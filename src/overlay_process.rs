//! OpenVR overlay child process supervision: launch-manifest preparation,
//! executable and `openvr_api.dll` identity checks, bounded `EVENT` parsing
//! from the child pipes, v16 startup/shutdown semantics, graceful -> kill ->
//! bounded-reap teardown, and per-run manifest cleanup.
//!
//! Port of PuriPuly Heart's `core/overlay/process.py`
//! (`OverlayProcessManager` startup/shutdown), `core/overlay/process_adapter.py`
//! (`_AsyncioOverlayProcess` pipe readers and the bounded reverse queue), and
//! `core/overlay/process_runners.py` (`DefaultOverlayProcessRunner`
//! prepare/spawn) (AGPL-3.0-or-later, local reference revision
//! `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - The per-run launch manifest is written under the portable
//!   `var/data_user` directory and deleted on every exit path; it carries the
//!   per-launch session token, so its contents are never logged.
//! - The child is spawned as `<exe> --config <manifest>`; the packaged child
//!   (`PuriPulyHeartOverlay.exe`) must sit beside the pinned
//!   `openvr_api.dll` (SHA-256 verified before launch). `PURIPULY_SKIP_VR_PREFLIGHT`
//!   is removed from the child environment, never set: production always runs
//!   the SteamVR/OpenVR preflight. The quiet-tail/handoff experiment variables
//!   are pinned to the production values (`p05`/`off`).
//! - Child `EVENT {json}` lines are parsed from stdout AND stderr (the child
//!   emits `startup_error` on stderr and readiness/shutdown events on
//!   stdout). Lines are capped at 4 KiB, lifecycle events are coalesced into
//!   a bounded queue (terminal failures merge exactly like PuriPuly's
//!   reverse queue), stale instance/generation controls are rejected, and
//!   non-event child lines are logged only with a declared `[overlay][LEVEL]`
//!   prefix, truncated, token-redacted, and capped per run.
//! - Startup waits for a trusted `overlay_ready` (matching instance id,
//!   runtime generation 1, exact v16 capability contracts) and fails on
//!   child `startup_error`/`runtime_error`, on child exit (exit codes 10/12/
//!   20/21 map to `contract_mismatch`/`bridge_auth_failed`/
//!   `openvr_init_failed`/`renderer_init_failed`), or on the startup
//!   deadline (`startup_timeout`).
//! - Shutdown requests a graceful close (the bridge `shutdown` broadcast),
//!   waits for `shutdown_complete` plus process exit up to the graceful
//!   deadline, then kills and reaps with a bounded wait; the receipt records
//!   the PuriPuly outcome vocabulary (`shutdown_forced`,
//!   `shutdown_not_acknowledged`, `shutdown_terminal_unavailable`,
//!   `runtime_exit_nonzero`, `termination_unconfirmed`,
//!   `shutdown_cleanup_failed`).
//!
//! Deliberate deviations and bounds:
//!
//! - Synchronous with owned reader threads and a condvar-bounded queue
//!   instead of asyncio tasks; no unbounded threads or channels. Blocking
//!   waits take explicit timeouts; [`OverlayChild::poll`] is the
//!   non-blocking connected-monitor step the owner drives.
//! - `std::process::Child::kill` is the only terminate primitive on Windows
//!   (PuriPuly's `terminate()` is also `TerminateProcess` there), so the
//!   1 s terminate grace collapses into the graceful-shutdown wait.
//! - High-volume desktop/diagnostic event types (`overlay_event`,
//!   `overlay_trace`, `shutdown_ack`, `desktop_first_visible`,
//!   `desktop_renderer_diagnostic`) are counted, never queued: the OpenVR
//!   child never sends them (same rule as the bridge).
//! - The child diagnostic dump artifacts (`OverlayDiagnosticsRecorder`) are
//!   not ported; bounded counters plus the log capture replace them.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::overlay_protocol::{
    OPENVR_RUNTIME_DLL_FILE_NAME, OverlayCapabilities, OverlayChildFailure, OverlayChildMessage,
    OverlayFailureReason, OverlayManifest, SessionToken, exit_code, openvr_runtime_dll_matches,
};

/// File name of the packaged PuriPuly OpenVR child inside `overlay/`.
pub const OVERLAY_EXECUTABLE_NAME: &str = "PuriPulyHeartOverlay.exe";

/// Child runtime-configuration variables (PuriPuly `process_runners.py`).
pub const QUIET_TAIL_PROFILE_ENV: &str = "PURIPULY_OVERLAY_QUIET_TAIL_PROFILE";
pub const HANDOFF_EXPERIMENT_ENV: &str = "PURIPULY_OVERLAY_HANDOFF_EXPERIMENT";
/// The production values PuriPuly's default runner pins.
pub const QUIET_TAIL_PROFILE_PRODUCTION: &str = "p05";
pub const HANDOFF_EXPERIMENT_PRODUCTION: &str = "off";
/// Child test hook that skips the SteamVR preflight. Removed from the child
/// environment on every spawn; production never sets it.
pub const VR_PREFLIGHT_SKIP_ENV: &str = "PURIPULY_SKIP_VR_PREFLIGHT";

/// Child pipe line cap (PuriPuly `_REVERSE_LINE_BYTE_LIMIT`); a longer line
/// is discarded whole and counted.
pub const CHILD_LINE_BYTE_LIMIT: usize = 4 * 1024;
/// Child lines logged per run at their declared level; the rest are counted
/// (bounded logs, mirroring `peer_native`).
pub const MAX_LOGGED_CHILD_LINES: u64 = 16;
/// Longest child line fragment kept for logs.
pub const MAX_CHILD_LOG_LINE_CHARS: usize = 160;
/// Poll interval while waiting for a killed child to exit.
const EXIT_WAIT_POLL: Duration = Duration::from_millis(20);
/// Bound on reader-thread cleanup after a confirmed exit.
const READER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
/// Wake interval for startup/shutdown waits so exit checks interleave with
/// event intake the way PuriPuly's `asyncio.wait` sets do.
const WAIT_TICK: Duration = Duration::from_millis(25);
/// After an observed startup exit, terminal events that raced the exit are
/// reconciled for this long before the exit code is mapped (PuriPuly
/// reconciles terminal events on every exit before classifying).
const TERMINAL_EVENT_GRACE: Duration = Duration::from_millis(200);

/// Parent-side and child-side failure vocabulary (PuriPuly
/// `OverlayProcessManager.failure_reason` values).
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayProcessFailure {
    /// The child executable does not exist.
    MissingExecutable(PathBuf),
    /// The packaged child has no `openvr_api.dll` beside it.
    OpenVrRuntimeMissing(PathBuf),
    /// The bundled `openvr_api.dll` does not match the pinned SHA-256.
    OpenVrRuntimeMismatch(PathBuf),
    /// The launch manifest could not be serialized or written.
    ManifestInvalid(String),
    /// The child process could not be spawned (or its pipes are missing).
    SpawnFailed(String),
    /// No trusted `overlay_ready` before the startup deadline.
    StartupTimeout,
    /// `overlay_ready` with a wrong runtime generation or capabilities.
    UnsupportedBinary,
    /// Child-reported terminal reason (event or exit-code mapping).
    ChildReported(OverlayFailureReason),
    /// The child exited while connected without a shutdown request.
    RuntimeCrashed,
    /// The child did not exit within the bounded reap after kill.
    TerminationUnconfirmed,
    /// Shutdown required a kill.
    ShutdownForced,
    /// The child exited 0 without ever acknowledging the shutdown request.
    ShutdownNotAcknowledged,
    /// The child acknowledged but never sent `shutdown_complete`.
    ShutdownTerminalUnavailable,
    /// The child exited nonzero during shutdown.
    RuntimeExitNonzero,
    /// Child pipe readers could not be reaped.
    ReaderCleanupFailed,
    /// The per-run manifest file could not be deleted.
    ManifestCleanupFailed,
}

impl OverlayProcessFailure {
    /// Stable reason string (PuriPuly failure-reason vocabulary).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MissingExecutable(_) => "missing_executable",
            Self::OpenVrRuntimeMissing(_) => "packaged_openvr_dll_missing",
            Self::OpenVrRuntimeMismatch(_) => "openvr_dll_hash_mismatch",
            Self::ManifestInvalid(_) => "manifest_invalid",
            Self::SpawnFailed(_) => "spawn_failed",
            Self::StartupTimeout => "startup_timeout",
            Self::UnsupportedBinary => "unsupported_binary",
            Self::ChildReported(reason) => reason.as_str(),
            Self::RuntimeCrashed => "runtime_crashed",
            Self::TerminationUnconfirmed => "termination_unconfirmed",
            Self::ShutdownForced => "shutdown_forced",
            Self::ShutdownNotAcknowledged => "shutdown_not_acknowledged",
            Self::ShutdownTerminalUnavailable => "shutdown_terminal_unavailable",
            Self::RuntimeExitNonzero => "runtime_exit_nonzero",
            Self::ReaderCleanupFailed => "overlay_reader_cleanup_failed",
            Self::ManifestCleanupFailed => "shutdown_cleanup_failed",
        }
    }
}

impl fmt::Display for OverlayProcessFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingExecutable(path) => {
                write!(
                    formatter,
                    "overlay executable not found: {}",
                    path.display()
                )
            }
            Self::OpenVrRuntimeMissing(path) => {
                write!(
                    formatter,
                    "packaged OpenVR runtime DLL not found: {}",
                    path.display()
                )
            }
            Self::OpenVrRuntimeMismatch(path) => write!(
                formatter,
                "packaged OpenVR runtime DLL does not match the pinned identity: {}",
                path.display()
            ),
            Self::ManifestInvalid(message) => {
                write!(formatter, "overlay manifest invalid: {message}")
            }
            Self::SpawnFailed(message) => write!(formatter, "overlay spawn failed: {message}"),
            other => formatter.write_str(other.as_str()),
        }
    }
}

impl std::error::Error for OverlayProcessFailure {}

/// Exit-code -> failure-reason mapping (PuriPuly
/// `_EXIT_CODE_TO_FAILURE_REASON`): 10 contract mismatch, 12 bridge auth,
/// 20 OpenVR startup, 21 renderer startup; anything else is `unknown`.
pub fn failure_reason_for_exit_code(exit_code_value: Option<i32>) -> OverlayFailureReason {
    match exit_code_value {
        Some(code) if code == exit_code::CONTRACT_MISMATCH => {
            OverlayFailureReason::ContractMismatch
        }
        Some(code) if code == exit_code::BRIDGE_AUTH_FAILED => {
            OverlayFailureReason::BridgeAuthFailed
        }
        Some(code) if code == exit_code::OPENVR_STARTUP_FAILED => {
            OverlayFailureReason::OpenVrInitFailed
        }
        Some(code) if code == exit_code::RENDERER_STARTUP_FAILED => {
            OverlayFailureReason::RendererInitFailed
        }
        _ => OverlayFailureReason::Unknown,
    }
}

/// Bounded counters for child pipe intake (PuriPuly diagnostics-recorder
/// counters plus the bounded-log counters).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayChildCounters {
    /// Lines longer than [`CHILD_LINE_BYTE_LIMIT`], discarded whole.
    pub oversized_lines: u64,
    /// Stale or malformed known-type events refused at the queue.
    pub rejected_controls: u64,
    /// Counted-but-never-queued diagnostic event types.
    pub dropped_diagnostics: u64,
    /// Non-event, non-log lines (PuriPuly `unstamped_child_line`).
    pub unstamped_lines: u64,
    /// Child lines logged at their declared level.
    pub logged_lines: u64,
    /// Declared-level lines suppressed by the per-run logging cap.
    pub suppressed_log_lines: u64,
    /// Logged lines that contained the session token (redacted).
    pub redacted_log_lines: u64,
}

