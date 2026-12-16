#include "sortformer_engine.hpp"

#include <algorithm>
#include <cctype>
#include <cmath>
#include <set>
#include <utility>

namespace hxsd {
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

// Matches sortformer::new_session's model-card presets in the pinned vad.cpp:
// 9 + 4 frames (1.04 s), 6 + 2 frames (0.64 s), 3 + 1 frames (0.32 s), else
// half the chunk (or the offline 40-frame right context for large chunks).
int recommended_lookahead_frames(int slice_frames) {
    switch (slice_frames) {
        case 9: return 4;
        case 6: return 2;
        case 3: return 1;
        default: return std::min(kMaxLookaheadFrames, slice_frames >= kMaxSliceFrames ? kMaxLookaheadFrames
                                                                                      : slice_frames / 2);
    }
}

} // namespace

SortformerEngine::~SortformerEngine() { shutdown(); }

bool SortformerEngine::load(const StartParams& params, std::string& code, std::string& message) {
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
        if (selected.name.empty()) {
            selected.name = "cpu";
            selected.description = "CPU (vad.cpp kernels)";
            selected.backend = "cpu";
            selected.device_type = "cpu";
        }
    }

    vad_model_params mp = vad_model_default_params();
    mp.device = selected.name.c_str();
    mp.n_threads = params.threads;
    // vad.cpp reports loader details on stderr; protocol errors stay sanitized
    // and never echo model paths or internal source paths.
    model_ = vad_model_load(params.model_path.c_str(), mp);
    if (model_ == nullptr) {
        code = "model_load_failed";
        message = "model failed to load or is not a valid GGUF diarization artifact";
        return false;
    }
    if (vad_model_output(model_) != VAD_OUTPUT_SPEAKERS) {
        shutdown();
        code = "unsupported_output";
        message = "only per-speaker diarization models are supported; speech VAD and smart-turn models are not accepted";
        return false;
    }
    const int n_outputs = vad_model_n_outputs(model_);
    if (n_outputs < 1 || n_outputs > static_cast<int>(kMaxSpeakers)) {
        shutdown();
        code = "unsupported_output";
        message = "diarization model output channel count exceeds the 8-speaker limit";
        return false;
    }
    const int sr = vad_model_sample_rate(model_);
    const int hop = vad_model_hop_samples(model_);
    if (sr != 16000 || hop != kHopSamples) {
        shutdown();
        code = "unsupported_sample_rate";
        message = "Sortformer diarization requires 16000 Hz mono audio and 10 ms output frames";
        return false;
    }
    if (params.device == "vulkan" &&
        (!is_vulkan_device(selected) || selected.name != vad_model_device(model_))) {
        shutdown();
        code = "device_mismatch";
        message = "model did not activate the requested Vulkan device";
        return false;
    }

    const int slice_frames = params.slice_samples > 0
                                 ? std::max(1, (params.slice_samples + kEncoderFrameSamples - 1) / kEncoderFrameSamples)
                                 : 9;
    int lookahead_frames = 0;
    if (params.lookahead_samples >= 0) {
        lookahead_frames = (params.lookahead_samples + kEncoderFrameSamples - 1) / kEncoderFrameSamples;
        if (lookahead_frames > kMaxLookaheadFrames) {
            shutdown();
            code = "invalid_stream_config";
            message = "lookahead_samples exceeds the model maximum of 3200 ms";
            return false;
        }
    } else {
        lookahead_frames = recommended_lookahead_frames(slice_frames);
    }
    stream_params_.slice_samples = slice_frames * kEncoderFrameSamples;
    stream_params_.lookahead_samples = lookahead_frames * kEncoderFrameSamples;

    info_.arch = vad_model_arch(model_);
    info_.device = vad_model_device(model_);
    info_.device_description = selected.description;
    info_.device_id = selected.device_id;
    info_.sample_rate = sr;
    info_.hop_samples = hop;
    info_.warmup_samples = vad_model_warmup_samples(model_);
    info_.output_count = n_outputs;
    info_.max_lookahead_samples = vad_model_max_lookahead_samples(model_);
    info_.slice_samples = stream_params_.slice_samples;
    info_.lookahead_samples = stream_params_.lookahead_samples;
    info_.input_buffer_latency_samples = stream_params_.slice_samples + stream_params_.lookahead_samples;
    max_history_frames_ = static_cast<std::size_t>(params.segment_history_seconds) * (16000 / kHopSamples);
    return true;
}

