#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <deque>
#include <exception>
#include <filesystem>
#include <iostream>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#include <windows.h>
#endif

#include "ggml-backend.h"
#include "ggml.h"
#include "protocol.hpp"
#include "voice_engine.hpp"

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
    for (const auto& info : hxve::enumerate_devices()) {
        list.push_back({
            {"name", info.name},
            {"description", info.description},
            {"device_type", info.device_type},
            {"device_id", info.device_id.empty() ? nlohmann::json(nullptr) : nlohmann::json(info.device_id)},
            {"is_gpu", info.is_gpu},
        });
    }
    return {{"type", "devices"}, {"protocol", hxve::kVersion}, {"devices", std::move(list)}};
}

// Serializes envelope writes from the stdin reader thread and the single
// inference worker thread so binary frames never interleave on stdout.
class OutputWriter {
public:
    bool send(const nlohmann::json& msg) {
        std::lock_guard<std::mutex> lock(mu_);
        return hxve::write_json(out_, msg);
    }
    bool error(const std::string& code, const std::string& message, bool fatal,
               uint64_t utterance_id = 0, bool has_id = false) {
        std::lock_guard<std::mutex> lock(mu_);
        return hxve::write_error(out_, code, message, fatal, utterance_id, has_id);
    }
    bool good() const { return out_.good(); }

private:
    std::ostream& out_ = std::cout;
    std::mutex mu_;
};

struct PendingJob {
    hxve::EmbedParams params;
    std::vector<float> pcm;
    std::chrono::steady_clock::time_point enqueued_at;
};

// Bounded FIFO of pending utterance jobs; the worker executes voice-detect
// strictly one job at a time because the ggml backend is a singleton.
class JobQueue {
public:
    void init(std::size_t capacity) { capacity_ = capacity; }

    bool try_push(PendingJob job) {
        std::lock_guard<std::mutex> lock(mu_);
        if (stop_ || queue_.size() >= capacity_) return false;
        active_ids_.insert(job.params.utterance_id);
        queue_.push_back(std::move(job));
        cv_.notify_one();
        return true;
    }

    bool is_active(uint64_t utterance_id) const {
        std::lock_guard<std::mutex> lock(mu_);
        return active_ids_.count(utterance_id) != 0;
    }

    enum class CancelResult { QueuedRemoved, InflightMarked, NotFound };

    CancelResult cancel(uint64_t utterance_id) {
        std::lock_guard<std::mutex> lock(mu_);
        for (auto it = queue_.begin(); it != queue_.end(); ++it) {
            if (it->params.utterance_id == utterance_id) {
                queue_.erase(it);
                active_ids_.erase(utterance_id);
                return CancelResult::QueuedRemoved;
            }
        }
        if (inflight_id_ == utterance_id) {
            inflight_cancelled_ = true;
            return CancelResult::InflightMarked;
        }
        return CancelResult::NotFound;
    }

    std::optional<PendingJob> wait_pop(bool& inflight_cancelled) {
        std::unique_lock<std::mutex> lock(mu_);
        cv_.wait(lock, [this] { return stop_ || !queue_.empty(); });
        if (queue_.empty()) return std::nullopt;
        PendingJob job = std::move(queue_.front());
        queue_.pop_front();
        inflight_id_ = job.params.utterance_id;
        inflight_cancelled_ = false;
        inflight_cancelled = false;
        return job;
    }

    void finish(uint64_t utterance_id, bool& was_cancelled) {
        std::lock_guard<std::mutex> lock(mu_);
        was_cancelled = inflight_cancelled_;
        inflight_id_ = 0;
        inflight_cancelled_ = false;
        active_ids_.erase(utterance_id);
    }

    void stop() {
        std::lock_guard<std::mutex> lock(mu_);
        stop_ = true;
        queue_.clear();
        cv_.notify_all();
    }

private:
    mutable std::mutex mu_;
    std::condition_variable cv_;
    std::deque<PendingJob> queue_;
    std::set<uint64_t> active_ids_;
    std::size_t capacity_ = 8;
    bool stop_ = false;
    uint64_t inflight_id_ = 0;
    bool inflight_cancelled_ = false;
};

} // namespace