/// How a managed child is launched. `extra_env` exists for test doubles
/// (production launches carry no extra environment, like `peer_native`).
/// The instance id and runtime generation arm the pipe parsers' staleness
/// filter (PuriPuly `attach_diagnostics(overlay_instance_id=...)`).
#[derive(Clone, Debug)]
pub struct OverlaySpawn {
    pub executable: PathBuf,
    pub manifest_path: PathBuf,
    /// Redaction secret for child-line logging; never logged itself.
    pub session_token: SessionToken,
    pub overlay_instance_id: String,
    pub runtime_generation: u64,
    pub extra_env: Vec<(String, String)>,
}

/// One owned child process (PuriPuly `OverlayManagedProcess`). All waits are
/// bounded; implementations must never block past the given timeout.
pub trait OverlayChildHandle {
    fn pid(&self) -> Option<u32>;
    /// Next parsed child event, waiting at most `timeout`.
    fn next_event(&mut self, timeout: Duration) -> Option<OverlayChildMessage>;
    /// Every event queued so far, without waiting.
    fn drain_events(&mut self) -> Vec<OverlayChildMessage>;
    /// Exit code if the child has exited, without waiting.
    fn try_exit(&mut self) -> Option<i32>;
    /// Forceful terminate request (idempotent for an exited child).
    fn terminate(&mut self) -> io::Result<()>;
    /// Bounded reap after [`Self::terminate`]; `None` when the deadline
    /// passed without a confirmed exit.
    fn wait_exit(&mut self, timeout: Duration) -> Option<i32>;
    /// Join the pipe readers; bounded (PuriPuly `finish_readers`).
    fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure>;
    fn counters(&self) -> OverlayChildCounters;
}

/// Child process factory (PuriPuly `OverlayProcessRunner`): prepare the
/// executable identity, then spawn with a written manifest. Handles are
/// `Send` so the future owner can supervise the child from its own thread.
pub trait OverlayChildFactory {
    /// Validate and return the executable to launch. For the packaged child
    /// name this includes the pinned `openvr_api.dll` identity check.
    fn prepare(&self, manifest: &OverlayManifest) -> Result<PathBuf, OverlayProcessFailure>;
    fn spawn(
        &self,
        request: &OverlaySpawn,
    ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure>;
}

/// Coalescing key for the bounded lifecycle queue (PuriPuly
/// `_BoundedProcessEventQueue` lifecycle controls).
#[derive(Clone, Copy, Eq, PartialEq)]
enum QueueKey {
    Ready,
    /// `startup_error`/`runtime_error` share one merged terminal slot.
    Terminal,
    ShutdownComplete,
    OwnerStatus,
}

#[derive(Default)]
struct QueueState {
    entries: VecDeque<(QueueKey, OverlayChildMessage)>,
}

/// Bounded reverse queue (PuriPuly `_BoundedProcessEventQueue`, lifecycle
/// subset): one slot per lifecycle type, terminal failures merged in place,
/// everything else counted instead of queued. Bounded by construction.
#[derive(Default)]
struct BoundedEventQueue {
    state: Mutex<QueueState>,
    available: Condvar,
}

impl BoundedEventQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn key(message: &OverlayChildMessage) -> Option<QueueKey> {
        match message {
            OverlayChildMessage::OverlayReady { .. } => Some(QueueKey::Ready),
            OverlayChildMessage::StartupError(_) | OverlayChildMessage::RuntimeError(_) => {
                Some(QueueKey::Terminal)
            }
            OverlayChildMessage::ShutdownComplete { .. } => Some(QueueKey::ShutdownComplete),
            OverlayChildMessage::OwnerStatus { .. } => Some(QueueKey::OwnerStatus),
            OverlayChildMessage::Auth { .. } => None,
        }
    }

    fn push(&self, message: OverlayChildMessage) {
        let Some(key) = Self::key(&message) else {
            return;
        };
        let mut state = self.lock();
        if key == QueueKey::Terminal
            && let Some((_, existing)) = state
                .entries
                .iter_mut()
                .find(|(entry_key, _)| *entry_key == QueueKey::Terminal)
        {
            merge_terminal(existing, message);
            self.available.notify_one();
            return;
        }
        state.entries.retain(|(entry_key, _)| *entry_key != key);
        state.entries.push_back((key, message));
        drop(state);
        self.available.notify_one();
    }

    fn pop(state: &mut QueueState) -> Option<OverlayChildMessage> {
        state.entries.pop_front().map(|(_, message)| message)
    }

    fn next(&self, timeout: Duration) -> Option<OverlayChildMessage> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if let Some(message) = Self::pop(&mut state) {
                return Some(message);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, _) = self
                .available
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    fn drain(&self) -> Vec<OverlayChildMessage> {
        let mut state = self.lock();
        let mut drained = Vec::new();
        while let Some(message) = Self::pop(&mut state) {
            drained.push(message);
        }
        drained
    }
}

/// PuriPuly's terminal-failure merge: the first terminal event keeps its
/// slot and reason; later compatible events only fill missing
/// `primary_failure_reason`/`cleanup_failure_reason`. The merge happens only
/// when the existing event names no instance or the same one; an incompatible
/// instance id drops the new event entirely.
fn merge_terminal(existing: &mut OverlayChildMessage, incoming: OverlayChildMessage) {
    let (existing_failure, incoming_failure) = match (existing, incoming) {
        (
            OverlayChildMessage::StartupError(existing)
            | OverlayChildMessage::RuntimeError(existing),
            OverlayChildMessage::StartupError(incoming)
            | OverlayChildMessage::RuntimeError(incoming),
        ) => (existing, incoming),
        _ => return,
    };
    // PuriPuly: `existing.get("overlay_instance_id") in (None, incoming)`.
    if existing_failure.overlay_instance_id.is_some()
        && existing_failure.overlay_instance_id != incoming_failure.overlay_instance_id
    {
        return;
    }
    if existing_failure.primary_failure_reason.is_none() {
        existing_failure.primary_failure_reason = incoming_failure.primary_failure_reason;
    }
    if existing_failure.cleanup_failure_reason.is_none() {
        existing_failure.cleanup_failure_reason = incoming_failure.cleanup_failure_reason;
    }
}

/// Identity the pipe parsers enforce (PuriPuly `_parse_event_line` staleness
/// filter): events naming another instance or another runtime generation
/// are rejected before they reach the queue.
struct ChildIdentity {
    overlay_instance_id: String,
    runtime_generation: u64,
}

/// Shared sink for the two pipe reader threads: bounded line intake, event
/// parsing, and bounded token-redacted logging.
struct ChildLineSink {
    queue: Arc<BoundedEventQueue>,
    counters: Arc<Mutex<OverlayChildCounters>>,
    identity: ChildIdentity,
    session_token: String,
}

impl ChildLineSink {
    fn lock_counters(&self) -> MutexGuard<'_, OverlayChildCounters> {
        self.counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn count(&self, update: impl FnOnce(&mut OverlayChildCounters)) {
        update(&mut self.lock_counters());
    }

    /// Handle one complete (already length-bounded) child line.
    fn handle_line(&self, line: &[u8], stream_name: &'static str) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let candidate = text.strip_prefix("EVENT ").unwrap_or(text).trim();
        if candidate.starts_with('{')
            && let Ok(value) = serde_json::from_str::<Value>(candidate)
            && value.get("type").and_then(Value::as_str).is_some()
        {
            self.handle_event_value(value);
            return;
        }
        self.handle_log_line(text, stream_name);
    }

    fn handle_event_value(&self, value: Value) {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "overlay_ready" | "startup_error" | "runtime_error" | "shutdown_complete"
            | "owner_status" => {}
            // Known high-volume/desktop types: counted, never queued (the
            // OpenVR child never sends them).
            "overlay_event"
            | "overlay_trace"
            | "shutdown_ack"
            | "desktop_first_visible"
            | "desktop_renderer_diagnostic" => {
                self.count(|counters| counters.dropped_diagnostics += 1);
                return;
            }
            _ => {
                self.count(|counters| counters.unstamped_lines += 1);
                return;
            }
        }
        let message: OverlayChildMessage = match serde_json::from_value(value) {
            Ok(message) => message,
            Err(_) => {
                self.count(|counters| counters.rejected_controls += 1);
                return;
            }
        };
        if self.is_stale(&message) {
            self.count(|counters| counters.rejected_controls += 1);
            return;
        }
        self.queue.push(message);
    }

    /// PuriPuly rejects stale instance/generation on every lifecycle type
    /// except `overlay_ready` (whose generation is validated by the
    /// supervisor as `unsupported_binary` instead).
    fn is_stale(&self, message: &OverlayChildMessage) -> bool {
        let (instance, generation) = match message {
            OverlayChildMessage::StartupError(failure)
            | OverlayChildMessage::RuntimeError(failure) => (
                failure.overlay_instance_id.as_deref(),
                failure.runtime_generation,
            ),
            OverlayChildMessage::ShutdownComplete {
                overlay_instance_id,
                runtime_generation,
            }
            | OverlayChildMessage::OwnerStatus {
                overlay_instance_id,
                runtime_generation,
                ..
            } => (
                Some(overlay_instance_id.as_str()),
                Some(*runtime_generation),
            ),
            _ => return false,
        };
        if let Some(instance) = instance
            && instance != self.identity.overlay_instance_id
        {
            return true;
        }
        generation.is_some_and(|generation| generation != self.identity.runtime_generation)
    }

    /// PuriPuly `_log_passthrough_line`: only declared `[overlay][LEVEL]`
    /// lines are logged, truncated and token-redacted, capped per run.
    fn handle_log_line(&self, line: &str, stream_name: &'static str) {
        let level = if line.starts_with("[overlay][ERROR]") {
            log::Level::Error
        } else if line.starts_with("[overlay][WARN]") {
            log::Level::Warn
        } else if line.starts_with("[overlay][INFO]") || line.starts_with("[overlay][DIAG]") {
            log::Level::Info
        } else {
            self.count(|counters| counters.unstamped_lines += 1);
            return;
        };
        let mut counters = self.lock_counters();
        if counters.logged_lines >= MAX_LOGGED_CHILD_LINES {
            counters.suppressed_log_lines += 1;
            return;
        }
        counters.logged_lines += 1;
        let redacted = !self.session_token.is_empty() && line.contains(&self.session_token);
        if redacted {
            counters.redacted_log_lines += 1;
        }
        drop(counters);
        let mut shown: String = if redacted {
            line.replace(&self.session_token, "<redacted>")
        } else {
            line.to_string()
        };
        if shown.chars().count() > MAX_CHILD_LOG_LINE_CHARS {
            shown = shown.chars().take(MAX_CHILD_LOG_LINE_CHARS).collect();
            shown.push('…');
        }
        log::log!(level, "[overlay-child] stream={stream_name} {shown}");
    }
}

/// Bounded line splitter shared by both pipe readers (PuriPuly discards
/// oversized lines whole; the partial bytes are dropped at the newline, and
/// an oversized final line without a newline is discarded and counted at
/// EOF).
fn read_child_stream<R: Read>(mut stream: R, stream_name: &'static str, sink: &ChildLineSink) {
    let mut pending: Vec<u8> = Vec::new();
    let mut overflowing = false;
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                if overflowing {
                    sink.count(|counters| counters.oversized_lines += 1);
                } else if !pending.is_empty() {
                    sink.handle_line(&pending, stream_name);
                }
                return;
            }
            Ok(count) => {
                for &byte in &chunk[..count] {
                    if byte == b'\n' {
                        if overflowing {
                            sink.count(|counters| counters.oversized_lines += 1);
                        } else {
                            sink.handle_line(&pending, stream_name);
                        }
                        pending.clear();
                        overflowing = false;
                    } else if !overflowing {
                        if pending.len() < CHILD_LINE_BYTE_LIMIT {
                            pending.push(byte);
                        } else {
                            pending.clear();
                            overflowing = true;
                        }
                    }
                }
            }
            Err(_) => return,
        }
    }
}

/// The real child handle: `std::process::Child` plus two owned pipe reader
/// threads feeding the bounded queue.
struct RealOverlayChildHandle {
    child: Child,
    queue: Arc<BoundedEventQueue>,
    counters: Arc<Mutex<OverlayChildCounters>>,
    readers: Vec<JoinHandle<()>>,
    exit_code: Option<i32>,
}