bool SortformerEngine::find_stream(uint32_t stream_id, StreamSlot*& slot, std::string& code, std::string& message) {
    const auto it = streams_.find(stream_id);
    if (it == streams_.end()) {
        code = "unknown_stream";
        message = "stream_id has not been created";
        return false;
    }
    slot = &it->second;
    return true;
}

bool SortformerEngine::create_stream(uint32_t stream_id, std::string& code, std::string& message) {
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
    vad_stream* s = vad_stream_new_with_params(model_, stream_params_);
    if (s == nullptr) {
        code = "stream_create_failed";
        message = "failed to create Sortformer stream";
        return false;
    }
    streams_.emplace(stream_id, StreamSlot{s, 0, 0, 0, {}, false});
    return true;
}

bool SortformerEngine::close_stream(uint32_t stream_id, std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    vad_stream_free(slot->stream);
    streams_.erase(stream_id);
    return true;
}

bool SortformerEngine::reset_stream(uint32_t stream_id, std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    vad_stream_reset(slot->stream);
    slot->next_frame = 0;
    slot->total_pushed_samples = 0;
    slot->history_start_frame = 0;
    slot->history.clear();
    slot->flushed = false;
    return true;
}

void SortformerEngine::append_history(StreamSlot& slot, const float* probs, uint32_t frame_count) {
    if (frame_count == 0) return;
    const std::size_t n_out = static_cast<std::size_t>(info_.output_count);
    if (frame_count >= max_history_frames_) {
        slot.history_start_frame = slot.next_frame - max_history_frames_;
        slot.history.assign(probs + static_cast<std::size_t>(frame_count - max_history_frames_) * n_out,
                            probs + static_cast<std::size_t>(frame_count) * n_out);
        return;
    }
    const std::size_t old_frames = slot.history.size() / n_out;
    if (old_frames + frame_count > max_history_frames_) {
        const std::size_t drop = old_frames + frame_count - max_history_frames_;
        slot.history.erase(slot.history.begin(), slot.history.begin() + drop * n_out);
        slot.history_start_frame += drop;
    }
    slot.history.insert(slot.history.end(), probs, probs + static_cast<std::size_t>(frame_count) * n_out);
}

void SortformerEngine::respond(StreamSlot& slot, uint64_t batch_first_frame, uint64_t& first_frame,
                               uint32_t& output_count, uint64_t& first_frame_end_sample,
                               uint32_t& buffered_samples, const float*& probs) const {
    first_frame = batch_first_frame;
    output_count = static_cast<uint32_t>(info_.output_count);
    first_frame_end_sample = (first_frame + 1) * static_cast<uint64_t>(info_.hop_samples);
    const int buffered = vad_stream_n_buffered(slot.stream);
    buffered_samples = buffered > 0 ? static_cast<uint32_t>(buffered) : 0;
    probs = prob_buf_.data();
}

bool SortformerEngine::push(uint32_t stream_id, const uint8_t* sample_bytes, uint32_t sample_count,
                            uint64_t& first_frame, uint32_t& frame_count, uint32_t& output_count,
                            uint64_t& first_frame_end_sample, uint32_t& buffered_samples, const float*& probs,
                            std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    if (slot->flushed) {
        code = "stream_flushed";
        message = "stream was flushed; reset_stream before pushing more audio";
        return false;
    }
    decode_f32_le(sample_bytes, sample_count, decode_buf_);
    const int pending = vad_stream_n_pending(slot->stream, static_cast<int>(sample_count));
    if (pending < 0 || pending > static_cast<int>(kMaxPushSamples)) {
        code = "inference_failed";
        message = "Sortformer pending-frame query failed";
        return false;
    }
    prob_buf_.resize(static_cast<std::size_t>(pending > 0 ? pending : 1) * info_.output_count);
    const int produced = vad_stream_push(slot->stream, decode_buf_.data(), static_cast<int>(sample_count),
                                         prob_buf_.data(), pending);
    if (produced < 0 || produced > pending) {
        code = "inference_failed";
        message = "Sortformer stream push failed";
        return false;
    }
    const uint64_t batch_first_frame = slot->next_frame;
    slot->next_frame += static_cast<uint64_t>(produced);
    slot->total_pushed_samples += sample_count;
    if (produced > 0) append_history(*slot, prob_buf_.data(), static_cast<uint32_t>(produced));
    frame_count = static_cast<uint32_t>(produced);
    respond(*slot, batch_first_frame, first_frame, output_count, first_frame_end_sample, buffered_samples, probs);
    return true;
}