int main(int argc, char** argv) {
    if (argc > 1) {
        const std::string arg = argv[1];
        if (arg == "--version") {
            std::cout << "prototype-1-voice-detect-helper protocol=" << hxve::kVersion
                      << " voice-detect.cpp=cf9e1d5641c710bf7d6fc9642f9b4cf7d2bde9b6"
                      << " ggml=707321c4cf6d21cb4bc831aa8b687dbf01a521ce\n";
            return 0;
        }
        std::cerr << "usage: prototype-1-voice-detect-helper [--version]  (binary HXVE protocol on stdin/stdout)\n";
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

    OutputWriter out;
    hxve::VoiceEngine engine;
    JobQueue jobs;
    std::thread worker;
    bool started = false;

    auto stop_worker = [&]() {
        jobs.stop();
        if (worker.joinable()) worker.join();
    };

    try {
        while (true) {
            hxve::Envelope env;
            std::string code, message;
            const hxve::ReadResult status = hxve::read_envelope(std::cin, env, code, message);
            if (status == hxve::ReadResult::CleanEof) break;
            if (status == hxve::ReadResult::Error) {
                out.error(code, message, true);
                stop_worker();
                engine.shutdown();
                return 2;
            }
            if (env.kind != hxve::EnvelopeKind::Control) {
                out.error("unexpected_envelope", "expected a JSON control envelope", true);
                stop_worker();
                engine.shutdown();
                return 2;
            }
            hxve::Command cmd;
            if (!hxve::parse_command(env.payload, cmd, code, message)) {
                if (!started && code == "unknown_command") {
                    out.error("expected_start", "first message must be start", true);
                    stop_worker();
                    engine.shutdown();
                    return 2;
                }
                out.error(code, message, false);
                continue;
            }
            if (cmd.type == hxve::CommandType::ListDevices) {
                if (!out.send(devices_json())) { stop_worker(); engine.shutdown(); return 2; }
                continue;
            }
            if (cmd.type == hxve::CommandType::Ping) {
                if (!out.send({{"type", "pong"}, {"protocol", hxve::kVersion}})) {
                    stop_worker(); engine.shutdown(); return 2;
                }
                continue;
            }
            if (cmd.type == hxve::CommandType::Shutdown) {
                break;
            }
            if (!started) {
                if (cmd.type != hxve::CommandType::Start) {
                    out.error("expected_start", "first message must be start", true);
                    stop_worker();
                    engine.shutdown();
                    return 2;
                }
                if (!engine.load(cmd.start, code, message)) {
                    out.error(code, message, true);
                    stop_worker();
                    engine.shutdown();
                    return 1;
                }
                started = true;
                jobs.init(cmd.start.max_pending_jobs);
                worker = std::thread([&]() {
                    while (true) {
                        bool inflight_cancelled = false;
                        auto job_opt = jobs.wait_pop(inflight_cancelled);
                        if (!job_opt.has_value()) break;
                        PendingJob job = std::move(*job_opt);
                        const uint64_t id = job.params.utterance_id;
                        bool was_cancelled = false;
                        const auto elapsed = std::chrono::steady_clock::now() - job.enqueued_at;
                        const auto wait_ms = std::chrono::duration_cast<std::chrono::milliseconds>(elapsed).count();
                        if (wait_ms > static_cast<int64_t>(job.params.timeout_ms)) {
                            jobs.finish(id, was_cancelled);
                            out.error("job_expired", "queued embedding job exceeded its timeout before starting",
                                      false, id, true);
                            continue;
                        }
                        std::vector<float> vector;
                        double compute_ms = 0.0;
                        const bool ok = engine.embed_pcm(job.pcm, vector, compute_ms, code, message);
                        jobs.finish(id, was_cancelled);
                        if (was_cancelled) {
                            out.send({{"type", "cancelled"}, {"utterance_id", id}});
                        } else if (!ok) {
                            out.error(code, message, false, id, true);
                        } else {
                            out.send({
                                {"type", "embedding"},
                                {"utterance_id", id},
                                {"encoder_family", engine.info().encoder_family},
                                {"dim", vector.size()},
                                {"compute_ms", compute_ms},
                                {"active_device", engine.info().active_device},
                                {"vector", std::move(vector)},
                            });
                        }
                        if (!out.good()) break;
                    }
                });
                const hxve::ModelInfo& info = engine.info();
                if (!out.send({
                        {"type", "ready"},
                        {"protocol", hxve::kVersion},
                        {"abi", info.abi_version},
                        {"arch", info.arch},
                        {"encoder_name", info.encoder_name},
                        {"encoder_family", info.encoder_family},
                        {"dim", info.dim},
                        {"sample_rate", hxve::kSampleRate},
                        {"selected_device", info.selected_device},
                        {"active_device", info.active_device},
                        {"device_id", info.device_id.empty() ? nlohmann::json(nullptr) : nlohmann::json(info.device_id)},
                        {"threads", info.threads},
                        {"max_pending_jobs", info.max_pending_jobs},
                        {"max_utterance_samples", hxve::kMaxUtteranceSamples},
                    })) {
                    stop_worker();
                    engine.shutdown();
                    return 2;
                }
                continue;
            }
            if (cmd.type == hxve::CommandType::Start) {
                out.error("already_started", "model is already loaded", false);
                continue;
            }
            if (cmd.type == hxve::CommandType::Embed) {
                hxve::Envelope audio;
                const hxve::ReadResult audio_status = hxve::read_envelope(std::cin, audio, code, message);
                if (audio_status != hxve::ReadResult::Ok || audio.kind != hxve::EnvelopeKind::Audio) {
                    if (audio_status == hxve::ReadResult::Error) {
                        out.error(code, message, true, cmd.embed.utterance_id, true);
                    } else {
                        out.error("expected_audio", "embed must be followed by a binary PCM envelope", true,
                                  cmd.embed.utterance_id, true);
                    }
                    stop_worker();
                    engine.shutdown();
                    return 2;
                }
                if (jobs.is_active(cmd.embed.utterance_id)) {
                    out.error("duplicate_utterance", "utterance_id is already queued or running", false,
                              cmd.embed.utterance_id, true);
                    continue;
                }
                std::vector<float> pcm;
                if (!hxve::parse_embed_pcm(audio.payload, cmd.embed.sample_count, pcm, code, message)) {
                    out.error(code, message, false, cmd.embed.utterance_id, true);
                    continue;
                }
                PendingJob job{cmd.embed, std::move(pcm), std::chrono::steady_clock::now()};
                if (!jobs.try_push(std::move(job))) {
                    out.error("queue_full", "pending embedding queue is full or stopping", false,
                              cmd.embed.utterance_id, true);
                }
                continue;
            }
            if (cmd.type == hxve::CommandType::Cancel) {
                const auto result = jobs.cancel(cmd.utterance_id);
                if (result == JobQueue::CancelResult::QueuedRemoved) {
                    out.send({{"type", "cancelled"}, {"utterance_id", cmd.utterance_id}});
                } else if (result == JobQueue::CancelResult::NotFound) {
                    out.error("unknown_utterance", "no queued or running job for utterance_id", false,
                              cmd.utterance_id, true);
                }
                // For an in-flight job the worker emits the single terminal
                // cancelled response after the uninterruptible kernel returns.
                continue;
            }
            out.error("unknown_command", "unsupported control command", false);
        }
    } catch (const std::exception&) {
        // Never leak exception text (which could embed model or source paths).
        out.error("internal_error", "internal helper error", true);
        stop_worker();
        engine.shutdown();
        return 2;
    }

    stop_worker();
    engine.shutdown();
    out.send({{"type", "shutdown"}});
    return 0;
}
