#pragma once

#include <cstddef>
#include <cstdint>
#include <istream>
#include <ostream>
#include <string>
#include <vector>

#include <nlohmann/json.hpp>

namespace hxsd {

// Wire framing follows the 12-byte little-endian envelope style of the other
// native helpers: magic "HXSD" | version u16 (=1) | kind u16 | length u32.
// "HXSD" is deliberately distinct from causal speech VAD's "HXVD" so a speech
// VAD client and a Sortformer diarization client can never share a pipe.
inline constexpr char kMagic[4] = {'H', 'X', 'S', 'D'};
inline constexpr uint16_t kVersion = 1;
inline constexpr std::size_t kHeaderLen = 12;
inline constexpr std::size_t kMaxControlLen = 64 * 1024;
inline constexpr uint32_t kMaxPushSamples = 65536; // 4.096 s at 16 kHz
inline constexpr std::size_t kPushHeaderLen = 8;   // stream_id u32 | sample_count u32
inline constexpr std::size_t kMaxAudioLen = kPushHeaderLen + kMaxPushSamples * 4;
// stream_id u32 | first_frame u64 | frame_count u32 | output_count u32 |
// first_frame_end_sample u64 | buffered_samples u32
inline constexpr std::size_t kPushResponseHeaderLen = 32;
inline constexpr uint32_t kMaxStreamId = 65535;
inline constexpr std::size_t kMaxStreams = 16;
inline constexpr int kMaxThreads = 64;

// Sortformer / Nemotron-3-Diarization constants (verified against GGUF metadata).
inline constexpr uint32_t kMaxSpeakers = 8;
inline constexpr int kHopSamples = 160;           // 10 ms at 16 kHz
inline constexpr int kEncoderFrameSamples = 1280; // 80 ms = 8 mel hops
inline constexpr int kMaxLookaheadFrames = 40;    // 3.2 s right context ceiling (40 x 80 ms)
inline constexpr int kMaxSliceFrames = 340;       // 27.2 s offline-style chunk ceiling

enum class EnvelopeKind : uint16_t { Control = 1, Audio = 2 };

struct Envelope {
    EnvelopeKind kind = EnvelopeKind::Control;
    std::vector<uint8_t> payload;
};

enum class ReadResult { Ok, CleanEof, Error };

ReadResult read_envelope(std::istream& in, Envelope& out, std::string& code, std::string& message);
bool write_envelope(std::ostream& out, EnvelopeKind kind, const uint8_t* data, std::size_t len);
bool write_json(std::ostream& out, const nlohmann::json& msg);
bool write_error(std::ostream& out, const std::string& code, const std::string& message, bool fatal,
                 uint32_t stream_id = 0);

struct DeviceInfo {
    std::string name;
    std::string description;
    std::string backend;     // "cpu" or "Vulkan"
    std::string device_type; // "cpu", "gpu", "igpu", "accel", "unknown"
    std::string device_id;   // persistent PCI bus id; empty when unavailable
    uint64_t memory_total = 0;
    uint64_t memory_free = 0;
};

std::vector<DeviceInfo> enumerate_devices();

struct StartParams {
    std::string model_path;
    std::string device = "cpu";
    std::string device_id; // optional persistent PCI bus id for Vulkan
    int threads = 4;
    int slice_samples = 0;          // 0 = model default (9 encoder frames = 720 ms)
    int lookahead_samples = -1;     // -1 = recommended preset for the slice
    int segment_history_seconds = 600; // rolling per-stream history for segment queries (1..3600)
};

struct SegmentParams {
    float threshold = 0.5f;
    float neg_threshold = -1.0f; // < 0 = max(threshold - 0.15, 0.01)
    int min_speech_ms = 100;
    int min_silence_ms = 80;
    int speech_pad_ms = 0;
    uint32_t max_segments = 256;
    bool clear = false;
};

enum class CommandType {
    Start,
    ListDevices,
    CreateStream,
    CloseStream,
    ResetStream,
    FlushStream,
    GetSegments,
    Shutdown,
};

struct Command {
    CommandType type = CommandType::Shutdown;
    uint32_t stream_id = 0;
    StartParams start;
    SegmentParams segments;
};

bool parse_command(const std::vector<uint8_t>& payload, Command& cmd, std::string& code, std::string& message);
bool parse_push(const std::vector<uint8_t>& payload, uint32_t& stream_id, uint32_t& sample_count,
                const uint8_t*& sample_bytes, std::string& code, std::string& message);
void decode_f32_le(const uint8_t* data, std::size_t count, std::vector<float>& out);
bool write_push_response(std::ostream& out, uint32_t stream_id, uint64_t first_frame, uint32_t output_count,
                         uint64_t first_frame_end_sample, uint32_t buffered_samples, const float* probs,
                         uint32_t frame_count);

} // namespace hxsd
