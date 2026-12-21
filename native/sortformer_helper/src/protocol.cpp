#include "protocol.hpp"

#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstring>
#include <limits>

#include "ggml-backend.h"

#ifdef PROTOTYPE_1_WITH_VULKAN
#include "vulkan_identity.hpp"
#endif

namespace hxsd {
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

void write_u64(uint8_t* p, uint64_t v) {
    write_u32(p, static_cast<uint32_t>(v & 0xffffffffu));
    write_u32(p + 4, static_cast<uint32_t>(v >> 32));
}

bool read_exact(std::istream& in, uint8_t* dst, std::size_t n) {
    in.read(reinterpret_cast<char*>(dst), static_cast<std::streamsize>(n));
    return in.good();
}

bool valid_device_id(const std::string& id) {
    if (id.empty() || id.size() > 128 || id.front() == ' ' || id.back() == ' ') return false;
    return std::none_of(id.begin(), id.end(), [](unsigned char ch) {
        return std::iscntrl(ch) != 0 || std::isspace(ch) != 0;
    });
}

const char* device_type_name(enum ggml_backend_dev_type type) {
    switch (type) {
        case GGML_BACKEND_DEVICE_TYPE_CPU: return "cpu";
        case GGML_BACKEND_DEVICE_TYPE_GPU: return "gpu";
        case GGML_BACKEND_DEVICE_TYPE_IGPU: return "igpu";
        case GGML_BACKEND_DEVICE_TYPE_ACCEL: return "accel";
        default: return "unknown";
    }
}

bool read_int(const nlohmann::json& obj, const char* key, int64_t lo, int64_t hi, int& out,
              std::string& code, std::string& message) {
    const auto it = obj.find(key);
    if (it == obj.end()) return true;
    if (!it->is_number_integer()) {
        code = "invalid_command";
        message = std::string("'") + key + "' must be an integer";
        return false;
    }
    const int64_t v = it->get<int64_t>();
    if (v < lo || v > hi) {
        code = "invalid_command";
        message = std::string("'") + key + "' is outside the supported range";
        return false;
    }
    out = static_cast<int>(v);
    return true;
}

bool read_probability(const nlohmann::json& obj, const char* key, float lo, float hi, float& out,
                      std::string& code, std::string& message) {
    const auto it = obj.find(key);
    if (it == obj.end()) return true;
    if (!it->is_number()) {
        code = "invalid_command";
        message = std::string("'") + key + "' must be a number";
        return false;
    }
    const double v = it->get<double>();
    if (!std::isfinite(v) || v < lo || v > hi) {
        code = "invalid_command";
        message = std::string("'") + key + "' is outside the supported range";
        return false;
    }
    out = static_cast<float>(v);
    return true;
}

} // namespace

std::vector<DeviceInfo> enumerate_devices() {
    std::vector<DeviceInfo> out;
    for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
        const ggml_backend_dev_t dev = ggml_backend_dev_get(i);
        if (dev == nullptr) continue;
        ggml_backend_dev_props props{};
        ggml_backend_dev_get_props(dev, &props);
        const char* reg_name = ggml_backend_reg_name(ggml_backend_dev_backend_reg(dev));
        DeviceInfo info;
        info.name = ggml_backend_dev_name(dev) != nullptr ? ggml_backend_dev_name(dev) : "";
        info.description = ggml_backend_dev_description(dev) != nullptr ? ggml_backend_dev_description(dev) : "";
        info.backend = reg_name != nullptr ? reg_name : "";
        info.device_type = device_type_name(props.type);
        info.device_id = props.device_id != nullptr ? props.device_id : "";
        info.memory_total = props.memory_total;
        info.memory_free = props.memory_free;
        out.push_back(std::move(info));
    }