impl RealOverlayChildHandle {
    fn spawn(request: &OverlaySpawn) -> Result<Self, OverlayProcessFailure> {
        let mut command = Command::new(&request.executable);
        command
            .arg("--config")
            .arg(&request.manifest_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Production never skips the SteamVR preflight.
            .env_remove(VR_PREFLIGHT_SKIP_ENV)
            .env(QUIET_TAIL_PROFILE_ENV, QUIET_TAIL_PROFILE_PRODUCTION)
            .env(HANDOFF_EXPERIMENT_ENV, HANDOFF_EXPERIMENT_PRODUCTION);
        for (key, value) in &request.extra_env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|error| OverlayProcessFailure::SpawnFailed(error.to_string()))?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OverlayProcessFailure::SpawnFailed(
                "the overlay child has no stdout pipe".to_string(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(OverlayProcessFailure::SpawnFailed(
                "the overlay child has no stderr pipe".to_string(),
            ));
        };
        let queue = Arc::new(BoundedEventQueue::default());
        let counters = Arc::new(Mutex::new(OverlayChildCounters::default()));
        let mut readers = Vec::new();
        for (stream_name, stream) in [
            ("stdout", Box::new(stdout) as Box<dyn Read + Send>),
            ("stderr", Box::new(stderr) as Box<dyn Read + Send>),
        ] {
            let sink = ChildLineSink {
                queue: Arc::clone(&queue),
                counters: Arc::clone(&counters),
                identity: ChildIdentity {
                    overlay_instance_id: request.overlay_instance_id.clone(),
                    runtime_generation: request.runtime_generation,
                },
                session_token: request.session_token.expose().to_string(),
            };
            let reader = thread::Builder::new()
                .name(format!("hex-vrc-overlay-{stream_name}"))
                .spawn(move || read_child_stream(stream, stream_name, &sink));
            match reader {
                Ok(reader) => readers.push(reader),
                Err(error) => {
                    for reader in readers {
                        drop(reader);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(OverlayProcessFailure::SpawnFailed(format!(
                        "the overlay pipe reader could not be started: {error}"
                    )));
                }
            }
        }
        Ok(Self {
            child,
            queue,
            counters,
            readers,
            exit_code: None,
        })
    }

    fn record_status(&mut self, status: std::process::ExitStatus) -> i32 {
        let code = status.code().unwrap_or(-1);
        self.exit_code = Some(code);
        code
    }
}

impl OverlayChildHandle for RealOverlayChildHandle {
    fn pid(&self) -> Option<u32> {
        Some(self.child.id())
    }

    fn next_event(&mut self, timeout: Duration) -> Option<OverlayChildMessage> {
        self.queue.next(timeout)
    }

    fn drain_events(&mut self) -> Vec<OverlayChildMessage> {
        self.queue.drain()
    }

    fn try_exit(&mut self) -> Option<i32> {
        if let Some(code) = self.exit_code {
            return Some(code);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => Some(self.record_status(status)),
            Ok(None) => None,
            Err(error) => {
                log::debug!("[overlay-process] try_wait failed: {error}");
                None
            }
        }
    }

    fn terminate(&mut self) -> io::Result<()> {
        if self.try_exit().is_some() {
            return Ok(());
        }
        match self.child.kill() {
            Ok(()) => Ok(()),
            // A child that exited between the check and the kill is fine.
            Err(error) if self.try_exit().is_some() => {
                log::debug!("[overlay-process] kill raced with exit: {error}");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(code) = self.try_exit() {
                return Some(code);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            thread::sleep(remaining.min(EXIT_WAIT_POLL));
        }
    }

    fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure> {
        let deadline = Instant::now() + READER_CLEANUP_TIMEOUT;
        let mut failed = false;
        for reader in self.readers.drain(..) {
            while !reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                if reader.join().is_err() {
                    failed = true;
                }
            } else {
                // Detached: the thread ends when the pipe reaches EOF; the
                // child is already dead so this cannot outlive the parent.
                failed = true;
            }
        }
        if failed {
            Err(OverlayProcessFailure::ReaderCleanupFailed)
        } else {
            Ok(())
        }
    }

    fn counters(&self) -> OverlayChildCounters {
        *self
            .counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Production factory: launches the packaged (or explicitly configured)
/// PuriPuly OpenVR child.
#[derive(Clone, Debug)]
pub struct RealOverlayChildFactory {
    pub executable_path: PathBuf,
}

impl RealOverlayChildFactory {
    pub fn new(executable_path: PathBuf) -> Self {
        Self { executable_path }
    }

    /// The packaged child path for a portable installation:
    /// `<overlay_dir>/PuriPulyHeartOverlay.exe`.
    pub fn packaged(overlay_dir: &Path) -> Self {
        Self::new(overlay_dir.join(OVERLAY_EXECUTABLE_NAME))
    }
}

impl OverlayChildFactory for RealOverlayChildFactory {
    fn prepare(&self, manifest: &OverlayManifest) -> Result<PathBuf, OverlayProcessFailure> {
        let _ = manifest;
        let path = &self.executable_path;
        if !path.is_file() {
            return Err(OverlayProcessFailure::MissingExecutable(path.clone()));
        }
        // PuriPuly validates the bundled OpenVR runtime only for the
        // packaged child name; test doubles skip the identity check.
        if path.file_name().and_then(|name| name.to_str()) == Some(OVERLAY_EXECUTABLE_NAME) {
            let dll_path = path.with_file_name(OPENVR_RUNTIME_DLL_FILE_NAME);
            let bytes = fs::read(&dll_path)
                .map_err(|_| OverlayProcessFailure::OpenVrRuntimeMissing(dll_path.clone()))?;
            if !openvr_runtime_dll_matches(&bytes) {
                return Err(OverlayProcessFailure::OpenVrRuntimeMismatch(dll_path));
            }
        }
        Ok(path.clone())
    }

    fn spawn(
        &self,
        request: &OverlaySpawn,
    ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure> {
        Ok(Box::new(RealOverlayChildHandle::spawn(request)?))
    }
}

/// The graceful-shutdown request the supervisor issues before killing: the
/// owner adapts `OverlayBridge::broadcast_shutdown`. Errors are recorded,
/// never propagated (PuriPuly `graceful_shutdown_request_failed`).
pub type GracefulShutdownRequest<'a> = &'a mut dyn FnMut() -> Result<(), String>;

/// Everything needed to build the per-run launch manifest and manifest file.
#[derive(Clone, Debug)]
pub struct OverlayLaunchSpec {
    pub bridge_url: String,
    pub session_token: SessionToken,
    pub overlay_instance_id: String,
    pub runtime_generation: u64,
    pub app_version: String,
    pub locale: String,
    /// Child log directory (manifest `log_dir`).
    pub log_dir: PathBuf,
    /// Manifest `log_level`.
    pub log_level: String,
    /// Directory for the per-run manifest file (portable `var/data_user`).
    pub manifest_dir: PathBuf,
    /// Extra child environment; production launches keep this empty.
    pub extra_env: Vec<(String, String)>,
}

/// Supervisor timeouts (PuriPuly defaults; tests shrink them).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayProcessConfig {
    /// Startup deadline, also written into the manifest
    /// (`startup_deadline_ms`).
    pub startup_timeout: Duration,
    /// How long a graceful shutdown may take before the kill
    /// (PuriPuly `graceful_shutdown_timeout_s` = 3 s).
    pub graceful_shutdown_timeout: Duration,
    /// Bounded reap after the kill (PuriPuly `kill_exit_timeout_s` = 2 s).
    pub kill_exit_timeout: Duration,
}

impl Default for OverlayProcessConfig {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(15),
            graceful_shutdown_timeout: Duration::from_secs(3),
            kill_exit_timeout: Duration::from_secs(2),
        }
    }
}

/// Whether the graceful request was issued (PuriPuly
/// `_shutdown_graceful_request`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GracefulRequestOutcome {
    #[default]
    NotAttempted,
    /// No graceful request was configured (PuriPuly `unavailable`).
    Unavailable,
    Sent,
    Failed,
}

/// Reader cleanup outcome (PuriPuly `_shutdown_reader_cleanup`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReaderCleanupOutcome {
    #[default]
    NotObserved,
    Complete,
    Failed,
}

/// Shutdown receipt (PuriPuly `shutdown_receipt`, trimmed to the OpenVR
/// child's evidence).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayShutdownReceipt {
    pub graceful_request: GracefulRequestOutcome,
    /// A trusted `shutdown_complete` was received (the OpenVR child has no
    /// separate `shutdown_ack`; both PuriPuly flags collapse into this).
    pub acknowledged: bool,
    /// Terminal shutdown status (`shutdown_complete`) was received.
    pub terminal_status_received: bool,
    pub terminate_requested: bool,
    pub forced: bool,
    pub exit_confirmed: bool,
    pub exit_code: Option<i32>,
    pub reader_cleanup: ReaderCleanupOutcome,
    pub graceful_completed: bool,
    pub cleanup_succeeded: bool,
    pub terminal_cause: Option<OverlayProcessFailure>,
}

/// Supervisor phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayChildPhase {
    Starting,
    Connected,
    Failed,
    Stopping,
    Off,
}

/// One step of the connected monitor (PuriPuly `_monitor_connected_process`
/// collapsed into a caller-driven poll).
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayChildPoll {
    /// A child event arrived; the caller decides what it means.
    Event(OverlayChildMessage),
    /// The child exited without a shutdown request (PuriPuly
    /// `runtime_crashed` once classified by the owner).
    Exited(i32),
    /// Nothing happened within the poll timeout.
    Idle,
}

/// The supervised overlay child (PuriPuly `OverlayProcessManager`, OpenVR
/// target): owns the handle, the per-run manifest, startup gating, and the
/// graceful -> kill -> bounded-reap teardown.
pub struct OverlayChild {
    handle: Box<dyn OverlayChildHandle + Send>,
    config: OverlayProcessConfig,
    overlay_instance_id: String,
    runtime_generation: u64,
    manifest_path: Option<PathBuf>,
    pending_events: VecDeque<OverlayChildMessage>,
    phase: OverlayChildPhase,
    failure: Option<OverlayProcessFailure>,
    last_exit_code: Option<i32>,
    receipt: OverlayShutdownReceipt,
    shutdown_finalized: bool,
}

impl fmt::Debug for OverlayChild {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OverlayChild")
            .field("overlay_instance_id", &self.overlay_instance_id)
            .field("runtime_generation", &self.runtime_generation)
            .field("phase", &self.phase)
            .field("failure", &self.failure)
            .field("last_exit_code", &self.last_exit_code)
            .finish_non_exhaustive()
    }
}

/// Result of one startup-loop event classification.
enum StartupOutcome {
    Ready,
    Ignore,
    Fail(OverlayProcessFailure),
}

