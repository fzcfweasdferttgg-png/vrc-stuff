#include <cmath>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <limits>
#include <sstream>
#include <string>
#include <vector>

#include "protocol.hpp"

namespace {

int failures = 0;

#define CHECK(cond)                                                                                       \
    do {                                                                                                  \
        if (!(cond)) {                                                                                    \
            std::cerr << "FAIL " << __FILE__ << ":" << __LINE__ << ": " #cond "\n";                      \
            ++failures;                                                                                   \
        }                                                                                                 \
    } while (0)

void write_u16(uint8_t* p, uint16_t v) {
    p[0] = static_cast<uint8_t>(v & 0xff);
    p[1] = static_cast<uint8_t>((v >> 8) & 0xff);
}

void write_u32(uint8_t* p, uint32_t v) {
    for (int i = 0; i < 4; ++i) p[i] = static_cast<uint8_t>((v >> (8 * i)) & 0xff);
}

uint32_t read_u32(const uint8_t* p) {
    return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
           (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

uint64_t read_u64(const uint8_t* p) {
    return read_u32(p) | (static_cast<uint64_t>(read_u32(p + 4)) << 32);
}

std::vector<uint8_t> make_header(uint16_t kind, uint32_t len) {
    std::vector<uint8_t> h(hxsd::kHeaderLen);
    std::memcpy(h.data(), hxsd::kMagic, 4);
    write_u16(h.data() + 4, hxsd::kVersion);
    write_u16(h.data() + 6, kind);
    write_u32(h.data() + 8, len);
    return h;
}

void test_envelope_round_trip() {
    const std::vector<uint8_t> control = {0x00, 0xff, 0x7b, 0x7d, 0x0d, 0x0a};
    std::ostringstream out;
    CHECK(hxsd::write_envelope(out, hxsd::EnvelopeKind::Control, control.data(), control.size()));
    std::istringstream in(out.str());
    hxsd::Envelope env;
    std::string code, msg;
    CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Ok);
    CHECK(env.kind == hxsd::EnvelopeKind::Control);
    CHECK(env.payload == control);
    CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::CleanEof);
}

void test_envelope_rejections() {
    std::string code, msg;
    hxsd::Envelope env;
    {
        std::istringstream in(std::string("\x48\x58", 2));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "truncated_header");
    }
    {
        auto h = make_header(1, 10);
        h[0] = 'X';
        h.resize(12 + 10, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "bad_magic");
    }
    {
        // Causal speech VAD uses HXVD; it must be rejected on an HXSD pipe.
        auto h = make_header(1, 0);
        h[2] = 'V';
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "bad_magic");
    }
    {
        auto h = make_header(1, 0);
        h[4] = 2;
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "unsupported_version");
    }
    {
        auto h = make_header(99, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "unknown_kind");
    }
    {
        auto h = make_header(1, static_cast<uint32_t>(hxsd::kMaxControlLen + 1));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, static_cast<uint32_t>(hxsd::kMaxAudioLen + 1));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, 16);
        h.resize(12 + 7, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Error);
        CHECK(code == "truncated_payload");
    }
}

