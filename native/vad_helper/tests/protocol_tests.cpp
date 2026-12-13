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

std::vector<uint8_t> make_header(uint16_t kind, uint32_t len) {
    std::vector<uint8_t> h(hxvad::kHeaderLen);
    std::memcpy(h.data(), hxvad::kMagic, 4);
    write_u16(h.data() + 4, hxvad::kVersion);
    write_u16(h.data() + 6, kind);
    write_u32(h.data() + 8, len);
    return h;
}

void test_envelope_round_trip() {
    const std::vector<uint8_t> control = {0x00, 0xff, 0x7b, 0x7d, 0x0d, 0x0a};
    std::ostringstream out;
    CHECK(hxvad::write_envelope(out, hxvad::EnvelopeKind::Control, control.data(), control.size()));
    std::istringstream in(out.str());
    hxvad::Envelope env;
    std::string code, msg;
    CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Ok);
    CHECK(env.kind == hxvad::EnvelopeKind::Control);
    CHECK(env.payload == control);
    CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::CleanEof);
}

void test_envelope_rejections() {
    std::string code, msg;
    hxvad::Envelope env;
    {
        std::istringstream in(std::string("\x48\x58", 2));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "truncated_header");
    }
    {
        auto h = make_header(1, 10);
        h[0] = 'X';
        h.resize(12 + 10, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "bad_magic");
    }
    {
        auto h = make_header(1, 0);
        h[4] = 2;
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "unsupported_version");
    }
    {
        auto h = make_header(99, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "unknown_kind");
    }
    {
        auto h = make_header(1, static_cast<uint32_t>(hxvad::kMaxControlLen + 1));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, static_cast<uint32_t>(hxvad::kMaxAudioLen + 1));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, 16);
        h.resize(12 + 7, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Error);
        CHECK(code == "truncated_payload");
    }
}

void test_command_parsing() {
    std::string code, msg;
    hxvad::Command cmd;
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxvad::CommandType::Start);
        CHECK(cmd.start.device == "cpu");
        CHECK(cmd.start.threads == 4);
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 2}, {"model", "model.gguf"}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unsupported_protocol");
    }
    {
        const auto j = nlohmann::json{{"type", "start"}, {"protocol", 1}, {"model", ""}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}, {"device", "cuda"}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unsupported_device");
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}, {"device", "vulkan"}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.start.device == "vulkan");
        CHECK(cmd.start.device_id.empty());
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
            {"device", "vulkan"}, {"device_id", "0000:09:00.0"}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.start.device_id == "0000:09:00.0");
    }
    for (const auto& bad_id : {nlohmann::json(" 0000:09:00.0"), nlohmann::json("0000:09:00.0 "),
                               nlohmann::json("0000 09:00.0"), nlohmann::json(42)}) {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
            {"device", "vulkan"}, {"device_id", bad_id}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_command");
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"},
            {"device", "cpu"}, {"device_id", "0000:09:00.0"}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_command");
    }
    {
        const auto j = nlohmann::json{{"type", "list_devices"}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxvad::CommandType::ListDevices);
    }
    {
        const auto j = nlohmann::json{
            {"type", "start"}, {"protocol", 1}, {"model", "model.gguf"}, {"threads", 65}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
    }
    {
        const auto j = nlohmann::json{{"type", "create_stream"}, {"stream_id", 65535}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxvad::CommandType::CreateStream);
        CHECK(cmd.stream_id == 65535);
    }
    for (const auto& bad_id : {nlohmann::json(0), nlohmann::json(65536), nlohmann::json(-1),
                               nlohmann::json("1")}) {
        const auto j = nlohmann::json{{"type", "reset_stream"}, {"stream_id", bad_id}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "invalid_stream_id");
    }
    {
        const std::string bad = "{not json";
        CHECK(!hxvad::parse_command({bad.begin(), bad.end()}, cmd, code, msg));
        CHECK(code == "invalid_json");
    }
    {
        const auto j = nlohmann::json{{"type", "bogus"}}.dump();
        CHECK(!hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(code == "unknown_command");
    }
    {
        const auto j = nlohmann::json{{"type", "shutdown"}}.dump();
        CHECK(hxvad::parse_command({j.begin(), j.end()}, cmd, code, msg));
        CHECK(cmd.type == hxvad::CommandType::Shutdown);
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
        CHECK(hxvad::parse_push(payload, id, count, bytes, code, msg));
        CHECK(id == 1 && count == 2);
        std::vector<float> decoded;
        hxvad::decode_f32_le(bytes, count, decoded);
        CHECK(decoded[0] == 0.25f && decoded[1] == -0.5f);
    }
    {
        std::vector<uint8_t> payload(7);
        CHECK(!hxvad::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
    for (float bad : {std::numeric_limits<float>::quiet_NaN(), std::numeric_limits<float>::infinity(),
                      -std::numeric_limits<float>::infinity()}) {
        std::vector<uint8_t> payload(8 + 8);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 2);
        const float samples[2] = {0.1f, bad};
        std::memcpy(payload.data() + 8, samples, 8);
        CHECK(!hxvad::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "non_finite_pcm");
    }
    {
        std::vector<uint8_t> payload(8 + 4);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 2); // says 2 samples, carries 1
        CHECK(!hxvad::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
    {
        std::vector<uint8_t> payload(8);
        write_u32(payload.data(), 1);
        write_u32(payload.data() + 4, 0);
        CHECK(!hxvad::parse_push(payload, id, count, bytes, code, msg));
        CHECK(code == "invalid_frame");
    }
}

void test_error_envelope_is_sanitized() {
    std::ostringstream out;
    CHECK(hxvad::write_error(out, "unknown_stream", "stream_id has not been created", false, 7));
    std::istringstream in(out.str());
    hxvad::Envelope env;
    std::string code, msg;
    CHECK(hxvad::read_envelope(in, env, code, msg) == hxvad::ReadResult::Ok);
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
    test_error_envelope_is_sanitized();
    if (failures != 0) {
        std::cerr << failures << " protocol check(s) failed\n";
        return 1;
    }
    std::cout << "protocol_tests: ok\n";
    return 0;
}
