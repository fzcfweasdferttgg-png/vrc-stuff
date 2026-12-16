#pragma once

#include <cstddef>
#include <cstdint>
#include <istream>
#include <ostream>
#include <string>
#include <vector>

#include <nlohmann/json.hpp>

namespace hxve {

// 12-byte little-endian envelope: magic "HXVE" | version u16 (=1) | kind u16 |
// length u32. "HXVE" is distinct from Sortformer ("HXSD") and causal speech
// VAD ("HXVD") so helper pipes can never be mixed by accident.
inline constexpr char kMagic[4] = {'H', 'X', 'V', 'E'};
inline constexpr uint16_t kVersion = 1;
inline constexpr std::size_t kHeaderLen = 12;
// Bounded control payload: large enough for a worst-case 16,384-dim JSON
// float array (~256 KiB) while still rejecting unbounded frames.
inline constexpr std::size_t kMaxControlLen = 256 * 1024;
inline constexpr uint32_t kSampleRate = 16000;
inline constexpr uint32_t kMaxUtteranceSamples = kSampleRate * 60; // 60 s ceiling
inline constexpr std::size_t kMaxAudioLen = kMaxUtteranceSamples * 4;
inline constexpr uint32_t kMaxThreads = 64;
inline constexpr uint32_t kMaxPendingJobs = 32;
inline constexpr uint32_t kMaxEmbeddingDim = 16384;
inline constexpr uint32_t kProbeSamples = 1600; // 100 ms silent backend probe
inline constexpr uint32_t kMinJobTimeoutMs = 100;
inline constexpr uint32_t kDefaultJobTimeoutMs = 10000;
inline constexpr uint32_t kMaxJobTimeoutMs = 120000;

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
                 uint64_t utterance_id = 0, bool has_utterance_id = false);

struct DeviceInfo {
    std::string name;
    std::string description;
    std::string device_type; // "cpu", "gpu", "igpu", "accel", "unknown"
    std::string device_id;   // persistent PCI bus id (e.g. "0000:03:00.0"), or ""
    bool is_gpu = false;
};

std::vector<DeviceInfo> enumerate_devices();

struct StartParams {
    std::string model_path;
    std::string device = "cpu"; // "cpu" or "vulkan"
    std::string device_id;      // required persistent PCI bus id for vulkan
    uint32_t threads = 4;
    uint32_t max_pending_jobs = 8;
    std::string expected_encoder_family; // optional exact family assertion
    std::string artifact_sha256;         // optional lowercase 64-hex identity
};

struct EmbedParams {
    uint64_t utterance_id = 0;
    uint32_t sample_count = 0;
    uint32_t sample_rate = kSampleRate;
    uint32_t timeout_ms = kDefaultJobTimeoutMs;
};

enum class CommandType {
    ListDevices,
    Start,
    Embed,
    Cancel,
    Ping,
    Shutdown,
};

struct Command {
    CommandType type = CommandType::Shutdown;
    StartParams start;
    EmbedParams embed;
    uint64_t utterance_id = 0;
};

bool parse_command(const std::vector<uint8_t>& payload, Command& cmd, std::string& code, std::string& message);
bool parse_embed_pcm(const std::vector<uint8_t>& payload, uint32_t expected_samples,
                     std::vector<float>& out, std::string& code, std::string& message);

} // namespace hxve
