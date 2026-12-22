//! Optional local MCP test adapter built on the official `rmcp` 3.13.0 SDK.
//!
//! Exposes deterministic synthetic checks plus typed capture control through
//! a per-installation Windows named pipe (no TCP/HTTP listener required). The
//! asynchronous SDK runs on its own Tokio tasks and forwards typed commands to
//! the single-owner application thread over a bounded channel. Plaintext
//! provider secrets, transcript text, and arbitrary paths are never exposed.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rmcp::ErrorData as McpProtocolError;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::app::{AppCore, AppIntent, AppSnapshot, NoticeCode};
use crate::checks::{
    CheckResultStore, ScenarioDescriptor, SyntheticCheckReport, list_scenarios, run_check,
};
use crate::ports::CancellationToken as CheckCancellation;
use crate::settings::{SecretString, SecretsStore};
use crate::speaker_identity::{
    EnrollmentRequest, EnrollmentResult, EvaluationReport, EvaluationRequest,
    SpeakerIdentityService,
};

pub const MCP_SCHEMA_VERSION: u32 = 1;
pub const PIPE_TOKEN_SECRET_NAME: &str = "mcp.pipe_token";
pub const MAX_MCP_REQUEST_BYTES: usize = 64 * 1024;
const MAX_PIPE_HANDSHAKE_BYTES: usize = 1024;
const PIPE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_CONNECT_RETRY: Duration = Duration::from_millis(50);
pub const STDIO_PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
pub const COMMAND_CHANNEL_CAPACITY: usize = 16;
const MAX_CONCURRENT_MCP_CALLS: usize = 4;

// ---------------------------------------------------------------------------
// Bounded bridge between Tokio MCP tasks and the single-owner AppCore thread.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum BridgeAction {
    Status,
    Dispatch(AppIntent),
}

#[derive(Clone, Debug)]
pub struct BridgeError {
    pub code: NoticeCode,
    pub message: String,
}

impl BridgeError {
    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: NoticeCode::OperationFailed,
            message: message.into(),
        }
    }
}

pub type BridgeReply = tokio::sync::oneshot::Sender<Result<AppSnapshot, BridgeError>>;

#[derive(Debug)]
pub struct BridgeRequest {
    pub action: BridgeAction,
    pub reply: BridgeReply,
}

pub type BridgeFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<AppSnapshot, BridgeError>> + Send + 'a>,
>;

pub trait McpAppBridge: Send + Sync {
    fn call(&self, action: BridgeAction, timeout: Duration) -> BridgeFuture<'_>;
}

#[derive(Clone)]
pub struct ChannelBridge {
    sender: mpsc::SyncSender<BridgeRequest>,
}

impl ChannelBridge {
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<BridgeRequest>) {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        (Self { sender }, receiver)
    }
}

impl McpAppBridge for ChannelBridge {
    fn call(&self, action: BridgeAction, timeout: Duration) -> BridgeFuture<'_> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = self.sender.try_send(BridgeRequest {
            action,
            reply: reply_tx,
        });
        Box::pin(async move {
            if sent.is_err() {
                return Err(BridgeError::unavailable(
                    "application bridge is busy or closed",
                ));
            }
            match tokio::time::timeout(timeout, reply_rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(BridgeError::unavailable("application bridge closed")),
                Err(_) => Err(BridgeError::unavailable("application bridge timed out")),
            }
        })
    }
}

struct CancelIdentityOnDrop(CheckCancellation);

impl Drop for CancelIdentityOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Drain pending MCP bridge commands on the application owner thread.
pub fn pump_bridge(core: &mut AppCore, receiver: &mpsc::Receiver<BridgeRequest>) {
    while let Ok(request) = receiver.try_recv() {
        let result = match request.action {
            BridgeAction::Status => Ok(core.snapshot()),
            BridgeAction::Dispatch(intent) => core
                .dispatch(intent)
                .map(|()| core.snapshot())
                .map_err(|error| BridgeError {
                    code: error.notice_code(),
                    message: error.to_string(),
                }),
        };
        let _ = request.reply.send(result);
    }
    core.poll();
}

// ---------------------------------------------------------------------------
// MCP wire DTOs (redacted; never raw snapshots or secrets).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct EmptyParams {}

