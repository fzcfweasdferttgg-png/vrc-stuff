//! End-to-end MCP adapter verification with the official `rmcp` 3.13.0 client
//! over a real Windows named pipe, plus `prototype-1 check --json` CLI checks.
//! Uses deterministic fake runtimes only; no GPU, microphone, model, or network.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use prototype_1::app::AppCore;
use prototype_1::checks::SYNTHETIC_REPORT_SCHEMA_VERSION;
use prototype_1::mcp::{ChannelBridge, McpCheckServer, pump_bridge, run_named_pipe_server};
use prototype_1::paths::AppPaths;
use prototype_1::ports::{
    PipelineEvent, PipelineLaunchConfig, PipelineRuntime, PortError, UnavailablePipelineRuntime,
};
use prototype_1::settings::{SecretsStore, SettingsStore};
use rmcp::model::{
    CallToolRequestParams, CancelledNotificationParam, ClientCapabilities, ClientConfig,
    Implementation,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeRuntime {
    events: Option<mpsc::Sender<PipelineEvent>>,
    stream_id: Option<prototype_1::domain::StreamId>,
}

impl PipelineRuntime for FakeRuntime {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        self.stream_id = Some(config.stream_id);
        self.events = Some(events);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), PortError> {
        if let (Some(events), Some(stream_id)) = (&self.events, self.stream_id) {
            let _ = events.send(PipelineEvent::Stopped { stream_id });
        }
        Ok(())
    }
}

fn synthetic_model(
    role: prototype_1::settings::ModelRole,
) -> prototype_1::settings::ModelArtifactSpec {
    prototype_1::settings::ModelArtifactSpec {
        id: format!("it-{role:?}"),
        role,
        repository: "it/models".to_owned(),
        revision: "f".repeat(40),
        remote_path: "model.gguf".to_owned(),
        local_filename: format!("{role:?}.gguf"),
        byte_size: 64,
        sha256: "a".repeat(64),
        encoder_family: (role == prototype_1::settings::ModelRole::Embeddings)
            .then(|| prototype_1::domain::EncoderFamily::new("campplus-it").unwrap()),
    }
}

