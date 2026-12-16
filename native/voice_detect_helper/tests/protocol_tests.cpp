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
    std::vector<uint8_t> h(hxve::kHeaderLen);
    std::memcpy(h.data(), hxve::kMagic, 4);
    write_u16(h.data() + 4, hxve::kVersion);
    write_u16(h.data() + 6, kind);
    write_u32(h.data() + 8, len);
    return h;
}

bool parse_ok(const std::string& json, hxve::Command& cmd) {
    const std::vector<uint8_t> bytes(json.begin(), json.end());
    std::string code, msg;
    return hxve::parse_command(bytes, cmd, code, msg);
}

bool parse_err(const std::string& json, const std::string& expected_code) {
    hxve::Command cmd;
    std::string code, msg;
    const std::vector<uint8_t> bytes(json.begin(), json.end());
    return !hxve::parse_command(bytes, cmd, code, msg) && code == expected_code;
}

void test_envelope_round_trip() {
    const std::vector<uint8_t> control = {0x00, 0xff, 0x7b, 0x7d, 0x0d, 0x0a};
    std::ostringstream out;
    CHECK(hxve::write_envelope(out, hxve::EnvelopeKind::Control, control.data(), control.size()));
    std::istringstream in(out.str());
    hxve::Envelope env;
    std::string code, msg;
    CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Ok);
    CHECK(env.kind == hxve::EnvelopeKind::Control);
    CHECK(env.payload == control);
    CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::CleanEof);
}

void test_envelope_rejections() {
    std::string code, msg;
    hxve::Envelope env;
    {
        std::istringstream in(std::string("\x48\x58", 2));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "truncated_header");
    }
    {
        auto h = make_header(1, 4);
        h[0] = 'X';
        h.resize(12 + 4, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "bad_magic");
    }
    {
        // Sortformer ("HXSD") and causal VAD ("HXVD") pipes must never cross.
        for (char tag : {'S', 'D'}) {
            auto h = make_header(1, 0);
            h[2] = tag;
            std::istringstream in(std::string(h.begin(), h.end()));
            CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
            CHECK(code == "bad_magic");
        }
    }
    {
        auto h = make_header(1, 0);
        h[4] = 2;
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "unsupported_version");
    }
    {
        auto h = make_header(99, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "unknown_kind");
    }
    {
        auto h = make_header(1, static_cast<uint32_t>(hxve::kMaxControlLen + 1));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, static_cast<uint32_t>(hxve::kMaxAudioLen + 4));
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "payload_too_large");
    }
    {
        auto h = make_header(2, 16);
        h.resize(12 + 7, 0);
        std::istringstream in(std::string(h.begin(), h.end()));
        CHECK(hxve::read_envelope(in, env, code, msg) == hxve::ReadResult::Error);
        CHECK(code == "truncated_payload");
    }
}

