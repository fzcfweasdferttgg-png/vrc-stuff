#pragma once

#include <cstdint>
#include <map>
#include <string>
#include <vector>

#include "protocol.hpp"
#include "vad.h"

namespace hxvad {

struct ModelInfo {
    std::string arch;
    std::string device;
    std::string device_description;
    std::string device_id;
    int sample_rate = 0;
    int hop_samples = 0;
    int warmup_samples = 0;
    int max_lookahead_samples = 0;
};

// Owns one loaded causal speech-VAD model and up to kMaxStreams independent
// vad_stream sessions. Contains no gating, routing, or channel policy.
class VadEngine {
public:
    VadEngine() = default;
    ~VadEngine();
    VadEngine(const VadEngine&) = delete;
    VadEngine& operator=(const VadEngine&) = delete;

    bool load(const StartParams& params, std::string& code, std::string& message);
    const ModelInfo& info() const { return info_; }

    bool create_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool close_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool reset_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool push(uint32_t stream_id, const uint8_t* sample_bytes, uint32_t sample_count, uint64_t& first_frame,
              uint32_t& frame_count, const float*& probs, std::string& code, std::string& message);
    bool flush(uint32_t stream_id, uint64_t& first_frame, uint32_t& frame_count, const float*& probs,
               std::string& code, std::string& message);
    void shutdown();

private:
    struct StreamSlot {
        vad_stream* stream = nullptr;
        uint64_t next_frame = 0;
    };

    bool find_stream(uint32_t stream_id, StreamSlot*& slot, std::string& code, std::string& message);

    vad_model* model_ = nullptr;
    ModelInfo info_;
    std::map<uint32_t, StreamSlot> streams_;
    std::vector<float> decode_buf_;
    std::vector<float> prob_buf_;
};

} // namespace hxvad
