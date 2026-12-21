#include "voice_engine.hpp"

#include <algorithm>
#include <cctype>
#include <chrono>
#include <cmath>
#include <cstdlib>

namespace hxve {
namespace {

bool equals_ignore_case(const std::string& a, const std::string& b) {
    return a.size() == b.size() && std::equal(a.begin(), a.end(), b.begin(), [](unsigned char x, unsigned char y) {
        return std::tolower(x) == std::tolower(y);
    });
}

bool set_env(const char* key, const std::string& value) {
#ifdef _WIN32
    return _putenv_s(key, value.c_str()) == 0;
#else
    return setenv(key, value.c_str(), 1) == 0;
#endif
}

bool valid_family_string(const std::string& family) {
    if (family.empty() || family.size() > 256) return false;
    return std::none_of(family.begin(), family.end(), [](unsigned char ch) {
        return std::iscntrl(ch) != 0 || std::isspace(ch) != 0;
    });
}

} // namespace

VoiceEngine::~VoiceEngine() { shutdown(); }

bool VoiceEngine::load(const StartParams& params, std::string& code, std::string& message) {
    if (ctx_ != nullptr) {
        code = "already_started";
        message = "model is already loaded";
        return false;
    }
    const std::vector<DeviceInfo> devices = enumerate_devices();
    DeviceInfo selected;
    if (params.device == "vulkan") {
        for (const auto& info : devices) {
            if (info.is_gpu && !info.device_id.empty() && equals_ignore_case(info.device_id, params.device_id)) {
                selected = info;
                break;
            }
        }
        if (selected.name.empty()) {
            code = devices.empty() ? "vulkan_unavailable" : "unknown_device";
            message = "the selected Vulkan PCI device is not available in the helper";
            return false;
        }
    } else {
        for (const auto& info : devices) {
            if (!info.is_gpu && (equals_ignore_case(info.name, "cpu") || info.device_type == "cpu")) {
                selected = info;
                break;
            }
        }
        if (selected.name.empty()) {
            selected.name = "cpu";
            selected.description = "CPU";
            selected.device_type = "cpu";
        }
    }

    // Configure the process-global backend before its lazy first creation.
    // The exact BDF has already been matched above. The backend accepts its
    // stable Vulkan name as a selector; active_device is verified after load.
    const std::string device_selector = params.device == "vulkan" ? selected.name : std::string("cpu");
    const std::string threads_str = std::to_string(params.threads);
    if (!set_env("VOICEDETECT_DEVICE", device_selector) ||
        !set_env("VOICEDETECT_THREADS", threads_str)) {
        code = "environment_failed";
        message = "failed to configure the native backend environment";
        return false;
    }

    ctx_ = voicedetect_capi_load(params.model_path.c_str());
    if (ctx_ == nullptr) {
        code = "model_load_failed";
        message = "model failed to load or is not a valid voice-detect GGUF artifact";
        return false;
    }

    const char* family_c = voicedetect_capi_encoder_family(ctx_);
    const char* arch_c = voicedetect_capi_encoder_arch(ctx_);
    const char* name_c = voicedetect_capi_encoder_name(ctx_);
    const int dim = voicedetect_capi_embedding_dim(ctx_);
    info_.encoder_family = family_c ? family_c : "";
    info_.arch = arch_c ? arch_c : "";
    info_.encoder_name = name_c ? name_c : "";
    info_.dim = dim > 0 ? static_cast<uint32_t>(dim) : 0;
    info_.abi_version = voicedetect_capi_abi_version();
    info_.selected_device = selected.name;
    info_.device_id = selected.device_id;
    info_.threads = params.threads;
    info_.max_pending_jobs = params.max_pending_jobs;

    if (info_.dim == 0 || info_.dim > kMaxEmbeddingDim || !valid_family_string(info_.encoder_family)) {
        shutdown();
        code = "unsupported_model";
        message = "model has an unsupported embedding dimension or encoder family";
        return false;
    }
    if (!params.expected_encoder_family.empty() && params.expected_encoder_family != info_.encoder_family) {
        shutdown();
        code = "encoder_family_mismatch";
        message = "loaded model encoder family does not match the expected family";
        return false;
    }

    // Force lazy backend creation with a short silent probe so an explicit
    // Vulkan selection that fell back to CPU is caught at startup, not later.
    const std::vector<float> silence(kProbeSamples, 0.0f);
    float* probe_vec = nullptr;
    int probe_dim = 0;
    const int rc = voicedetect_capi_embed_pcm(ctx_, silence.data(), static_cast<int>(silence.size()),
                                              static_cast<int>(kSampleRate), &probe_vec, &probe_dim);
    voicedetect_capi_free_vec(probe_vec);
    if (rc != 0 || probe_dim != dim) {
        shutdown();
        code = "backend_probe_failed";
        message = "native backend failed to compute the startup probe";
        return false;
    }
    const char* active_c = voicedetect_capi_active_device(ctx_);
    info_.active_device = active_c ? active_c : "";
    if (!equals_ignore_case(info_.active_device, selected.name)) {
        shutdown();
        code = "device_mismatch";
        message = "native backend did not activate the requested device";
        return false;
    }
    return true;
}

bool VoiceEngine::embed_pcm(const std::vector<float>& pcm, std::vector<float>& out_vector,
                            double& out_compute_ms, std::string& code, std::string& message) {
    if (ctx_ == nullptr) {
        code = "not_started";
        message = "model is not loaded";
        return false;
    }
    if (pcm.empty() || pcm.size() > kMaxUtteranceSamples) {
        code = "invalid_frame";
        message = "PCM sample count is outside the supported utterance bound";
        return false;
    }
    const auto t0 = std::chrono::steady_clock::now();
    float* vec = nullptr;
    int dim = 0;
    const int rc = voicedetect_capi_embed_pcm(ctx_, pcm.data(), static_cast<int>(pcm.size()),
                                              static_cast<int>(kSampleRate), &vec, &dim);
    const auto t1 = std::chrono::steady_clock::now();
    out_compute_ms = std::chrono::duration<double, std::milli>(t1 - t0).count();
    if (rc != 0 || vec == nullptr || dim != static_cast<int>(info_.dim)) {
        voicedetect_capi_free_vec(vec);
        code = "embed_failed";
        message = "native embedding computation failed";
        return false;
    }
    out_vector.assign(vec, vec + dim);
    voicedetect_capi_free_vec(vec);
    for (const float value : out_vector) {
        if (!std::isfinite(value)) {
            out_vector.clear();
            code = "non_finite_embedding";
            message = "native embedding contained non-finite values";
            return false;
        }
    }
    return true;
}

void VoiceEngine::shutdown() {
    if (ctx_ != nullptr) {
        voicedetect_capi_free(ctx_);
        ctx_ = nullptr;
    }
    // Release the process-global ggml backend (including Vulkan buffers) only
    // after every voicedetect_ctx has been freed.
    voicedetect_capi_shutdown();
}

} // namespace hxve
