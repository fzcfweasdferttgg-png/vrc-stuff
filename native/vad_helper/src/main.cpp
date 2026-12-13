#include <cstdio>
#include <exception>
#include <filesystem>
#include <iostream>
#include <string>

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#include <windows.h>
#endif

#include "ggml-backend.h"
#include "ggml.h"
#include "protocol.hpp"
#include "vad_engine.hpp"

namespace {

void ggml_log_to_stderr(enum ggml_log_level level, const char* text, void* /*user_data*/) {
    if (level == GGML_LOG_LEVEL_DEBUG || level == GGML_LOG_LEVEL_INFO || level == GGML_LOG_LEVEL_CONT) return;
    std::fputs(text, stderr);
    std::fflush(stderr);
}

void load_backends_beside_executable() {
#ifdef _WIN32
    wchar_t buffer[MAX_PATH] = {};
    const DWORD len = GetModuleFileNameW(nullptr, buffer, MAX_PATH);
    if (len > 0 && len < MAX_PATH) {
        const auto dir = std::filesystem::path(std::wstring(buffer, len)).parent_path();
        ggml_backend_load_all_from_path(dir.u8string().c_str());
        return;
    }
#endif
    ggml_backend_load_all_from_path(nullptr);
}

nlohmann::json devices_json() {
    nlohmann::json list = nlohmann::json::array();
    for (const auto& info : hxvad::enumerate_devices()) {
        list.push_back({
            {"name", info.name},
            {"description", info.description},
            {"backend", info.backend},
            {"device_type", info.device_type},
            {"device_id", info.device_id.empty() ? nlohmann::json(nullptr) : nlohmann::json(info.device_id)},
            {"memory_total", info.memory_total},
            {"memory_free", info.memory_free},
        });
    }
    return {{"type", "devices"}, {"protocol", hxvad::kVersion}, {"devices", std::move(list)}};
}

bool handle_stream_command(hxvad::VadEngine& engine, const hxvad::Command& cmd) {
    std::string code, message;
    bool ok = false;
    switch (cmd.type) {
        case hxvad::CommandType::CreateStream:
            ok = engine.create_stream(cmd.stream_id, code, message);
            if (ok) return hxvad::write_json(std::cout, {{"type", "stream_created"}, {"stream_id", cmd.stream_id}});
            break;
        case hxvad::CommandType::CloseStream:
            ok = engine.close_stream(cmd.stream_id, code, message);
            if (ok) return hxvad::write_json(std::cout, {{"type", "stream_closed"}, {"stream_id", cmd.stream_id}});
            break;
        case hxvad::CommandType::ResetStream:
            ok = engine.reset_stream(cmd.stream_id, code, message);
            if (ok) return hxvad::write_json(std::cout, {{"type", "stream_reset"}, {"stream_id", cmd.stream_id}});
            break;
        case hxvad::CommandType::FlushStream: {
            uint64_t first_frame = 0;
            uint32_t frame_count = 0;
            const float* probs = nullptr;
            ok = engine.flush(cmd.stream_id, first_frame, frame_count, probs, code, message);
            if (ok) return hxvad::write_push_response(std::cout, cmd.stream_id, first_frame, probs, frame_count);
            break;
        }
        default:
            break;
    }
    return hxvad::write_error(std::cout, code, message, false, cmd.stream_id);
}

} // namespace