impl OverlayChild {
    /// Prepare the executable, write the per-run manifest, and spawn. The
    /// child is in [`OverlayChildPhase::Starting`]; call
    /// [`Self::wait_ready`] next.
    pub fn launch(
        factory: &dyn OverlayChildFactory,
        config: OverlayProcessConfig,
        spec: &OverlayLaunchSpec,
    ) -> Result<Self, OverlayProcessFailure> {
        let manifest = OverlayManifest {
            contract_version: crate::overlay_protocol::OVERLAY_CONTRACT_VERSION,
            app_version: spec.app_version.clone(),
            overlay_instance_id: spec.overlay_instance_id.clone(),
            bridge_url: spec.bridge_url.clone(),
            session_token: spec.session_token.clone(),
            parent_pid: std::process::id(),
            startup_deadline_ms: u32::try_from(config.startup_timeout.as_millis())
                .unwrap_or(u32::MAX),
            log_dir: spec.log_dir.to_string_lossy().into_owned(),
            log_level: spec.log_level.clone(),
            locale: spec.locale.clone(),
        };
        let executable = factory.prepare(&manifest)?;
        let manifest_path = write_manifest(spec, &manifest)?;
        let request = OverlaySpawn {
            executable,
            manifest_path: manifest_path.clone(),
            session_token: spec.session_token.clone(),
            overlay_instance_id: spec.overlay_instance_id.clone(),
            runtime_generation: spec.runtime_generation,
            extra_env: spec.extra_env.clone(),
        };
        let handle = match factory.spawn(&request) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = fs::remove_file(&manifest_path);
                return Err(error);
            }
        };
        Ok(Self {
            handle,
            config,
            overlay_instance_id: spec.overlay_instance_id.clone(),
            runtime_generation: spec.runtime_generation,
            manifest_path: Some(manifest_path),
            pending_events: VecDeque::new(),
            phase: OverlayChildPhase::Starting,
            failure: None,
            last_exit_code: None,
            receipt: OverlayShutdownReceipt::default(),
            shutdown_finalized: false,
        })
    }

    pub fn phase(&self) -> OverlayChildPhase {
        self.phase
    }

    pub fn failure(&self) -> Option<&OverlayProcessFailure> {
        self.failure.as_ref()
    }

    pub fn receipt(&self) -> &OverlayShutdownReceipt {
        &self.receipt
    }

    pub fn last_exit_code(&self) -> Option<i32> {
        self.last_exit_code
    }

    pub fn pid(&self) -> Option<u32> {
        self.handle.pid()
    }

    pub fn overlay_instance_id(&self) -> &str {
        &self.overlay_instance_id
    }

    pub fn counters(&self) -> OverlayChildCounters {
        self.handle.counters()
    }

    /// The per-run manifest path while it exists (tests assert cleanup).
    pub fn manifest_path(&self) -> Option<&Path> {
        self.manifest_path.as_deref()
    }

    /// Wait for a trusted `overlay_ready` (PuriPuly `_wait_for_startup`).
    /// On failure the child is terminated, reaped, and the manifest removed;
    /// the failure is also recorded on the child.
    pub fn wait_ready(
        &mut self,
        graceful: Option<GracefulShutdownRequest<'_>>,
    ) -> Result<(), OverlayProcessFailure> {
        let deadline = Instant::now() + self.config.startup_timeout;
        loop {
            if let Some(code) = self.handle.try_exit() {
                self.record_exit(code);
                return self.reconcile_startup_exit(code);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let failure = OverlayProcessFailure::StartupTimeout;
                self.fail(failure.clone(), graceful);
                return Err(failure);
            }
            if let Some(message) = self.handle.next_event(remaining.min(WAIT_TICK)) {
                match self.classify_startup(message) {
                    StartupOutcome::Ready => {
                        self.phase = OverlayChildPhase::Connected;
                        return Ok(());
                    }
                    StartupOutcome::Ignore => {}
                    StartupOutcome::Fail(failure) => {
                        self.fail(failure.clone(), graceful);
                        return Err(failure);
                    }
                }
            }
        }
    }

    /// The child exited during startup: reconcile terminal events that
    /// raced the exit (the child writes `startup_error` and exits
    /// immediately, and the pipe reader may lag the exit observation),
    /// then fall back to the exit-code mapping. Empty polls do not end the
    /// reconciliation: it continues until [`TERMINAL_EVENT_GRACE`] expires
    /// so a delayed terminal event still wins over the exit-code mapping.
    fn reconcile_startup_exit(&mut self, code: i32) -> Result<(), OverlayProcessFailure> {
        let deadline = Instant::now() + TERMINAL_EVENT_GRACE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(message) = self.handle.next_event(remaining.min(WAIT_TICK)) else {
                continue;
            };
            match self.classify_startup(message) {
                StartupOutcome::Ready => {
                    // A ready that raced the exit connects; the owner
                    // observes the exit through `poll` (`runtime_crashed`).
                    self.phase = OverlayChildPhase::Connected;
                    return Ok(());
                }
                StartupOutcome::Ignore => {}
                StartupOutcome::Fail(failure) => {
                    self.fail(failure.clone(), None);
                    return Err(failure);
                }
            }
        }
        let failure =
            OverlayProcessFailure::ChildReported(failure_reason_for_exit_code(Some(code)));
        self.fail(failure.clone(), None);
        Err(failure)
    }

    /// Connected monitor step (PuriPuly `_monitor_connected_process`): one
    /// event or an exit observation, whichever comes first. Exit while
    /// connected is classified by the owner (`runtime_crashed`).
    pub fn poll(&mut self, timeout: Duration) -> OverlayChildPoll {
        // Events win over a simultaneous exit so a terminal event is not
        // lost to the exit race (PuriPuly reconciles terminal events first).
        if let Some(message) = self.pending_events.pop_front() {
            return OverlayChildPoll::Event(message);
        }
        let mut drained = self.handle.drain_events().into_iter();
        if let Some(first) = drained.next() {
            self.pending_events.extend(drained);
            return OverlayChildPoll::Event(first);
        }
        if let Some(code) = self.handle.try_exit() {
            self.record_exit(code);
            return OverlayChildPoll::Exited(code);
        }
        if let Some(message) = self.handle.next_event(timeout) {
            return OverlayChildPoll::Event(message);
        }
        if let Some(code) = self.handle.try_exit() {
            self.record_exit(code);
            return OverlayChildPoll::Exited(code);
        }
        OverlayChildPoll::Idle
    }

    /// Fail the child (startup or connected): request a graceful close,
    /// terminate if still running, reap, clean the manifest, and record the
    /// first failure. Idempotent.
    pub fn fail(
        &mut self,
        failure: OverlayProcessFailure,
        graceful: Option<GracefulShutdownRequest<'_>>,
    ) {
        if self.failure.is_none() {
            self.failure = Some(failure.clone());
        }
        // PuriPuly `_fail` -> `_set_shutdown_failure`: the failing reason is
        // the terminal cause unless one was already recorded; cleanup-time
        // evidence cannot displace it.
        if self.receipt.terminal_cause.is_none() {
            self.receipt.terminal_cause = Some(failure);
        }
        self.phase = OverlayChildPhase::Failed;
        if self.shutdown_finalized {
            return;
        }
        // PuriPuly `_complete_failure` attempts the configured graceful
        // request even when the child already exited; only the terminate
        // escalation is gated on the exit state.
        self.graceful_then_kill(graceful);
        self.cleanup_manifest();
        self.shutdown_finalized = true;
    }

    /// Graceful -> kill -> bounded reap -> manifest cleanup (PuriPuly
    /// `_stop_owned_process`). Idempotent: later calls return the cached
    /// receipt.
    pub fn shutdown(
        &mut self,
        graceful: Option<GracefulShutdownRequest<'_>>,
    ) -> OverlayShutdownReceipt {
        if self.shutdown_finalized {
            return self.receipt.clone();
        }
        self.phase = OverlayChildPhase::Stopping;
        // PuriPuly attempts the configured graceful request even when the
        // child already exited; only the terminate escalation is gated on
        // the exit state.
        self.graceful_then_kill(graceful);
        self.receipt.graceful_completed = self.receipt.terminal_status_received
            && self.receipt.exit_code == Some(0)
            && self.receipt.terminal_cause.is_none();
        let cause = if let Some(cause) = self.receipt.terminal_cause.clone() {
            Some(cause)
        } else if !self.receipt.exit_confirmed {
            Some(OverlayProcessFailure::TerminationUnconfirmed)
        } else if self.receipt.forced {
            Some(OverlayProcessFailure::ShutdownForced)
        } else if self.receipt.exit_code != Some(0) {
            Some(OverlayProcessFailure::RuntimeExitNonzero)
        } else if self.receipt.graceful_request == GracefulRequestOutcome::Sent
            || self.receipt.graceful_request == GracefulRequestOutcome::Failed
        {
            if !self.receipt.graceful_completed {
                if self.receipt.acknowledged {
                    Some(OverlayProcessFailure::ShutdownTerminalUnavailable)
                } else {
                    Some(OverlayProcessFailure::ShutdownNotAcknowledged)
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(cause) = cause {
            if self.failure.is_none() {
                self.failure = Some(cause.clone());
            }
            self.receipt.terminal_cause = Some(cause);
        }
        self.cleanup_manifest();
        self.shutdown_finalized = true;
        // PuriPuly: cleanup succeeded only when no terminal cause and no
        // failure was recorded.
        if self.receipt.terminal_cause.is_none() && self.failure.is_none() {
            self.phase = OverlayChildPhase::Off;
            self.receipt.cleanup_succeeded = true;
        } else {
            self.phase = OverlayChildPhase::Failed;
            self.receipt.cleanup_succeeded = false;
        }
        self.receipt.clone()
    }

    fn exit_confirmed(&mut self) -> bool {
        if self.last_exit_code.is_some() {
            return true;
        }
        if let Some(code) = self.handle.try_exit() {
            self.record_exit(code);
            return true;
        }
        false
    }

    fn record_exit(&mut self, code: i32) {
        self.last_exit_code = Some(code);
        self.receipt.exit_confirmed = true;
        self.receipt.exit_code = Some(code);
    }

    fn classify_startup(&self, message: OverlayChildMessage) -> StartupOutcome {
        match message {
            OverlayChildMessage::OverlayReady {
                overlay_instance_id,
                runtime_generation,
                capabilities,
            } => {
                if overlay_instance_id != self.overlay_instance_id {
                    log::debug!("[overlay-process] ignoring stale overlay_ready");
                    return StartupOutcome::Ignore;
                }
                if runtime_generation != self.runtime_generation
                    || capabilities != OverlayCapabilities::v16()
                {
                    return StartupOutcome::Fail(OverlayProcessFailure::UnsupportedBinary);
                }
                StartupOutcome::Ready
            }
            OverlayChildMessage::StartupError(failure)
            | OverlayChildMessage::RuntimeError(failure) => {
                if !self.terminal_identity_matches(&failure) {
                    return StartupOutcome::Ignore;
                }
                let reason = failure
                    .failure_reason
                    .as_deref()
                    .and_then(OverlayFailureReason::from_reason_str)
                    .unwrap_or(OverlayFailureReason::Unknown);
                StartupOutcome::Fail(OverlayProcessFailure::ChildReported(reason))
            }
            // Shutdown/owner messages during startup carry no lifecycle
            // meaning here; owner status is the bridge channel's concern.
            OverlayChildMessage::ShutdownComplete { .. }
            | OverlayChildMessage::OwnerStatus { .. }
            | OverlayChildMessage::Auth { .. } => StartupOutcome::Ignore,
        }
    }

    /// PuriPuly's terminal-event identity rule: absent fields are accepted,
    /// present fields must match this launch.
    fn terminal_identity_matches(&self, failure: &OverlayChildFailure) -> bool {
        if let Some(instance) = failure.overlay_instance_id.as_deref()
            && instance != self.overlay_instance_id
        {
            return false;
        }
        if let Some(generation) = failure.runtime_generation
            && generation != self.runtime_generation
        {
            return false;
        }
        true
    }

    /// PuriPuly `_request_graceful_shutdown_before_terminate` plus the
    /// terminate/bounded-reap escalation of `terminate()`.
    fn graceful_then_kill(&mut self, graceful: Option<GracefulShutdownRequest<'_>>) {
        // Reconcile events that raced the shutdown request (PuriPuly
        // reconciles the active event task before sending): a terminal
        // status already queued must not be waited on or lost.
        self.drain_shutdown_events();
        let request_attempted = match graceful {
            Some(request) => {
                match request() {
                    Ok(()) => self.receipt.graceful_request = GracefulRequestOutcome::Sent,
                    Err(error) => {
                        log::debug!("[overlay-process] graceful shutdown request failed: {error}");
                        self.receipt.graceful_request = GracefulRequestOutcome::Failed;
                    }
                }
                true
            }
            None => {
                if self.receipt.graceful_request == GracefulRequestOutcome::NotAttempted {
                    self.receipt.graceful_request = GracefulRequestOutcome::Unavailable;
                }
                false
            }
        };
        if request_attempted {
            let deadline = Instant::now() + self.config.graceful_shutdown_timeout;
            loop {
                if self.exit_confirmed() {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                if let Some(message) = self.handle.next_event(remaining.min(WAIT_TICK)) {
                    self.record_shutdown_event(message);
                }
            }
            // An exit racing the last queued events must not lose the
            // terminal status (PuriPuly reconciles terminal events on exit).
            self.drain_shutdown_events();
        }
        if !self.exit_confirmed() {
            self.receipt.terminate_requested = true;
            self.receipt.forced = true;
            if let Err(error) = self.handle.terminate() {
                log::debug!("[overlay-process] terminate failed: {error}");
            }
            match self.handle.wait_exit(self.config.kill_exit_timeout) {
                Some(code) => self.record_exit(code),
                None => {
                    // PuriPuly raises `termination_unconfirmed` before reader
                    // cleanup: a live child's readers cannot finish, and the
                    // unconfirmed reap must stay the recorded cause.
                    log::warn!("[overlay-process] termination unconfirmed");
                    return;
                }
            }
        }
        self.finish_readers();
        self.drain_shutdown_events();
    }

    fn record_shutdown_event(&mut self, message: OverlayChildMessage) {
        match message {
            OverlayChildMessage::ShutdownComplete {
                overlay_instance_id,
                runtime_generation,
            } => {
                if overlay_instance_id == self.overlay_instance_id
                    && runtime_generation == self.runtime_generation
                {
                    self.receipt.acknowledged = true;
                    self.receipt.terminal_status_received = true;
                }
            }
            OverlayChildMessage::StartupError(failure)
            | OverlayChildMessage::RuntimeError(failure)
                if self.terminal_identity_matches(&failure)
                    && self.receipt.terminal_cause.is_none() =>
            {
                let reason = failure
                    .failure_reason
                    .as_deref()
                    .and_then(OverlayFailureReason::from_reason_str)
                    .unwrap_or(OverlayFailureReason::Unknown);
                self.receipt.terminal_cause = Some(OverlayProcessFailure::ChildReported(reason));
            }
            _ => {}
        }
    }

    fn drain_shutdown_events(&mut self) {
        let mut pending = std::mem::take(&mut self.pending_events);
        pending.extend(self.handle.drain_events());
        for message in pending {
            self.record_shutdown_event(message);
        }
    }

    fn finish_readers(&mut self) {
        match self.handle.finish_readers() {
            Ok(()) => self.receipt.reader_cleanup = ReaderCleanupOutcome::Complete,
            Err(_) => {
                self.receipt.reader_cleanup = ReaderCleanupOutcome::Failed;
                if self.receipt.terminal_cause.is_none() {
                    self.receipt.terminal_cause = Some(OverlayProcessFailure::ReaderCleanupFailed);
                }
            }
        }
    }

    fn cleanup_manifest(&mut self) {
        let Some(path) = self.manifest_path.take() else {
            return;
        };
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                log::warn!(
                    "[overlay-process] manifest cleanup failed for {}: {error}",
                    path.display()
                );
                if self.receipt.terminal_cause.is_none() {
                    self.receipt.terminal_cause =
                        Some(OverlayProcessFailure::ManifestCleanupFailed);
                }
            }
        }
    }
}

impl Drop for OverlayChild {
    fn drop(&mut self) {
        // No graceful wait in Drop: an unstopped child is killed and
        // reaped with the bounded wait, and the manifest is removed.
        let _ = self.shutdown(None);
    }
}

/// Write the per-run manifest under `manifest_dir` (PuriPuly
/// `_write_manifest`, relocated from the temp dir to portable
/// `var/data_user`). The file name carries the sanitized instance id plus a
/// per-process sequence so concurrent runs never share a file (PuriPuly uses
/// a unique tempfile). The file carries the session token: its path is
/// logged, its contents never are.
fn write_manifest(
    spec: &OverlayLaunchSpec,
    manifest: &OverlayManifest,
) -> Result<PathBuf, OverlayProcessFailure> {
    fs::create_dir_all(&spec.manifest_dir)
        .map_err(|error| OverlayProcessFailure::ManifestInvalid(error.to_string()))?;
    let sanitized: String = spec
        .overlay_instance_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let seq = RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = spec.manifest_dir.join(format!(
        "hex-vrc-overlay-{sanitized}-{}-{seq}.json",
        std::process::id()
    ));
    let json = serde_json::to_string(manifest)
        .map_err(|error| OverlayProcessFailure::ManifestInvalid(error.to_string()))?;
    fs::write(&path, json)
        .map_err(|error| OverlayProcessFailure::ManifestInvalid(error.to_string()))?;
    Ok(path)
}

/// Monotonic sequence for per-run manifest names and test directories.
static RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Test-only shared utilities for modules that spawn real child processes.
#[cfg(test)]
pub(crate) mod test_support {
    /// Serialize real-child tests across modules: each spawns a process and
    /// a bridge, and too many starting at once starve the other
    /// timing-sensitive tests on the same machine.
    pub(crate) fn real_child_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::cell::{Cell, RefCell};
    use std::sync::atomic::Ordering;

    use super::*;

    // --- fakes ---------------------------------------------------------

    #[derive(Clone, Debug)]
    enum FakeExit {
        /// Never exits on its own; `terminate` has no effect either.
        Running,
        /// Exits once every queued event has been consumed.
        AfterEvents(i32),
        /// Exits only after `terminate`.
        OnTerminate(i32),
        /// Already exited.
        Exited(i32),
        /// Never exits, even after terminate (unconfirmed reap).
        Unkillable,
    }

    #[derive(Default)]
    struct FakeChildState {
        events: VecDeque<OverlayChildMessage>,
        exit: Option<FakeExit>,
        terminate_calls: u32,
        finish_readers_fails: bool,
        counters: OverlayChildCounters,
        /// Models a pipe reader that lags the exit observation: queued
        /// events become visible only at this instant.
        events_available_at: Option<Instant>,
    }

    /// A scripted child handle whose state the test keeps driving through
    /// the graceful-shutdown closure (the closure stands in for the bridge
    /// broadcast that would make the real child answer).
    #[derive(Clone, Default)]
    struct FakeChildHandle {
        shared: Arc<Mutex<FakeChildState>>,
    }

    impl FakeChildHandle {
        fn new(events: Vec<OverlayChildMessage>, exit: FakeExit) -> Self {
            let handle = Self::default();
            {
                let mut state = handle.lock();
                state.events = events.into();
                state.exit = Some(exit);
            }
            handle
        }

        fn lock(&self) -> MutexGuard<'_, FakeChildState> {
            self.shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// Script the child's answer to the graceful request.
        fn answer_shutdown(&self, events: Vec<OverlayChildMessage>, exit: i32) {
            let mut state = self.lock();
            state.events.extend(events);
            state.exit = Some(FakeExit::Exited(exit));
        }

        /// Delay the visibility of queued events, like a pipe reader that
        /// lags the exit observation.
        fn delay_events(&self, delay: Duration) {
            self.lock().events_available_at = Some(Instant::now() + delay);
        }

        fn events_visible(state: &FakeChildState) -> bool {
            state
                .events_available_at
                .is_none_or(|available_at| Instant::now() >= available_at)
        }

        fn terminate_calls(&self) -> u32 {
            self.lock().terminate_calls
        }
    }

    impl OverlayChildHandle for FakeChildHandle {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }

        fn next_event(&mut self, timeout: Duration) -> Option<OverlayChildMessage> {
            let mut state = self.lock();
            if state.events.is_empty() || !Self::events_visible(&state) {
                // Throttle the supervisor's poll loop like a blocking wait.
                drop(state);
                thread::sleep(timeout.min(Duration::from_millis(1)));
                return None;
            }
            state.events.pop_front()
        }

        fn drain_events(&mut self) -> Vec<OverlayChildMessage> {
            let mut state = self.lock();
            if !Self::events_visible(&state) {
                return Vec::new();
            }
            state.events.drain(..).collect()
        }

        fn try_exit(&mut self) -> Option<i32> {
            let state = self.lock();
            match state.exit {
                Some(FakeExit::Exited(code)) => Some(code),
                Some(FakeExit::AfterEvents(code)) if state.events.is_empty() => Some(code),
                _ => None,
            }
        }

        fn terminate(&mut self) -> io::Result<()> {
            let mut state = self.lock();
            state.terminate_calls += 1;
            if let Some(FakeExit::OnTerminate(code)) = state.exit {
                state.exit = Some(FakeExit::Exited(code));
            }
            Ok(())
        }

        fn wait_exit(&mut self, _timeout: Duration) -> Option<i32> {
            self.try_exit()
        }

        fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure> {
            if self.lock().finish_readers_fails {
                Err(OverlayProcessFailure::ReaderCleanupFailed)
            } else {
                Ok(())
            }
        }

        fn counters(&self) -> OverlayChildCounters {
            self.lock().counters
        }
    }

    struct FakeFactory {
        handle: FakeChildHandle,
        prepare_fails: bool,
        spawn_fails: bool,
        spawns: Cell<u32>,
        spawned_manifest: RefCell<Option<OverlayManifest>>,
        spawned_manifest_existed: Cell<bool>,
    }

    impl FakeFactory {
        fn with_handle(handle: FakeChildHandle) -> Self {
            Self {
                handle,
                prepare_fails: false,
                spawn_fails: false,
                spawns: Cell::new(0),
                spawned_manifest: RefCell::new(None),
                spawned_manifest_existed: Cell::new(false),
            }
        }
    }

    impl OverlayChildFactory for FakeFactory {
        fn prepare(&self, manifest: &OverlayManifest) -> Result<PathBuf, OverlayProcessFailure> {
            if self.prepare_fails {
                return Err(OverlayProcessFailure::MissingExecutable(PathBuf::from(
                    "missing-overlay.exe",
                )));
            }
            *self.spawned_manifest.borrow_mut() = Some(manifest.clone());
            Ok(PathBuf::from("fake-overlay.exe"))
        }

        fn spawn(
            &self,
            request: &OverlaySpawn,
        ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure> {
            self.spawns.set(self.spawns.get() + 1);
            self.spawned_manifest_existed
                .set(request.manifest_path.is_file());
            if self.spawn_fails {
                return Err(OverlayProcessFailure::SpawnFailed("scripted".to_string()));
            }
            Ok(Box::new(self.handle.clone()))
        }
    }

    // --- helpers ---------------------------------------------------------

    fn test_dir(label: &str) -> PathBuf {
        let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hex-vrc-overlay-process-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn launch_spec(dir: &Path) -> OverlayLaunchSpec {
        OverlayLaunchSpec {
            bridge_url: "ws://127.0.0.1:51234".to_string(),
            session_token: SessionToken::new("per-launch-secret"),
            overlay_instance_id: "overlay-test".to_string(),
            runtime_generation: 1,
            app_version: "0.1.0".to_string(),
            locale: "en".to_string(),
            log_dir: dir.join("logs"),
            log_level: "info".to_string(),
            manifest_dir: dir.join("data_user"),
            extra_env: Vec::new(),
        }
    }

    fn fast_config() -> OverlayProcessConfig {
        OverlayProcessConfig {
            startup_timeout: Duration::from_millis(200),
            graceful_shutdown_timeout: Duration::from_millis(120),
            kill_exit_timeout: Duration::from_millis(120),
        }
    }

    /// Real-child tests tolerate process spawn plus the loopback WebSocket
    /// auth handshake; the deterministic fake-handle tests keep
    /// [`fast_config`].
    fn real_config() -> OverlayProcessConfig {
        OverlayProcessConfig {
            startup_timeout: Duration::from_secs(5),
            graceful_shutdown_timeout: Duration::from_secs(1),
            kill_exit_timeout: Duration::from_secs(1),
        }
    }

    fn ready_event() -> OverlayChildMessage {
        OverlayChildMessage::OverlayReady {
            overlay_instance_id: "overlay-test".to_string(),
            runtime_generation: 1,
            capabilities: OverlayCapabilities::v16(),
        }
    }

    fn shutdown_complete_event() -> OverlayChildMessage {
        OverlayChildMessage::ShutdownComplete {
            overlay_instance_id: "overlay-test".to_string(),
            runtime_generation: 1,
        }
    }

    fn startup_error_event(reason: &str) -> OverlayChildMessage {
        OverlayChildMessage::StartupError(OverlayChildFailure {
            overlay_instance_id: Some("overlay-test".to_string()),
            runtime_generation: Some(1),
            failure_reason: Some(reason.to_string()),
            ..OverlayChildFailure::default()
        })
    }

    fn runtime_error_event(reason: &str) -> OverlayChildMessage {
        OverlayChildMessage::RuntimeError(OverlayChildFailure {
            failure_reason: Some(reason.to_string()),
            ..OverlayChildFailure::default()
        })
    }

    fn launch(
        factory: &FakeFactory,
        spec: &OverlayLaunchSpec,
    ) -> Result<OverlayChild, OverlayProcessFailure> {
        OverlayChild::launch(factory, fast_config(), spec)
    }

    // --- launch / prepare ------------------------------------------------

    #[test]
    fn launch_writes_the_manifest_and_spawn_sees_it() {
        let dir = test_dir("launch");
        let spec = launch_spec(&dir);
        let factory = FakeFactory::with_handle(FakeChildHandle::new(vec![], FakeExit::Running));
        let child = launch(&factory, &spec).expect("launch");
        assert!(factory.spawned_manifest_existed.get());
        let manifest = factory.spawned_manifest.borrow().clone().expect("manifest");
        assert_eq!(manifest.contract_version, 16);
        assert_eq!(manifest.bridge_url, "ws://127.0.0.1:51234");
        assert_eq!(manifest.session_token.expose(), "per-launch-secret");
        assert_eq!(manifest.overlay_instance_id, "overlay-test");
        assert_eq!(manifest.startup_deadline_ms, 200);
        assert_eq!(manifest.parent_pid, std::process::id());
        let manifest_path = child.manifest_path().expect("path").to_path_buf();
        assert!(manifest_path.starts_with(dir.join("data_user")));
        assert!(manifest_path.is_file());
        // The manifest file content is the exact v16 wire shape.
        let on_disk = fs::read_to_string(&manifest_path).unwrap();
        let reparsed = OverlayManifest::from_json(&on_disk).expect("reparse");
        assert_eq!(reparsed, manifest);
        drop(child);
        assert!(!manifest_path.exists(), "drop must remove the manifest");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_failure_never_spawns() {
        let dir = test_dir("prepare-fails");
        let spec = launch_spec(&dir);
        let mut factory = FakeFactory::with_handle(FakeChildHandle::new(vec![], FakeExit::Running));
        factory.prepare_fails = true;
        let error = launch(&factory, &spec).expect_err("prepare must fail");
        assert_eq!(error.as_str(), "missing_executable");
        assert_eq!(factory.spawns.get(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_failure_cleans_the_manifest() {
        let dir = test_dir("spawn-fails");
        let spec = launch_spec(&dir);
        let mut factory = FakeFactory::with_handle(FakeChildHandle::new(vec![], FakeExit::Running));
        factory.spawn_fails = true;
        let error = launch(&factory, &spec).expect_err("spawn must fail");
        assert_eq!(error.as_str(), "spawn_failed");
        let leftovers = fs::read_dir(dir.join("data_user"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "manifest must be removed after spawn failure");
        let _ = fs::remove_dir_all(&dir);
    }

    // --- startup ----------------------------------------------------------

    #[test]
    fn startup_ready_connects() {
        let dir = test_dir("ready");
        let spec = launch_spec(&dir);
        let factory = FakeFactory::with_handle(FakeChildHandle::new(
            vec![ready_event()],
            FakeExit::OnTerminate(0),
        ));
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        assert_eq!(child.phase(), OverlayChildPhase::Connected);
        assert_eq!(child.pid(), Some(4242));
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_ignores_stale_ready_and_duplicate_events() {
        let dir = test_dir("stale-ready");
        let spec = launch_spec(&dir);
        let mut stale = ready_event();
        if let OverlayChildMessage::OverlayReady {
            overlay_instance_id,
            ..
        } = &mut stale
        {
            *overlay_instance_id = "overlay-other".to_string();
        }
        let factory = FakeFactory::with_handle(FakeChildHandle::new(
            vec![stale, shutdown_complete_event(), ready_event()],
            FakeExit::OnTerminate(0),
        ));
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready after stale events");
        assert_eq!(child.phase(), OverlayChildPhase::Connected);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_rejects_wrong_generation_and_capabilities_as_unsupported() {
        for mutate in 0..2 {
            let dir = test_dir("unsupported");
            let spec = launch_spec(&dir);
            let mut ready = ready_event();
            match &mut ready {
                OverlayChildMessage::OverlayReady {
                    runtime_generation,
                    capabilities,
                    ..
                } => {
                    if mutate == 0 {
                        *runtime_generation = 2;
                    } else {
                        capabilities.native_presentation_retry.ownership = "shared".to_string();
                    }
                }
                _ => unreachable!(),
            }
            let factory = FakeFactory::with_handle(FakeChildHandle::new(
                vec![ready],
                FakeExit::OnTerminate(1),
            ));
            let mut child = launch(&factory, &spec).expect("launch");
            let error = child.wait_ready(None).expect_err("must fail");
            assert_eq!(error, OverlayProcessFailure::UnsupportedBinary);
            assert_eq!(child.phase(), OverlayChildPhase::Failed);
            drop(child);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn startup_error_event_maps_the_reason() {
        let dir = test_dir("startup-error");
        let spec = launch_spec(&dir);
        let factory = FakeFactory::with_handle(FakeChildHandle::new(
            vec![startup_error_event("steamvr_not_running")],
            FakeExit::AfterEvents(exit_code::OPENVR_STARTUP_FAILED),
        ));
        let mut child = launch(&factory, &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must fail");
        assert_eq!(
            error,
            OverlayProcessFailure::ChildReported(OverlayFailureReason::SteamVrNotRunning)
        );
        assert_eq!(error.as_str(), "steamvr_not_running");
        assert!(
            child.manifest_path().is_none(),
            "manifest cleaned on failure"
        );
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_codes_map_to_the_puripuly_reason_table() {
        assert_eq!(
            failure_reason_for_exit_code(Some(10)),
            OverlayFailureReason::ContractMismatch
        );
        assert_eq!(
            failure_reason_for_exit_code(Some(12)),
            OverlayFailureReason::BridgeAuthFailed
        );
        assert_eq!(
            failure_reason_for_exit_code(Some(20)),
            OverlayFailureReason::OpenVrInitFailed
        );
        assert_eq!(
            failure_reason_for_exit_code(Some(21)),
            OverlayFailureReason::RendererInitFailed
        );
        assert_eq!(
            failure_reason_for_exit_code(Some(1)),
            OverlayFailureReason::Unknown
        );
        assert_eq!(
            failure_reason_for_exit_code(None),
            OverlayFailureReason::Unknown
        );

        // End to end: the child exits 20 before any event (no SteamVR).
        let dir = test_dir("exit-20");
        let spec = launch_spec(&dir);
        let factory = FakeFactory::with_handle(FakeChildHandle::new(
            vec![],
            FakeExit::Exited(exit_code::OPENVR_STARTUP_FAILED),
        ));
        let mut child = launch(&factory, &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must fail");
        assert_eq!(
            error,
            OverlayProcessFailure::ChildReported(OverlayFailureReason::OpenVrInitFailed)
        );
        assert!(child.manifest_path().is_none());
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_exit_reconciles_a_terminal_event_that_arrives_late() {
        let dir = test_dir("late-terminal-startup");
        let spec = launch_spec(&dir);
        // The child exits 20 immediately, but the pipe reader delivers the
        // startup_error only after 50 ms: reconciliation must keep polling
        // until the grace expires instead of mapping the exit code at the
        // first empty poll.
        let handle = FakeChildHandle::new(
            vec![startup_error_event("steamvr_not_running")],
            FakeExit::Exited(exit_code::OPENVR_STARTUP_FAILED),
        );
        handle.delay_events(Duration::from_millis(50));
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must fail");
        assert_eq!(
            error,
            OverlayProcessFailure::ChildReported(OverlayFailureReason::SteamVrNotRunning)
        );
        assert_eq!(error.as_str(), "steamvr_not_running");
        assert!(child.manifest_path().is_none());
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_timeout_kills_and_reaps() {
        let dir = test_dir("timeout");
        let spec = launch_spec(&dir);
        let factory =
            FakeFactory::with_handle(FakeChildHandle::new(vec![], FakeExit::OnTerminate(1)));
        let mut child = launch(&factory, &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must time out");
        assert_eq!(error, OverlayProcessFailure::StartupTimeout);
        assert_eq!(child.phase(), OverlayChildPhase::Failed);
        assert!(child.receipt().terminate_requested);
        assert!(child.receipt().exit_confirmed);
        assert!(child.manifest_path().is_none());
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    // --- connected monitoring ---------------------------------------------

    #[test]
    fn connected_poll_reports_events_then_exit() {
        let dir = test_dir("connected-poll");
        let spec = launch_spec(&dir);
        let factory = FakeFactory::with_handle(FakeChildHandle::new(
            vec![ready_event(), runtime_error_event("render_failed")],
            FakeExit::AfterEvents(1),
        ));
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        match child.poll(Duration::ZERO) {
            OverlayChildPoll::Event(OverlayChildMessage::RuntimeError(failure)) => {
                assert_eq!(failure.failure_reason.as_deref(), Some("render_failed"));
            }
            other => panic!("expected runtime error event, got {other:?}"),
        }
        assert_eq!(child.poll(Duration::ZERO), OverlayChildPoll::Exited(1));
        assert_eq!(child.last_exit_code(), Some(1));
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    // --- shutdown ----------------------------------------------------------

    #[test]
    fn graceful_shutdown_with_terminal_status_is_clean() {
        let dir = test_dir("graceful-clean");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Running);
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let manifest_path = child.manifest_path().expect("path").to_path_buf();
        let mut requests = 0_u32;
        let receipt = {
            // The closure stands in for the bridge broadcast: the child
            // answers with shutdown_complete and exits 0.
            let mut request = || {
                requests += 1;
                handle.answer_shutdown(vec![shutdown_complete_event()], 0);
                Ok(())
            };
            child.shutdown(Some(&mut request))
        };
        assert_eq!(requests, 1);
        assert_eq!(receipt.graceful_request, GracefulRequestOutcome::Sent);
        assert!(receipt.acknowledged, "{receipt:?}");
        assert!(receipt.terminal_status_received, "{receipt:?}");
        assert!(receipt.graceful_completed, "{receipt:?}");
        assert!(receipt.cleanup_succeeded, "{receipt:?}");
        assert!(receipt.exit_confirmed);
        assert!(!receipt.forced);
        assert_eq!(receipt.exit_code, Some(0));
        assert_eq!(receipt.terminal_cause, None);
        assert_eq!(receipt.reader_cleanup, ReaderCleanupOutcome::Complete);
        assert_eq!(child.phase(), OverlayChildPhase::Off);
        assert!(!manifest_path.exists());
        // Idempotent: a second shutdown returns the cached receipt.
        assert_eq!(child.shutdown(None), receipt);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_zero_without_acknowledgement_maps_not_acknowledged() {
        let dir = test_dir("not-ack");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Running);
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        // The child exits 0 during the graceful wait but never sends
        // shutdown_complete.
        let receipt = {
            let mut request = || {
                handle.answer_shutdown(vec![], 0);
                Ok(())
            };
            child.shutdown(Some(&mut request))
        };
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ShutdownNotAcknowledged)
        );
        assert!(receipt.exit_confirmed);
        assert!(!receipt.forced);
        assert!(!receipt.cleanup_succeeded);
        assert_eq!(child.phase(), OverlayChildPhase::Failed);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_of_an_exited_child_still_requests_graceful_and_maps_not_acknowledged() {
        let dir = test_dir("exited-shutdown");
        let spec = launch_spec(&dir);
        // The child already exited 0 before the shutdown request (the ready
        // raced the exit and connected through the startup reconciliation).
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Exited(0));
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let mut requests = 0_u32;
        let receipt = {
            let mut request = || {
                requests += 1;
                Ok(())
            };
            child.shutdown(Some(&mut request))
        };
        assert_eq!(
            requests, 1,
            "the graceful request is attempted even for an exited child"
        );
        assert_eq!(receipt.graceful_request, GracefulRequestOutcome::Sent);
        assert!(receipt.exit_confirmed);
        assert_eq!(receipt.exit_code, Some(0));
        assert!(!receipt.forced);
        assert!(!receipt.acknowledged);
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ShutdownNotAcknowledged)
        );
        assert!(!receipt.cleanup_succeeded);
        assert_eq!(child.phase(), OverlayChildPhase::Failed);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ack_without_terminal_status_maps_terminal_unavailable() {
        let dir = test_dir("terminal-unavailable");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Running);
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        // shutdown_ack is a desktop-child control the OpenVR child never
        // sends; simulate the acked-but-incomplete case through a merged
        // terminal event plus a clean exit instead: the receipt records the
        // terminal cause and never claims a graceful completion.
        let receipt = {
            let mut request = || {
                handle.answer_shutdown(vec![runtime_error_event("runtime_disconnected")], 1);
                Ok(())
            };
            child.shutdown(Some(&mut request))
        };
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ChildReported(
                OverlayFailureReason::RuntimeDisconnected
            ))
        );
        assert!(!receipt.graceful_completed);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unacknowledged_shutdown_is_forced_and_mapped() {
        let dir = test_dir("forced");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(1));
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let mut request = || Ok(());
        let receipt = child.shutdown(Some(&mut request));
        assert!(receipt.forced);
        assert!(receipt.terminate_requested);
        assert_eq!(handle.terminate_calls(), 1);
        assert!(receipt.exit_confirmed);
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ShutdownForced)
        );
        assert_eq!(receipt.exit_code, Some(1));
        assert!(!receipt.cleanup_succeeded);
        assert_eq!(child.phase(), OverlayChildPhase::Failed);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_graceful_request_still_escalates_to_kill() {
        let dir = test_dir("request-failed");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(0));
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let mut request = || Err("bridge is stopping".to_string());
        let receipt = child.shutdown(Some(&mut request));
        assert_eq!(receipt.graceful_request, GracefulRequestOutcome::Failed);
        assert!(receipt.forced);
        assert!(receipt.exit_confirmed);
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ShutdownForced)
        );
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unconfirmed_termination_is_reported() {
        let dir = test_dir("unconfirmed");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Unkillable);
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let receipt = child.shutdown(None);
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::TerminationUnconfirmed)
        );
        assert!(!receipt.exit_confirmed);
        assert_eq!(child.phase(), OverlayChildPhase::Failed);
        // Idempotent: a second shutdown returns the cached receipt.
        let again = child.shutdown(None);
        assert_eq!(again, receipt);
        // Drop must not panic on an unreaped fake.
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn late_terminal_events_during_shutdown_become_the_cause() {
        let dir = test_dir("late-terminal");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::Running);
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        // The terminal event arrives only in the post-exit drain, racing
        // the exit observation.
        let receipt = {
            let mut request = || {
                handle.answer_shutdown(
                    vec![
                        shutdown_complete_event(),
                        runtime_error_event("runtime_disconnected"),
                    ],
                    0,
                );
                Ok(())
            };
            child.shutdown(Some(&mut request))
        };
        assert!(receipt.acknowledged, "{receipt:?}");
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ChildReported(
                OverlayFailureReason::RuntimeDisconnected
            ))
        );
        assert!(!receipt.graceful_completed);
        drop(child);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_kills_an_unstopped_child_and_removes_the_manifest() {
        let dir = test_dir("drop");
        let spec = launch_spec(&dir);
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(1));
        let factory = FakeFactory::with_handle(handle.clone());
        let mut child = launch(&factory, &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let manifest_path = child.manifest_path().expect("path").to_path_buf();
        drop(child);
        assert_eq!(handle.terminate_calls(), 1);
        assert!(!manifest_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    // --- pipe parsing / bounded queue --------------------------------------

    fn sink_with(
        queue: &Arc<BoundedEventQueue>,
        counters: &Arc<Mutex<OverlayChildCounters>>,
        token: &str,
    ) -> ChildLineSink {
        ChildLineSink {
            queue: Arc::clone(queue),
            counters: Arc::clone(counters),
            identity: ChildIdentity {
                overlay_instance_id: "overlay-test".to_string(),
                runtime_generation: 1,
            },
            session_token: token.to_string(),
        }
    }

    #[test]
    fn event_lines_parse_from_both_streams_and_stale_controls_are_rejected() {
        let queue = Arc::new(BoundedEventQueue::default());
        let counters = Arc::new(Mutex::new(OverlayChildCounters::default()));
        let sink = sink_with(&queue, &counters, "per-launch-secret");
        sink.handle_line(
            br#"EVENT {"type":"overlay_ready","overlay_instance_id":"overlay-test","runtime_generation":1,"capabilities":{"execution_contract":{"version":1,"revision":"r2"},"native_presentation_retry":{"version":2,"ownership":"exclusive"},"speaker_identity_presentation":{"version":2,"policy":"immutable_first_readable_style"}}}"#,
            "stdout",
        );
        // Stale instance and stale generation controls are rejected.
        sink.handle_line(
            br#"EVENT {"type":"shutdown_complete","overlay_instance_id":"overlay-other","runtime_generation":1}"#,
            "stdout",
        );
        sink.handle_line(
            br#"EVENT {"type":"startup_error","failure_reason":"x","runtime_generation":7}"#,
            "stderr",
        );
        // A reason-only startup error (the CLI path) is accepted.
        sink.handle_line(
            br#"EVENT {"type":"startup_error","failure_reason":"manifest_invalid"}"#,
            "stderr",
        );
        // Unknown types and malformed JSON are counted, never queued.
        sink.handle_line(br#"EVENT {"type":"mystery"}"#, "stdout");
        sink.handle_line(b"EVENT {not json}", "stdout");
        // High-volume diagnostic types are counted, never queued.
        sink.handle_line(br#"EVENT {"type":"overlay_trace","event":"x"}"#, "stdout");

        let events = queue.drain();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            events[0],
            OverlayChildMessage::OverlayReady { .. }
        ));
        assert!(matches!(events[1], OverlayChildMessage::StartupError(_)));
        let counters = *counters.lock().unwrap();
        assert_eq!(counters.rejected_controls, 2);
        assert_eq!(counters.dropped_diagnostics, 1);
        assert!(counters.unstamped_lines >= 2, "{counters:?}");
    }

    #[test]
    fn terminal_failures_merge_and_lifecycle_slots_stay_bounded() {
        let queue = BoundedEventQueue::default();
        queue.push(runtime_error_event("runtime_disconnected"));
        let mut second = runtime_error_event("openvr_failed");
        if let OverlayChildMessage::RuntimeError(failure) = &mut second {
            failure.primary_failure_reason = Some("openvr_failed".to_string());
        }
        queue.push(second);
        queue.push(ready_event());
        queue.push(shutdown_complete_event());
        queue.push(shutdown_complete_event());
        for index in 0..64 {
            queue.push(OverlayChildMessage::OwnerStatus {
                overlay_instance_id: "overlay-test".to_string(),
                runtime_generation: 1,
                health_challenge_id: Some(index),
                latest_applied_revision: None,
            });
        }
        let events = queue.drain();
        // One merged terminal + one ready + one shutdown + one owner status.
        assert_eq!(events.len(), 4, "{events:?}");
        let OverlayChildMessage::RuntimeError(merged) = &events[0] else {
            panic!("terminal first, got {events:?}");
        };
        // First reason wins; later fields only fill gaps.
        assert_eq!(
            merged.failure_reason.as_deref(),
            Some("runtime_disconnected")
        );
        assert_eq!(
            merged.primary_failure_reason.as_deref(),
            Some("openvr_failed")
        );
        let OverlayChildMessage::OwnerStatus {
            health_challenge_id,
            ..
        } = &events[3]
        else {
            panic!("owner status last, got {events:?}");
        };
        assert_eq!(*health_challenge_id, Some(63), "latest coalesced status");
    }

    #[test]
    fn incompatible_terminal_instance_does_not_replace_the_first() {
        let queue = BoundedEventQueue::default();
        queue.push(startup_error_event("steamvr_not_running"));
        let mut foreign = startup_error_event("bridge_failed");
        if let OverlayChildMessage::StartupError(failure) = &mut foreign {
            failure.overlay_instance_id = Some("overlay-other".to_string());
        }
        queue.push(foreign);
        let events = queue.drain();
        assert_eq!(events.len(), 1);
        let OverlayChildMessage::StartupError(failure) = &events[0] else {
            panic!("startup error expected");
        };
        assert_eq!(
            failure.failure_reason.as_deref(),
            Some("steamvr_not_running")
        );
    }

    #[test]
    fn child_lines_are_bounded_and_token_redacted() {
        let queue = Arc::new(BoundedEventQueue::default());
        let counters = Arc::new(Mutex::new(OverlayChildCounters::default()));
        let sink = sink_with(&queue, &counters, "per-launch-secret");
        // Declared-level lines are logged up to the cap; the token in a
        // logged line is redacted.
        sink.handle_line(
            b"[overlay][ERROR] startup_failure token=per-launch-secret",
            "stderr",
        );
        for _ in 0..MAX_LOGGED_CHILD_LINES + 4 {
            sink.handle_line(b"[overlay][INFO] hello", "stdout");
        }
        // Undeclared lines are never logged.
        sink.handle_line(b"random noise per-launch-secret", "stdout");
        let counters = *counters.lock().unwrap();
        assert_eq!(counters.logged_lines, MAX_LOGGED_CHILD_LINES);
        // 1 ERROR + 20 INFO declared lines against the cap of 16.
        assert_eq!(counters.suppressed_log_lines, 5);
        assert_eq!(counters.redacted_log_lines, 1);
        assert_eq!(counters.unstamped_lines, 1);
    }

    #[test]
    fn oversized_lines_are_discarded_whole() {
        let queue = Arc::new(BoundedEventQueue::default());
        let counters = Arc::new(Mutex::new(OverlayChildCounters::default()));
        let sink = sink_with(&queue, &counters, "token");
        let mut stream: Vec<u8> = Vec::new();
        stream.extend_from_slice(&vec![b'x'; CHILD_LINE_BYTE_LIMIT + 100]);
        stream.push(b'\n');
        stream.extend_from_slice(b"[overlay][WARN] after flood\n");
        let mut reader: &[u8] = &stream;
        read_child_stream(&mut reader, "stdout", &sink);
        let counters = *counters.lock().unwrap();
        assert_eq!(counters.oversized_lines, 1);
        assert_eq!(
            counters.logged_lines, 1,
            "the line after the flood survives"
        );
    }

    #[test]
    fn an_unterminated_oversized_final_line_is_counted_at_eof() {
        let queue = Arc::new(BoundedEventQueue::default());
        let counters = Arc::new(Mutex::new(OverlayChildCounters::default()));
        let sink = sink_with(&queue, &counters, "token");
        // The child dies mid-line: the oversized tail has no newline and is
        // discarded whole, but still counted like any oversized line.
        let stream = vec![b'x'; CHILD_LINE_BYTE_LIMIT + 100];
        let mut reader: &[u8] = &stream;
        read_child_stream(&mut reader, "stdout", &sink);
        let counters = *counters.lock().unwrap();
        assert_eq!(counters.oversized_lines, 1);
        assert_eq!(counters.logged_lines, 0);
        assert_eq!(counters.unstamped_lines, 0);
    }

    #[test]
    fn child_handles_are_send_for_future_supervision() {
        fn assert_send<T: Send>() {}
        assert_send::<OverlayChild>();
        assert_send::<RealOverlayChildHandle>();
        assert_send::<FakeChildHandle>();
        assert_send::<Box<dyn OverlayChildHandle + Send>>();
    }

    // --- real process through the fake-overlay-child example ---------------

    use crate::overlay_bridge::{OverlayBridge, OverlayBridgeConfig};

    const ENV_FAKE_OVERLAY: &str = "HEX_VRC_FAKE_OVERLAY_CHILD";

    /// The fake-overlay-child example binary, built by `cargo test`
    /// alongside the test binaries (same discovery as `peer_native`).
    fn fake_overlay_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("fake_overlay_child{}", std::env::consts::EXE_SUFFIX);
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("examples").join(&name);
            if candidate.exists() {
                return candidate;
            }
        }
        panic!(
            "the fake overlay example is not built; run the full `cargo test` (not --lib) so examples are built (test binary: {})",
            exe.display()
        );
    }

    fn fake_spec(dir: &Path, bridge: &OverlayBridge, mode: &str) -> OverlayLaunchSpec {
        let mut spec = launch_spec(dir);
        spec.bridge_url = bridge.url().to_string();
        spec.session_token = bridge.session_token().clone();
        spec.overlay_instance_id = bridge.overlay_instance_id().to_string();
        spec.runtime_generation = bridge.runtime_generation();
        spec.extra_env = vec![(ENV_FAKE_OVERLAY.to_string(), mode.to_string())];
        spec
    }

    fn test_bridge() -> OverlayBridge {
        OverlayBridge::start(OverlayBridgeConfig {
            overlay_instance_id: Some("overlay-test".to_string()),
            read_tick: Duration::from_millis(5),
            auth_timeout: Duration::from_secs(2),
            heartbeat_tick: Duration::from_millis(10),
            challenge_interval: Duration::from_millis(50),
            owner_health_timeout: Duration::from_millis(1500),
            acceptance_timeout: Duration::from_millis(500),
            ..OverlayBridgeConfig::default()
        })
        .expect("bridge")
    }

    fn real_factory() -> RealOverlayChildFactory {
        RealOverlayChildFactory::new(fake_overlay_exe())
    }

    /// Serialize the real-child tests: each spawns a process and a bridge,
    /// and nine of them starting at once starves the other timing-sensitive
    /// tests on the same machine. Shared with the overlay owner tests.
    fn real_child_lock() -> std::sync::MutexGuard<'static, ()> {
        super::test_support::real_child_lock()
    }

    #[test]
    fn real_child_ready_and_graceful_shutdown_round_trip() {
        let _guard = real_child_lock();
        let dir = test_dir("real-ready");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "ready");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        let mut graceful = || {
            bridge
                .broadcast_shutdown()
                .map_err(|error| error.to_string())
        };
        child.wait_ready(Some(&mut graceful)).expect("ready");
        assert_eq!(child.phase(), OverlayChildPhase::Connected);
        let manifest_path = child.manifest_path().expect("path").to_path_buf();
        let receipt = child.shutdown(Some(&mut graceful));
        assert!(receipt.graceful_completed, "{receipt:?}");
        assert!(receipt.cleanup_succeeded, "{receipt:?}");
        assert_eq!(receipt.exit_code, Some(0));
        assert_eq!(receipt.reader_cleanup, ReaderCleanupOutcome::Complete);
        assert!(!manifest_path.exists());
        let mut bridge = bridge;
        bridge.stop().expect("bridge stop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_startup_error_maps_the_reported_reason() {
        let _guard = real_child_lock();
        let dir = test_dir("real-startup-error");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "startup-error-steamvr_not_running");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must fail");
        assert_eq!(
            error,
            OverlayProcessFailure::ChildReported(OverlayFailureReason::SteamVrNotRunning)
        );
        assert!(child.manifest_path().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_exit_code_maps_without_any_event() {
        let _guard = real_child_lock();
        let dir = test_dir("real-exit-20");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "exit-20");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must fail");
        assert_eq!(
            error,
            OverlayProcessFailure::ChildReported(OverlayFailureReason::OpenVrInitFailed)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_startup_timeout_kills_and_reaps() {
        let _guard = real_child_lock();
        let dir = test_dir("real-timeout");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "hang");
        let config = OverlayProcessConfig {
            startup_timeout: Duration::from_millis(300),
            ..real_config()
        };
        let mut child = OverlayChild::launch(&real_factory(), config, &spec).expect("launch");
        let error = child.wait_ready(None).expect_err("must time out");
        assert_eq!(error, OverlayProcessFailure::StartupTimeout);
        assert!(child.receipt().exit_confirmed, "{:?}", child.receipt());
        assert!(child.manifest_path().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_forced_shutdown_kills_a_stuck_child() {
        let _guard = real_child_lock();
        let dir = test_dir("real-forced");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "ready-no-shutdown");
        let config = OverlayProcessConfig {
            graceful_shutdown_timeout: Duration::from_millis(300),
            kill_exit_timeout: Duration::from_millis(500),
            ..real_config()
        };
        let mut child = OverlayChild::launch(&real_factory(), config, &spec).expect("launch");
        let mut graceful = || {
            bridge
                .broadcast_shutdown()
                .map_err(|error| error.to_string())
        };
        child.wait_ready(Some(&mut graceful)).expect("ready");
        let receipt = child.shutdown(Some(&mut graceful));
        assert!(receipt.forced, "{receipt:?}");
        assert!(receipt.exit_confirmed, "{receipt:?}");
        assert_eq!(
            receipt.terminal_cause,
            Some(OverlayProcessFailure::ShutdownForced)
        );
        let mut bridge = bridge;
        bridge.stop().expect("bridge stop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_crash_after_ready_is_observed_by_poll() {
        let _guard = real_child_lock();
        let dir = test_dir("real-crash");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "ready-crash");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        child.wait_ready(None).expect("ready");
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            match child.poll(Duration::from_millis(25)) {
                OverlayChildPoll::Exited(code) => break code,
                OverlayChildPoll::Event(_) | OverlayChildPoll::Idle => {
                    assert!(Instant::now() < deadline, "crash not observed");
                }
            }
        };
        assert_eq!(exit, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_flood_stays_bounded_and_still_connects() {
        let _guard = real_child_lock();
        let dir = test_dir("real-flood");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "flood");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        child.wait_ready(None).expect("ready despite the flood");
        let counters = child.counters();
        assert!(counters.oversized_lines > 0, "{counters:?}");
        assert!(counters.dropped_diagnostics > 0, "{counters:?}");
        assert!(counters.suppressed_log_lines > 0, "{counters:?}");
        assert!(
            counters.logged_lines <= MAX_LOGGED_CHILD_LINES,
            "{counters:?}"
        );
        let receipt = child.shutdown(None);
        assert!(receipt.exit_confirmed, "{receipt:?}");
        let mut bridge = bridge;
        bridge.stop().expect("bridge stop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_child_late_events_after_shutdown_complete_are_drained() {
        let _guard = real_child_lock();
        let dir = test_dir("real-late");
        let bridge = test_bridge();
        let spec = fake_spec(&dir, &bridge, "late-events");
        let mut child =
            OverlayChild::launch(&real_factory(), real_config(), &spec).expect("launch");
        let mut graceful = || {
            bridge
                .broadcast_shutdown()
                .map_err(|error| error.to_string())
        };
        child.wait_ready(Some(&mut graceful)).expect("ready");
        let receipt = child.shutdown(Some(&mut graceful));
        assert!(receipt.graceful_completed, "{receipt:?}");
        assert_eq!(receipt.exit_code, Some(0));
        let mut bridge = bridge;
        bridge.stop().expect("bridge stop");
        let _ = fs::remove_dir_all(&dir);
    }

    // --- packaged identity ---------------------------------------------------

    #[test]
    fn packaged_prepare_validates_exe_and_pinned_dll() {
        let dir = test_dir("identity");
        let exe = dir.join(OVERLAY_EXECUTABLE_NAME);
        let manifest = OverlayManifest {
            contract_version: 16,
            app_version: "0.1.0".to_string(),
            overlay_instance_id: "overlay-test".to_string(),
            bridge_url: "ws://127.0.0.1:1".to_string(),
            session_token: SessionToken::new("token"),
            parent_pid: 1,
            startup_deadline_ms: 1000,
            log_dir: "logs".to_string(),
            log_level: "info".to_string(),
            locale: "en".to_string(),
        };
        let factory = RealOverlayChildFactory::packaged(&dir);
        let error = factory.prepare(&manifest).expect_err("missing exe");
        assert_eq!(error.as_str(), "missing_executable");

        fs::write(&exe, b"fake child").unwrap();
        let error = factory.prepare(&manifest).expect_err("missing dll");
        assert_eq!(error.as_str(), "packaged_openvr_dll_missing");

        fs::write(
            dir.join(OPENVR_RUNTIME_DLL_FILE_NAME),
            b"not the pinned dll",
        )
        .unwrap();
        let error = factory.prepare(&manifest).expect_err("hash mismatch");
        assert_eq!(error.as_str(), "openvr_dll_hash_mismatch");

        // A non-packaged executable name skips the DLL identity check.
        let other = RealOverlayChildFactory::new(dir.join("fake-overlay.exe"));
        fs::write(dir.join("fake-overlay.exe"), b"test double").unwrap();
        assert!(other.prepare(&manifest).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    // --- real packaged child contract (skips unless exe+dll exist) ---------

    /// Locate the real packaged child: `HEX_VRC_OVERLAY_EXE` points at the
    /// exe (the pinned `openvr_api.dll` must sit beside it). Absent either,
    /// the contract test is skipped.
    fn real_packaged_child() -> Option<PathBuf> {
        let exe = PathBuf::from(std::env::var_os("HEX_VRC_OVERLAY_EXE")?);
        if !exe.is_file() {
            eprintln!(
                "skipping real overlay contract test: {} does not exist",
                exe.display()
            );
            return None;
        }
        let dll = exe.with_file_name(OPENVR_RUNTIME_DLL_FILE_NAME);
        if !dll.is_file() {
            eprintln!(
                "skipping real overlay contract test: {} does not exist",
                dll.display()
            );
            return None;
        }
        Some(exe)
    }

    #[test]
    fn real_packaged_child_without_steamvr_fails_openvr_startup() {
        let Some(exe) = real_packaged_child() else {
            return;
        };
        let _guard = real_child_lock();
        let dir = test_dir("packaged-contract");
        let bridge = test_bridge();
        let mut spec = fake_spec(&dir, &bridge, "");
        spec.extra_env.clear();
        let config = OverlayProcessConfig {
            startup_timeout: Duration::from_secs(30),
            ..OverlayProcessConfig::default()
        };
        let mut child = OverlayChild::launch(&RealOverlayChildFactory::new(exe), config, &spec)
            .expect("launch");
        let mut graceful = || {
            bridge
                .broadcast_shutdown()
                .map_err(|error| error.to_string())
        };
        match child.wait_ready(Some(&mut graceful)) {
            Err(failure) => {
                // Without SteamVR the child must fail in the OpenVR startup
                // family (exit 20 or a specific steamvr_* reason); a live
                // overlay is never claimed.
                let reason = match &failure {
                    OverlayProcessFailure::ChildReported(reason) => *reason,
                    other => panic!("unexpected failure class: {other:?}"),
                };
                assert!(
                    matches!(
                        reason,
                        OverlayFailureReason::OpenVrInitFailed
                            | OverlayFailureReason::SteamVrNotInstalled
                            | OverlayFailureReason::SteamVrNotRunning
                            | OverlayFailureReason::HmdNotFound
                    ),
                    "expected the OpenVR startup failure family, got {reason:?}"
                );
                assert_eq!(
                    reason.exit_code(),
                    exit_code::OPENVR_STARTUP_FAILED,
                    "the OpenVR startup family exits 20"
                );
            }
            Ok(()) => {
                // A machine with SteamVR running can genuinely connect; that
                // is an environment property, not a contract result. Shut
                // down cleanly and record the skip.
                eprintln!(
                    "skipping real overlay contract assertions: SteamVR is available on this machine"
                );
                let receipt = child.shutdown(Some(&mut graceful));
                assert!(receipt.exit_confirmed, "{receipt:?}");
            }
        }
        let mut bridge = bridge;
        bridge.stop().expect("bridge stop");
        let _ = fs::remove_dir_all(&dir);
    }
}
