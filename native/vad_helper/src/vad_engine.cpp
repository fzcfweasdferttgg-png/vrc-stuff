#include "vad_engine.hpp"

#include <algorithm>
#include <cctype>

namespace hxvad {
namespace {

bool equals_ignore_case(const std::string& a, const std::string& b) {
    return a.size() == b.size() && std::equal(a.begin(), a.end(), b.begin(), [](unsigned char x, unsigned char y) {
        return std::tolower(x) == std::tolower(y);
    });
}

bool is_vulkan_device(const DeviceInfo& info) {
    return equals_ignore_case(info.backend, "vulkan") ||
           info.name.rfind("Vulkan", 0) == 0;
}

} // namespace

VadEngine::~VadEngine() { shutdown(); }

bool VadEngine::load(const StartParams& params, std::string& code, std::string& message) {
    if (model_ != nullptr) {
        code = "already_started";
        message = "model is already loaded";
        return false;
    }
    const std::vector<DeviceInfo> devices = enumerate_devices();
    DeviceInfo selected;
    if (params.device == "vulkan") {
        const DeviceInfo* match = nullptr;
        for (const auto& info : devices) {
            if (!is_vulkan_device(info)) continue;
            if (!params.device_id.empty()) {
                if (!info.device_id.empty() && equals_ignore_case(info.device_id, params.device_id)) {
                    match = &info;
                    break;
                }
            } else if (match == nullptr) {
                match = &info;
            }
        }
        if (match == nullptr) {
            code = params.device_id.empty() ? "vulkan_unavailable" : "unknown_device";
            message = params.device_id.empty()
                          ? "no Vulkan device is available in the helper"
                          : "the selected Vulkan device id is not available in the helper";
            return false;
        }
        selected = *match;
    } else {
        for (const auto& info : devices) {
            if (info.name == "cpu") {
                selected = info;
                break;
            }
        }
        if (selected.name.empty()) selected = {"cpu", "CPU (vad.cpp kernels)", "cpu", "cpu", "", 0, 0};
    }

    vad_model_params mp = vad_model_default_params();
    mp.device = selected.name.c_str();
    mp.n_threads = params.threads;
    // vad.cpp reports loader details on stderr; protocol errors stay sanitized
    // and never echo model paths or internal source paths.
    model_ = vad_model_load(params.model_path.c_str(), mp);
    if (model_ == nullptr) {
        code = "model_load_failed";
        message = "model failed to load or is not a valid GGUF VAD artifact";
        return false;
    }
    if (vad_model_output(model_) != VAD_OUTPUT_SPEECH || vad_model_n_outputs(model_) != 1) {
        shutdown();
        code = "unsupported_output";
        message = "only single-output speech VAD models are supported";
        return false;
    }
    if (vad_model_max_lookahead_samples(model_) != 0) {
        shutdown();
        code = "non_causal_model";
        message = "models requiring future audio lookahead are not supported";
        return false;
    }
    const int sr = vad_model_sample_rate(model_);
    const int hop = vad_model_hop_samples(model_);
    if (sr != 16000 || hop <= 0) {
        shutdown();
        code = "unsupported_sample_rate";
        message = "model must produce speech frames from 16000 Hz mono audio";
        return false;
    }
    if (params.device == "vulkan" &&
        (!is_vulkan_device(selected) || selected.name != vad_model_device(model_))) {
        shutdown();
        code = "device_mismatch";
        message = "model did not activate the requested Vulkan device";
        return false;
    }
    info_.arch = vad_model_arch(model_);
    info_.device = vad_model_device(model_);
    info_.device_description = selected.description;
    info_.device_id = selected.device_id;
    info_.sample_rate = sr;
    info_.hop_samples = hop;
    info_.warmup_samples = vad_model_warmup_samples(model_);
    info_.max_lookahead_samples = vad_model_max_lookahead_samples(model_);
    return true;
}

bool VadEngine::find_stream(uint32_t stream_id, StreamSlot*& slot, std::string& code, std::string& message) {
    const auto it = streams_.find(stream_id);
    if (it == streams_.end()) {
        code = "unknown_stream";
        message = "stream_id has not been created";
        return false;
    }
    slot = &it->second;
    return true;
}

bool VadEngine::create_stream(uint32_t stream_id, std::string& code, std::string& message) {
    if (model_ == nullptr) {
        code = "not_started";
        message = "model is not loaded";
        return false;
    }
    if (streams_.count(stream_id) != 0) {
        code = "stream_exists";
        message = "stream_id already exists";
        return false;
    }
    if (streams_.size() >= kMaxStreams) {
        code = "too_many_streams";
        message = "maximum number of concurrent streams reached";
        return false;
    }
    vad_stream* s = vad_stream_new(model_);
    if (s == nullptr) {
        code = "stream_create_failed";
        message = "failed to create VAD stream";
        return false;
    }
    streams_.emplace(stream_id, StreamSlot{s, 0});
    return true;
}

bool VadEngine::close_stream(uint32_t stream_id, std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    vad_stream_free(slot->stream);
    streams_.erase(stream_id);
    return true;
}

bool VadEngine::reset_stream(uint32_t stream_id, std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    vad_stream_reset(slot->stream);
    slot->next_frame = 0;
    return true;
}

bool VadEngine::push(uint32_t stream_id, const uint8_t* sample_bytes, uint32_t sample_count, uint64_t& first_frame,
                     uint32_t& frame_count, const float*& probs, std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    decode_f32_le(sample_bytes, sample_count, decode_buf_);
    const int pending = vad_stream_n_pending(slot->stream, static_cast<int>(sample_count));
    if (pending < 0) {
        code = "inference_failed";
        message = "VAD pending-frame query failed";
        return false;
    }
    prob_buf_.resize(pending > 0 ? static_cast<std::size_t>(pending) : 1);
    const int produced = vad_stream_push(slot->stream, decode_buf_.data(), static_cast<int>(sample_count),
                                         prob_buf_.data(), pending);
    if (produced < 0 || produced > pending) {
        code = "inference_failed";
        message = "VAD stream push failed";
        return false;
    }
    first_frame = slot->next_frame;
    slot->next_frame += static_cast<uint64_t>(produced);
    frame_count = static_cast<uint32_t>(produced);
    probs = prob_buf_.data();
    return true;
}

bool VadEngine::flush(uint32_t stream_id, uint64_t& first_frame, uint32_t& frame_count, const float*& probs,
                      std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    const int pending = vad_stream_n_flush(slot->stream);
    if (pending < 0) {
        code = "inference_failed";
        message = "VAD flush query failed";
        return false;
    }
    prob_buf_.resize(pending > 0 ? static_cast<std::size_t>(pending) : 1);
    const int produced = vad_stream_flush(slot->stream, prob_buf_.data(), pending);
    if (produced < 0 || produced > pending) {
        code = "inference_failed";
        message = "VAD stream flush failed";
        return false;
    }
    first_frame = slot->next_frame;
    slot->next_frame += static_cast<uint64_t>(produced);
    frame_count = static_cast<uint32_t>(produced);
    probs = prob_buf_.data();
    return true;
}

void VadEngine::shutdown() {
    for (auto& kv : streams_) vad_stream_free(kv.second.stream);
    streams_.clear();
    if (model_ != nullptr) {
        vad_model_free(model_);
        model_ = nullptr;
    }
}

} // namespace hxvad