bool SortformerEngine::flush(uint32_t stream_id, uint64_t& first_frame, uint32_t& frame_count,
                             uint32_t& output_count, uint64_t& first_frame_end_sample,
                             uint32_t& buffered_samples, const float*& probs, std::string& code,
                             std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;
    const int pending = vad_stream_n_flush(slot->stream);
    if (pending < 0 || pending > static_cast<int>(kMaxPushSamples)) {
        code = "inference_failed";
        message = "Sortformer flush query failed";
        return false;
    }
    prob_buf_.resize(static_cast<std::size_t>(pending > 0 ? pending : 1) * info_.output_count);
    const int produced = vad_stream_flush(slot->stream, prob_buf_.data(), pending);
    if (produced < 0 || produced > pending) {
        code = "inference_failed";
        message = "Sortformer stream flush failed";
        return false;
    }
    const uint64_t batch_first_frame = slot->next_frame;
    slot->next_frame += static_cast<uint64_t>(produced);
    slot->flushed = true;
    if (produced > 0) append_history(*slot, prob_buf_.data(), static_cast<uint32_t>(produced));
    frame_count = static_cast<uint32_t>(produced);
    respond(*slot, batch_first_frame, first_frame, output_count, first_frame_end_sample, buffered_samples, probs);
    return true;
}

