#pragma once

#include <cstdint>
#include <string>
#include <vector>

#include "protocol.hpp"
#include "voicedetect_capi.h"

namespace hxve {

struct ModelInfo {
    int abi_version = 0;
    std::string arch;
    std::string encoder_name;
    std::string encoder_family;
    uint32_t dim = 0;
    std::string selected_device;
    std::string active_device;
    std::string device_id;
    uint32_t threads = 4;
    uint32_t max_pending_jobs = 8;
};

// Owns one loaded voice-detect model context in this helper process.
// All embed_pcm calls are serialized by the host worker loop because the
// underlying ggml backend is a process-global singleton without a mutex.
class VoiceEngine {
public:
    VoiceEngine() = default;
    ~VoiceEngine();
    VoiceEngine(const VoiceEngine&) = delete;
    VoiceEngine& operator=(const VoiceEngine&) = delete;

    bool load(const StartParams& params, std::string& code, std::string& message);
    bool is_loaded() const { return ctx_ != nullptr; }
    const ModelInfo& info() const { return info_; }

    bool embed_pcm(const std::vector<float>& pcm, std::vector<float>& out_vector,
                   double& out_compute_ms, std::string& code, std::string& message);
    void shutdown();

private:
    voicedetect_ctx* ctx_ = nullptr;
    ModelInfo info_;
};

} // namespace hxve