int main(int argc, char** argv) {
    if (argc > 1) {
        const std::string arg = argv[1];
        if (arg == "--version") {
            std::cout << "hex-vrc-vad-helper protocol=" << hxvad::kVersion << " vad.cpp=adf856b7e68cc1fff8db5da2688e34b6fb46da7e\n";
            return 0;
        }
        std::cerr << "usage: hex-vrc-vad-helper [--version]  (binary HXVD protocol on stdin/stdout)\n";
        return arg == "--help" ? 0 : 1;
    }

#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    std::ios::sync_with_stdio(false);
    std::cin.tie(nullptr);
    ggml_log_set(ggml_log_to_stderr, nullptr);
    load_backends_beside_executable();

    hxvad::VadEngine engine;
    bool started = false;
    try {
        while (true) {
            hxvad::Envelope env;
            std::string code, message;
            const hxvad::ReadResult status = hxvad::read_envelope(std::cin, env, code, message);
            if (status == hxvad::ReadResult::CleanEof) return 0;
            if (status == hxvad::ReadResult::Error) {
                hxvad::write_error(std::cout, code, message, true);
                return 2;
            }
            if (env.kind == hxvad::EnvelopeKind::Audio) {
                if (!started) {
                    hxvad::write_error(std::cout, "expected_start", "first message must be start", true);
                    return 2;
                }
                uint32_t stream_id = 0, sample_count = 0;
                const uint8_t* sample_bytes = nullptr;
                if (!hxvad::parse_push(env.payload, stream_id, sample_count, sample_bytes, code, message)) {
                    if (!hxvad::write_error(std::cout, code, message, false, stream_id)) return 2;
                    continue;
                }
                uint64_t first_frame = 0;
                uint32_t frame_count = 0;
                const float* probs = nullptr;
                if (!engine.push(stream_id, sample_bytes, sample_count, first_frame, frame_count, probs, code,
                                 message)) {
                    if (!hxvad::write_error(std::cout, code, message, false, stream_id)) return 2;
                    continue;
                }
                if (!hxvad::write_push_response(std::cout, stream_id, first_frame, probs, frame_count)) return 2;
                continue;
            }
            if (env.kind != hxvad::EnvelopeKind::Control) {
                hxvad::write_error(std::cout, "unexpected_envelope", "expected a JSON control envelope", true);
                return 2;
            }
            hxvad::Command cmd;
            if (!hxvad::parse_command(env.payload, cmd, code, message)) {
                if (!started && code == "unknown_command") {
                    hxvad::write_error(std::cout, "expected_start", "first message must be start", true);
                    return 2;
                }
                hxvad::write_error(std::cout, code, message, false);
                continue;
            }
            if (cmd.type == hxvad::CommandType::ListDevices) {
                if (!hxvad::write_json(std::cout, devices_json())) return 2;
                continue;
            }
            if (cmd.type == hxvad::CommandType::Shutdown) {
                hxvad::write_json(std::cout, {{"type", "shutdown"}});
                return 0;
            }
            if (!started) {
                if (cmd.type != hxvad::CommandType::Start) {
                    hxvad::write_error(std::cout, "expected_start", "first message must be start", true);
                    return 2;
                }
                if (!engine.load(cmd.start, code, message)) {
                    hxvad::write_error(std::cout, code, message, true);
                    return 1;
                }
                started = true;
                const hxvad::ModelInfo& info = engine.info();
                if (!hxvad::write_json(std::cout,
                                       {{"type", "ready"},
                                        {"protocol", hxvad::kVersion},
                                        {"arch", info.arch},
                                        {"device", info.device},
                                        {"device_description", info.device_description},
                                        {"device_id", info.device_id.empty() ? nlohmann::json(nullptr) : nlohmann::json(info.device_id)},
                                        {"sample_rate", info.sample_rate},
                                        {"hop_samples", info.hop_samples},
                                        {"frame_samples", info.hop_samples},
                                        {"warmup_samples", info.warmup_samples},
                                        {"output_kind", "speech"},
                                        {"output_count", 1},
                                        {"max_lookahead_samples", info.max_lookahead_samples}})) {
                    return 2;
                }
                continue;
            }
            if (cmd.type == hxvad::CommandType::Start) {
                hxvad::write_error(std::cout, "already_started", "model is already loaded", false);
                continue;
            }
            if (cmd.type != hxvad::CommandType::CreateStream && cmd.type != hxvad::CommandType::CloseStream &&
                cmd.type != hxvad::CommandType::ResetStream && cmd.type != hxvad::CommandType::FlushStream) {
                hxvad::write_error(std::cout, "unknown_command", "unsupported control command", false);
                continue;
            }
            if (!handle_stream_command(engine, cmd)) return 2;
        }
    } catch (const std::exception&) {
        // Never leak exception text (which could embed paths or internals).
        hxvad::write_error(std::cout, "internal_error", "internal helper error", true);
        return 2;
    }
}