#[derive(Clone, Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCheckParams {
    /// Registered synthetic scenario identifier from `list_checks`.
    pub scenario_id: String,
}

#[derive(Clone, Debug, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckResultParams {
    /// Run identifier returned by `run_check`.
    pub run_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ErrorOutput {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct StatusOutput {
    pub schema_version: u32,
    pub pipeline_phase: String,
    pub active_stream: Option<u64>,
    pub backend: String,
    pub audio_source_kind: String,
    pub utterance_count: usize,
    pub speaker_count: usize,
    pub notice_codes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ListChecksOutput {
    pub schema_version: u32,
    pub synthetic: bool,
    pub scenarios: Vec<ScenarioDescriptor>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct RunCheckOutput {
    pub schema_version: u32,
    pub synthetic: bool,
    pub run_id: String,
    pub scenario_id: String,
    pub passed: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct CaptureOutput {
    pub schema_version: u32,
    pub accepted: bool,
    pub pipeline_phase: String,
    pub active_stream: Option<u64>,
    pub error_code: Option<String>,
}

// ---------------------------------------------------------------------------
// rmcp server implementation.
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct McpCheckServer {
    tool_router: ToolRouter<Self>,
    bridge: Arc<dyn McpAppBridge>,
    checks: Arc<Mutex<CheckResultStore>>,
    permits: Arc<Semaphore>,
    shutting_down: Arc<AtomicBool>,
    identity: Option<Arc<SpeakerIdentityService>>,
}

impl McpCheckServer {
    pub fn new(bridge: Arc<dyn McpAppBridge>, shutting_down: Arc<AtomicBool>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            bridge,
            checks: Arc::new(Mutex::new(CheckResultStore::default())),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_CALLS)),
            shutting_down,
            identity: None,
        }
    }

    #[must_use]
    pub fn with_identity_service(mut self, service: SpeakerIdentityService) -> Self {
        self.identity = Some(Arc::new(service));
        self
    }

    async fn run_tool<T, Fut>(
        &self,
        ctx: &RequestContext<RoleServer>,
        operation: Fut,
    ) -> CallToolResponse
    where
        T: Serialize + rmcp::schemars::JsonSchema,
        Fut: std::future::Future<Output = Result<T, ErrorOutput>>,
    {
        if self.shutting_down.load(Ordering::Acquire) {
            return tool_error("unavailable", "the MCP server is shutting down");
        }
        let Ok(_permit) = self.permits.clone().try_acquire_owned() else {
            return tool_error("busy", "too many concurrent MCP calls; retry shortly");
        };
        let result = tokio::select! {
            () = ctx.ct.cancelled() => Err(ErrorOutput {
                code: "cancelled".to_owned(),
                message: "the MCP request was cancelled".to_owned(),
            }),
            output = operation => output,
        };
        match result {
            Ok(output) => match serde_json::to_value(output) {
                Ok(value) => CallToolResult::structured(value).into(),
                Err(_) => tool_error("encode_failed", "the result could not be encoded"),
            },
            Err(error) => match serde_json::to_value(error) {
                Ok(payload) => CallToolResult::structured_error(payload).into(),
                Err(_) => tool_error("failed", "the operation failed"),
            },
        }
    }

    async fn run_identity_tool<T, F>(
        &self,
        ctx: &RequestContext<RoleServer>,
        operation: F,
    ) -> CallToolResponse
    where
        T: Serialize + rmcp::schemars::JsonSchema + Send + 'static,
        F: FnOnce(
                Arc<SpeakerIdentityService>,
                CheckCancellation,
            ) -> Result<T, crate::adapters::voice_detect::VoiceDetectError>
            + Send
            + 'static,
    {
        let Some(service) = self.identity.clone() else {
            return tool_error(
                "unavailable",
                "speaker identity service is not attached to this MCP server",
            );
        };
        self.run_tool(ctx, async move {
            let cancellation = CheckCancellation::new();
            let guard = CancelIdentityOnDrop(cancellation.clone());
            let task = tokio::task::spawn_blocking(move || operation(service, cancellation));
            let result = task.await;
            drop(guard);
            match result {
                Ok(Ok(output)) => Ok(output),
                Ok(Err(error)) => Err(ErrorOutput {
                    code: "identity_failed".to_owned(),
                    message: error.to_string(),
                }),
                Err(_) => Err(ErrorOutput {
                    code: "identity_task_failed".to_owned(),
                    message: "the identity worker terminated unexpectedly".to_owned(),
                }),
            }
        })
        .await
    }
}

fn tool_error(code: &str, message: &str) -> CallToolResponse {
    let payload = serde_json::json!({ "code": code, "message": message });
    CallToolResult::structured_error(payload).into()
}

#[tool_router]
impl McpCheckServer {
    /// Read-only lifecycle and backend status. Never returns secrets or text.
    #[tool(
        description = "Get prototype-1 pipeline phase, active stream generation, backend, source kind, and bounded counts.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<StatusOutput>(),
        annotations(title = "Get status", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_status(
        &self,
        Parameters(_params): Parameters<EmptyParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                let snapshot = self
                    .bridge
                    .call(BridgeAction::Status, BRIDGE_REPLY_TIMEOUT)
                    .await
                    .map_err(|error| ErrorOutput {
                        code: error.code.as_str().to_owned(),
                        message: error.message,
                    })?;
                Ok(StatusOutput::from(&snapshot))
            })
            .await)
    }

    /// List deterministic synthetic scenarios (`synthetic: true`).
    #[tool(
        description = "List registered deterministic synthetic scenarios. Synthetic checks never claim real multi-speaker model accuracy.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<ListChecksOutput>(),
        annotations(title = "List synthetic checks", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_checks(
        &self,
        Parameters(_params): Parameters<EmptyParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                Ok(ListChecksOutput {
                    schema_version: MCP_SCHEMA_VERSION,
                    synthetic: true,
                    scenarios: list_scenarios(),
                })
            })
            .await)
    }

    /// Run one synthetic scenario using deterministic fakes and store its bounded report.
    #[tool(
        description = "Run one deterministic synthetic check by scenario_id. No GPU, microphone, network, or real model is used.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<RunCheckOutput>(),
        annotations(title = "Run synthetic check", read_only_hint = true, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn run_check(
        &self,
        Parameters(params): Parameters<RunCheckParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                let cancellation = CheckCancellation::new();
                let report: SyntheticCheckReport = run_check(&params.scenario_id, &cancellation)
                    .map_err(|message| ErrorOutput {
                        code: if message.starts_with("unknown synthetic scenario") {
                            "unknown_scenario".to_owned()
                        } else {
                            "check_failed".to_owned()
                        },
                        message,
                    })?;
                let mut store = self.checks.lock().map_err(|_| ErrorOutput {
                    code: "store_poisoned".to_owned(),
                    message: "check result store is unavailable".to_owned(),
                })?;
                store.insert(report.clone());
                Ok(RunCheckOutput {
                    schema_version: MCP_SCHEMA_VERSION,
                    synthetic: true,
                    run_id: report.run_id,
                    scenario_id: report.scenario_id,
                    passed: report.passed,
                    error: report.error,
                })
            })
            .await)
    }

    /// Retrieve the versioned report for a previously executed synthetic check.
    #[tool(
        description = "Get the full versioned synthetic check report (expected/actual outcomes and per-assertion results).",
        output_schema = rmcp::handler::server::tool::schema_for_output::<SyntheticCheckReport>(),
        annotations(title = "Get check result", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_check_result(
        &self,
        Parameters(params): Parameters<CheckResultParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                let store = self.checks.lock().map_err(|_| ErrorOutput {
                    code: "store_poisoned".to_owned(),
                    message: "check result store is unavailable".to_owned(),
                })?;
                let report = store
                    .get(&params.run_id)
                    .cloned()
                    .ok_or_else(|| ErrorOutput {
                        code: "unknown_run".to_owned(),
                        message: format!(
                            "no synthetic check result found for run_id {}",
                            params.run_id
                        ),
                    })?;
                Ok(report)
            })
            .await)
    }

    /// Dispatch typed `StartPipeline` to the application; reports real backend errors honestly.
    #[tool(
        description = "Request pipeline start through typed intents. Returns accepted=false with the real error code when native helpers or settings are not ready.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<CaptureOutput>(),
        annotations(title = "Start capture", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn start_capture(
        &self,
        Parameters(_params): Parameters<EmptyParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                Ok(self.capture_intent(AppIntent::StartPipeline).await)
            })
            .await)
    }

    /// Dispatch typed `StopPipeline` to the application.
    #[tool(
        description = "Request pipeline stop through typed intents; shutdown completes on matching Stopped or the bounded shutdown watchdog.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<CaptureOutput>(),
        annotations(title = "Stop capture", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn stop_capture(
        &self,
        Parameters(_params): Parameters<EmptyParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_tool(&ctx, async {
                Ok(self.capture_intent(AppIntent::StopPipeline).await)
            })
            .await)
    }

    /// Enroll a named identity from an explicit bounded WAV clip.
    #[tool(
        description = "Enroll a speaker using the verified ECAPA model and an explicit WAV clip. Persists atomically; use identity_id for an additional sample. No network or GUI is used.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<EnrollmentResult>(),
        annotations(title = "Enroll speaker", read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn enroll_speaker(
        &self,
        Parameters(request): Parameters<EnrollmentRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_identity_tool(&ctx, move |service, cancellation| {
                service.enroll_with_cancellation(&request, &cancellation)
            })
            .await)
    }

    /// Evaluate known/unknown/overlapping speakers from a versioned manifest.
    #[tool(
        description = "Run the real ECAPA identity benchmark from a versioned JSON manifest. Reports known/unknown/overlap metrics and cosine similarity, not calibrated probabilities. Enrollment and evaluation audio are disjoint.",
        output_schema = rmcp::handler::server::tool::schema_for_output::<EvaluationReport>(),
        annotations(title = "Evaluate speakers", read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn evaluate_speakers(
        &self,
        Parameters(request): Parameters<EvaluationRequest>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpProtocolError> {
        Ok(self
            .run_identity_tool(&ctx, move |service, cancellation| {
                service.evaluate_with_cancellation(&request, &cancellation)
            })
            .await)
    }
}

impl McpCheckServer {
    async fn capture_intent(&self, intent: AppIntent) -> CaptureOutput {
        match self
            .bridge
            .call(BridgeAction::Dispatch(intent), BRIDGE_REPLY_TIMEOUT)
            .await
        {
            Ok(snapshot) => CaptureOutput {
                schema_version: MCP_SCHEMA_VERSION,
                accepted: true,
                pipeline_phase: snapshot.pipeline.phase.label().to_ascii_lowercase(),
                active_stream: snapshot.pipeline.active_stream.map(|id| id.0),
                error_code: snapshot
                    .pipeline
                    .error
                    .as_ref()
                    .map(|notice| notice.code.as_str().to_owned()),
            },
            Err(error) => {
                let current = self
                    .bridge
                    .call(BridgeAction::Status, BRIDGE_REPLY_TIMEOUT)
                    .await
                    .ok();
                CaptureOutput {
                    schema_version: MCP_SCHEMA_VERSION,
                    accepted: false,
                    pipeline_phase: current.as_ref().map_or_else(
                        || "unknown".to_owned(),
                        |snapshot| snapshot.pipeline.phase.label().to_ascii_lowercase(),
                    ),
                    active_stream: current
                        .and_then(|snapshot| snapshot.pipeline.active_stream.map(|id| id.0)),
                    error_code: Some(error.code.as_str().to_owned()),
                }
            }
        }
    }
}

impl From<&AppSnapshot> for StatusOutput {
    fn from(snapshot: &AppSnapshot) -> Self {
        let source_kind = match snapshot.audio.source {
            crate::settings::AudioSourceConfig::Microphone { .. } => "microphone",
            crate::settings::AudioSourceConfig::WavFixture { .. } => "wav-fixture",
            crate::settings::AudioSourceConfig::SystemLoopback { .. } => "system-loopback",
        };
        Self {
            schema_version: MCP_SCHEMA_VERSION,
            pipeline_phase: snapshot.pipeline.phase.label().to_ascii_lowercase(),
            active_stream: snapshot.pipeline.active_stream.map(|id| id.0),
            backend: snapshot.pipeline.backend_label.clone(),
            audio_source_kind: source_kind.to_owned(),
            utterance_count: snapshot.utterances.len(),
            speaker_count: snapshot.speakers.len(),
            notice_codes: snapshot
                .notices
                .iter()
                .map(|notice| notice.code.as_str().to_owned())
                .collect(),
        }
    }
}

// The `rmcp` macro generates the async trait adapter around the tool router.
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpCheckServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(Implementation::new(
            "prototype-1",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "Local prototype-1 adapter. Call list_checks, then run_check and get_check_result for deterministic synthetic checks. enroll_speaker and evaluate_speakers use real ECAPA embeddings and explicit local WAV/manifest inputs; similarity is not a calibrated probability. Never send API keys or provider secrets.",
        )
    }
}

