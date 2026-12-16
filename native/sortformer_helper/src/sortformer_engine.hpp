#pragma once

#include <cstdint>
#include <map>
#include <string>
#include <vector>

#include "protocol.hpp"
#include "vad.h"

namespace hxsd {

struct ModelInfo {
    std::string arch;
    std::string device;
    std::string device_description;
    std::string device_id;
    int sample_rate = 0;
    int hop_samples = 0;
    int warmup_samples = 0;
    int output_count = 0;
    int max_lookahead_samples = 0;
    int slice_samples = 0;
    int lookahead_samples = 0;
    int input_buffer_latency_samples = 0;
};

// Owns one loaded Sortformer / Nemotron-3-Diarization model and up to
// kMaxStreams independent chunked vad_stream sessions. Contains no gating,
// utterance assembly, identity registry, routing, or channel policy.
class SortformerEngine {
public:
    SortformerEngine() = default;
    ~SortformerEngine();
    SortformerEngine(const SortformerEngine&) = delete;
    SortformerEngine& operator=(const SortformerEngine&) = delete;

    bool load(const StartParams& params, std::string& code, std::string& message);
    const ModelInfo& info() const { return info_; }

    bool create_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool close_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool reset_stream(uint32_t stream_id, std::string& code, std::string& message);
    bool push(uint32_t stream_id, const uint8_t* sample_bytes, uint32_t sample_count, uint64_t& first_frame,
              uint32_t& frame_count, uint32_t& output_count, uint64_t& first_frame_end_sample,
              uint32_t& buffered_samples, const float*& probs, std::string& code, std::string& message);
    bool flush(uint32_t stream_id, uint64_t& first_frame, uint32_t& frame_count, uint32_t& output_count,
               uint64_t& first_frame_end_sample, uint32_t& buffered_samples, const float*& probs,
               std::string& code, std::string& message);
    bool get_segments(uint32_t stream_id, const SegmentParams& params, nlohmann::json& out,
                      std::string& code, std::string& message);
    void shutdown();

private:
    struct StreamSlot {
        vad_stream* stream = nullptr;
        uint64_t next_frame = 0;
        uint64_t total_pushed_samples = 0;
        uint64_t history_start_frame = 0;
        std::vector<float> history;
        bool flushed = false;
    };

    bool find_stream(uint32_t stream_id, StreamSlot*& slot, std::string& code, std::string& message);
    void append_history(StreamSlot& slot, const float* probs, uint32_t frame_count);
    void respond(StreamSlot& slot, uint64_t batch_first_frame, uint64_t& first_frame, uint32_t& output_count,
                 uint64_t& first_frame_end_sample, uint32_t& buffered_samples, const float*& probs) const;

    vad_model* model_ = nullptr;
    vad_stream_params stream_params_{};
    ModelInfo info_;
    std::size_t max_history_frames_ = 60000;
    std::map<uint32_t, StreamSlot> streams_;
    std::vector<float> decode_buf_;
    std::vector<float> prob_buf_;
};

} // namespace hxsd