bool SortformerEngine::get_segments(uint32_t stream_id, const SegmentParams& params, nlohmann::json& out,
                                    std::string& code, std::string& message) {
    StreamSlot* slot = nullptr;
    if (!find_stream(stream_id, slot, code, message)) return false;

    const std::size_t n_out = static_cast<std::size_t>(info_.output_count);
    const std::size_t n_frames = slot->history.size() / n_out;
    const uint64_t history_end_frame = slot->history_start_frame + n_frames;
    const int64_t history_end_sample = static_cast<int64_t>(history_end_frame) * info_.hop_samples;
    const bool truncated = slot->history_start_frame > 0;

    nlohmann::json segments = nlohmann::json::array();
    nlohmann::json overlaps = nlohmann::json::array();
    bool overlaps_truncated = false;

    if (n_frames > 0) {
        vad_segment_params vp = vad_segment_default_params();
        vp.threshold = params.threshold;
        vp.neg_threshold = params.neg_threshold;
        vp.min_speech_ms = params.min_speech_ms;
        vp.min_silence_ms = params.min_silence_ms;
        vp.speech_pad_ms = params.speech_pad_ms;
        vp.max_speech_s = 0.0f;

        // Evaluate all segments in the bounded history (up to 4096) so overlap
        // regions are complete, then return up to max_segments in the response.
        constexpr int kMaxEvaluatedSegments = 4096;
        std::vector<vad_segment> found(kMaxEvaluatedSegments);
        const int total_found = vad_segments_from_probs(
            slot->history.data(), static_cast<int>(n_frames), info_.output_count, info_.hop_samples,
            info_.sample_rate, history_end_sample, vp, found.data(), kMaxEvaluatedSegments);
        const int n_found = std::min(total_found, kMaxEvaluatedSegments);
        if (total_found > kMaxEvaluatedSegments) {
            code = "too_many_segments";
            message = "segment history contains too many segments; narrow the time range or use clear";
            return false;
        }

        struct Event { int64_t sample; int delta; int channel; };
        std::vector<Event> events;
        events.reserve(static_cast<std::size_t>(n_found) * 2);
        for (int i = 0; i < n_found; ++i) {
            events.push_back({found[i].start, 1, found[i].channel});
            events.push_back({found[i].end, -1, found[i].channel});
        }
        std::sort(events.begin(), events.end(), [](const Event& a, const Event& b) {
            if (a.sample != b.sample) return a.sample < b.sample;
            return a.delta < b.delta; // ends before starts at the same sample
        });

        std::multiset<int> active;
        int64_t overlap_start = -1;
        std::vector<int> overlap_speakers;
        auto close_overlap = [&](int64_t end_sample) {
            if (overlap_start < 0) return;
            if (static_cast<int>(overlaps.size()) < 256) {
                uint32_t mask = 0;
                for (const int ch : overlap_speakers) mask |= (1u << ch);
                overlaps.push_back({
                    {"start_sample", overlap_start},
                    {"end_sample", end_sample},
                    {"start_ms", overlap_start / 16},
                    {"end_ms", end_sample / 16},
                    {"speakers", overlap_speakers},
                    {"speaker_mask", mask},
                    {"speaker_count", static_cast<uint32_t>(overlap_speakers.size())},
                });
            } else {
                overlaps_truncated = true;
            }
            overlap_start = -1;
            overlap_speakers.clear();
        };
        for (std::size_t i = 0; i < events.size();) {
            const int64_t pos = events[i].sample;
            while (i < events.size() && events[i].sample == pos) {
                if (events[i].delta < 0) active.erase(active.find(events[i].channel));
                else active.insert(events[i].channel);
                ++i;
            }
            if (active.size() >= 2) {
                // Close and reopen whenever the active speaker set changes so
                // every overlap interval names the exact speakers involved.
                if (overlap_start >= 0) close_overlap(pos);
                overlap_start = pos;
                overlap_speakers.assign(active.begin(), active.end());
            } else if (overlap_start >= 0) {
                close_overlap(pos);
            }
        }
        if (overlap_start >= 0) close_overlap(history_end_sample);

        auto overlaps_range = [&](int64_t start_sample, int64_t end_sample) -> int64_t {
            int64_t overlap_samples = 0;
            for (const auto& ov : overlaps) {
                const int64_t s = ov["start_sample"].get<int64_t>();
                const int64_t e = ov["end_sample"].get<int64_t>();
                if (e <= start_sample) continue;
                if (s >= end_sample) break;
                overlap_samples += std::max<int64_t>(0, std::min(end_sample, e) - std::max(start_sample, s));
            }
            return overlap_samples;
        };

        const int n_return = std::min(n_found, static_cast<int>(params.max_segments));
        for (int i = 0; i < n_return; ++i) {
            const int64_t start_frame = std::max<int64_t>(found[i].start / info_.hop_samples,
                                                          static_cast<int64_t>(slot->history_start_frame));
            const int64_t end_frame = std::max<int64_t>(found[i].end / info_.hop_samples, start_frame);
            double sum = 0.0;
            double peak = 0.0;
            int64_t counted = 0;
            for (int64_t f = start_frame; f < end_frame && f < static_cast<int64_t>(history_end_frame); ++f) {
                const float v = slot->history[static_cast<std::size_t>(f - static_cast<int64_t>(slot->history_start_frame)) * n_out +
                                              found[i].channel];
                sum += v;
                peak = std::max(peak, static_cast<double>(v));
                ++counted;
            }
            const int64_t ov_samples = overlaps_range(found[i].start, found[i].end);
            segments.push_back({
                {"speaker", found[i].channel},
                {"speaker_mask", 1u << found[i].channel},
                {"start_sample", found[i].start},
                {"end_sample", found[i].end},
                {"start_ms", found[i].start / 16},
                {"end_ms", found[i].end / 16},
                {"mean_probability", counted > 0 ? sum / counted : 0.0},
                {"peak_probability", peak},
                {"overlap", ov_samples > 0},
                {"overlap_samples", ov_samples},
                {"final", slot->flushed || found[i].end < history_end_sample},
            });
        }

        out = {{"type", "segments"},
               {"stream_id", stream_id},
               {"history_start_frame", slot->history_start_frame},
               {"history_end_frame", history_end_frame},
               {"history_end_sample", history_end_sample},
               {"truncated", truncated || n_found < total_found},
               {"segments_truncated", n_return < n_found},
               {"overlaps_truncated", overlaps_truncated},
               {"flushed", slot->flushed},
               {"segments", std::move(segments)},
               {"overlaps", std::move(overlaps)}};
    } else {
        out = {{"type", "segments"},
               {"stream_id", stream_id},
               {"history_start_frame", slot->history_start_frame},
               {"history_end_frame", history_end_frame},
               {"history_end_sample", history_end_sample},
               {"truncated", truncated},
               {"segments_truncated", false},
               {"overlaps_truncated", false},
               {"flushed", slot->flushed},
               {"segments", std::move(segments)},
               {"overlaps", std::move(overlaps)}};
    }
    if (params.clear) {
        slot->history.clear();
        slot->history_start_frame = history_end_frame;
    }
    return true;
}

void SortformerEngine::shutdown() {
    for (auto& kv : streams_) vad_stream_free(kv.second.stream);
    streams_.clear();
    if (model_ != nullptr) {
        vad_model_free(model_);
        model_ = nullptr;
    }
}

} // namespace hxsd