// ---------------------------------------------------------------------------
// Same-computer Windows named pipe + stdio bridge (adapted from hex-vrc).
// ---------------------------------------------------------------------------

/// Derive a stable per-installation pipe path so portable copies never collide.
pub fn mcp_pipe_name(installation_root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let canonical = std::fs::canonicalize(installation_root)
        .unwrap_or_else(|_| installation_root.to_path_buf());
    let normalized = canonical
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let mut short = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(short, "{byte:02x}");
    }
    format!(r"\\.\pipe\prototype-1-mcp-{short}")
}

/// Load or create the local named-pipe handshake token in plaintext secrets.json.
pub fn ensure_pipe_token(secrets: &mut SecretsStore) -> Result<String, String> {
    if let Some(existing) = secrets.secret_for_provider(PIPE_TOKEN_SECRET_NAME) {
        let token = existing.expose().to_owned();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    if !secrets.is_writable() {
        return Err(secrets
            .warning()
            .unwrap_or("secrets store is read-only")
            .to_owned());
    }
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("could not generate pipe token: {error}"))?;
    let mut token = String::with_capacity(64);
    for byte in &bytes {
        let _ = write!(token, "{byte:02x}");
    }
    secrets
        .set(PIPE_TOKEN_SECRET_NAME, SecretString::new(token.clone()))
        .map_err(|error| error.to_string())?;
    Ok(token)
}