#ifdef PROTOTYPE_1_WITH_VULKAN
    const auto identities = prototype_1::enumerate_windows_vulkan_identities();
    for (auto& info : out) {
        if (info.device_id.empty() && info.name.rfind("Vulkan", 0) == 0) {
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
        message = "envelope magic is not HXSD";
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
                 uint32_t stream_id) {
    nlohmann::json msg = {{"type", "error"}, {"code", code}, {"message", message}, {"fatal", fatal}};
    if (stream_id != 0) msg["stream_id"] = stream_id;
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
    if (type == "start") {
        cmd.type = CommandType::Start;
        const auto proto_it = json.find("protocol");
        if (proto_it == json.end() || !proto_it->is_number_unsigned() || proto_it->get<uint64_t>() != kVersion) {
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
        if (cmd.start.model_path.empty() || cmd.start.model_path.size() > 4096) {
            code = "invalid_command";
            message = "model path must be 1..4096 characters";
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
            if (cmd.start.device != "vulkan" || !id_it->is_string()) {
                code = "invalid_command";
                message = "'device_id' requires the vulkan device";
                return false;
            }
            cmd.start.device_id = id_it->get<std::string>();
            if (!cmd.start.device_id.empty() && !valid_device_id(cmd.start.device_id)) {
                code = "invalid_command";
                message = "'device_id' must be a valid persistent PCI identifier";
                return false;
            }
        }
        if (!read_int(json, "threads", 1, kMaxThreads, cmd.start.threads, code, message) ||
            !read_int(json, "slice_samples", 0, kMaxSliceFrames * kEncoderFrameSamples,
                      cmd.start.slice_samples, code, message) ||
            !read_int(json, "lookahead_samples", -1, kMaxLookaheadFrames * kEncoderFrameSamples,
                      cmd.start.lookahead_samples, code, message) ||
            !read_int(json, "segment_history_seconds", 1, 3600,
                      cmd.start.segment_history_seconds, code, message)) {
            return false;
        }
        return true;
    }
    if (type == "shutdown") {
        cmd.type = CommandType::Shutdown;
        return true;
    }
    if (type == "list_devices") {
        cmd.type = CommandType::ListDevices;
        return true;
    }
    if (type == "create_stream" || type == "close_stream" || type == "reset_stream" ||
        type == "flush_stream" || type == "get_segments") {
        const auto id_it = json.find("stream_id");
        if (id_it == json.end() || !id_it->is_number_unsigned()) {
            code = "invalid_stream_id";
            message = "stream_id must be an unsigned integer in 1..65535";
            return false;
        }
        const uint64_t id = id_it->get<uint64_t>();
        if (id == 0 || id > kMaxStreamId) {
            code = "invalid_stream_id";
            message = "stream_id must be in 1..65535";
            return false;
        }
        cmd.stream_id = static_cast<uint32_t>(id);
        if (type == "create_stream") {
            cmd.type = CommandType::CreateStream;
        } else if (type == "close_stream") {
            cmd.type = CommandType::CloseStream;
        } else if (type == "reset_stream") {
            cmd.type = CommandType::ResetStream;
        } else if (type == "flush_stream") {
            cmd.type = CommandType::FlushStream;
        } else {
            cmd.type = CommandType::GetSegments;
            int max_segments = 256;
            if (!read_probability(json, "threshold", 0.01, 0.99, cmd.segments.threshold, code, message) ||
                !read_probability(json, "neg_threshold", -1.0, 0.99, cmd.segments.neg_threshold, code, message) ||
                !read_int(json, "min_speech_ms", 0, 60000, cmd.segments.min_speech_ms, code, message) ||
                !read_int(json, "min_silence_ms", 0, 60000, cmd.segments.min_silence_ms, code, message) ||
                !read_int(json, "speech_pad_ms", 0, 5000, cmd.segments.speech_pad_ms, code, message) ||
                !read_int(json, "max_segments", 1, 256, max_segments, code, message)) {
                return false;
            }
            cmd.segments.max_segments = static_cast<uint32_t>(max_segments);
            const auto clear_it = json.find("clear");
            if (clear_it != json.end()) {
                if (!clear_it->is_boolean()) {
                    code = "invalid_command";
                    message = "'clear' must be a boolean";
                    return false;
                }
                cmd.segments.clear = clear_it->get<bool>();
            }
        }
        return true;
    }
    code = "unknown_command";
    message = "unknown control command type";
    return false;
}

bool parse_push(const std::vector<uint8_t>& payload, uint32_t& stream_id, uint32_t& sample_count,
                const uint8_t*& sample_bytes, std::string& code, std::string& message) {
    if (payload.size() < kPushHeaderLen) {
        code = "invalid_frame";
        message = "push payload is shorter than 8 bytes";
        return false;
    }
    stream_id = read_u32(payload.data());
    sample_count = read_u32(payload.data() + 4);
    if (stream_id == 0 || stream_id > kMaxStreamId) {
        code = "invalid_stream_id";
        message = "stream_id must be in 1..65535";
        return false;
    }
    if (sample_count == 0 || sample_count > kMaxPushSamples) {
        code = "invalid_frame";
        message = "push sample_count must be between 1 and 65536";
        return false;
    }
    if (payload.size() != kPushHeaderLen + static_cast<std::size_t>(sample_count) * 4) {
        code = "invalid_frame";
        message = "push payload byte length does not match sample_count";
        return false;
    }
    sample_bytes = payload.data() + kPushHeaderLen;
    static_assert(sizeof(float) == 4 && std::numeric_limits<float>::is_iec559, "IEEE-754 float32 required");
    for (uint32_t i = 0; i < sample_count; ++i) {
        float v;
        std::memcpy(&v, sample_bytes + static_cast<std::size_t>(i) * 4, 4);
        if (!std::isfinite(v)) {
            code = "non_finite_pcm";
            message = "push samples must all be finite";
            return false;
        }
    }
    return true;
}

void decode_f32_le(const uint8_t* data, std::size_t count, std::vector<float>& out) {
    out.resize(count);
    if (count > 0) std::memcpy(out.data(), data, count * 4);
}

bool write_push_response(std::ostream& out, uint32_t stream_id, uint64_t first_frame, uint32_t output_count,
                         uint64_t first_frame_end_sample, uint32_t buffered_samples, const float* probs,
                         uint32_t frame_count) {
    if (output_count == 0 || output_count > kMaxSpeakers || frame_count > kMaxPushSamples) return false;
    const uint64_t value_count = static_cast<uint64_t>(frame_count) * output_count;
    if (value_count > std::numeric_limits<std::size_t>::max() / 4) return false;
    std::vector<uint8_t> payload(kPushResponseHeaderLen + static_cast<std::size_t>(value_count) * 4);
    write_u32(payload.data(), stream_id);
    write_u64(payload.data() + 4, first_frame);
    write_u32(payload.data() + 12, frame_count);
    write_u32(payload.data() + 16, output_count);
    write_u64(payload.data() + 20, first_frame_end_sample);
    write_u32(payload.data() + 28, buffered_samples);
    if (value_count > 0) {
        std::memcpy(payload.data() + kPushResponseHeaderLen, probs, static_cast<std::size_t>(value_count) * 4);
    }
    return write_envelope(out, EnvelopeKind::Audio, payload.data(), payload.size());
}

} // namespace hxsd
