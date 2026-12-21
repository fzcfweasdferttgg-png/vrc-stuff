#include "protocol.hpp"

#include <algorithm>
#include <cctype>
#include <cstring>
#include <limits>

#include "voicedetect_capi.h"

#ifdef PROTOTYPE_1_WITH_VULKAN
#include "vulkan_identity.hpp"
#endif

namespace hxve {
namespace {

uint16_t read_u16(const uint8_t* p) {
    return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}

uint32_t read_u32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

void write_u16(uint8_t* p, uint16_t v) {
    p[0] = static_cast<uint8_t>(v & 0xff);
    p[1] = static_cast<uint8_t>((v >> 8) & 0xff);
}

void write_u32(uint8_t* p, uint32_t v) {
    p[0] = static_cast<uint8_t>(v & 0xff);
    p[1] = static_cast<uint8_t>((v >> 8) & 0xff);
    p[2] = static_cast<uint8_t>((v >> 16) & 0xff);
    p[3] = static_cast<uint8_t>((v >> 24) & 0xff);
}

bool read_exact(std::istream& in, uint8_t* dst, std::size_t n) {
    in.read(reinterpret_cast<char*>(dst), static_cast<std::streamsize>(n));
    return in.good();
}

bool valid_device_id(const std::string& id) {
    if (id.size() != 12 || id[4] != ':' || id[7] != ':' || id[10] != '.') return false;
    return std::all_of(id.begin(), id.end(), [](unsigned char ch) {
        return std::isxdigit(ch) != 0 || ch == ':' || ch == '.';
    });
}

bool valid_family(const std::string& family) {
    if (family.size() > 256) return false;
    return std::none_of(family.begin(), family.end(), [](unsigned char ch) {
        return std::iscntrl(ch) != 0 || std::isspace(ch) != 0;
    });
}

bool valid_sha256_hex(const std::string& hex) {
    return hex.size() == 64 && std::all_of(hex.begin(), hex.end(), [](unsigned char ch) {
        return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f');
    });
}

bool read_uint(const nlohmann::json& obj, const char* key, uint64_t lo, uint64_t hi, uint64_t& out,
               std::string& code, std::string& message) {
    const auto it = obj.find(key);
    if (it == obj.end() || !it->is_number_unsigned()) {
        code = "invalid_command";
        message = std::string("'") + key + "' must be an unsigned integer";
        return false;
    }
    const uint64_t v = it->get<uint64_t>();
    if (v < lo || v > hi) {
        code = "invalid_command";
        message = std::string("'") + key + "' is outside the supported range";
        return false;
    }
    out = v;
    return true;
}

bool read_optional_uint(const nlohmann::json& obj, const char* key, uint64_t lo, uint64_t hi,
                        uint64_t& out, std::string& code, std::string& message) {
    if (obj.find(key) == obj.end()) return true;
    return read_uint(obj, key, lo, hi, out, code, message);
}

} // namespace

std::vector<DeviceInfo> enumerate_devices() {
    std::vector<DeviceInfo> out;
    const int count = voicedetect_capi_device_count();
    for (int i = 0; i < count; ++i) {
        const char* name = "";
        const char* description = "";
        const char* device_id = "";
        int is_gpu = 0;
        if (!voicedetect_capi_device_info(i, &name, &description, &device_id, &is_gpu)) continue;
        DeviceInfo info;
        info.name = name ? name : "";
        info.description = description ? description : "";
        info.device_id = device_id ? device_id : "";
        info.is_gpu = is_gpu != 0;
        if (info.name == "cpu" || info.name == "CPU") {
            info.device_type = "cpu";
        } else if (info.is_gpu) {
            info.device_type = "gpu";
        } else {
            info.device_type = "unknown";
        }
        out.push_back(std::move(info));
    }
#ifdef PROTOTYPE_1_WITH_VULKAN
    const auto identities = prototype_1::enumerate_windows_vulkan_identities();
    for (auto& info : out) {
        if (info.device_id.empty() && info.is_gpu) {
            info.device_id = prototype_1::select_unique_bdf(identities, info.description);
        }
    }
#endif
    return out;
}

ReadResult read_envelope(std::istream& in, Envelope& out, std::string& code, std::string& message) {
    uint8_t header[kHeaderLen];
    in.read(reinterpret_cast<char*>(header), kHeaderLen);
    const std::streamsize got = in.gcount();
    if (got == 0 && in.eof()) return ReadResult::CleanEof;
    if (got != static_cast<std::streamsize>(kHeaderLen)) {
        code = "truncated_header";
        message = "stdin ended inside an envelope header";
        return ReadResult::Error;
    }
    if (std::memcmp(header, kMagic, 4) != 0) {
        code = "bad_magic";
        message = "envelope magic is not HXVE";
        return ReadResult::Error;
    }
    const uint16_t version = read_u16(header + 4);
    if (version != kVersion) {
        code = "unsupported_version";
        message = "unsupported envelope version";
        return ReadResult::Error;
    }
    const uint16_t raw_kind = read_u16(header + 6);
    if (raw_kind != static_cast<uint16_t>(EnvelopeKind::Control) &&
        raw_kind != static_cast<uint16_t>(EnvelopeKind::Audio)) {
        code = "unknown_kind";
        message = "unknown envelope kind";
        return ReadResult::Error;
    }
    const uint32_t length = read_u32(header + 8);
    const uint32_t max_len = raw_kind == static_cast<uint16_t>(EnvelopeKind::Control)
                                 ? static_cast<uint32_t>(kMaxControlLen)
                                 : static_cast<uint32_t>(kMaxAudioLen);
    if (length > max_len) {
        code = "payload_too_large";
        message = "envelope payload exceeds the protocol limit";
        return ReadResult::Error;
    }
    out.kind = static_cast<EnvelopeKind>(raw_kind);
    out.payload.resize(length);
    if (length > 0 && !read_exact(in, out.payload.data(), length)) {
        code = "truncated_payload";
        message = "stdin ended inside an envelope payload";
        return ReadResult::Error;
    }
    return ReadResult::Ok;
}

bool write_envelope(std::ostream& out, EnvelopeKind kind, const uint8_t* data, std::size_t len) {
    if (len > std::numeric_limits<uint32_t>::max()) return false;
    uint8_t header[kHeaderLen];
    std::memcpy(header, kMagic, 4);
    write_u16(header + 4, kVersion);
    write_u16(header + 6, static_cast<uint16_t>(kind));
    write_u32(header + 8, static_cast<uint32_t>(len));
    out.write(reinterpret_cast<const char*>(header), kHeaderLen);
    if (len > 0) out.write(reinterpret_cast<const char*>(data), static_cast<std::streamsize>(len));
    out.flush();
    return out.good();
}

bool write_json(std::ostream& out, const nlohmann::json& msg) {
    const std::string body = msg.dump();
    if (body.size() > kMaxControlLen) return false;
    return write_envelope(out, EnvelopeKind::Control, reinterpret_cast<const uint8_t*>(body.data()), body.size());
}

bool write_error(std::ostream& out, const std::string& code, const std::string& message, bool fatal,
                 uint64_t utterance_id, bool has_utterance_id) {
    nlohmann::json msg = {{"type", "error"}, {"code", code}, {"message", message}, {"fatal", fatal}};
    if (has_utterance_id) msg["utterance_id"] = utterance_id;
    return write_json(out, msg);
}

bool parse_command(const std::vector<uint8_t>& payload, Command& cmd, std::string& code, std::string& message) {
    const auto json = nlohmann::json::parse(payload.begin(), payload.end(), nullptr, false);
    if (json.is_discarded() || !json.is_object()) {
        code = "invalid_json";
        message = "control payload must be a JSON object";
        return false;
    }
    const auto type_it = json.find("type");
    if (type_it == json.end() || !type_it->is_string()) {
        code = "invalid_command";
        message = "control message requires a string 'type'";
        return false;
    }
    const std::string type = type_it->get<std::string>();
    if (type == "list_devices") {
        cmd.type = CommandType::ListDevices;
        return true;
    }
    if (type == "ping") {
        cmd.type = CommandType::Ping;
        return true;
    }
    if (type == "shutdown") {
        cmd.type = CommandType::Shutdown;
        return true;
    }
    if (type == "start") {
        cmd.type = CommandType::Start;
        uint64_t proto = 0;
        if (!read_uint(json, "protocol", kVersion, kVersion, proto, code, message)) {
            code = "unsupported_protocol";
            message = "start requires protocol version 1";
            return false;
        }
        const auto model_it = json.find("model");
        if (model_it == json.end() || !model_it->is_string()) {
            code = "invalid_command";
            message = "start requires a string 'model' path";
            return false;
        }
        cmd.start.model_path = model_it->get<std::string>();
        if (cmd.start.model_path.empty() || cmd.start.model_path.size() > 4096 ||
            cmd.start.model_path.find('\0') != std::string::npos) {
            code = "invalid_command";
            message = "model path must be 1..4096 characters without NUL bytes";
            return false;
        }
        const auto device_it = json.find("device");
        if (device_it != json.end()) {
            if (!device_it->is_string()) {
                code = "invalid_command";
                message = "'device' must be a string";
                return false;
            }
            cmd.start.device = device_it->get<std::string>();
            if (cmd.start.device != "cpu" && cmd.start.device != "vulkan") {
                code = "unsupported_device";
                message = "only cpu and vulkan devices are supported";
                return false;
            }
        }
        const auto id_it = json.find("device_id");
        if (id_it != json.end() && !id_it->is_null()) {
            if (!id_it->is_string()) {
                code = "invalid_command";
                message = "'device_id' must be a string or null";
                return false;
            }
            cmd.start.device_id = id_it->get<std::string>();
        }
        if (cmd.start.device == "vulkan") {
            if (!valid_device_id(cmd.start.device_id)) {
                code = "invalid_command";
                message = "vulkan requires an exact 'device_id' in DDDD:BB:DD.F form";
                return false;
            }
        } else if (!cmd.start.device_id.empty()) {
            code = "invalid_command";
            message = "'device_id' is only valid with the vulkan device";
            return false;
        }
        uint64_t threads = cmd.start.threads;
        uint64_t pending = cmd.start.max_pending_jobs;
        if (!read_optional_uint(json, "threads", 1, kMaxThreads, threads, code, message) ||
            !read_optional_uint(json, "max_pending_jobs", 1, kMaxPendingJobs, pending, code, message)) {
            return false;
        }
        cmd.start.threads = static_cast<uint32_t>(threads);
        cmd.start.max_pending_jobs = static_cast<uint32_t>(pending);
        const auto fam_it = json.find("expected_encoder_family");
        if (fam_it != json.end() && !fam_it->is_null()) {
            if (!fam_it->is_string()) {
                code = "invalid_command";
                message = "'expected_encoder_family' must be a string";
                return false;
            }
            cmd.start.expected_encoder_family = fam_it->get<std::string>();
            if (cmd.start.expected_encoder_family.empty() || !valid_family(cmd.start.expected_encoder_family)) {
                code = "invalid_command";
                message = "'expected_encoder_family' must be a non-empty identifier without whitespace";
                return false;
            }
        }
        const auto hash_it = json.find("artifact_sha256");
        if (hash_it != json.end() && !hash_it->is_null()) {
            if (!hash_it->is_string()) {
                code = "invalid_command";
                message = "'artifact_sha256' must be a string";
                return false;
            }
            cmd.start.artifact_sha256 = hash_it->get<std::string>();
            if (!cmd.start.artifact_sha256.empty() && !valid_sha256_hex(cmd.start.artifact_sha256)) {
                code = "invalid_command";
                message = "'artifact_sha256' must be 64 lowercase hex characters";
                return false;
            }
        }
        return true;
    }
    if (type == "embed") {
        cmd.type = CommandType::Embed;
        uint64_t utterance_id = 0, samples = 0, rate = kSampleRate, timeout = kDefaultJobTimeoutMs;
        if (!read_uint(json, "utterance_id", 0, std::numeric_limits<uint64_t>::max(), utterance_id, code, message) ||
            !read_uint(json, "sample_count", 1, kMaxUtteranceSamples, samples, code, message)) {
            return false;
        }
        if (!read_optional_uint(json, "sample_rate", 1, 384000, rate, code, message)) return false;
        if (rate != kSampleRate) {
            code = "unsupported_sample_rate";
            message = "embedding PCM must be 16000 Hz mono f32";
            return false;
        }
        if (!read_optional_uint(json, "timeout_ms", kMinJobTimeoutMs, kMaxJobTimeoutMs, timeout, code, message)) {
            return false;
        }
        cmd.embed.utterance_id = utterance_id;
        cmd.embed.sample_count = static_cast<uint32_t>(samples);
        cmd.embed.sample_rate = static_cast<uint32_t>(rate);
        cmd.embed.timeout_ms = static_cast<uint32_t>(timeout);
        return true;
    }
    if (type == "cancel") {
        cmd.type = CommandType::Cancel;
        return read_uint(json, "utterance_id", 0, std::numeric_limits<uint64_t>::max(),
                         cmd.utterance_id, code, message);
    }
    code = "unknown_command";
    message = "unknown control command type";
    return false;
}

bool parse_embed_pcm(const std::vector<uint8_t>& payload, uint32_t expected_samples,
                     std::vector<float>& out, std::string& code, std::string& message) {
    if (expected_samples == 0 || expected_samples > kMaxUtteranceSamples) {
        code = "invalid_frame";
        message = "sample_count is outside the supported utterance bound";
        return false;
    }
    if (payload.size() != static_cast<std::size_t>(expected_samples) * 4) {
        code = "invalid_frame";
        message = "audio payload byte length does not match sample_count";
        return false;
    }
    static_assert(sizeof(float) == 4 && std::numeric_limits<float>::is_iec559, "IEEE-754 float32 required");
    // Bit-level IEEE-754 exponent check rejects both quiet and signaling NaNs
    // and infinities without performing floating-point arithmetic on them.
    for (uint32_t i = 0; i < expected_samples; ++i) {
        uint32_t bits = 0;
        std::memcpy(&bits, payload.data() + static_cast<std::size_t>(i) * 4, 4);
        if ((bits & 0x7f800000u) == 0x7f800000u) {
            code = "non_finite_pcm";
            message = "PCM samples must all be finite";
            return false;
        }
    }
    out.resize(expected_samples);
    std::memcpy(out.data(), payload.data(), payload.size());
    return true;
}

} // namespace hxve