void test_command_parsing() {
    std::string code, msg;
    hxsd::Command cmd;
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxsd::CommandType::Start);
        CHECK(cmd.start.device == "cpu");
        CHECK(cmd.start.threads == 4);
        CHECK(cmd.start.slice_samples == 0);
        CHECK(cmd.start.lookahead_samples == -1);
        CHECK(cmd.start.segment_history_seconds == 600);
    }
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
                                      {"slice_samples", 7680}, {"lookahead_samples", 2560},
                                      {"segment_history_seconds", 60}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.start.slice_samples == 7680);
        CHECK(cmd.start.lookahead_samples == 2560);
        CHECK(cmd.start.segment_history_seconds == 60);
    }
    for (const auto& extra : {
             nlohmann::json{{"slice_samples", -1}},
             nlohmann::json{{"slice_samples", 341 * 1280}},
             nlohmann::json{{"lookahead_samples", -2}},
             nlohmann::json{{"lookahead_samples", 41 * 1280}},
             nlohmann::json{{"segment_history_seconds", 0}},
             nlohmann::json{{"segment_history_seconds", 3601}},
             nlohmann::json{{"threads", 0}},
             nlohmann::json{{"threads", 65}}}) {
        auto obj = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}};
        for (const auto& kv : extra.items()) obj[kv.key()] = kv.value();
        const auto j = obj.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_command");
    }
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 2}, {"model", "model.gguf"}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unsupported_protocol");
    }
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", ""}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}, {"device", "cuda"}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unsupported_device");
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
            {"device", "vulkan"}, {"device_id", "0000:09:00.0"}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.start.device_id == "0000:09:00.0");
    }
    for (const auto& bad_id : {nlohmann::json(" 0000:09:00.0"), nlohmann::json("0000:09:00.0 "),
                               nlohmann::json("0000 09:00.0"), nlohmann::json(42)}) {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
            {"device", "vulkan"}, {"device_id", bad_id}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_command");
    }
    {
        const auto j = nlohmann::json{{"type", "list_devices"}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxsd::CommandType::ListDevices);
    }
    {
        const auto j = nlohmann::json{{"type", "create_stream"}, {"stream_id", 65535}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxsd::CommandType::CreateStream);
        CHECK(cmd.stream_id == 65535);
    }
    for (const auto& bad_id : {nlohmann::json(0), nlohmann::json(65536), nlohmann::json(-1),
                               nlohmann::json("1")}) {
        const auto j = nlohmann::json{{"type", "reset_stream"}, {"stream_id", bad_id}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_stream_id");
    }
    {
        const auto j = nlohmann::json{{"type", "get_segments"}, {"stream_id", 3},
                                      {"threshold", 0.6}, {"min_speech_ms", 120},
                                      {"min_silence_ms", 60}, {"clear", true}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxsd::CommandType::GetSegments);
        CHECK(std::abs(cmd.segments.threshold - 0.6f) < 1e-6f);
        CHECK(cmd.segments.min_speech_ms == 120);
        CHECK(cmd.segments.clear);
    }
    for (const auto& extra : {
             nlohmann::json{{"threshold", 0.0}},
             nlohmann::json{{"threshold", 1.0}},
             nlohmann::json{{"neg_threshold", -1.5}},
             nlohmann::json{{"min_speech_ms", -1}},
             nlohmann::json{{"speech_pad_ms", 5001}},
             nlohmann::json{{"max_segments", 0}},
             nlohmann::json{{"max_segments", 257}},
             nlohmann::json{{"clear", "yes"}}}) {
        auto obj = nlohmann::json{{"type", "get_segments"}, {"stream_id", 1}};
        for (const auto& kv : extra.items()) obj[kv.key()] = kv.value();
        const auto j = obj.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_command");
    }
    {
        const std::string bad = "{not json";
        CHECK(!hxsd::parse_command({bad.begin(), bad.end()}, cmd, code, msg));
        CHECK(code == "invalid_json");
    }
    {
        const auto j = nlohmann::json{{"type", "bogus"}}.dump();
        CHECK(!hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unknown_command");
    }
    {
        const auto j = nlohmann::json{{"type", "shutdown"}}.dump();
        CHECK(hxsd::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxsd::CommandType::Shutdown);
    }
}

void test_push_validation() {
    std::string code, msg;
    uint32_t id = 0, count = 0;
    const uint8_t* bytes = nullptr;
    {
        std::vector<uint8_t> payload(8 + 8);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 2);
        const float samples[2] = {0.25f, -0.5f};
        std::memcpy(payload.data() + 8, samples, 8);
        CHECK(hxsd::parse_push(payload, id, count, bytes, code, msg));
        CHECK(id == 1 && count == 2);
        std::vector<float> decoded;
        hxsd::decode_f32_le(bytes, count, decoded);
        CHECK(decoded[0] == 0.25f && decoded[1] == -0.5f);
    }
    {
        std::vector<uint8_t> payload(7);
        CHECK(!hxsd::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
    for (float bad : {std::numeric_limits<float>::quiet_NaN(), std::numeric_limits<float>::infinity(),
                      -std::numeric_limits<float>::infinity()}) {
        std::vector<uint8_t> payload(8 + 8);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 2);
        const float samples[2] = {0.1f, bad};
        std::memcpy(payload.data() + 8, samples, 8);
        CHECK(!hxsd::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "non_finite_pcm");
    }
    {
        std::vector<uint8_t> payload(8 + 4);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 2); // says 2 samples, carries 1
        CHECK(!hxsd::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
    {
        std::vector<uint8_t> payload(8);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 0);
        CHECK(!hxsd::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
}

void test_push_response_layout() {
    float probs[16];
    for (int i = 0; i < 16; ++i) probs[i] = 0.01f * i;
    std::ostringstream out;
    CHECK(hxsd::write_push_response(out, 7, 90, 8, 14560, 4224, probs, 2));
    std::istringstream in(out.str());
    hxsd::Envelope env;
    std::string code, msg;
    CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Ok);
    CHECK(env.kind == hxsd::EnvelopeKind::Audio);
    CHECK(env.payload.size() == hxsd::kPushResponseHeaderLen + 16 * 4);
    const uint8_t* p = env.payload.data();
    CHECK(read_u32(p) == 7);
    CHECK(read_u64(p + 4) == 90);
    CHECK(read_u32(p + 12) == 2);
    CHECK(read_u32(p + 16) == 8);
    CHECK(read_u64(p + 20) == 14560);
    CHECK(read_u32(p + 28) == 4224);
    float round_trip[16];
    std::memcpy(round_trip, p + hxsd::kPushResponseHeaderLen, sizeof(round_trip));
    CHECK(std::memcmp(probs, round_trip, sizeof(probs)) == 0);

    // Header-only empty response is valid; zero output channels is rejected.
    std::ostringstream empty_out;
    CHECK(hxsd::write_push_response(empty_out, 1, 0, 8, 160, 160, nullptr, 0));
    CHECK(!hxsd::write_push_response(empty_out, 1, 0, 0, 0, 0, nullptr, 0));
    CHECK(!hxsd::write_push_response(empty_out, 1, 0, 9, 0, 0, nullptr, 0));
}

void test_error_envelope_is_sanitized() {
    std::ostringstream out;
    CHECK(hxsd::write_error(out, "unknown_stream", "stream_id has not been created", false, 7));
    std::istringstream in(out.str());
    hxsd::Envelope env;
    std::string code, msg;
    CHECK(hxsd::read_envelope(in, env, code, msg) == hxsd::ReadResult::Ok);
    const auto j = nlohmann::json::parse(env.payload.begin(), env.payload.end());
    CHECK(j.at("type") == "error");
    CHECK(j.at("code") == "unknown_stream");
    CHECK(j.at("fatal") == false);
    CHECK(j.at("stream_id") == 7);
    const std::string body = j.dump();
    CHECK(body.find(":\\") == std::string::npos);
    CHECK(body.find("U:/") == std::string::npos);
}

} // namespace

int main() {
    test_envelope_round_trip();
    test_envelope_rejections();
    test_command_parsing();
    test_push_validation();
    test_push_response_layout();
    test_error_envelope_is_sanitized();
    if (failures != 0) {
        std::cerr << failures << " protocol check(s) failed\n";
        return 1;
    }
    std::cout << "protocol_tests: ok\n";
    return 0;
}