struct RunningServer {
    cancel: CancellationToken,
    shutdown: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl RunningServer {
    fn stop(self) {
        self.cancel.cancel();
        self.shutdown.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

fn spawn_server(
    pipe_name: &str,
    token: &str,
    runtime: Box<dyn PipelineRuntime>,
) -> (RunningServer, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    paths.ensure_directories().unwrap();
    let mut settings_store = SettingsStore::load(&paths.settings_file);
    settings_store
        .update(|settings| {
            use prototype_1::settings::ModelRole;
            settings.native.backend = prototype_1::settings::ComputeBackend::Cpu;
            settings.models.diarization = Some(synthetic_model(ModelRole::Diarization));
            settings.models.stt = Some(synthetic_model(ModelRole::SpeechToText));
            settings.models.embeddings = Some(synthetic_model(ModelRole::Embeddings));
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let identity = prototype_1::speaker_identity::SpeakerIdentityService::new(paths.clone());
    let mut core = AppCore::new(paths, settings_store, secrets, runtime);

    let (bridge, receiver) = ChannelBridge::new(16);
    let shutdown = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let server =
        McpCheckServer::new(Arc::new(bridge), shutdown.clone()).with_identity_service(identity);
    let pipe_name = pipe_name.to_owned();
    let token = token.to_owned();
    let server_cancel = cancel.clone();
    let server_shutdown = shutdown.clone();

    let thread = std::thread::Builder::new()
        .name("mcp-it-pump".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .unwrap();
            rt.block_on(async move {
                let pipe_task = tokio::spawn(run_named_pipe_server(
                    pipe_name,
                    server,
                    token,
                    server_cancel,
                ));
                while !server_shutdown.load(Ordering::Acquire) {
                    pump_bridge(&mut core, &receiver);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                pipe_task.abort();
            });
        })
        .unwrap();

    (
        RunningServer {
            cancel,
            shutdown,
            thread,
        },
        dir,
    )
}

fn unique_pipe(label: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        r"\\.\pipe\prototype-1-it-{label}-{}-{seq}",
        std::process::id()
    )
}

async fn connect_client(
    pipe_name: &str,
    token: &str,
) -> rmcp::service::RunningService<rmcp::RoleClient, ClientConfig> {
    let mut client = None;
    for _ in 0..50 {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(pipe_name) {
            Ok(pipe) => {
                client = Some(pipe);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    let pipe = client.unwrap();
    let (read, mut write) = tokio::io::split(pipe);
    let handshake = format!("{{\"token\":\"{token}\"}}\n");
    write.write_all(handshake.as_bytes()).await.unwrap();
    let transport = AsyncRwTransport::new_client(BufReader::new(read), write);
    let info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("prototype-1-it-client", "0.1.0"),
    );
    rmcp::service::serve_client(info, transport).await.unwrap()
}

fn tool_args(value: &Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn structured(result: &rmcp::model::CallToolResult) -> Value {
    result.structured_content.clone().unwrap()
}

async fn check_identity_tool_errors(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>,
) {
    let enrollment = client
        .call_tool(
            CallToolRequestParams::new("enroll_speaker").with_arguments(tool_args(&json!({
                "display_name": "Test Speaker",
                "audio_path": "missing.wav"
            }))),
        )
        .await
        .unwrap();
    assert_eq!(enrollment.is_error, Some(true));
    assert_eq!(structured(&enrollment)["code"], "identity_failed");

    let evaluation = client
        .call_tool(
            CallToolRequestParams::new("evaluate_speakers").with_arguments(tool_args(&json!({
                "manifest_path": "missing-manifest.json"
            }))),
        )
        .await
        .unwrap();
    assert_eq!(evaluation.is_error, Some(true));
    assert_eq!(structured(&evaluation)["code"], "identity_failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_rmcp_client_exercises_all_tools_over_named_pipe() {
    let pipe = unique_pipe("full");
    let token = "test-token-0123456789abcdef";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(FakeRuntime::default()));
    let client = connect_client(&pipe, token).await;

    let tools = client.list_tools(None).await.unwrap();
    let names: BTreeSet<&str> = tools.tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "enroll_speaker",
            "evaluate_speakers",
            "get_check_result",
            "get_status",
            "list_checks",
            "run_check",
            "start_capture",
            "stop_capture",
        ])
    );
    for tool in &tools.tools {
        assert!(
            tool.output_schema.is_some(),
            "{} lacks output schema",
            tool.name
        );
        assert!(
            tool.annotations.is_some(),
            "{} lacks annotations",
            tool.name
        );
    }

    let status = client
        .call_tool(CallToolRequestParams::new("get_status").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    assert_eq!(structured(&status)["pipeline_phase"], "idle");

    let checks = client
        .call_tool(CallToolRequestParams::new("list_checks").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    let checks_json = structured(&checks);
    assert_eq!(checks_json["synthetic"], true);
    assert_eq!(checks_json["scenarios"].as_array().unwrap().len(), 7);

    let run = client
        .call_tool(
            CallToolRequestParams::new("run_check").with_arguments(tool_args(
                &json!({"scenario_id": "overlap-preserves-uncertainty"}),
            )),
        )
        .await
        .unwrap();
    let run_json = structured(&run);
    assert_eq!(run_json["synthetic"], true);
    assert_eq!(run_json["passed"], true);
    let run_id = run_json["run_id"].as_str().unwrap();

    let report = client
        .call_tool(
            CallToolRequestParams::new("get_check_result")
                .with_arguments(tool_args(&json!({"run_id": run_id}))),
        )
        .await
        .unwrap();
    let report_json = structured(&report);
    assert_eq!(
        report_json["schema_version"],
        SYNTHETIC_REPORT_SCHEMA_VERSION
    );
    assert_eq!(report_json["synthetic"], true);
    assert!(report_json["assertions"].as_array().unwrap().len() >= 2);

    let bad_check = client
        .call_tool(
            CallToolRequestParams::new("run_check")
                .with_arguments(tool_args(&json!({"scenario_id": "does-not-exist"}))),
        )
        .await
        .unwrap();
    assert_eq!(bad_check.is_error, Some(true));
    assert_eq!(structured(&bad_check)["code"], "unknown_scenario");

    let missing_run = client
        .call_tool(
            CallToolRequestParams::new("get_check_result")
                .with_arguments(tool_args(&json!({"run_id": "check-9999"}))),
        )
        .await
        .unwrap();
    assert_eq!(missing_run.is_error, Some(true));
    assert_eq!(structured(&missing_run)["code"], "unknown_run");

    check_identity_tool_errors(&client).await;

    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_rmcp_client_controls_capture_and_cancels_cleanly() {
    let pipe = unique_pipe("capture");
    let token = "test-token-abcdef0123456789";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(FakeRuntime::default()));
    let client = connect_client(&pipe, token).await;

    let started = client
        .call_tool(
            CallToolRequestParams::new("start_capture").with_arguments(tool_args(&json!({}))),
        )
        .await
        .unwrap();
    assert_eq!(structured(&started)["accepted"], true);
    assert_eq!(structured(&started)["pipeline_phase"], "running");

    let stopped = client
        .call_tool(CallToolRequestParams::new("stop_capture").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    assert_eq!(structured(&stopped)["accepted"], true);

    // Cancellation notification and clean client/server shutdown.
    client
        .peer()
        .notify_cancelled(CancelledNotificationParam::new(
            None,
            Some("test cancellation".to_owned()),
        ))
        .await
        .unwrap();
    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_capture_reports_unavailable_native_runtime_honestly() {
    let pipe = unique_pipe("honest");
    let token = "test-token-fedcba9876543210";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(UnavailablePipelineRuntime));
    let client = connect_client(&pipe, token).await;

    let started = client
        .call_tool(
            CallToolRequestParams::new("start_capture").with_arguments(tool_args(&json!({}))),
        )
        .await
        .unwrap();
    let output = structured(&started);
    assert_eq!(output["accepted"], false);
    assert_eq!(output["error_code"], "pipeline-unavailable");

    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_unterminated_handshake_is_rejected_and_later_client_works() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let pipe = unique_pipe("oversized-handshake");
    let token = "test-token-1122334455667788";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(FakeRuntime::default()));

    let mut raw = prototype_1::mcp::open_pipe_with_retry(&pipe, Duration::from_secs(2))
        .await
        .unwrap();
    raw.write_all(&vec![b'x'; 128 * 1024]).await.unwrap();
    let mut buf = [0_u8; 64];
    let read = tokio::time::timeout(Duration::from_secs(3), raw.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8_lossy(&buf[..read]);
    assert!(reply.contains("unauthorized"), "unexpected reply: {reply}");

    let client = connect_client(&pipe, token).await;
    let checks = client
        .call_tool(CallToolRequestParams::new("list_checks").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    assert_eq!(structured(&checks)["synthetic"], true);
    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_server_on_same_pipe_aborts_instead_of_creating_second_instance() {
    let pipe = unique_pipe("duplicate-server");
    let token = "test-token-9988776655443322";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(FakeRuntime::default()));
    // Wait until server 1 owns the first pipe instance.
    let probe = prototype_1::mcp::open_pipe_with_retry(&pipe, Duration::from_secs(2))
        .await
        .unwrap();
    drop(probe);

    let (dummy_bridge, _rx) = ChannelBridge::new(1);
    let dummy_shutdown = Arc::new(AtomicBool::new(false));
    let dummy_server = McpCheckServer::new(Arc::new(dummy_bridge), dummy_shutdown);
    let duplicate_cancel = CancellationToken::new();
    let result = prototype_1::mcp::run_named_pipe_server(
        pipe.clone(),
        dummy_server,
        token.to_owned(),
        duplicate_cancel.clone(),
    )
    .await;
    assert!(
        result.is_err(),
        "second server must abort on first_pipe_instance"
    );
    assert!(pipe.contains("duplicate-server"));

    let client = connect_client(&pipe, token).await;
    let status = client
        .call_tool(CallToolRequestParams::new("get_status").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    assert_eq!(structured(&status)["pipeline_phase"], "idle");
    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_capture_intents_report_real_phase_and_active_stream() {
    let pipe = unique_pipe("real-phase");
    let token = "test-token-5566778899001122";
    let (server, _dir) = spawn_server(&pipe, token, Box::new(FakeRuntime::default()));
    let client = connect_client(&pipe, token).await;

    let idle_stop = client
        .call_tool(CallToolRequestParams::new("stop_capture").with_arguments(tool_args(&json!({}))))
        .await
        .unwrap();
    let idle_json = structured(&idle_stop);
    assert_eq!(idle_json["accepted"], false);
    assert_eq!(idle_json["pipeline_phase"], "idle");
    assert_eq!(idle_json["active_stream"], Value::Null);
    assert_eq!(idle_json["error_code"], "not-running");

    let started = client
        .call_tool(
            CallToolRequestParams::new("start_capture").with_arguments(tool_args(&json!({}))),
        )
        .await
        .unwrap();
    let stream_id = structured(&started)["active_stream"].clone();
    assert!(stream_id.is_u64());

    let duplicate_start = client
        .call_tool(
            CallToolRequestParams::new("start_capture").with_arguments(tool_args(&json!({}))),
        )
        .await
        .unwrap();
    let dup_json = structured(&duplicate_start);
    assert_eq!(dup_json["accepted"], false);
    assert_eq!(dup_json["error_code"], "already-active");
    assert_eq!(dup_json["pipeline_phase"], "running");
    assert_eq!(dup_json["active_stream"], stream_id);

    client.cancel().await.unwrap();
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_pipe_open_retries_delayed_server_startup() {
    let pipe = unique_pipe("delayed-stdio");
    let server_pipe = pipe.clone();
    let token = "test-token-3344556677889900".to_owned();
    let server_token = token.clone();
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();

    let delayed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let (bridge, _rx) = ChannelBridge::new(1);
        let server = McpCheckServer::new(Arc::new(bridge), Arc::new(AtomicBool::new(false)));
        let _ = prototype_1::mcp::run_named_pipe_server(
            server_pipe,
            server,
            server_token,
            server_cancel,
        )
        .await;
    });

    let started_at = tokio::time::Instant::now();
    let mut pipe_client = prototype_1::mcp::open_pipe_with_retry(&pipe, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(started_at.elapsed() >= Duration::from_millis(100));
    let handshake = serde_json::json!({"token": token}).to_string() + "\n";
    tokio::io::AsyncWriteExt::write_all(&mut pipe_client, handshake.as_bytes())
        .await
        .unwrap();
    drop(pipe_client);
    cancel.cancel();
    let _ = delayed.await;

    let missing_pipe = unique_pipe("never-created");
    assert!(
        prototype_1::mcp::open_pipe_with_retry(&missing_pipe, Duration::from_millis(100))
            .await
            .is_err()
    );
}

#[test]
fn cli_check_json_emits_versioned_synthetic_report() {
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .args(["check", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["synthetic"], true);
    assert_eq!(report["total"], 7);
    assert_eq!(report["failed"], 0);
}

#[test]
fn cli_unknown_scenario_fails_with_nonzero_exit() {
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .args(["check", "--json", "--scenario", "missing"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}