#[cfg(windows)]
pub async fn run_named_pipe_server(
    pipe_name: String,
    server: McpCheckServer,
    token: String,
    cancel: CancellationToken,
) -> Result<(), String> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut first_instance = true;
    while !cancel.is_cancelled() {
        let mut options = ServerOptions::new();
        options.reject_remote_clients(true);
        if first_instance {
            options.first_pipe_instance(true);
        }
        let pipe = match options.create(&pipe_name) {
            Ok(pipe) => pipe,
            Err(error) if first_instance => {
                return Err(format!(
                    "could not create first named-pipe instance {pipe_name}: {error}"
                ));
            }
            Err(_) if cancel.is_cancelled() => return Ok(()),
            Err(_) => {
                tokio::time::sleep(PIPE_CONNECT_RETRY).await;
                continue;
            }
        };
        first_instance = false;
        let connected = tokio::select! {
            () = cancel.cancelled() => false,
            result = pipe.connect() => result.is_ok(),
        };
        if !connected {
            if cancel.is_cancelled() {
                break;
            }
            return Err(format!("named-pipe connection failed on {pipe_name}"));
        }
        let client_server = server.clone();
        let client_token = token.clone();
        let client_cancel = cancel.child_token();
        tokio::spawn(async move {
            let _ = handle_pipe_client(pipe, client_server, &client_token, client_cancel).await;
        });
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[cfg(windows)]
async fn handle_pipe_client(
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    server: McpCheckServer,
    expected_token: &str,
    cancel: CancellationToken,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = tokio::io::split(pipe);
    let mut reader = BufReader::new(read);
    let mut handshake = Vec::new();
    let max_handshake = u64::try_from(MAX_PIPE_HANDSHAKE_BYTES + 1).unwrap_or(1_025);
    let read_result = tokio::time::timeout(
        PIPE_HANDSHAKE_TIMEOUT,
        (&mut reader)
            .take(max_handshake)
            .read_until(b'\n', &mut handshake),
    )
    .await
    .map_err(|_| "handshake timed out".to_owned())?
    .map_err(|_| "handshake read failed".to_owned())?;
    if read_result == 0 || handshake.len() > MAX_PIPE_HANDSHAKE_BYTES || !handshake.ends_with(b"\n")
    {
        let _ = write.write_all(b"{\"error\":\"unauthorized\"}\n").await;
        return Err("invalid or oversized handshake".to_owned());
    }
    let authorized = serde_json::from_slice::<serde_json::Value>(&handshake)
        .ok()
        .and_then(|value| value.get("token")?.as_str().map(str::to_owned))
        .is_some_and(|token| !expected_token.is_empty() && token == expected_token);
    if !authorized {
        let _ = write.write_all(b"{\"error\":\"unauthorized\"}\n").await;
        return Err("unauthorized handshake".to_owned());
    }
    let transport = rmcp::transport::async_rw::AsyncRwTransport::new_server(reader, write)
        .with_max_line_length(MAX_MCP_REQUEST_BYTES);
    let running = rmcp::service::serve_server_with_ct(server, transport, cancel)
        .await
        .map_err(|error| format!("initialize failed: {error}"))?;
    let _ = running.waiting().await;
    Ok(())
}

/// Open the local named pipe with a bounded retry window for a server that is
/// still starting (`ERROR_FILE_NOT_FOUND`) or whose instances are briefly busy
/// (`ERROR_PIPE_BUSY`).
#[cfg(windows)]
pub async fn open_pipe_with_retry(
    pipe_name: &str,
    max_wait: Duration,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(pipe_name) {
            Ok(pipe) => return Ok(pipe),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY)
                ) && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Bridge stdin/stdout to the running application's named pipe (no TCP stack).
#[cfg(windows)]
pub fn run_mcp_stdio(pipe_name: &str, token: &str) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(|error| format!("could not start the stdio runtime: {error}"))?;
    let pipe_name = pipe_name.to_owned();
    let token = token.to_owned();
    runtime.block_on(async move {
        let pipe = open_pipe_with_retry(&pipe_name, STDIO_PIPE_CONNECT_TIMEOUT)
            .await
            .map_err(|error| format!("prototype-1 MCP pipe {pipe_name} is unavailable ({error}); run 'prototype-1 mcp serve' first"))?;
        let (mut pipe_read, mut pipe_write) = tokio::io::split(pipe);
        let handshake = serde_json::json!({"token": token}).to_string() + "\n";
        pipe_write
            .write_all(handshake.as_bytes())
            .await
            .map_err(|_| "the MCP pipe closed during authentication".to_owned())?;

        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut stdin_buf = [0_u8; 4096];
        let mut pending = Vec::with_capacity(4096);
        let mut discarding_oversized = false;
        let mut pipe_buf = [0_u8; 8192];

        loop {
            tokio::select! {
                read = stdin.read(&mut stdin_buf) => {
                    let count = read.map_err(|_| "stdin read failed".to_owned())?;
                    if count == 0 {
                        break;
                    }
                    for byte in &stdin_buf[..count] {
                        if discarding_oversized {
                            if *byte == b'\n' {
                                discarding_oversized = false;
                                pending.clear();
                            }
                            continue;
                        }
                        pending.push(*byte);
                        if pending.len() > MAX_MCP_REQUEST_BYTES {
                            pending.clear();
                            discarding_oversized = true;
                        } else if *byte == b'\n' {
                            pipe_write.write_all(&pending).await.map_err(|_| "pipe write failed".to_owned())?;
                            pending.clear();
                        }
                    }
                }
                read = pipe_read.read(&mut pipe_buf) => {
                    let count = read.map_err(|_| "pipe read failed".to_owned())?;
                    if count == 0 {
                        return Err("the application closed the MCP pipe".to_owned());
                    }
                    stdout.write_all(&pipe_buf[..count]).await.map_err(|_| "stdout write failed".to_owned())?;
                    stdout.flush().await.map_err(|_| "stdout flush failed".to_owned())?;
                }
            }
        }
        Ok(())
    })
}