void test_command_parsing() {
    hxve::Command cmd;
    CHECK(parse_ok(R"({"type":"list_devices"})", cmd) && cmd.type == hxve::CommandType::ListDevices);
    CHECK(parse_ok(R"({"type":"ping"})", cmd) && cmd.type == hxve::CommandType::Ping);
    CHECK(parse_ok(R"({"type":"shutdown"})", cmd) && cmd.type == hxve::CommandType::Shutdown);

    CHECK(parse_ok(R"({"type":"start","protocol":1,"model":"ecapa.gguf","device":"cpu"})", cmd));
    CHECK(cmd.start.threads == 4 && cmd.start.max_pending_jobs == 8);
    CHECK(parse_ok(R"({"type":"start","protocol":1,"model":"ecapa.gguf","device":"vulkan",)"
                   R"("device_id":"0000:03:00.0","threads":8,"max_pending_jobs":4,)"
                   R"("expected_encoder_family":"voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192"})", cmd));
    CHECK(cmd.start.device_id == "0000:03:00.0" && cmd.start.threads == 8);

    CHECK(parse_err("not json", "invalid_json"));
    CHECK(parse_err(R"({"type":"start","protocol":2,"model":"x.gguf"})", "unsupported_protocol"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":""})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","device":"cuda"})", "unsupported_device"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","device":"vulkan"})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","device_id":"0000:03:00.0"})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","threads":0})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","max_pending_jobs":33})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","artifact_sha256":"ABC"})", "invalid_command"));
    CHECK(parse_err(R"({"type":"start","protocol":1,"model":"x.gguf","expected_encoder_family":"bad family"})", "invalid_command"));

    CHECK(parse_ok(R"({"type":"embed","utterance_id":42,"sample_count":48000})", cmd));
    CHECK(cmd.type == hxve::CommandType::Embed && cmd.embed.utterance_id == 42 &&
          cmd.embed.sample_count == 48000 && cmd.embed.sample_rate == 16000 &&
          cmd.embed.timeout_ms == 10000);
    CHECK(parse_err(R"({"type":"embed","utterance_id":42,"sample_count":0})", "invalid_command"));
    CHECK(parse_err(R"({"type":"embed","utterance_id":42,"sample_count":960001})", "invalid_command"));
    CHECK(parse_err(R"({"type":"embed","utterance_id":42,"sample_count":16000,"sample_rate":44100})", "unsupported_sample_rate"));
    CHECK(parse_err(R"({"type":"embed","utterance_id":42,"sample_count":16000,"timeout_ms":1})", "invalid_command"));
    CHECK(parse_err(R"({"type":"embed","sample_count":16000})", "invalid_command"));

    CHECK(parse_ok(R"({"type":"cancel","utterance_id":7})", cmd) && cmd.utterance_id == 7);
    CHECK(parse_err(R"({"type":"cancel","utterance_id":-1})", "invalid_command"));
    CHECK(parse_err(R"({"type":"transcribe"})", "unknown_command"));
}

void test_pcm_bounds_and_finiteness() {
    std::string code, msg;
    std::vector<float> pcm;
    const float samples[3] = {0.0f, -0.5f, 1.0f};
    const auto* bytes = reinterpret_cast<const uint8_t*>(samples);
    const std::vector<uint8_t> payload(bytes, bytes + sizeof(samples));
    CHECK(hxve::parse_embed_pcm(payload, 3, pcm, code, msg));
    CHECK(pcm.size() == 3 && pcm[1] == -0.5f);
    CHECK(!hxve::parse_embed_pcm(payload, 4, pcm, code, msg) && code == "invalid_frame");
    CHECK(!hxve::parse_embed_pcm(payload, 0, pcm, code, msg) && code == "invalid_frame");
    CHECK(!hxve::parse_embed_pcm(payload, hxve::kMaxUtteranceSamples + 1, pcm, code, msg));

    for (uint32_t bits : {0x7f800000u, 0xff800000u, 0x7fc00000u, 0x7f800001u}) {
        std::vector<uint8_t> bad = payload;
        std::memcpy(bad.data() + 4, &bits, 4);
        CHECK(!hxve::parse_embed_pcm(bad, 3, pcm, code, msg));
        CHECK(code == "non_finite_pcm");
    }
    // Finite extreme values remain accepted.
    const float extreme[2] = {std::numeric_limits<float>::max(), -0.0f};
    const auto* eb = reinterpret_cast<const uint8_t*>(extreme);
    CHECK(hxve::parse_embed_pcm(std::vector<uint8_t>(eb, eb + sizeof(extreme)), 2, pcm, code, msg));
}

} // namespace

int main() {
    test_envelope_round_trip();
    test_envelope_rejections();
    test_command_parsing();
    test_pcm_bounds_and_finiteness();
    if (failures != 0) {
        std::cerr << failures << " check(s) failed\n";
        return 1;
    }
    std::cout << "voice_detect_protocol_tests: all checks passed\n";
    return 0;
}
