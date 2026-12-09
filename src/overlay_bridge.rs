//! OpenVR overlay bridge v16 parent side: authenticated loopback WebSocket
//! server, current+pending scene mailbox, session health, and bounded
//! metadata-only diagnostics.
//!
//! Port of PuriPuly Heart's `core/overlay/bridge.py`,
//! `core/overlay/bridge_mailbox.py`, `core/overlay/bridge_session.py`,
//! `core/overlay/bridge_transport.py`, and `core/overlay/child_diagnostics.py`
//! (AGPL-3.0-or-later, local reference revision
//! `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - One loopback WebSocket server on an ephemeral port with a per-launch
//!   random session token; the token is consumed by the first valid `auth`
//!   and released again when that connection detaches, so a reconnecting
//!   child re-authenticates with the same manifest token.
//! - `auth` validation pins the contract version, the overlay instance id,
//!   the runtime generation, and the exact v16 capability contracts
//!   (`execution_contract` v1/r2, `native_presentation_retry` v2 exclusive,
//!   `speaker_identity_presentation` v2 immutable_first_readable_style).
//! - Startup barrier: after auth the current scene is replayed before any
//!   queued control; a shutdown requested during the barrier is sent first
//!   and abandons the pending startup scene.
//! - The mailbox keeps the current scene plus one pending scene; admissions
//!   require strictly increasing revisions, superseded pending scenes are
//!   receipted, and block expirations are revalidated at send time
//!   (including the SELF-scene retry rearm).
//! - Session health: `health_challenge` every second, a 3 s owner-health
//!   deadline, and a 2 s native-acceptance deadline cleared only by a
//!   validated `owner_status` for a current challenge. Failures surface as
//!   `native_owner_unresponsive`/`native_acceptance_timeout` runtime errors.
//! - Reverse traffic is allowlist-projected into bounded metadata-only
//!   events; unknown message types and wrong owner identities retire the
//!   connection.
//!
//! Deliberate deviations and bounds:
//!
//! - One owned blocking thread per bridge (`tungstenite`, no tokio, no TLS)
//!   instead of asyncio tasks. Socket reads use short timeouts as the loop
//!   tick; the writer drains at most [`MAX_WRITES_PER_TICK`] messages per
//!   iteration so reads and heartbeats interleave the way PuriPuly's
//!   separate tasks do. No lock is ever held across socket I/O.
//! - A pre-auth connection is retired after `auth_timeout` (PuriPuly waits
//!   forever; a single-threaded accept loop cannot let a stalled pre-auth
//!   connection starve the authenticated child).
//! - PuriPuly's unresolved-transport bookkeeping collapses: a close that
//!   fails or times out is aborted (TCP shutdown) immediately, so the
//!   one-time token is released on every detach/retire path and `stop`
//!   reports close failures instead of raising an ExceptionGroup.
//! - Child `overlay_event`/`overlay_trace` diagnostics are counted and
//!   queued as metadata-only stubs, never retained verbatim; the nested
//!   `evidence` map and Python exception-class failure fields are counted
//!   as rejected records, not projected (the OpenVR child never sends
//!   them). Bridge lifecycle diagnostics are a bounded drop-oldest deque.
//! - Desktop runtime controls (`desktop_runtime_controls_enabled`) are not
//!   ported: hex-vrc only drives the OpenVR child.
//! - The session token and transcript text never appear in `Debug` output
//!   or logs (hex-vrc secret rules).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{Builder as ThreadBuilder, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use tungstenite::handshake::server::{NoCallback, ServerHandshake};
use tungstenite::handshake::{HandshakeError, MidHandshake};
use tungstenite::protocol::{Message, WebSocket, WebSocketConfig};

use crate::overlay_protocol::{
    NATIVE_SELF_SCENE_TARGET, NativeFreshRenderGenerations, NativeFreshRenderTargets,
    NativeQuietTailEpisode, NativeQuietTailEpisodes, NativeQuietTailPhase,
    OVERLAY_CONTRACT_VERSION, OVERLAY_EXECUTION_CONTRACT_REVISION,
    OVERLAY_EXECUTION_CONTRACT_VERSION, OVERLAY_NATIVE_RETRY_CONTRACT_OWNERSHIP,
    OVERLAY_NATIVE_RETRY_CONTRACT_VERSION, OVERLAY_SPEAKER_IDENTITY_CONTRACT_POLICY,
    OVERLAY_SPEAKER_IDENTITY_CONTRACT_VERSION, OverlayBlockVariant, OverlayChannel,
    OverlayPresentationBlock, OverlayPresentationSnapshot, OverlayProtocolError, SessionToken,
};

/// Inbound/outbound scene payload cap (PuriPuly `_SCENE_BYTE_LIMIT`).
pub const SCENE_BYTE_LIMIT: usize = 1024 * 1024;
/// Reverse control payload cap (PuriPuly `_CONTROL_BYTE_LIMIT`).
pub const CONTROL_BYTE_LIMIT: usize = 4 * 1024;
/// Pending control slot cap (PuriPuly `_CONTROL_SLOT_LIMIT`).
pub const CONTROL_SLOT_LIMIT: usize = 8;
/// Reverse diagnostic flood cap (PuriPuly `_REVERSE_DIAGNOSTIC_LIMIT`).
pub const REVERSE_DIAGNOSTIC_LIMIT: usize = 128;
/// Reverse diagnostic payload cap (PuriPuly `_REVERSE_DIAGNOSTIC_BYTE_LIMIT`).
pub const REVERSE_DIAGNOSTIC_BYTE_LIMIT: usize = 4 * 1024;
/// WebSocket write buffer target (PuriPuly `_WRITE_LIMIT`).
pub const WRITE_BUFFER_LIMIT: usize = 64 * 1024;
/// Delivery receipts remembered (PuriPuly `_DELIVERY_RECEIPT_LIMIT`).
pub const DELIVERY_RECEIPT_LIMIT: usize = 128;
/// Bridge lifecycle diagnostics remembered (bounded drop-oldest deque).
pub const BRIDGE_DIAGNOSTIC_LIMIT: usize = 128;
/// Messages the writer drains per loop iteration before servicing reads, so
/// a snapshot flood cannot starve `owner_status` intake the way PuriPuly's
/// separate asyncio tasks never do.
const MAX_WRITES_PER_TICK: usize = 8;

const STATE_RUNNING: u8 = 0;
const STATE_STOPPING: u8 = 1;
const STATE_STOPPED: u8 = 2;

const SHUTDOWN_CONTROL_KEY: &str = "shutdown";
const HEALTH_CHALLENGE_CONTROL_KEY: &str = "health_challenge";
const SHUTDOWN_MESSAGE: &str = r#"{"type":"shutdown"}"#;
const AUTH_ERROR_MESSAGE: &str = r#"{"type":"auth_error"}"#;

/// Failure-reason vocabulary shared by child and parent diagnostics
/// (PuriPuly `NATIVE_FAILURE_REASONS`).
const NATIVE_FAILURE_REASONS: &[&str] = &[
    "manifest_invalid",
    "contract_mismatch",
    "bridge_auth_failed",
    "steamvr_not_installed",
    "steamvr_not_running",
    "hmd_not_found",
    "openvr_init_failed",
    "renderer_init_failed",
    "gpu_readiness_late",
    "gpu_readiness_cancelled",
    "gpu_query_failed",
    "gpu_stalled",
    "bridge_failed",
    "render_failed",
    "openvr_failed",
    "runtime_disconnected",
    "stopped",
    "unknown",
    "startup_timeout",
    "spawn_failed",
    "unsupported_binary",
    "shutdown_cleanup_failed",
    "termination_unconfirmed",
    "reverse_control_capacity",
    "native_owner_unresponsive",
    "native_acceptance_timeout",
    "runtime_replaced",
    "window_reveal_lost",
    "window_visibility_unstable",
    "window_observation_failed",
    "window_bounds_failed",
    "window_native_ready_failed",
    "window_identity_failed",
    "window_configuration_failed",
    "missing_executable",
    "invalid_manifest",
    "runtime_control_invalid",
    "runtime_crashed",
    "startup_cancelled",
    "shutdown_terminal_unavailable",
    "shutdown_forced",
    "shutdown_not_acknowledged",
    "runtime_exit_nonzero",
];

/// Owner-status classifications (PuriPuly `_CLASSIFICATIONS`).
const OWNER_CLASSIFICATIONS: &[&str] = &[
    "terminal_failed",
    "pose_unavailable",
    "recovering",
    "due",
    "intentional_hidden",
    "no_drawable_content",
    "healthy_idle",
];

/// Presentation in-flight stages (PuriPuly `_STAGES`).
const PRESENTATION_STAGES: &[&str] = &[
    "logical_revision_accepted",
    "render_returned",
    "readiness_observed",
    "submission_attempted",
    "submission_returned",
    "visibility_requested",
    "compositor_observed",
    "visibility_observed",
];

/// Child startup phases (PuriPuly `CHILD_PHASES`).
const CHILD_PHASES: &[&str] = &[
    "launched",
    "page_configured",
    "native_ready",
    "bounds_confirmed",
    "visible_confirmed",
    "ready",
    "startup",
    "connected",
    "shutdown",
    "failed",
    "off",
];

/// Cleanup stages (PuriPuly `_CLEANUP_STAGES`).
const CLEANUP_STAGES: &[&str] = &[
    "window_close",
    "diagnostic_close",
    "parent_monitor_close",
    "writer_close",
    "process_terminate",
    "process_wait",
    "server_close",
    "task_close",
    "temp_cleanup",
    "reader_cleanup",
];

/// Terminal evidence states (PuriPuly `project_child_failure`).
const EVIDENCE_STATES: &[&str] = &["retained", "incomplete", "unavailable", "unknown"];

/// Bridge configuration. All timeouts default to PuriPuly's values; tests
/// shrink them. Contains no secrets: the session token and instance id are
/// generated at [`OverlayBridge::start`].
#[derive(Clone)]
pub struct OverlayBridgeConfig {
    /// Overlay instance identity the child must present in `auth`. Generated
    /// (`overlay-<16 hex>`) when `None`.
    pub overlay_instance_id: Option<String>,
    /// Runtime generation the child must present (PuriPuly always launches
    /// generation 1).
    pub runtime_generation: u64,
    /// Scene replayed to the child right after auth (PuriPuly
    /// `initial_snapshot`).
    pub initial_snapshot: OverlayPresentationSnapshot,
    /// Socket read timeout used as the bridge loop tick.
    pub read_tick: Duration,
    /// Bound on TCP accept -> WebSocket handshake -> valid `auth`.
    pub auth_timeout: Duration,
    /// Session-health tick (PuriPuly heartbeat loop sleeps 0.25 s).
    pub heartbeat_tick: Duration,
    /// `health_challenge` cadence (PuriPuly 1 s).
    pub challenge_interval: Duration,
    /// Owner-health deadline (PuriPuly 3 s).
    pub owner_health_timeout: Duration,
    /// Native-acceptance deadline after a scene write (PuriPuly 2 s).
    pub acceptance_timeout: Duration,
    /// Scene write timeout (PuriPuly 5 s).
    pub scene_write_timeout: Duration,
    /// Control write timeout (PuriPuly 1 s).
    pub control_write_timeout: Duration,
    /// Connection close timeout (PuriPuly 1 s).
    pub close_timeout: Duration,
}

impl Default for OverlayBridgeConfig {
    fn default() -> Self {
        Self {
            overlay_instance_id: None,
            runtime_generation: 1,
            initial_snapshot: OverlayPresentationSnapshot::default(),
            read_tick: Duration::from_millis(25),
            auth_timeout: Duration::from_secs(5),
            heartbeat_tick: Duration::from_millis(250),
            challenge_interval: Duration::from_secs(1),
            owner_health_timeout: Duration::from_secs(3),
            acceptance_timeout: Duration::from_secs(2),
            scene_write_timeout: Duration::from_secs(5),
            control_write_timeout: Duration::from_secs(1),
            close_timeout: Duration::from_secs(1),
        }
    }
}

impl fmt::Debug for OverlayBridgeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The initial snapshot carries transcript text: only its shape is
        // shown, never block content.
        formatter
            .debug_struct("OverlayBridgeConfig")
            .field("overlay_instance_id", &self.overlay_instance_id)
            .field("runtime_generation", &self.runtime_generation)
            .field("initial_snapshot_revision", &self.initial_snapshot.revision)
            .field(
                "initial_snapshot_blocks",
                &self.initial_snapshot.blocks.len(),
            )
            .field("read_tick", &self.read_tick)
            .field("auth_timeout", &self.auth_timeout)
            .field("heartbeat_tick", &self.heartbeat_tick)
            .field("challenge_interval", &self.challenge_interval)
            .field("owner_health_timeout", &self.owner_health_timeout)
            .field("acceptance_timeout", &self.acceptance_timeout)
            .field("scene_write_timeout", &self.scene_write_timeout)
            .field("control_write_timeout", &self.control_write_timeout)
            .field("close_timeout", &self.close_timeout)
            .finish()
    }
}

/// Bridge failure (startup, control, or stop). Never carries tokens or
/// transcript text.
#[derive(Debug)]
pub enum OverlayBridgeError {
    /// The loopback listener could not be bound.
    Bind(std::io::Error),
    /// The bridge thread could not be spawned.
    Spawn(std::io::Error),
    /// The OS random source failed while minting the session token.
    Random(getrandom::Error),
    /// A snapshot or control payload could not be encoded.
    Protocol(OverlayProtocolError),
    /// A control was requested while the bridge was stopping or stopped
    /// (PuriPuly `OverlayBridge is not accepting controls`).
    NotAcceptingControls,
    /// The control mailbox was full (PuriPuly `control capacity exhausted`).
    ControlCapacity,
    /// Connection close failures collected during stop (PuriPuly raises an
    /// ExceptionGroup for these).
    StopFailures(Vec<&'static str>),
    /// The bridge thread panicked.
    ThreadPanicked,
}

impl fmt::Display for OverlayBridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bind(error) => write!(formatter, "overlay bridge bind failed: {error}"),
            Self::Spawn(error) => write!(formatter, "overlay bridge spawn failed: {error}"),
            Self::Random(error) => write!(formatter, "overlay bridge random failed: {error}"),
            Self::Protocol(error) => write!(formatter, "overlay bridge protocol failed: {error}"),
            Self::NotAcceptingControls => {
                formatter.write_str("overlay bridge is not accepting controls")
            }
            Self::ControlCapacity => formatter.write_str("overlay control capacity exhausted"),
            Self::StopFailures(causes) => {
                write!(
                    formatter,
                    "overlay bridge stop failed: {}",
                    causes.join(", ")
                )
            }
            Self::ThreadPanicked => formatter.write_str("overlay bridge thread panicked"),
        }
    }
}

impl std::error::Error for OverlayBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bind(error) | Self::Spawn(error) => Some(error),
            Self::Random(error) => Some(error),
            Self::Protocol(error) => Some(error),
            _ => None,
        }
    }
}

impl From<OverlayProtocolError> for OverlayBridgeError {
    fn from(error: OverlayProtocolError) -> Self {
        Self::Protocol(error)
    }
}

/// Receipt stage (PuriPuly `OverlayDeliveryReceipt.stage`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryStage {
    /// `written`: the scene left the transport.
    TransportWritten,
    /// `ambiguous`: the write outcome is unknown (timeout, failure).
    AmbiguousReceipt,
    /// `superseded_product`: a newer or stale revision replaced the scene.
    SupersededProduct,
    /// Every other outcome (admission, rejection, send-time pruning).
    DeliveryAdmitted,
}

impl DeliveryStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TransportWritten => "transport_written",
            Self::AmbiguousReceipt => "ambiguous_receipt",
            Self::SupersededProduct => "superseded_product",
            Self::DeliveryAdmitted => "delivery_admitted",
        }
    }
}

/// Receipt outcome (PuriPuly `OverlayDeliveryReceipt.outcome`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryOutcome {
    /// Scene admitted into the mailbox.
    Admitted,
    /// Scene written to the transport.
    Written,
    /// Write outcome unknown (timeout, failure, cancellation).
    Ambiguous,
    /// A newer or stale revision replaced the scene.
    SupersededProduct,
    /// Scene refused (oversized, stopping, shutdown during startup).
    DeliveryRejected,
    /// Expired blocks were pruned while sending.
    SendTimePruned,
}

impl DeliveryOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Written => "written",
            Self::Ambiguous => "ambiguous",
            Self::SupersededProduct => "superseded_product",
            Self::DeliveryRejected => "delivery_rejected",
            Self::SendTimePruned => "send_time_pruned",
        }
    }
}

/// One delivery receipt (PuriPuly `OverlayDeliveryReceipt`). Metadata only:
/// revisions, causes, and the monotonic observation time.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayDeliveryReceipt {
    pub stage: DeliveryStage,
    pub outcome: DeliveryOutcome,
    pub scene_revision: Option<u64>,
    pub connection_epoch: Option<u64>,
    pub cause: Option<&'static str>,
    pub observed_at: f64,
}

/// Projected `owner_status` (PuriPuly `project_child_owner_status` plus the
/// session-health challenge verdict). Every field is allowlisted metadata;
/// unknown keys and invalid values are counted in `rejected_records`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OwnerStatusEvent {
    pub overlay_instance_id: Option<String>,
    pub runtime_generation: Option<u64>,
    pub health_challenge_id: Option<u64>,
    pub health_challenge_validated: bool,
    pub health_challenge_issued_at: Option<f64>,
    pub classification: String,
    pub latest_applied_revision: Option<u64>,
    pub latest_handoff_revision: Option<u64>,
    pub current_covered_handoff: Option<bool>,
    pub confirmed_hide: Option<bool>,
    pub desired_visible: Option<bool>,
    pub observed_runtime_visible: Option<bool>,
    pub due_elapsed_ms: Option<u64>,
    pub in_flight_stage: Option<String>,
    pub primary_failure_reason: Option<String>,
    pub cleanup_failure_reason: Option<String>,
    pub diagnostic_dropped: Option<u64>,
    pub reliable_delivery_failures: Option<u64>,
    pub rejected_records: u64,
}

/// Which failure message a [`ChildFailureEvent`] projects.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub enum ChildFailureKind {
    /// `startup_error` (before `overlay_ready`).
    #[default]
    Startup,
    /// `runtime_error` (after `overlay_ready`, or parent-generated session
    /// health failures).
    Runtime,
}

/// Projected `startup_error`/`runtime_error` (PuriPuly
/// `project_child_failure`). Allowlisted metadata only; the nested
/// `evidence` map and Python exception-class fields are counted as rejected
/// rather than projected (the OpenVR child never sends them).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ChildFailureEvent {
    pub kind: ChildFailureKind,
    pub failure_reason: String,
    pub overlay_instance_id: Option<String>,
    pub runtime_generation: Option<u64>,
    pub primary_failure_reason: Option<String>,
    pub cleanup_failure_reason: Option<String>,
    pub exit_code: Option<i64>,
    pub errno: Option<i64>,
    pub winerror: Option<i64>,
    pub startup_phase: Option<String>,
    pub stage: Option<String>,
    pub cleanup_stage: Option<String>,
    pub evidence_state: Option<String>,
    pub diagnostic_dropped: Option<i64>,
    pub reliable_delivery_failures: Option<i64>,
    pub rejected_records: u64,
}

impl ChildFailureEvent {
    /// Parent-generated session-health failure (PuriPuly pushes
    /// `{"type": "runtime_error", "failure_reason": cause}`).
    fn native_runtime_failure(cause: &'static str) -> Self {
        Self {
            kind: ChildFailureKind::Runtime,
            failure_reason: cause.to_string(),
            ..Self::default()
        }
    }
}

/// Identity carried by `overlay_ready`/`shutdown_complete`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ChildIdentityEvent {
    pub overlay_instance_id: Option<String>,
    pub runtime_generation: Option<u64>,
}

/// Known desktop-runtime/window control types. The OpenVR child never sends
/// them; they are accepted and coalesced so a stray desktop message cannot
/// retire the connection, but never projected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopControlKind {
    DesktopFirstVisible,
    ShutdownAck,
    WindowBoundsChanged,
    InteractionModeChanged,
    ResetToBottomCenter,
}

/// High-volume child diagnostic types, queued as metadata-only stubs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildDiagnosticKind {
    OverlayEvent,
    OverlayTrace,
}

/// One child-originated event for the supervisor (PuriPuly `bridge.messages`
/// entries). Metadata only: no transcript text, no tokens.
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayChildEvent {
    OwnerStatus(OwnerStatusEvent),
    StartupError(ChildFailureEvent),
    RuntimeError(ChildFailureEvent),
    OverlayReady(ChildIdentityEvent),
    ShutdownComplete(ChildIdentityEvent),
    DesktopControl(DesktopControlKind),
    Diagnostic(ChildDiagnosticKind),
}

/// Bridge lifecycle diagnostics (PuriPuly `OverlayDiagnosticsRecorder`
/// bridge events), bounded and metadata-only.
#[derive(Clone, Debug, PartialEq)]
pub enum OverlayBridgeDiagnostic {
    /// A connection authenticated (PuriPuly `connection_authenticated`).
    ConnectionAuthenticated { epoch: u64, revision: u64 },
    /// The child closed the connection cleanly (PuriPuly
    /// `connection_detached`).
    ConnectionDetached { epoch: u64 },
    /// The connection was retired after an error (PuriPuly
    /// `connection_retired`).
    ConnectionRetired {
        epoch: Option<u64>,
        cause: &'static str,
    },
    /// An auth request was rejected (PuriPuly logs a warning). Never
    /// includes the presented token.
    AuthRejected,
    /// A scene write failed (PuriPuly `send_failure`).
    SendFailure {
        revision: Option<u64>,
        cause: &'static str,
    },
    /// A scene was admitted while no child was connected (PuriPuly
    /// `snapshot_stored_unsent`).
    SnapshotStoredUnsent { revision: u64 },
    /// The control mailbox was full (PuriPuly `control_overflow`).
    ControlOverflow,
}

/// One admitted scene: the normalized snapshot, its wire message, and the
/// caller's block expirations (PuriPuly `SceneEnvelope` without the
/// informational `admitted_at`, which nothing reads).
#[derive(Clone)]
struct SceneEnvelope {
    snapshot: OverlayPresentationSnapshot,
    message: String,
    block_expirations: HashMap<String, f64>,
}

/// One queued control (PuriPuly `ControlEnvelope`).
#[derive(Clone)]
struct ControlEnvelope {
    key: String,
    message: String,
}

/// Scene admission result (PuriPuly `SceneAdmission` without the stored
/// snapshot, which callers already own).
struct SceneAdmission {
    receipt: OverlayDeliveryReceipt,
    writer_required: bool,
}

/// Serialize a snapshot message exactly like PuriPuly's `make_scene`:
/// `{"type":"snapshot","payload":<normalized snapshot>}` compact JSON.
fn make_scene(
    snapshot: &OverlayPresentationSnapshot,
    block_expirations: &HashMap<String, f64>,
) -> Result<SceneEnvelope, OverlayProtocolError> {
    let mut normalized = snapshot.clone();
    normalized.normalize();
    let payload = serde_json::to_value(&normalized)
        .map_err(|error| OverlayProtocolError::new(format!("snapshot encode failed: {error}")))?;
    let message = json!({"type": "snapshot", "payload": payload}).to_string();
    Ok(SceneEnvelope {
        snapshot: normalized,
        message,
        block_expirations: block_expirations.clone(),
    })
}

/// PuriPuly `NativeRetryIntentProjection._scene_drawable`.
fn scene_drawable(block: &OverlayPresentationBlock) -> bool {
    !block.primary_text.trim().is_empty()
        || (block.secondary_enabled && !block.secondary_text.trim().is_empty())
}

/// PuriPuly `NativeRetryIntentProjection.self_scene_phase`.
fn self_scene_phase(blocks: &[OverlayPresentationBlock]) -> NativeQuietTailPhase {
    if blocks.iter().any(|block| {
        block.channel == OverlayChannel::SelfChannel
            && block.block_variant == OverlayBlockVariant::ActiveSelf
            && !block.primary_text.trim().is_empty()
    }) {
        NativeQuietTailPhase::Stream
    } else {
        NativeQuietTailPhase::Final
    }
}

/// PuriPuly `NativeRetryIntentProjection.next_generation`.
fn next_generation(current: Option<u64>) -> u64 {
    match current {
        None => 1,
        Some(u64::MAX) => 0,
        Some(value) => value + 1,
    }
}

/// The current+pending scene mailbox (PuriPuly `OverlayBridgeMailbox`).
struct Mailbox {
    snapshot: OverlayPresentationSnapshot,
    current_scene: SceneEnvelope,
    pending_scene: Option<SceneEnvelope>,
    pending_controls: VecDeque<ControlEnvelope>,
    replay_required: bool,
    startup_barrier_epoch: Option<u64>,
    last_snapshot_revision: u64,
    delivery_receipts: VecDeque<OverlayDeliveryReceipt>,
}

impl Mailbox {
    fn new(initial_snapshot: OverlayPresentationSnapshot) -> Result<Self, OverlayProtocolError> {
        let current_scene = make_scene(&initial_snapshot, &HashMap::new())?;
        let last_snapshot_revision = initial_snapshot.revision;
        Ok(Self {
            snapshot: initial_snapshot,
            current_scene,
            pending_scene: None,
            pending_controls: VecDeque::new(),
            replay_required: false,
            startup_barrier_epoch: None,
            last_snapshot_revision,
            delivery_receipts: VecDeque::new(),
        })
    }

    /// Bytes retained by the current and pending scenes (PuriPuly
    /// `retained_scene_bytes`, deduplicated like the Python identity map).
    fn retained_scene_bytes(&self) -> usize {
        let mut bytes = self.current_scene.message.len();
        if let Some(pending) = &self.pending_scene
            && pending.message != self.current_scene.message
        {
            bytes += pending.message.len();
        }
        bytes
    }

    /// Re-serialize the current scene after auth (PuriPuly
    /// `rebuild_current`; without desktop startup controls the message is
    /// unchanged, so an impossible encode failure keeps the admitted one).
    fn rebuild_current(&mut self) {
        if let Ok(envelope) = make_scene(
            &self.current_scene.snapshot,
            &self.current_scene.block_expirations,
        ) {
            self.current_scene = envelope;
        }
    }

    /// Admit a new scene (PuriPuly `admit_scene`): strictly increasing
    /// revisions, one pending slot with supersession receipts, and the
    /// empty-safety-scene fallback for oversized payloads.
    fn admit_scene(
        &mut self,
        snapshot: OverlayPresentationSnapshot,
        block_expirations: HashMap<String, f64>,
        now: f64,
    ) -> Result<SceneAdmission, OverlayProtocolError> {
        if snapshot.revision <= self.last_snapshot_revision {
            return Ok(SceneAdmission {
                receipt: self.record_delivery(
                    DeliveryOutcome::SupersededProduct,
                    Some(snapshot.revision),
                    Some("stale_revision"),
                    None,
                    now,
                ),
                writer_required: false,
            });
        }
        self.last_snapshot_revision = snapshot.revision;
        let revision = snapshot.revision;
        let mut envelope = make_scene(&snapshot, &block_expirations)?;
        if envelope.message.len() > SCENE_BYTE_LIMIT {
            let safety_snapshot = OverlayPresentationSnapshot {
                blocks: Vec::new(),
                speaker_divider: false,
                native_fresh_render_generations: None,
                native_fresh_render_targets: None,
                native_quiet_tail_episodes: None,
                ..snapshot
            };
            envelope = make_scene(&safety_snapshot, &HashMap::new())?;
            self.snapshot = safety_snapshot;
            self.current_scene = envelope.clone();
            self.pending_scene = Some(envelope);
            return Ok(SceneAdmission {
                receipt: self.record_delivery(
                    DeliveryOutcome::DeliveryRejected,
                    Some(revision),
                    Some("scene_payload_exhausted"),
                    None,
                    now,
                ),
                writer_required: true,
            });
        }
        self.snapshot = envelope.snapshot.clone();
        self.current_scene = envelope.clone();
        if let Some(pending) = &self.pending_scene {
            self.record_delivery(
                DeliveryOutcome::SupersededProduct,
                Some(pending.snapshot.revision),
                Some("newer_scene"),
                None,
                now,
            );
        }
        self.pending_scene = Some(envelope);
        Ok(SceneAdmission {
            receipt: self.record_delivery(
                DeliveryOutcome::Admitted,
                Some(revision),
                None,
                None,
                now,
            ),
            writer_required: true,
        })
    }

    /// Queue a control (PuriPuly `enqueue_control`): the shutdown key is
    /// terminal (evicts non-shutdown controls and is reserved one slot);
    /// other keys fail when the non-terminal capacity is exhausted.
    fn enqueue_control(&mut self, key: &str, message: String, terminal: bool) -> bool {
        if message.len() > CONTROL_BYTE_LIMIT {
            return false;
        }
        if terminal
            && !self
                .pending_controls
                .iter()
                .any(|control| control.key == key)
        {
            while self.pending_controls.len() >= CONTROL_SLOT_LIMIT {
                let Some(position) = self
                    .pending_controls
                    .iter()
                    .position(|control| control.key != SHUTDOWN_CONTROL_KEY)
                else {
                    break;
                };
                self.pending_controls.remove(position);
            }
        }
        let shutdown_pending = self
            .pending_controls
            .iter()
            .any(|control| control.key == SHUTDOWN_CONTROL_KEY);
        let nonterminal_limit = CONTROL_SLOT_LIMIT - usize::from(shutdown_pending);
        if !terminal
            && !self
                .pending_controls
                .iter()
                .any(|control| control.key == key)
            && self.pending_controls.len() >= nonterminal_limit
        {
            return false;
        }
        if let Some(position) = self
            .pending_controls
            .iter()
            .position(|control| control.key == key)
        {
            self.pending_controls.remove(position);
        }
        self.pending_controls.push_back(ControlEnvelope {
            key: key.to_string(),
            message,
        });
        true
    }

    /// Take the next control to write (PuriPuly `take_control`): shutdown
    /// first even across the startup barrier, then FIFO, gated while the
    /// startup snapshot is still owed.
    fn take_control(&mut self, epoch: u64) -> Option<ControlEnvelope> {
        if let Some(position) = self
            .pending_controls
            .iter()
            .position(|control| control.key == SHUTDOWN_CONTROL_KEY)
            && let Some(control) = self.pending_controls.remove(position)
        {
            return Some(control);
        }
        if self.startup_barrier_epoch == Some(epoch) {
            return None;
        }
        self.pending_controls.pop_front()
    }

    /// Drop the pending startup scene after a shutdown won the barrier
    /// (PuriPuly `abandon_startup_scene`).
    fn abandon_startup_scene(&mut self, cause: &'static str, now: f64) {
        self.startup_barrier_epoch = None;
        self.replay_required = false;
        if let Some(scene) = self.pending_scene.take() {
            self.record_delivery(
                DeliveryOutcome::DeliveryRejected,
                Some(scene.snapshot.revision),
                Some(cause),
                None,
                now,
            );
        }
    }

    /// Take the next scene to write (PuriPuly `take_scene_for_write`): a
    /// required replay replaces the pending slot with the current scene.
    fn take_scene_for_write(&mut self) -> Option<SceneEnvelope> {
        if self.replay_required {
            self.replay_required = false;
            self.pending_scene = None;
            return Some(self.current_scene.clone());
        }
        self.pending_scene.take()
    }

    /// Revalidate block expirations at send time (PuriPuly
    /// `revalidated_scene_message`), including the SELF-scene retry rearm.
    fn revalidated_scene_message(
        &mut self,
        envelope: &SceneEnvelope,
        now: f64,
    ) -> Result<String, OverlayProtocolError> {
        let valid_blocks: Vec<OverlayPresentationBlock> = envelope
            .snapshot
            .blocks
            .iter()
            .filter(|block| {
                envelope
                    .block_expirations
                    .get(&block.id)
                    .is_none_or(|expiration| now < *expiration)
            })
            .cloned()
            .collect();
        if valid_blocks.len() == envelope.snapshot.blocks.len() {
            return Ok(envelope.message.clone());
        }
        let visible: HashSet<&str> = valid_blocks.iter().map(|block| block.id.as_str()).collect();
        let drawable = valid_blocks.iter().any(scene_drawable);
        let targets = envelope.snapshot.native_fresh_render_targets.as_ref();
        let mut self_target = targets
            .and_then(|targets| targets.self_target.as_ref())
            .filter(|target| {
                visible.contains(target.as_str())
                    || (target.as_str() == NATIVE_SELF_SCENE_TARGET && drawable)
            })
            .cloned();
        let peer_target = targets
            .and_then(|targets| targets.peer.as_ref())
            .filter(|target| visible.contains(target.as_str()))
            .cloned();
        let episodes = envelope.snapshot.native_quiet_tail_episodes.as_ref();
        let generations = envelope.snapshot.native_fresh_render_generations.as_ref();
        let mut self_episode = episodes
            .and_then(|episodes| episodes.self_episode)
            .filter(|_| self_target.is_some());
        let mut self_generation = generations.and_then(|generations| generations.self_generation);
        let removed_self = envelope.snapshot.blocks.iter().any(|block| {
            block.channel == OverlayChannel::SelfChannel && !visible.contains(block.id.as_str())
        });
        let rearm_self = drawable && removed_self && self_generation.is_some();
        if rearm_self {
            self_target = Some(NATIVE_SELF_SCENE_TARGET.to_string());
            self_generation = Some(next_generation(self_generation));
            self_episode = Some(NativeQuietTailEpisode {
                phase: self_scene_phase(&valid_blocks),
                generation: next_generation(
                    episodes
                        .and_then(|episodes| episodes.self_episode)
                        .map(|episode| episode.generation),
                ),
            });
        }
        self.record_delivery(
            DeliveryOutcome::SendTimePruned,
            Some(envelope.snapshot.revision),
            Some(if rearm_self {
                "expired_self_scene_rearmed"
            } else {
                "expired_blocks"
            }),
            None,
            now,
        );
        let has_self_target = self_target.is_some();
        let has_peer_target = peer_target.is_some();
        let snapshot = OverlayPresentationSnapshot {
            blocks: valid_blocks,
            speaker_divider: false,
            native_fresh_render_generations: Some(NativeFreshRenderGenerations {
                self_generation: if has_self_target {
                    self_generation
                } else {
                    None
                },
                peer: generations
                    .and_then(|generations| generations.peer)
                    .filter(|_| has_peer_target),
            }),
            native_fresh_render_targets: Some(NativeFreshRenderTargets {
                self_target,
                peer: peer_target,
            }),
            native_quiet_tail_episodes: Some(NativeQuietTailEpisodes {
                self_episode,
                peer: episodes
                    .and_then(|episodes| episodes.peer)
                    .filter(|_| has_peer_target),
            }),
            ..envelope.snapshot.clone()
        };
        Ok(make_scene(&snapshot, &HashMap::new())?.message)
    }

    /// Record one delivery receipt (PuriPuly `record_delivery`), bounded to
    /// [`DELIVERY_RECEIPT_LIMIT`] drop-oldest.
    fn record_delivery(
        &mut self,
        outcome: DeliveryOutcome,
        scene_revision: Option<u64>,
        cause: Option<&'static str>,
        connection_epoch: Option<u64>,
        now: f64,
    ) -> OverlayDeliveryReceipt {
        let stage = match outcome {
            DeliveryOutcome::Written => DeliveryStage::TransportWritten,
            DeliveryOutcome::Ambiguous => DeliveryStage::AmbiguousReceipt,
            DeliveryOutcome::SupersededProduct => DeliveryStage::SupersededProduct,
            _ => DeliveryStage::DeliveryAdmitted,
        };
        let receipt = OverlayDeliveryReceipt {
            stage,
            outcome,
            scene_revision,
            connection_epoch,
            cause,
            observed_at: now,
        };
        if self.delivery_receipts.len() >= DELIVERY_RECEIPT_LIMIT {
            self.delivery_receipts.pop_front();
        }
        self.delivery_receipts.push_back(receipt.clone());
        receipt
    }
}

/// Authenticated-session health (PuriPuly `AuthenticatedSessionHealth`):
/// challenge cadence, owner-health deadline, and native-acceptance deadline.
struct SessionHealth {
    overlay_instance_id: String,
    runtime_generation: u64,
    challenge_interval: f64,
    owner_health_timeout: f64,
    acceptance_timeout: f64,
    challenges: BTreeMap<u64, f64>,
    next_challenge_id: u64,
    next_challenge_at: f64,
    owner_health_deadline: Option<f64>,
    native_acceptance_revision: Option<u64>,
    native_acceptance_deadline: Option<f64>,
    failure_reported: bool,
    token_consumed: bool,
}

impl SessionHealth {
    fn new(
        overlay_instance_id: String,
        runtime_generation: u64,
        challenge_interval: Duration,
        owner_health_timeout: Duration,
        acceptance_timeout: Duration,
    ) -> Self {
        Self {
            overlay_instance_id,
            runtime_generation,
            challenge_interval: challenge_interval.as_secs_f64(),
            owner_health_timeout: owner_health_timeout.as_secs_f64(),
            acceptance_timeout: acceptance_timeout.as_secs_f64(),
            challenges: BTreeMap::new(),
            next_challenge_id: 1,
            next_challenge_at: 0.0,
            owner_health_deadline: None,
            native_acceptance_revision: None,
            native_acceptance_deadline: None,
            failure_reported: false,
            token_consumed: false,
        }
    }

    /// Begin health tracking for a fresh authenticated session (PuriPuly
    /// `begin`): the first challenge is due immediately.
    fn begin(&mut self, now: f64) {
        self.next_challenge_at = now;
        self.owner_health_deadline = Some(now + self.owner_health_timeout);
        self.failure_reported = false;
    }

    /// Validate an `auth` payload (PuriPuly `validate_auth`, native path):
    /// token, one-time consumption, stopping state, exact v16 capability
    /// contracts, contract version, instance id, and runtime generation.
    fn validate_auth(&self, payload: &Value, session_token: &str, stopping: bool) -> bool {
        if payload.get("type").and_then(Value::as_str) != Some("auth")
            || payload.get("session_token").and_then(Value::as_str) != Some(session_token)
            || self.token_consumed
            || stopping
        {
            return false;
        }
        let Some(capabilities) = payload.get("capabilities") else {
            return false;
        };
        if capabilities.get("execution_contract")
            != Some(&json!({
                "version": OVERLAY_EXECUTION_CONTRACT_VERSION,
                "revision": OVERLAY_EXECUTION_CONTRACT_REVISION,
            }))
        {
            return false;
        }
        if capabilities.get("speaker_identity_presentation")
            != Some(&json!({
                "version": OVERLAY_SPEAKER_IDENTITY_CONTRACT_VERSION,
                "policy": OVERLAY_SPEAKER_IDENTITY_CONTRACT_POLICY,
            }))
        {
            return false;
        }
        if capabilities.get("native_presentation_retry")
            != Some(&json!({
                "version": OVERLAY_NATIVE_RETRY_CONTRACT_VERSION,
                "ownership": OVERLAY_NATIVE_RETRY_CONTRACT_OWNERSHIP,
            }))
        {
            return false;
        }
        payload.get("contract_version").and_then(Value::as_u64)
            == Some(u64::from(OVERLAY_CONTRACT_VERSION))
            && payload.get("overlay_instance_id").and_then(Value::as_str)
                == Some(self.overlay_instance_id.as_str())
            && payload.get("runtime_generation").and_then(Value::as_u64)
                == Some(self.runtime_generation)
    }

    /// Issue the next challenge when due (PuriPuly `issue_challenge_if_due`).
    fn issue_challenge_if_due(&mut self, now: f64) -> Option<Value> {
        if now < self.next_challenge_at {
            return None;
        }
        let challenge_id = self.next_challenge_id;
        self.next_challenge_id += 1;
        self.record_challenge(challenge_id, now);
        self.next_challenge_at = now + self.challenge_interval;
        Some(json!({
            "type": "health_challenge",
            "challenge_id": challenge_id,
            "overlay_instance_id": self.overlay_instance_id,
            "runtime_generation": self.runtime_generation,
        }))
    }

    /// Remember an issued challenge, bounded to the four newest (PuriPuly
    /// `record_challenge`).
    fn record_challenge(&mut self, challenge_id: u64, issued_at: f64) {
        self.challenges.insert(challenge_id, issued_at);
        while self.challenges.len() > 4 {
            let Some(oldest) = self.challenges.keys().next().copied() else {
                break;
            };
            self.challenges.remove(&oldest);
        }
    }

    /// Arm the native-acceptance deadline after a scene write (PuriPuly
    /// `record_scene_written`): the revision only rises and the first
    /// unaccepted write owns the deadline.
    fn record_scene_written(&mut self, scene_revision: u64, now: f64) {
        self.native_acceptance_revision = Some(
            self.native_acceptance_revision
                .map_or(scene_revision, |current| current.max(scene_revision)),
        );
        if self.native_acceptance_deadline.is_none() {
            self.native_acceptance_deadline = Some(now + self.acceptance_timeout);
        }
    }

    /// Report the first session-health failure (PuriPuly `failure_due`).
    fn failure_due(&mut self, now: f64) -> Option<&'static str> {
        let cause = if self
            .native_acceptance_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            Some("native_acceptance_timeout")
        } else if self
            .owner_health_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            Some("native_owner_unresponsive")
        } else {
            None
        };
        if cause.is_none() || self.failure_reported {
            return None;
        }
        self.failure_reported = true;
        cause
    }

    /// Handle one `owner_status` (PuriPuly `handle_owner_status`): identity
    /// is mandatory, a validated current challenge extends the owner-health
    /// deadline and alone can clear the acceptance deadline.
    fn handle_owner_status(&mut self, message: &Value, now: f64) -> Result<OwnerStatusEvent, ()> {
        if message.get("overlay_instance_id").and_then(Value::as_str)
            != Some(self.overlay_instance_id.as_str())
            || message.get("runtime_generation").and_then(Value::as_u64)
                != Some(self.runtime_generation)
        {
            return Err(());
        }
        let challenge_id = message.get("health_challenge_id").and_then(Value::as_u64);
        let mut valid_response = false;
        let mut issued_at = None;
        if let Some(challenge_id) = challenge_id
            && let Some(at) = self.challenges.remove(&challenge_id)
            && now <= at + self.owner_health_timeout
        {
            valid_response = true;
            self.owner_health_deadline = Some(at + self.owner_health_timeout);
            issued_at = Some(at);
            self.challenges.retain(|prior, _| *prior > challenge_id);
        }
        let applied_revision = message
            .get("latest_applied_revision")
            .and_then(Value::as_u64);
        if valid_response
            && let (Some(applied), Some(expected)) =
                (applied_revision, self.native_acceptance_revision)
            && applied >= expected
        {
            self.native_acceptance_revision = None;
            self.native_acceptance_deadline = None;
        }
        let mut event = project_owner_status(message);
        event.health_challenge_validated = valid_response;
        event.health_challenge_issued_at = if valid_response { issued_at } else { None };
        Ok(event)
    }
}

/// Project an allowlisted failure reason (PuriPuly `safe_failure_reason`).
fn safe_failure_reason(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some(reason) if NATIVE_FAILURE_REASONS.contains(&reason) => reason.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Project an optional non-negative integer at most `i64::MAX` (PuriPuly's
/// `type(value) is int and 0 <= value <= (1 << 63) - 1`).
fn project_optional_u64(message: &Value, key: &str, rejected: &mut u64) -> Option<u64> {
    match message.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().filter(|value| *value <= i64::MAX as u64) {
            Some(value) => Some(value),
            None => {
                *rejected += 1;
                None
            }
        },
    }
}

/// Project an optional boolean (PuriPuly's `value is None or type is bool`).
fn project_optional_bool(message: &Value, key: &str, rejected: &mut u64) -> Option<bool> {
    match message.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => {
            *rejected += 1;
            None
        }
    }
}

/// Project an optional allowlisted reason (PuriPuly's
/// `None if value is None else safe_failure_reason(value)`).
fn project_optional_reason(message: &Value, key: &str, rejected: &mut u64) -> Option<String> {
    match message.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => {
            let safe = safe_failure_reason(Some(value));
            if value.as_str() != Some(safe.as_str()) {
                *rejected += 1;
            }
            Some(safe)
        }
    }
}

/// Project an optional allowlisted string (PuriPuly's stage/phase checks:
/// absent stays absent, present-but-invalid is rejected).
fn project_optional_allowlisted(
    message: &Value,
    key: &str,
    allowed: &[&str],
    rejected: &mut u64,
) -> Option<String> {
    match message.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str().filter(|value| allowed.contains(value)) {
            Some(value) => Some(value.to_string()),
            None => {
                *rejected += 1;
                None
            }
        },
    }
}

/// Project one `owner_status` into bounded metadata (PuriPuly
/// `project_child_owner_status`).
fn project_owner_status(message: &Value) -> OwnerStatusEvent {
    const KNOWN_KEYS: &[&str] = &[
        "type",
        "overlay_instance_id",
        "runtime_generation",
        "health_challenge_id",
        "health_challenge_validated",
        "health_challenge_issued_at",
        "classification",
        "latest_applied_revision",
        "latest_handoff_revision",
        "current_covered_handoff",
        "confirmed_hide",
        "desired_visible",
        "observed_runtime_visible",
        "due_elapsed_ms",
        "in_flight_stage",
        "primary_failure_reason",
        "cleanup_failure_reason",
        "diagnostic_dropped",
        "reliable_delivery_failures",
        "rejected_records",
        "terminal_status_delivery",
    ];
    let mut rejected: u64 = message.as_object().map_or(0, |map| {
        map.keys()
            .filter(|key| !KNOWN_KEYS.contains(&key.as_str()))
            .count() as u64
    });
    let classification = match message.get("classification").and_then(Value::as_str) {
        Some(value) if OWNER_CLASSIFICATIONS.contains(&value) => value.to_string(),
        _ => {
            rejected += 1;
            "unknown".to_string()
        }
    };
    let in_flight_stage = match message.get("in_flight_stage") {
        None | Some(Value::Null) => None,
        Some(value) => match value
            .as_str()
            .filter(|value| PRESENTATION_STAGES.contains(value))
        {
            Some(value) => Some(value.to_string()),
            None => {
                rejected += 1;
                None
            }
        },
    };
    let base_rejected_records = project_optional_u64(message, "rejected_records", &mut rejected);
    OwnerStatusEvent {
        overlay_instance_id: message
            .get("overlay_instance_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        runtime_generation: message.get("runtime_generation").and_then(Value::as_u64),
        health_challenge_id: message.get("health_challenge_id").and_then(Value::as_u64),
        health_challenge_validated: false,
        health_challenge_issued_at: None,
        classification,
        latest_applied_revision: project_optional_u64(
            message,
            "latest_applied_revision",
            &mut rejected,
        ),
        latest_handoff_revision: project_optional_u64(
            message,
            "latest_handoff_revision",
            &mut rejected,
        ),
        current_covered_handoff: project_optional_bool(
            message,
            "current_covered_handoff",
            &mut rejected,
        ),
        confirmed_hide: project_optional_bool(message, "confirmed_hide", &mut rejected),
        desired_visible: project_optional_bool(message, "desired_visible", &mut rejected),
        observed_runtime_visible: project_optional_bool(
            message,
            "observed_runtime_visible",
            &mut rejected,
        ),
        due_elapsed_ms: project_optional_u64(message, "due_elapsed_ms", &mut rejected),
        in_flight_stage,
        primary_failure_reason: project_optional_reason(
            message,
            "primary_failure_reason",
            &mut rejected,
        ),
        cleanup_failure_reason: project_optional_reason(
            message,
            "cleanup_failure_reason",
            &mut rejected,
        ),
        diagnostic_dropped: project_optional_u64(message, "diagnostic_dropped", &mut rejected),
        reliable_delivery_failures: project_optional_u64(
            message,
            "reliable_delivery_failures",
            &mut rejected,
        ),
        rejected_records: base_rejected_records.unwrap_or(0) + rejected,
    }
}

/// Project one `startup_error`/`runtime_error` into bounded metadata
/// (PuriPuly `project_child_failure` without the desktop-only `evidence`
/// map and Python exception-class fields, which are counted as rejected).
fn project_child_failure(message: &Value, kind: ChildFailureKind) -> ChildFailureEvent {
    const KNOWN_KEYS: &[&str] = &[
        "type",
        "failure_reason",
        "primary_failure_reason",
        "cleanup_failure_reason",
        "overlay_instance_id",
        "runtime_generation",
        "exit_code",
        "errno",
        "winerror",
        "diagnostic_dropped",
        "reliable_delivery_failures",
        "rejected_records",
        "exception_class",
        "cause_class_1",
        "cause_class_2",
        "cause_class_3",
        "cause_class_4",
        "startup_phase",
        "stage",
        "cleanup_stage",
        "evidence_state",
        "evidence",
    ];
    let mut rejected: u64 = message.as_object().map_or(0, |map| {
        map.keys()
            .filter(|key| !KNOWN_KEYS.contains(&key.as_str()))
            .count() as u64
    });
    let failure_reason = safe_failure_reason(message.get("failure_reason"));
    if message.get("failure_reason").and_then(Value::as_str) != Some(failure_reason.as_str()) {
        rejected += 1;
    }
    // Signed integer fields (PuriPuly: `-(1 << 31) <= value < (1 << 63)`).
    let project_signed = |message: &Value, key: &str, rejected: &mut u64| match message.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64().filter(|value| *value >= -(1_i64 << 31)) {
            Some(value) => Some(value),
            None => {
                *rejected += 1;
                None
            }
        },
    };
    let stage_allowed: &[&str] = &[PRESENTATION_STAGES, CHILD_PHASES].concat();
    // Python exception-class fields and the desktop evidence map are not
    // projected; their presence is counted as rejected.
    for key in [
        "exception_class",
        "cause_class_1",
        "cause_class_2",
        "cause_class_3",
        "cause_class_4",
    ] {
        if message.get(key).is_some_and(|value| !value.is_null()) {
            rejected += 1;
        }
    }
    if message
        .get("evidence")
        .is_some_and(|value| !value.is_null())
    {
        rejected += 1;
    }
    let base_rejected_records = project_signed(message, "rejected_records", &mut rejected)
        .and_then(|value| u64::try_from(value).ok());
    ChildFailureEvent {
        kind,
        failure_reason,
        overlay_instance_id: message
            .get("overlay_instance_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        runtime_generation: message.get("runtime_generation").and_then(Value::as_u64),
        primary_failure_reason: project_optional_reason(
            message,
            "primary_failure_reason",
            &mut rejected,
        ),
        cleanup_failure_reason: project_optional_reason(
            message,
            "cleanup_failure_reason",
            &mut rejected,
        ),
        exit_code: project_signed(message, "exit_code", &mut rejected),
        errno: project_signed(message, "errno", &mut rejected),
        winerror: project_signed(message, "winerror", &mut rejected),
        startup_phase: project_optional_allowlisted(
            message,
            "startup_phase",
            CHILD_PHASES,
            &mut rejected,
        ),
        stage: project_optional_allowlisted(message, "stage", stage_allowed, &mut rejected),
        cleanup_stage: project_optional_allowlisted(
            message,
            "cleanup_stage",
            CLEANUP_STAGES,
            &mut rejected,
        ),
        evidence_state: project_optional_allowlisted(
            message,
            "evidence_state",
            EVIDENCE_STATES,
            &mut rejected,
        ),
        diagnostic_dropped: project_signed(message, "diagnostic_dropped", &mut rejected),
        reliable_delivery_failures: project_signed(
            message,
            "reliable_delivery_failures",
            &mut rejected,
        ),
        rejected_records: base_rejected_records.unwrap_or(0) + rejected,
    }
}

/// Serialized size of one projected event, used for the reverse-control
/// byte cap. Encoding is infallible for these metadata types; an impossible
/// failure counts as oversized so the connection is retired instead of
/// queueing an unbounded payload.
fn serialized_event_len(event: &impl Serialize) -> usize {
    serde_json::to_string(event).map_or(usize::MAX, |encoded| encoded.len())
}

/// Reverse-control coalescing keys (PuriPuly `_REVERSE_CONTROL_TYPES`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReverseControlKey {
    OwnerStatus,
    StartupError,
    RuntimeError,
    OverlayReady,
    ShutdownComplete,
    Desktop(DesktopControlKind),
}

impl ReverseControlKey {
    /// PuriPuly `_REVERSE_CONTROL_SLOT_LIMIT` equals the number of control
    /// types; the key set is closed, so the buffer can never overflow.
    const SLOT_LIMIT: usize = 10;
}

/// The bounded reverse queue (PuriPuly `_BoundedReverseMessageQueue`):
/// control types coalesce by key, diagnostics are a bounded drop-oldest
/// deque with a dropped counter.
struct ReverseBuffer {
    controls: VecDeque<(ReverseControlKey, OverlayChildEvent)>,
    diagnostics: VecDeque<OverlayChildEvent>,
    dropped_diagnostics: u64,
}

impl ReverseBuffer {
    fn new() -> Self {
        Self {
            controls: VecDeque::new(),
            diagnostics: VecDeque::new(),
            dropped_diagnostics: 0,
        }
    }

    fn put_control(&mut self, key: ReverseControlKey, event: OverlayChildEvent) {
        if let Some(position) = self
            .controls
            .iter()
            .position(|(candidate, _)| *candidate == key)
        {
            self.controls.remove(position);
        }
        debug_assert!(self.controls.len() < ReverseControlKey::SLOT_LIMIT);
        self.controls.push_back((key, event));
    }

    fn put_diagnostic(&mut self, event: OverlayChildEvent, raw_len: usize) {
        if raw_len > REVERSE_DIAGNOSTIC_BYTE_LIMIT {
            self.dropped_diagnostics += 1;
            return;
        }
        if self.diagnostics.len() >= REVERSE_DIAGNOSTIC_LIMIT {
            self.diagnostics.pop_front();
            self.dropped_diagnostics += 1;
        }
        self.diagnostics.push_back(event);
    }

    /// Drain controls first (FIFO), then diagnostics, like PuriPuly's
    /// `get_nowait`.
    fn drain(&mut self) -> Vec<OverlayChildEvent> {
        let mut drained: Vec<OverlayChildEvent> =
            self.controls.drain(..).map(|(_, event)| event).collect();
        drained.extend(self.diagnostics.drain(..));
        drained
    }

    fn clear(&mut self) {
        self.controls.clear();
        self.diagnostics.clear();
    }
}

/// Bounded bridge lifecycle diagnostics (drop-oldest with a counter).
struct BoundedDiagnostics {
    events: VecDeque<OverlayBridgeDiagnostic>,
    dropped: u64,
}

impl BoundedDiagnostics {
    fn new() -> Self {
        Self {
            events: VecDeque::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, event: OverlayBridgeDiagnostic) {
        if self.events.len() >= BRIDGE_DIAGNOSTIC_LIMIT {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back(event);
    }

    fn drain(&mut self) -> Vec<OverlayBridgeDiagnostic> {
        self.events.drain(..).collect()
    }
}

/// State shared between the handle and the bridge thread. Locks guard only
/// in-memory state and are never held across socket I/O.
struct Shared {
    mailbox: Mutex<Mailbox>,
    child_events: Mutex<ReverseBuffer>,
    diagnostics: Mutex<BoundedDiagnostics>,
    state: AtomicU8,
    authenticated: AtomicBool,
    started: Instant,
}

impl Shared {
    /// Monotonic seconds since bridge start (PuriPuly `Clock.now`).
    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
}

/// Lock a mutex, recovering from poisoning (a panicked bridge thread must
/// not wedge the handle).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The authenticated connection owned by the bridge thread.
struct ActiveConnection {
    ws: WebSocket<TcpStream>,
    epoch: u64,
}

/// A connection that has not authenticated yet: either mid-handshake
/// (driven nonblocking so a slow peer cannot stall the loop) or waiting for
/// the auth message.
struct PendingConnection {
    state: PendingState,
    deadline: Instant,
}

enum PendingState {
    /// WebSocket handshake in progress on a nonblocking socket.
    Handshaking(MidHandshake<ServerHandshake<TcpStream, NoCallback>>),
    /// Handshake done; auth reads use blocking tick timeouts.
    AwaitingAuth(WebSocket<TcpStream>),
    /// Placeholder while the state is being driven; never observed.
    Transitioning,
}

enum AuthProgress {
    /// No complete auth message yet; keep waiting.
    Tick,
    /// Valid auth: promote to the authenticated connection.
    Accepted,
    /// Invalid auth: `auth_error` was sent; close.
    Rejected,
    /// Malformed traffic or a transport error; close without `auth_error`
    /// (PuriPuly lets the handler exception close the connection).
    Dropped,
    /// The auth deadline passed; close.
    Expired,
}

enum ReadOutcome {
    /// Timeout tick or an ignorable frame.
    Tick,
    /// The child closed the connection cleanly.
    Closed,
    /// Protocol/identity/transport failure: retire the connection.
    Retire(&'static str),
}

enum ConnFate {
    Alive,
    Detached,
    Retired(&'static str),
}

/// The OpenVR v16 parent-side bridge handle. Cheap to query from any
/// thread; all blocking network I/O stays on the owned bridge thread.
pub struct OverlayBridge {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<(), OverlayBridgeError>>>,
    url: String,
    session_token: SessionToken,
    overlay_instance_id: String,
    runtime_generation: u64,
}

impl fmt::Debug for OverlayBridge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OverlayBridge")
            .field("url", &self.url)
            .field("overlay_instance_id", &self.overlay_instance_id)
            .field("runtime_generation", &self.runtime_generation)
            .field("session_token", &self.session_token)
            .finish_non_exhaustive()
    }
}

impl OverlayBridge {
    /// Bind the loopback listener, mint the session token and instance id,
    /// and spawn the owned bridge thread.
    pub fn start(config: OverlayBridgeConfig) -> Result<Self, OverlayBridgeError> {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(OverlayBridgeError::Bind)?;
        let port = listener
            .local_addr()
            .map_err(OverlayBridgeError::Bind)?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(OverlayBridgeError::Bind)?;
        let mut session_token_bytes = [0_u8; 32];
        getrandom::fill(&mut session_token_bytes).map_err(OverlayBridgeError::Random)?;
        let session_token = SessionToken::new(hex_encode(&session_token_bytes));
        let overlay_instance_id = match config.overlay_instance_id.clone() {
            Some(instance_id) => instance_id,
            None => {
                let mut instance_bytes = [0_u8; 8];
                getrandom::fill(&mut instance_bytes).map_err(OverlayBridgeError::Random)?;
                format!("overlay-{}", hex_encode(&instance_bytes))
            }
        };
        let runtime_generation = config.runtime_generation;
        let shared = Arc::new(Shared {
            mailbox: Mutex::new(
                Mailbox::new(config.initial_snapshot.clone())
                    .map_err(OverlayBridgeError::Protocol)?,
            ),
            child_events: Mutex::new(ReverseBuffer::new()),
            diagnostics: Mutex::new(BoundedDiagnostics::new()),
            state: AtomicU8::new(STATE_RUNNING),
            authenticated: AtomicBool::new(false),
            started: Instant::now(),
        });
        let worker = BridgeWorker {
            listener,
            shared: Arc::clone(&shared),
            config: config.clone(),
            session_token: session_token.clone(),
            session_health: SessionHealth::new(
                overlay_instance_id.clone(),
                runtime_generation,
                config.challenge_interval,
                config.owner_health_timeout,
                config.acceptance_timeout,
            ),
            connection_epoch: 0,
            next_heartbeat_tick: 0.0,
        };
        let thread = ThreadBuilder::new()
            .name("hex-vrc-overlay-bridge".to_string())
            .spawn(move || worker.run())
            .map_err(OverlayBridgeError::Spawn)?;
        Ok(Self {
            shared,
            thread: Some(thread),
            url: format!("ws://127.0.0.1:{port}"),
            session_token,
            overlay_instance_id,
            runtime_generation,
        })
    }

    /// The actual ephemeral loopback URL for the launch manifest.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The per-launch session token for the launch manifest. Never logged.
    pub fn session_token(&self) -> &SessionToken {
        &self.session_token
    }

    /// The overlay instance id the child must present in `auth`.
    pub fn overlay_instance_id(&self) -> &str {
        &self.overlay_instance_id
    }

    /// The runtime generation the child must present in `auth`.
    pub fn runtime_generation(&self) -> u64 {
        self.runtime_generation
    }

    /// The currently stored snapshot (PuriPuly `bridge.snapshot()`).
    pub fn snapshot(&self) -> OverlayPresentationSnapshot {
        lock(&self.shared.mailbox).snapshot.clone()
    }

    /// Monotonic seconds on the bridge clock. Block expirations passed to
    /// [`Self::replace_snapshot`] use this clock.
    pub fn now(&self) -> f64 {
        self.shared.now()
    }

    /// Delivery receipts, oldest first (PuriPuly `bridge.delivery_receipts`).
    pub fn delivery_receipts(&self) -> Vec<OverlayDeliveryReceipt> {
        lock(&self.shared.mailbox)
            .delivery_receipts
            .iter()
            .cloned()
            .collect()
    }

    /// Bytes retained by the current and pending scenes.
    pub fn retained_scene_bytes(&self) -> usize {
        lock(&self.shared.mailbox).retained_scene_bytes()
    }

    /// Drain pending child events (PuriPuly `bridge.messages`): controls
    /// first, then diagnostics.
    pub fn drain_child_events(&self) -> Vec<OverlayChildEvent> {
        lock(&self.shared.child_events).drain()
    }

    /// Drain bridge lifecycle diagnostics.
    pub fn drain_diagnostics(&self) -> Vec<OverlayBridgeDiagnostic> {
        lock(&self.shared.diagnostics).drain()
    }

    /// Child diagnostic messages dropped by the bounds (flood or oversize).
    pub fn dropped_diagnostics(&self) -> u64 {
        lock(&self.shared.child_events).dropped_diagnostics
    }

    /// Bridge lifecycle diagnostics dropped by the bound.
    pub fn dropped_bridge_diagnostics(&self) -> u64 {
        lock(&self.shared.diagnostics).dropped
    }

    /// Admit a new scene (PuriPuly `replace_snapshot`). `block_expirations`
    /// maps block ids to monotonic expiry seconds on this bridge's clock;
    /// unlisted blocks never expire at send time. Admission is synchronous
    /// and lock-only; the owned thread performs the actual write.
    pub fn replace_snapshot(
        &self,
        snapshot: OverlayPresentationSnapshot,
        block_expirations: &HashMap<String, f64>,
    ) -> Result<OverlayDeliveryReceipt, OverlayBridgeError> {
        let now = self.shared.now();
        let mut mailbox = lock(&self.shared.mailbox);
        let state = self.shared.state.load(Ordering::Relaxed);
        if state != STATE_RUNNING {
            let cause = if state == STATE_STOPPED {
                "bridge_stopped"
            } else {
                "bridge_stopping"
            };
            return Ok(mailbox.record_delivery(
                DeliveryOutcome::DeliveryRejected,
                Some(snapshot.revision),
                Some(cause),
                None,
                now,
            ));
        }
        let admission = mailbox.admit_scene(snapshot, block_expirations.clone(), now)?;
        let revision = admission.receipt.scene_revision;
        drop(mailbox);
        if admission.writer_required
            && !self.shared.authenticated.load(Ordering::Relaxed)
            && let Some(revision) = revision
        {
            self.push_diagnostic(OverlayBridgeDiagnostic::SnapshotStoredUnsent { revision });
        }
        Ok(admission.receipt)
    }

    /// Queue the terminal shutdown control (PuriPuly `broadcast_shutdown`).
    /// The enqueue is synchronous (lock-only) like PuriPuly's; the owned
    /// thread writes it on its next pass, ahead of any scene.
    pub fn broadcast_shutdown(&self) -> Result<(), OverlayBridgeError> {
        let mut mailbox = lock(&self.shared.mailbox);
        if self.shared.state.load(Ordering::Relaxed) != STATE_RUNNING {
            return Err(OverlayBridgeError::NotAcceptingControls);
        }
        if mailbox.enqueue_control(SHUTDOWN_CONTROL_KEY, SHUTDOWN_MESSAGE.to_string(), true) {
            return Ok(());
        }
        // Terminal enqueue evicts non-shutdown controls, so this is
        // unreachable in practice; PuriPuly raises here too.
        self.push_diagnostic(OverlayBridgeDiagnostic::ControlOverflow);
        Err(OverlayBridgeError::ControlCapacity)
    }

    /// Stop the bridge: the owned thread closes the connection with a
    /// bounded close, terminalizes the pending scene, drains child events,
    /// and releases the session token, then the thread is joined. Close
    /// failures are reported (PuriPuly's ExceptionGroup). Idempotent.
    pub fn stop(&mut self) -> Result<(), OverlayBridgeError> {
        if self.thread.is_none() {
            return Ok(());
        }
        {
            let _mailbox = lock(&self.shared.mailbox);
            self.shared.state.store(STATE_STOPPING, Ordering::Relaxed);
        }
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let result = thread
            .join()
            .map_err(|_| OverlayBridgeError::ThreadPanicked);
        self.shared.state.store(STATE_STOPPED, Ordering::Relaxed);
        result?
    }

    fn push_diagnostic(&self, event: OverlayBridgeDiagnostic) {
        lock(&self.shared.diagnostics).push(event);
    }
}

impl Drop for OverlayBridge {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Lowercase hex encoding (tokens and instance ids only).
fn hex_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded
}

/// The bridge thread: accept, authenticate, write, read, and shut down.
struct BridgeWorker {
    listener: TcpListener,
    shared: Arc<Shared>,
    config: OverlayBridgeConfig,
    session_token: SessionToken,
    session_health: SessionHealth,
    connection_epoch: u64,
    next_heartbeat_tick: f64,
}

impl BridgeWorker {
    fn run(mut self) -> Result<(), OverlayBridgeError> {
        let mut pending: Option<PendingConnection> = None;
        let mut active: Option<ActiveConnection> = None;
        loop {
            if self.shared.state.load(Ordering::Relaxed) != STATE_RUNNING {
                break;
            }
            if pending.is_none() {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        // The handshake is driven nonblocking so a slow peer
                        // cannot stall the loop; auth reads switch back to
                        // blocking tick timeouts.
                        let _ = stream.set_nonblocking(true);
                        pending = Some(PendingConnection {
                            state: PendingState::Handshaking(ServerHandshake::start(
                                stream,
                                NoCallback,
                                Some(websocket_config()),
                            )),
                            deadline: Instant::now() + self.config.auth_timeout,
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => {
                        log::debug!("[overlay-bridge] accept failed: {error}");
                    }
                }
            }
            if let Some(connection) = &mut pending {
                match self.service_pending(connection) {
                    AuthProgress::Tick => {}
                    AuthProgress::Accepted => {
                        if let Some(connection) = pending.take()
                            && let PendingState::AwaitingAuth(ws) = connection.state
                        {
                            active = Some(self.activate(ws));
                        }
                    }
                    AuthProgress::Rejected | AuthProgress::Dropped | AuthProgress::Expired => {
                        if let Some(connection) = pending.take() {
                            self.close_pending(connection);
                        }
                    }
                }
            }
            if active.is_some() {
                let fate = match active.as_mut() {
                    Some(connection) => self.service_active(connection),
                    None => ConnFate::Alive,
                };
                match fate {
                    ConnFate::Alive => {}
                    ConnFate::Detached => {
                        if let Some(connection) = active.take() {
                            self.detach(connection);
                        }
                    }
                    ConnFate::Retired(cause) => {
                        if let Some(connection) = active.take() {
                            self.retire(connection, cause);
                        }
                    }
                }
            }
            // Pace the loop when nothing blocked this pass: an idle bridge
            // sleeps one tick, and a nonblocking handshake (which never
            // blocks) is retried on the next tick.
            let handshaking = matches!(
                &pending,
                Some(PendingConnection {
                    state: PendingState::Handshaking(_),
                    ..
                })
            );
            if active.is_none() && (pending.is_none() || handshaking) {
                std::thread::sleep(clamped_tick(self.config.read_tick));
            }
        }
        self.shutdown(active, pending)
    }

    /// Drive one pending connection: advance the nonblocking handshake, or
    /// read and validate the auth message.
    fn service_pending(&mut self, connection: &mut PendingConnection) -> AuthProgress {
        if Instant::now() >= connection.deadline {
            return AuthProgress::Expired;
        }
        match std::mem::replace(&mut connection.state, PendingState::Transitioning) {
            PendingState::Handshaking(mid) => match mid.handshake() {
                Ok(ws) => {
                    let _ = ws.get_ref().set_nonblocking(false);
                    let _ = ws
                        .get_ref()
                        .set_read_timeout(Some(clamped_tick(self.config.read_tick)));
                    connection.state = PendingState::AwaitingAuth(ws);
                    AuthProgress::Tick
                }
                Err(HandshakeError::Interrupted(mid)) => {
                    connection.state = PendingState::Handshaking(mid);
                    AuthProgress::Tick
                }
                Err(HandshakeError::Failure(error)) => {
                    log::debug!("[overlay-bridge] websocket handshake failed: {error}");
                    AuthProgress::Dropped
                }
            },
            PendingState::AwaitingAuth(mut ws) => {
                let progress = self.read_auth(&mut ws);
                // On rejection the socket is kept so `close_pending` sends a
                // bounded close frame after the `auth_error`; a dropped
                // transport is simply released.
                if !matches!(progress, AuthProgress::Dropped) {
                    connection.state = PendingState::AwaitingAuth(ws);
                }
                progress
            }
            PendingState::Transitioning => AuthProgress::Dropped,
        }
    }

    /// Read and validate the auth message of a handshaken connection.
    fn read_auth(&mut self, ws: &mut WebSocket<TcpStream>) -> AuthProgress {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    return AuthProgress::Dropped;
                };
                if !payload.is_object() {
                    return AuthProgress::Dropped;
                }
                let stopping = self.shared.state.load(Ordering::Relaxed) != STATE_RUNNING;
                if self.session_health.validate_auth(
                    &payload,
                    self.session_token.expose(),
                    stopping,
                ) {
                    return AuthProgress::Accepted;
                }
                // PuriPuly logs a warning; the token is never logged.
                log::warn!("[overlay-bridge] rejected overlay auth request");
                self.push_diagnostic(OverlayBridgeDiagnostic::AuthRejected);
                let _ = ws
                    .get_ref()
                    .set_write_timeout(Some(self.config.control_write_timeout));
                let _ = ws.send(Message::text(AUTH_ERROR_MESSAGE));
                AuthProgress::Rejected
            }
            Ok(Message::Close(_)) => AuthProgress::Dropped,
            Ok(Message::Binary(_)) => AuthProgress::Dropped,
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => AuthProgress::Tick,
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                AuthProgress::Tick
            }
            Err(_) => AuthProgress::Dropped,
        }
    }

    /// Promote an authenticated connection (PuriPuly `_handle_connection`
    /// auth path): consume the token, arm the startup barrier, replay the
    /// current scene, and begin session health.
    fn activate(&mut self, ws: WebSocket<TcpStream>) -> ActiveConnection {
        self.connection_epoch += 1;
        let epoch = self.connection_epoch;
        self.session_health.token_consumed = true;
        let now = self.shared.now();
        let revision = {
            let mut mailbox = lock(&self.shared.mailbox);
            mailbox.startup_barrier_epoch = Some(epoch);
            mailbox.rebuild_current();
            mailbox.replay_required = true;
            mailbox.snapshot.revision
        };
        self.session_health.begin(now);
        self.shared.authenticated.store(true, Ordering::Relaxed);
        self.push_diagnostic(OverlayBridgeDiagnostic::ConnectionAuthenticated { epoch, revision });
        ActiveConnection { ws, epoch }
    }

    /// One service pass over the authenticated connection: session health,
    /// queued writes, then inbound traffic.
    fn service_active(&mut self, connection: &mut ActiveConnection) -> ConnFate {
        if let Err(cause) = self.tick_session_health() {
            return ConnFate::Retired(cause);
        }
        if let Err(cause) = self.drain_writes(connection) {
            return ConnFate::Retired(cause);
        }
        match self.read_incoming(connection) {
            ReadOutcome::Tick => ConnFate::Alive,
            ReadOutcome::Closed => ConnFate::Detached,
            ReadOutcome::Retire(cause) => ConnFate::Retired(cause),
        }
    }

    /// Session-health tick (PuriPuly `_run_heartbeat_loop`): issue due
    /// challenges and surface the first health failure as a runtime error.
    fn tick_session_health(&mut self) -> Result<(), &'static str> {
        let now = self.shared.now();
        if now < self.next_heartbeat_tick {
            return Ok(());
        }
        self.next_heartbeat_tick = now + self.config.heartbeat_tick.as_secs_f64();
        if let Some(challenge) = self.session_health.issue_challenge_if_due(now) {
            self.enqueue_control(HEALTH_CHALLENGE_CONTROL_KEY, challenge.to_string(), false)?;
        }
        if let Some(cause) = self.session_health.failure_due(now) {
            lock(&self.shared.child_events).put_control(
                ReverseControlKey::RuntimeError,
                OverlayChildEvent::RuntimeError(ChildFailureEvent::native_runtime_failure(cause)),
            );
        }
        Ok(())
    }

    /// Queue one control, requesting connection retirement on overflow
    /// (PuriPuly `_enqueue_control`).
    fn enqueue_control(
        &mut self,
        key: &str,
        message: String,
        terminal: bool,
    ) -> Result<(), &'static str> {
        if lock(&self.shared.mailbox).enqueue_control(key, message, terminal) {
            return Ok(());
        }
        self.push_diagnostic(OverlayBridgeDiagnostic::ControlOverflow);
        Err("control_overflow")
    }

    /// Drain queued controls and scenes (PuriPuly `_run_writer`), bounded
    /// per pass so reads interleave.
    fn drain_writes(&mut self, connection: &mut ActiveConnection) -> Result<(), &'static str> {
        let mut writes = 0;
        loop {
            if writes >= MAX_WRITES_PER_TICK {
                return Ok(());
            }
            if self.shared.state.load(Ordering::Relaxed) != STATE_RUNNING {
                return Ok(());
            }
            enum Work {
                Control(ControlEnvelope),
                Scene(u64, String),
                Skip,
                Done,
            }
            let work = {
                let mut mailbox = lock(&self.shared.mailbox);
                let now = self.shared.now();
                if let Some(control) = mailbox.take_control(connection.epoch) {
                    Work::Control(control)
                } else if let Some(scene) = mailbox.take_scene_for_write() {
                    if scene.snapshot.revision < mailbox.current_scene.snapshot.revision {
                        mailbox.record_delivery(
                            DeliveryOutcome::SupersededProduct,
                            Some(scene.snapshot.revision),
                            Some("newer_scene"),
                            Some(connection.epoch),
                            now,
                        );
                        if mailbox.startup_barrier_epoch == Some(connection.epoch) {
                            mailbox.replay_required = true;
                        }
                        Work::Skip
                    } else {
                        match mailbox.revalidated_scene_message(&scene, now) {
                            Ok(message) => Work::Scene(scene.snapshot.revision, message),
                            Err(_) => Work::Skip,
                        }
                    }
                } else {
                    Work::Done
                }
            };
            match work {
                Work::Done => return Ok(()),
                Work::Skip => continue,
                Work::Control(control) => {
                    writes += 1;
                    match self.write_message(
                        connection,
                        &control.message,
                        self.config.control_write_timeout,
                    ) {
                        WriteOutcome::Written => {
                            if control.key == SHUTDOWN_CONTROL_KEY {
                                let mut mailbox = lock(&self.shared.mailbox);
                                if mailbox.startup_barrier_epoch == Some(connection.epoch) {
                                    mailbox.abandon_startup_scene(
                                        "shutdown_during_startup",
                                        self.shared.now(),
                                    );
                                }
                            }
                        }
                        WriteOutcome::Failed(cause) => return Err(cause),
                    }
                }
                Work::Scene(revision, message) => {
                    writes += 1;
                    match self.write_message(connection, &message, self.config.scene_write_timeout)
                    {
                        WriteOutcome::Written => {
                            {
                                let mut mailbox = lock(&self.shared.mailbox);
                                mailbox.record_delivery(
                                    DeliveryOutcome::Written,
                                    Some(revision),
                                    None,
                                    Some(connection.epoch),
                                    self.shared.now(),
                                );
                                if mailbox.startup_barrier_epoch == Some(connection.epoch) {
                                    mailbox.startup_barrier_epoch = None;
                                }
                            }
                            self.session_health
                                .record_scene_written(revision, self.shared.now());
                        }
                        WriteOutcome::Failed(cause) => {
                            {
                                let mut mailbox = lock(&self.shared.mailbox);
                                mailbox.record_delivery(
                                    DeliveryOutcome::Ambiguous,
                                    Some(revision),
                                    Some(cause),
                                    Some(connection.epoch),
                                    self.shared.now(),
                                );
                            }
                            self.push_diagnostic(OverlayBridgeDiagnostic::SendFailure {
                                revision: Some(revision),
                                cause,
                            });
                            return Err(cause);
                        }
                    }
                }
            }
        }
    }

    /// One bounded transport write (PuriPuly `OverlayTransportExecutor.write`).
    fn write_message(
        &self,
        connection: &mut ActiveConnection,
        message: &str,
        timeout: Duration,
    ) -> WriteOutcome {
        let _ = connection.ws.get_ref().set_write_timeout(Some(timeout));
        match connection.ws.send(Message::text(message)) {
            Ok(()) => WriteOutcome::Written,
            Err(error) => WriteOutcome::Failed(write_cause(&error)),
        }
    }

    /// Read one inbound message (PuriPuly `async for raw_message`).
    fn read_incoming(&mut self, connection: &mut ActiveConnection) -> ReadOutcome {
        match connection.ws.read() {
            Ok(Message::Text(text)) => self.handle_child_message(&text),
            Ok(Message::Binary(_)) => ReadOutcome::Retire("invalid_message"),
            Ok(Message::Close(_)) => ReadOutcome::Closed,
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => ReadOutcome::Tick,
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                ReadOutcome::Tick
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                ReadOutcome::Closed
            }
            Err(tungstenite::Error::Capacity(_)) => ReadOutcome::Retire("message_too_long"),
            Err(tungstenite::Error::Protocol(_)) => ReadOutcome::Retire("protocol_error"),
            Err(tungstenite::Error::Io(_)) => ReadOutcome::Retire("io_error"),
            Err(_) => ReadOutcome::Retire("read_error"),
        }
    }

    /// Dispatch one reverse message (PuriPuly `_handle_connection` read
    /// loop): project known types into bounded events, retire on unknown
    /// types, oversized controls, and wrong identities.
    fn handle_child_message(&mut self, text: &str) -> ReadOutcome {
        if text.len() > SCENE_BYTE_LIMIT {
            return ReadOutcome::Retire("invalid_message");
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return ReadOutcome::Retire("invalid_message");
        };
        if !message.is_object() {
            return ReadOutcome::Retire("invalid_message");
        }
        let message_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        match message_type {
            "owner_status" => {
                let now = self.shared.now();
                match self.session_health.handle_owner_status(&message, now) {
                    Ok(event) => {
                        if serialized_event_len(&event) > CONTROL_BYTE_LIMIT {
                            return ReadOutcome::Retire("reverse_control_oversized");
                        }
                        lock(&self.shared.child_events).put_control(
                            ReverseControlKey::OwnerStatus,
                            OverlayChildEvent::OwnerStatus(event),
                        );
                        ReadOutcome::Tick
                    }
                    Err(()) => ReadOutcome::Retire("invalid_owner_identity"),
                }
            }
            "startup_error" | "runtime_error" => {
                let kind = if message_type == "startup_error" {
                    ChildFailureKind::Startup
                } else {
                    ChildFailureKind::Runtime
                };
                let event = project_child_failure(&message, kind);
                if serialized_event_len(&event) > CONTROL_BYTE_LIMIT {
                    return ReadOutcome::Retire("reverse_control_oversized");
                }
                let (key, event) = if kind == ChildFailureKind::Startup {
                    (
                        ReverseControlKey::StartupError,
                        OverlayChildEvent::StartupError(event),
                    )
                } else {
                    (
                        ReverseControlKey::RuntimeError,
                        OverlayChildEvent::RuntimeError(event),
                    )
                };
                lock(&self.shared.child_events).put_control(key, event);
                ReadOutcome::Tick
            }
            "overlay_ready" | "shutdown_complete" => {
                if text.len() > CONTROL_BYTE_LIMIT {
                    return ReadOutcome::Retire("reverse_control_oversized");
                }
                let identity = ChildIdentityEvent {
                    overlay_instance_id: message
                        .get("overlay_instance_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    runtime_generation: message.get("runtime_generation").and_then(Value::as_u64),
                };
                let (key, event) = if message_type == "overlay_ready" {
                    (
                        ReverseControlKey::OverlayReady,
                        OverlayChildEvent::OverlayReady(identity),
                    )
                } else {
                    (
                        ReverseControlKey::ShutdownComplete,
                        OverlayChildEvent::ShutdownComplete(identity),
                    )
                };
                lock(&self.shared.child_events).put_control(key, event);
                ReadOutcome::Tick
            }
            "desktop_first_visible"
            | "shutdown_ack"
            | "window_bounds_changed"
            | "interaction_mode_changed"
            | "reset_to_bottom_center" => {
                if text.len() > CONTROL_BYTE_LIMIT {
                    return ReadOutcome::Retire("reverse_control_oversized");
                }
                let kind = match message_type {
                    "desktop_first_visible" => DesktopControlKind::DesktopFirstVisible,
                    "shutdown_ack" => DesktopControlKind::ShutdownAck,
                    "window_bounds_changed" => DesktopControlKind::WindowBoundsChanged,
                    "interaction_mode_changed" => DesktopControlKind::InteractionModeChanged,
                    _ => DesktopControlKind::ResetToBottomCenter,
                };
                lock(&self.shared.child_events).put_control(
                    ReverseControlKey::Desktop(kind),
                    OverlayChildEvent::DesktopControl(kind),
                );
                ReadOutcome::Tick
            }
            "overlay_event" | "overlay_trace" => {
                let kind = if message_type == "overlay_event" {
                    ChildDiagnosticKind::OverlayEvent
                } else {
                    ChildDiagnosticKind::OverlayTrace
                };
                lock(&self.shared.child_events)
                    .put_diagnostic(OverlayChildEvent::Diagnostic(kind), text.len());
                ReadOutcome::Tick
            }
            _ => ReadOutcome::Retire("unknown_reverse_message_type"),
        }
    }

    /// Clean detach (PuriPuly `_handle_connection` finally path): replay on
    /// the next auth and release the one-time token.
    fn detach(&mut self, mut connection: ActiveConnection) {
        let epoch = connection.epoch;
        {
            let mut mailbox = lock(&self.shared.mailbox);
            if mailbox.startup_barrier_epoch == Some(epoch) {
                mailbox.startup_barrier_epoch = None;
            }
        }
        self.session_health.token_consumed = false;
        self.shared.authenticated.store(false, Ordering::Relaxed);
        self.push_diagnostic(OverlayBridgeDiagnostic::ConnectionDetached { epoch });
        let _ = self.bounded_close(&mut connection.ws);
    }

    /// Retire a failed connection (PuriPuly `_retire_connection`): force a
    /// replay, release the token (the aborted socket resolves immediately),
    /// and close bounded.
    fn retire(&mut self, mut connection: ActiveConnection, cause: &'static str) {
        let epoch = connection.epoch;
        {
            let mut mailbox = lock(&self.shared.mailbox);
            if mailbox.startup_barrier_epoch == Some(epoch) {
                mailbox.startup_barrier_epoch = None;
            }
            mailbox.replay_required = true;
        }
        self.session_health.token_consumed = false;
        self.shared.authenticated.store(false, Ordering::Relaxed);
        self.push_diagnostic(OverlayBridgeDiagnostic::ConnectionRetired {
            epoch: Some(epoch),
            cause,
        });
        log::debug!("[overlay-bridge] connection retired: {cause}");
        let _ = self.bounded_close(&mut connection.ws);
    }

    /// Close a pre-auth connection without any bookkeeping. A mid-handshake
    /// socket is dropped with its state machine.
    fn close_pending(&mut self, connection: PendingConnection) {
        if let PendingState::AwaitingAuth(mut ws) = connection.state {
            let _ = self.bounded_close(&mut ws);
        }
    }

    /// Bounded close (PuriPuly `_bounded_close_connection`): send the close
    /// frame with the close timeout, then abort the TCP socket. A failure is
    /// reported instead of tracked as an unresolved transport.
    fn bounded_close(&self, ws: &mut WebSocket<TcpStream>) -> Result<(), &'static str> {
        let _ = ws
            .get_ref()
            .set_write_timeout(Some(self.config.close_timeout));
        let result = ws.close(None);
        let _ = ws.get_ref().shutdown(Shutdown::Both);
        match result {
            Ok(()) => Ok(()),
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(()),
            Err(error) => Err(write_cause(&error)),
        }
    }

    /// Stop ordering (PuriPuly `_stop_owned`): close connections bounded,
    /// terminalize the pending scene, clear controls and child events, and
    /// release the token.
    fn shutdown(
        mut self,
        active: Option<ActiveConnection>,
        pending: Option<PendingConnection>,
    ) -> Result<(), OverlayBridgeError> {
        let mut failures = Vec::new();
        if let Some(mut connection) = active {
            self.shared.authenticated.store(false, Ordering::Relaxed);
            if let Err(cause) = self.bounded_close(&mut connection.ws) {
                failures.push(cause);
            }
        }
        if let Some(connection) = pending {
            self.close_pending(connection);
        }
        {
            let now = self.shared.now();
            let mut mailbox = lock(&self.shared.mailbox);
            if let Some(scene) = mailbox.pending_scene.take() {
                mailbox.record_delivery(
                    DeliveryOutcome::DeliveryRejected,
                    Some(scene.snapshot.revision),
                    Some("bridge_stopping"),
                    None,
                    now,
                );
            }
            mailbox.pending_controls.clear();
            mailbox.replay_required = false;
            mailbox.startup_barrier_epoch = None;
        }
        lock(&self.shared.child_events).clear();
        self.session_health.token_consumed = false;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(OverlayBridgeError::StopFailures(failures))
        }
    }

    fn push_diagnostic(&self, event: OverlayBridgeDiagnostic) {
        lock(&self.shared.diagnostics).push(event);
    }
}

enum WriteOutcome {
    Written,
    Failed(&'static str),
}

/// Map one tungstenite write error to a receipt/retire cause (PuriPuly uses
/// the exception type name; timeouts are always `write_timeout`).
fn write_cause(error: &tungstenite::Error) -> &'static str {
    match error {
        tungstenite::Error::Io(io_error)
            if matches!(io_error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            "write_timeout"
        }
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            "connection_closed"
        }
        tungstenite::Error::WriteBufferFull(_) => "write_buffer_full",
        tungstenite::Error::Capacity(_) => "message_too_long",
        tungstenite::Error::Protocol(_) => "protocol_error",
        tungstenite::Error::Io(_) => "io_error",
        _ => "transport_error",
    }
}

/// Clamp a configured tick away from zero (a zero socket timeout is
/// platform-defined).
fn clamped_tick(tick: Duration) -> Duration {
    tick.max(Duration::from_millis(1))
}

/// WebSocket limits matching the native child and PuriPuly's server.
fn websocket_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(SCENE_BYTE_LIMIT);
    config.max_frame_size = Some(SCENE_BYTE_LIMIT);
    config.write_buffer_size = WRITE_BUFFER_LIMIT;
    config.max_write_buffer_size = SCENE_BYTE_LIMIT + WRITE_BUFFER_LIMIT;
    config
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::net::Shutdown as TcpShutdown;
    use std::thread::sleep;

    use serde_json::json;

    use super::*;
    use crate::overlay_presenter::{
        OverlayPresenter, OverlayPresenterConfig, SelfFinalUpdate, TranslationOutcome,
    };
    use crate::overlay_protocol::OverlayBridgeCommand;

    fn test_config() -> OverlayBridgeConfig {
        OverlayBridgeConfig {
            overlay_instance_id: Some("overlay-test".to_string()),
            read_tick: Duration::from_millis(5),
            auth_timeout: Duration::from_secs(2),
            heartbeat_tick: Duration::from_millis(10),
            challenge_interval: Duration::from_millis(50),
            owner_health_timeout: Duration::from_millis(300),
            acceptance_timeout: Duration::from_millis(200),
            scene_write_timeout: Duration::from_millis(500),
            control_write_timeout: Duration::from_millis(200),
            close_timeout: Duration::from_millis(200),
            ..OverlayBridgeConfig::default()
        }
    }

    fn start(config: OverlayBridgeConfig) -> OverlayBridge {
        OverlayBridge::start(config).expect("bridge start")
    }

    fn snapshot(revision: u64) -> OverlayPresentationSnapshot {
        OverlayPresentationSnapshot {
            revision,
            ..OverlayPresentationSnapshot::default()
        }
    }

    fn snapshot_with_blocks(
        revision: u64,
        blocks: Vec<OverlayPresentationBlock>,
    ) -> OverlayPresentationSnapshot {
        OverlayPresentationSnapshot {
            revision,
            blocks,
            ..OverlayPresentationSnapshot::default()
        }
    }

    fn block(id: &str, channel: OverlayChannel, text: &str) -> OverlayPresentationBlock {
        OverlayPresentationBlock {
            id: id.to_string(),
            occupant_key: id.to_string(),
            appearance_seq: 1,
            channel,
            block_variant: OverlayBlockVariant::Finalized,
            primary_text: text.to_string(),
            secondary_text: String::new(),
            secondary_enabled: false,
            primary_language: None,
            secondary_language: None,
            update_id: None,
            origin_wall_clock_ms: None,
            session_scope: None,
            source_text_hash: None,
            source_text_len: None,
            logical_turn_key: None,
            publication_scope: None,
            publication_generation: None,
            publication_order: None,
            publication_index: None,
            speaker_style: None,
        }
    }

    fn auth_payload(bridge: &OverlayBridge) -> Value {
        json!({
            "type": "auth",
            "session_token": bridge.session_token().expose(),
            "contract_version": 16,
            "overlay_instance_id": bridge.overlay_instance_id(),
            "runtime_generation": bridge.runtime_generation(),
            "capabilities": {
                "execution_contract": {"version": 1, "revision": "r2"},
                "native_presentation_retry": {"version": 2, "ownership": "exclusive"},
                "speaker_identity_presentation": {
                    "version": 2,
                    "policy": "immutable_first_readable_style"
                }
            }
        })
    }

    fn owner_status(
        bridge: &OverlayBridge,
        challenge_id: Option<u64>,
        applied: Option<u64>,
    ) -> Value {
        let mut value = json!({
            "type": "owner_status",
            "overlay_instance_id": bridge.overlay_instance_id(),
            "runtime_generation": bridge.runtime_generation(),
        });
        if let Some(challenge_id) = challenge_id {
            value["health_challenge_id"] = json!(challenge_id);
        }
        if let Some(applied) = applied {
            value["latest_applied_revision"] = json!(applied);
        }
        value
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            sleep(Duration::from_millis(5));
        }
        condition()
    }

    struct TestClient {
        ws: WebSocket<TcpStream>,
    }

    impl TestClient {
        fn connect(bridge: &OverlayBridge) -> Self {
            Self::connect_with_recv_buffer(bridge, None)
        }

        fn connect_with_recv_buffer(bridge: &OverlayBridge, recv_buffer: Option<usize>) -> Self {
            let address = bridge.url().trim_start_matches("ws://");
            let stream = TcpStream::connect(address).expect("tcp connect");
            if let Some(size) = recv_buffer {
                socket2::SockRef::from(&stream)
                    .set_recv_buffer_size(size)
                    .expect("recv buffer");
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            stream.set_nodelay(true).expect("nodelay");
            let (ws, _response) = tungstenite::client(bridge.url(), stream).expect("handshake");
            Self { ws }
        }

        fn send_value(&mut self, value: &Value) {
            self.ws
                .send(Message::text(value.to_string()))
                .expect("send");
        }

        fn send_auth(&mut self, bridge: &OverlayBridge) {
            self.send_value(&auth_payload(bridge));
        }

        fn recv_value(&mut self) -> Value {
            match self.ws.read().expect("read") {
                Message::Text(text) => serde_json::from_str(&text).expect("json"),
                other => panic!("expected text message, got {other:?}"),
            }
        }

        /// Read until the next snapshot message (challenges interleave).
        fn recv_snapshot(&mut self) -> Value {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let message = self.recv_value();
                if message["type"] == "snapshot" {
                    return message;
                }
                assert!(Instant::now() < deadline, "no snapshot arrived");
            }
        }

        /// Read until the next health challenge and return its id.
        fn recv_challenge(&mut self) -> u64 {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let message = self.recv_value();
                if message["type"] == "health_challenge" {
                    return message["challenge_id"].as_u64().expect("challenge id");
                }
                assert!(Instant::now() < deadline, "no health challenge arrived");
            }
        }

        /// Read with a timeout; `None` when nothing arrived in time.
        fn recv_within(&mut self, timeout: Duration) -> Option<Value> {
            self.ws
                .get_ref()
                .set_read_timeout(Some(timeout))
                .expect("read timeout");
            let result = match self.ws.read() {
                Ok(Message::Text(text)) => Some(serde_json::from_str(&text).expect("json")),
                Ok(other) => panic!("expected text message, got {other:?}"),
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    None
                }
                Err(error) => panic!("read failed: {error}"),
            };
            self.ws
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            result
        }

        /// Assert the bridge closes the connection (close frame, EOF, or
        /// reset) within a generous deadline.
        fn expect_closed(&mut self) {
            self.ws
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(500)))
                .expect("read timeout");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.ws.read() {
                    Ok(Message::Close(_)) => return,
                    Err(
                        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                    ) => return,
                    Err(tungstenite::Error::Io(error))
                        if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        assert!(Instant::now() < deadline, "connection did not close");
                    }
                    Err(_) => return,
                    Ok(_) => {}
                }
            }
        }

        fn close_cleanly(mut self) {
            let _ = self.ws.close(None);
        }
    }

    fn retired_causes(bridge: &OverlayBridge) -> Vec<&'static str> {
        bridge
            .drain_diagnostics()
            .iter()
            .filter_map(|event| match event {
                OverlayBridgeDiagnostic::ConnectionRetired { cause, .. } => Some(*cause),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn valid_auth_receives_the_initial_snapshot_then_a_health_challenge() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);

        // The startup barrier replays the current scene before any control.
        let first = client.recv_value();
        assert_eq!(first["type"], "snapshot");
        assert_eq!(first["payload"]["revision"], 0);
        assert_eq!(first["payload"]["blocks"], json!([]));

        // Challenges follow the snapshot and match the typed command shape.
        let challenge_id = client.recv_challenge();
        assert!(challenge_id >= 1);
        let expected = serde_json::to_value(OverlayBridgeCommand::HealthChallenge {
            challenge_id,
            overlay_instance_id: bridge.overlay_instance_id().to_string(),
            runtime_generation: bridge.runtime_generation(),
        })
        .expect("encode");
        assert_eq!(expected["type"], "health_challenge");
        assert_eq!(expected["overlay_instance_id"], "overlay-test");
        assert_eq!(expected["runtime_generation"], 1);
        bridge.stop().expect("stop");
    }

    #[test]
    fn wrong_token_is_rejected_without_consuming_the_token() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        let mut bad = auth_payload(&bridge);
        bad["session_token"] = json!("wrong-token");
        client.send_value(&bad);
        assert_eq!(client.recv_value(), json!({"type": "auth_error"}));
        client.expect_closed();

        // The failed attempt did not consume the one-time token.
        let mut good = TestClient::connect(&bridge);
        good.send_auth(&bridge);
        assert_eq!(good.recv_value()["type"], "snapshot");
        bridge.stop().expect("stop");
    }

    #[test]
    fn token_reuse_is_rejected_while_connected_and_allowed_after_detach() {
        let mut bridge = start(test_config());
        let mut first = TestClient::connect(&bridge);
        first.send_auth(&bridge);
        first.recv_snapshot();

        // A second connection with the same token is rejected while the
        // first is authenticated (one authenticated connection).
        let mut second = TestClient::connect(&bridge);
        second.send_auth(&bridge);
        assert_eq!(second.recv_value(), json!({"type": "auth_error"}));
        second.expect_closed();

        // After the connection ends the token is released again. A client
        // closing with unread challenges in its receive buffer may RST
        // instead of finishing the close handshake, so either a clean
        // detach or a retirement is acceptable; both release the token.
        first.close_cleanly();
        assert!(wait_until(Duration::from_secs(5), || {
            bridge.drain_diagnostics().iter().any(|event| {
                matches!(
                    event,
                    OverlayBridgeDiagnostic::ConnectionDetached { .. }
                        | OverlayBridgeDiagnostic::ConnectionRetired { .. }
                )
            })
        }));
        let mut third = TestClient::connect(&bridge);
        third.send_auth(&bridge);
        assert_eq!(third.recv_value()["type"], "snapshot");
        bridge.stop().expect("stop");
    }

    #[test]
    fn unmatched_contracts_capabilities_and_identity_are_rejected() {
        let mut bridge = start(test_config());
        type Mutation = Box<dyn Fn(&mut Value)>;
        let mutations: Vec<Mutation> = vec![
            Box::new(|auth| auth["contract_version"] = json!(15)),
            Box::new(|auth| auth["contract_version"] = json!(17)),
            Box::new(|auth| {
                auth["capabilities"]["native_presentation_retry"] =
                    json!({"version": 1, "ownership": "exclusive"})
            }),
            Box::new(|auth| {
                auth["capabilities"]["native_presentation_retry"] =
                    json!({"version": 2, "ownership": "shared"})
            }),
            Box::new(|auth| {
                auth["capabilities"]["native_presentation_retry"] =
                    json!({"version": 2, "ownership": "exclusive", "extension": true})
            }),
            Box::new(|auth| {
                auth["capabilities"]["execution_contract"] = json!({"version": 1, "revision": "r1"})
            }),
            Box::new(|auth| {
                auth["capabilities"]["speaker_identity_presentation"] =
                    json!({"version": 2, "policy": "mutable"})
            }),
            Box::new(|auth| auth["overlay_instance_id"] = json!("overlay-other")),
            Box::new(|auth| auth["runtime_generation"] = json!(2)),
            Box::new(|auth| {
                auth.as_object_mut().expect("object").remove("capabilities");
            }),
        ];
        for mutate in mutations {
            let mut client = TestClient::connect(&bridge);
            let mut auth = auth_payload(&bridge);
            mutate(&mut auth);
            client.send_value(&auth);
            assert_eq!(client.recv_value(), json!({"type": "auth_error"}));
            client.expect_closed();
        }
        // None of the rejections consumed the token.
        let mut good = TestClient::connect(&bridge);
        good.send_auth(&bridge);
        assert_eq!(good.recv_value()["type"], "snapshot");
        bridge.stop().expect("stop");
    }

    #[test]
    fn stale_revisions_are_rejected_without_sending() {
        let mut config = test_config();
        config.initial_snapshot = snapshot(2);
        let mut bridge = start(config);
        let receipt = bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("receipt");
        assert_eq!(receipt.outcome, DeliveryOutcome::SupersededProduct);
        assert_eq!(receipt.stage, DeliveryStage::SupersededProduct);
        assert_eq!(receipt.cause, Some("stale_revision"));
        assert_eq!(bridge.snapshot().revision, 2);

        // A connected child never sees the stale revision.
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        let replay = client.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 2);
        bridge.stop().expect("stop");
    }

    #[test]
    fn pending_scenes_coalesce_and_reconnect_replays_the_latest() {
        let mut bridge = start(test_config());
        bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("admit 1");
        bridge
            .replace_snapshot(snapshot(2), &HashMap::new())
            .expect("admit 2");
        let receipts = bridge.delivery_receipts();
        assert!(receipts.iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::SupersededProduct
                && receipt.cause == Some("newer_scene")
                && receipt.scene_revision == Some(1)
        }));

        // Only the latest scene is replayed to a new child.
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        let replay = client.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 2);
        client.close_cleanly();
        assert!(wait_until(Duration::from_secs(5), || {
            bridge.drain_diagnostics().iter().any(|event| {
                matches!(
                    event,
                    OverlayBridgeDiagnostic::ConnectionDetached { .. }
                        | OverlayBridgeDiagnostic::ConnectionRetired { .. }
                )
            })
        }));

        // A scene admitted while disconnected is stored and replayed.
        bridge
            .replace_snapshot(snapshot(3), &HashMap::new())
            .expect("admit 3");
        let mut reconnected = TestClient::connect(&bridge);
        reconnected.send_auth(&bridge);
        let replay = reconnected.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 3);
        bridge.stop().expect("stop");
    }

    #[test]
    fn send_time_pruning_drops_expired_blocks_on_the_wire() {
        let mut bridge = start(test_config());
        let expiration = bridge.now() + 0.3;
        let mut expirations = HashMap::new();
        expirations.insert("peer:0:1".to_string(), expiration);
        bridge
            .replace_snapshot(
                snapshot_with_blocks(
                    1,
                    vec![block("peer:0:1", OverlayChannel::Peer, "ephemeral")],
                ),
                &expirations,
            )
            .expect("admit");
        // Authenticate after the block expired: the replay is pruned.
        sleep(Duration::from_millis(500));
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        let replay = client.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 1);
        assert_eq!(replay["payload"]["blocks"], json!([]));
        assert!(bridge.delivery_receipts().iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::SendTimePruned
                && receipt.cause == Some("expired_blocks")
                && receipt.scene_revision == Some(1)
        }));
        bridge.stop().expect("stop");
    }

    #[test]
    fn oversized_scene_is_replaced_by_the_safety_snapshot() {
        let mut bridge = start(test_config());
        let huge = snapshot_with_blocks(
            1,
            vec![block(
                "peer:0:1",
                OverlayChannel::Peer,
                &"x".repeat(SCENE_BYTE_LIMIT + 1024),
            )],
        );
        let receipt = bridge
            .replace_snapshot(huge, &HashMap::new())
            .expect("receipt");
        assert_eq!(receipt.outcome, DeliveryOutcome::DeliveryRejected);
        assert_eq!(receipt.cause, Some("scene_payload_exhausted"));
        assert_eq!(receipt.scene_revision, Some(1));
        // The stored scene is the empty safety snapshot at the same revision.
        assert_eq!(bridge.snapshot().revision, 1);
        assert!(bridge.snapshot().blocks.is_empty());

        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        let replay = client.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 1);
        assert_eq!(replay["payload"]["blocks"], json!([]));
        bridge.stop().expect("stop");
    }

    #[test]
    fn unresponsive_writer_times_out_and_retires_the_connection() {
        let mut config = test_config();
        config.scene_write_timeout = Duration::from_millis(300);
        let mut bridge = start(config);
        let mut client = TestClient::connect_with_recv_buffer(&bridge, Some(4096));
        client.send_auth(&bridge);
        client.recv_snapshot();
        // The child stops reading; large scenes back up the transport.
        for revision in 1..=64u64 {
            let huge = snapshot_with_blocks(
                revision,
                vec![block(
                    &format!("peer:0:{revision}"),
                    OverlayChannel::Peer,
                    &"x".repeat(900_000),
                )],
            );
            bridge
                .replace_snapshot(huge, &HashMap::new())
                .expect("admit");
        }
        assert!(
            wait_until(Duration::from_secs(10), || {
                bridge.delivery_receipts().iter().any(|receipt| {
                    receipt.outcome == DeliveryOutcome::Ambiguous
                        && receipt.cause == Some("write_timeout")
                })
            }),
            "receipts: {:?}",
            bridge.delivery_receipts()
        );
        assert!(wait_until(Duration::from_secs(5), || {
            !retired_causes(&bridge).is_empty()
        }));
        // The token is released: a reconnecting child authenticates again.
        let mut reconnected = TestClient::connect(&bridge);
        reconnected.send_auth(&bridge);
        assert_eq!(reconnected.recv_value()["type"], "snapshot");
        bridge.stop().expect("stop");
    }

    #[test]
    fn unknown_message_type_retires_the_connection() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        client.send_value(&json!({
            "type": "validity_challenge",
            "challenge_id": 11,
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1
        }));
        assert!(wait_until(Duration::from_secs(5), || {
            retired_causes(&bridge).contains(&"unknown_reverse_message_type")
        }));
        client.expect_closed();
        bridge.stop().expect("stop");
    }

    #[test]
    fn wrong_owner_identity_retires_the_connection() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        client.send_value(&json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-other",
            "runtime_generation": 1
        }));
        assert!(wait_until(Duration::from_secs(5), || {
            retired_causes(&bridge).contains(&"invalid_owner_identity")
        }));
        client.expect_closed();

        let mut second = TestClient::connect(&bridge);
        second.send_auth(&bridge);
        second.recv_snapshot();
        second.send_value(&json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 99
        }));
        assert!(wait_until(Duration::from_secs(5), || {
            retired_causes(&bridge).contains(&"invalid_owner_identity")
        }));
        second.expect_closed();
        bridge.stop().expect("stop");
    }

    #[test]
    fn validated_owner_status_extends_health_and_clears_acceptance() {
        let mut config = test_config();
        config.owner_health_timeout = Duration::from_millis(500);
        config.acceptance_timeout = Duration::from_secs(2);
        let mut bridge = start(config);
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("admit");
        client.recv_snapshot();

        // Answer challenges with the applied revision: both deadlines stay
        // clear while responses keep arriving.
        for _ in 0..6 {
            let challenge_id = client.recv_challenge();
            client.send_value(&owner_status(&bridge, Some(challenge_id), Some(1)));
        }
        let events = bridge.drain_child_events();
        assert!(events.iter().any(|event| {
            matches!(event, OverlayChildEvent::OwnerStatus(status) if status.health_challenge_validated)
        }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, OverlayChildEvent::RuntimeError(_)))
        );

        // Stop answering: the owner-health deadline lapses once.
        assert!(wait_until(Duration::from_secs(5), || {
            bridge.drain_child_events().iter().any(|event| {
                matches!(
                    event,
                    OverlayChildEvent::RuntimeError(failure)
                        if failure.failure_reason == "native_owner_unresponsive"
                )
            })
        }));
        bridge.stop().expect("stop");
    }

    #[test]
    fn unanswered_challenges_raise_native_owner_unresponsive() {
        let mut config = test_config();
        // Let the owner-health deadline lapse before the acceptance
        // deadline (armed by the initial snapshot write) so the
        // owner-unresponsive failure is the one that fires.
        config.owner_health_timeout = Duration::from_millis(200);
        config.acceptance_timeout = Duration::from_secs(2);
        let mut bridge = start(config);
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        // Never answer a challenge.
        assert!(wait_until(Duration::from_secs(5), || {
            bridge.drain_child_events().iter().any(|event| {
                matches!(
                    event,
                    OverlayChildEvent::RuntimeError(failure)
                        if failure.kind == ChildFailureKind::Runtime
                            && failure.failure_reason == "native_owner_unresponsive"
                )
            })
        }));
        bridge.stop().expect("stop");
    }

    #[test]
    fn unaccepted_scenes_raise_native_acceptance_timeout() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        // Answer every challenge with a valid id but never report the
        // written revision as applied: owner health stays alive while the
        // acceptance deadline lapses.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut timed_out = false;
        while Instant::now() < deadline && !timed_out {
            let challenge_id = client.recv_challenge();
            client.send_value(&owner_status(&bridge, Some(challenge_id), None));
            timed_out = bridge.drain_child_events().iter().any(|event| {
                matches!(
                    event,
                    OverlayChildEvent::RuntimeError(failure)
                        if failure.failure_reason == "native_acceptance_timeout"
                )
            });
        }
        assert!(timed_out, "native_acceptance_timeout never arrived");
        bridge.stop().expect("stop");
    }

    #[test]
    fn diagnostic_flood_is_bounded_and_lifecycle_controls_survive() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        client.recv_snapshot();
        for sequence in 0..200 {
            client.send_value(&json!({"type": "overlay_event", "sequence": sequence}));
        }
        client.send_value(&json!({
            "type": "startup_error",
            "failure_reason": "renderer_init_failed"
        }));
        client.send_value(&json!({
            "type": "shutdown_complete",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1
        }));
        // Accumulate across polls: draining is destructive, so a control
        // that arrives after an early poll must not be lost.
        let mut startup_seen = false;
        let mut complete_seen = false;
        let mut diagnostic_stubs = 0_usize;
        assert!(wait_until(Duration::from_secs(5), || {
            let mut drained_diagnostics = 0;
            for event in bridge.drain_child_events() {
                match event {
                    OverlayChildEvent::StartupError(_) => startup_seen = true,
                    OverlayChildEvent::ShutdownComplete(_) => complete_seen = true,
                    OverlayChildEvent::Diagnostic(_) => drained_diagnostics += 1,
                    _ => {}
                }
            }
            // Draining is destructive, so summing across polls measures
            // delivery timing rather than the buffer bound. The meaningful
            // invariant is the largest single drain, not the total.
            diagnostic_stubs = diagnostic_stubs.max(drained_diagnostics);
            startup_seen && complete_seen
        }));
        // The flood is bounded: at most the diagnostic cap is retained and
        // the overflow is counted.
        assert!(diagnostic_stubs <= REVERSE_DIAGNOSTIC_LIMIT);
        assert!(bridge.dropped_diagnostics() > 0);
        bridge.stop().expect("stop");
    }

    #[test]
    fn reverse_buffer_drains_controls_before_diagnostics() {
        let mut buffer = ReverseBuffer::new();
        buffer.put_diagnostic(
            OverlayChildEvent::Diagnostic(ChildDiagnosticKind::OverlayEvent),
            10,
        );
        buffer.put_control(
            ReverseControlKey::StartupError,
            OverlayChildEvent::StartupError(ChildFailureEvent::native_runtime_failure(
                "gpu_stalled",
            )),
        );
        buffer.put_control(
            ReverseControlKey::ShutdownComplete,
            OverlayChildEvent::ShutdownComplete(ChildIdentityEvent::default()),
        );
        let drained = buffer.drain();
        assert!(matches!(drained[0], OverlayChildEvent::StartupError(_)));
        assert!(matches!(drained[1], OverlayChildEvent::ShutdownComplete(_)));
        assert!(matches!(drained[2], OverlayChildEvent::Diagnostic(_)));
        // Coalescing keeps only the latest control of one type.
        buffer.put_control(
            ReverseControlKey::OwnerStatus,
            OverlayChildEvent::OwnerStatus(OwnerStatusEvent::default()),
        );
        buffer.put_control(
            ReverseControlKey::OwnerStatus,
            OverlayChildEvent::OwnerStatus(OwnerStatusEvent {
                classification: "due".to_string(),
                ..OwnerStatusEvent::default()
            }),
        );
        let drained = buffer.drain();
        assert_eq!(drained.len(), 1);
        assert!(
            matches!(drained[0], OverlayChildEvent::OwnerStatus(ref status) if status.classification == "due")
        );
    }

    #[test]
    fn shutdown_before_auth_wins_the_startup_barrier() {
        let mut bridge = start(test_config());
        bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("admit");
        // The shutdown control is queued synchronously, before any child
        // connects, so it wins the startup barrier deterministically.
        bridge.broadcast_shutdown().expect("shutdown");

        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        let first = client.recv_value();
        assert_eq!(first["type"], "shutdown");
        // The pending startup scene is abandoned, never published.
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Some(message) = client.recv_within(Duration::from_millis(50)) {
                assert_ne!(message["type"], "snapshot", "startup scene leaked");
            }
        }
        assert!(bridge.delivery_receipts().iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::DeliveryRejected
                && receipt.cause == Some("shutdown_during_startup")
                && receipt.scene_revision == Some(1)
        }));
        assert_eq!(bridge.snapshot().revision, 1);
        bridge.stop().expect("stop");
    }

    #[test]
    fn stop_terminalizes_the_pending_scene_and_rejects_new_admissions() {
        let mut bridge = start(test_config());
        let admitted = bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("admit");
        assert_eq!(admitted.outcome, DeliveryOutcome::Admitted);
        bridge.stop().expect("stop");
        assert!(bridge.delivery_receipts().iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::DeliveryRejected
                && receipt.cause == Some("bridge_stopping")
                && receipt.scene_revision == Some(1)
        }));
        let stopped = bridge
            .replace_snapshot(snapshot(2), &HashMap::new())
            .expect("receipt");
        assert_eq!(stopped.outcome, DeliveryOutcome::DeliveryRejected);
        assert_eq!(stopped.cause, Some("bridge_stopped"));
        assert!(matches!(
            bridge.broadcast_shutdown(),
            Err(OverlayBridgeError::NotAcceptingControls)
        ));
        // Stop is idempotent and child events were drained.
        bridge.stop().expect("second stop");
        assert!(bridge.drain_child_events().is_empty());
    }

    #[test]
    fn abrupt_disconnect_replays_the_current_scene_on_reconnect() {
        let mut bridge = start(test_config());
        let mut client = TestClient::connect(&bridge);
        client.send_auth(&bridge);
        assert_eq!(client.recv_snapshot()["payload"]["revision"], 0);
        bridge
            .replace_snapshot(snapshot(1), &HashMap::new())
            .expect("admit");
        assert_eq!(client.recv_snapshot()["payload"]["revision"], 1);
        assert!(bridge.delivery_receipts().iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::Written && receipt.scene_revision == Some(1)
        }));

        // Hard-drop the socket without a close frame.
        client
            .ws
            .get_ref()
            .shutdown(TcpShutdown::Both)
            .expect("shutdown");
        drop(client);
        assert!(wait_until(Duration::from_secs(5), || {
            bridge.drain_diagnostics().iter().any(|event| {
                matches!(
                    event,
                    OverlayBridgeDiagnostic::ConnectionDetached { .. }
                        | OverlayBridgeDiagnostic::ConnectionRetired { .. }
                )
            })
        }));

        let mut reconnected = TestClient::connect(&bridge);
        reconnected.send_auth(&bridge);
        let replay = reconnected.recv_snapshot();
        assert_eq!(replay["payload"]["revision"], 1);
        bridge.stop().expect("stop");
    }

    #[test]
    fn pre_auth_connections_are_retired_after_the_auth_timeout() {
        let mut config = test_config();
        config.auth_timeout = Duration::from_millis(300);
        let mut bridge = start(config);
        let mut client = TestClient::connect(&bridge);
        // Never send auth; the bridge retires the connection.
        client.expect_closed();
        bridge.stop().expect("stop");
    }

    #[test]
    fn static_control_messages_match_the_typed_commands() {
        assert_eq!(
            SHUTDOWN_MESSAGE,
            serde_json::to_string(&OverlayBridgeCommand::Shutdown).expect("encode")
        );
        assert_eq!(
            AUTH_ERROR_MESSAGE,
            serde_json::to_string(&OverlayBridgeCommand::AuthError).expect("encode")
        );
    }

    #[test]
    fn debug_output_never_discloses_secrets_or_transcript_text() {
        let mut config = test_config();
        config.initial_snapshot = snapshot_with_blocks(
            1,
            vec![block(
                "self:1",
                OverlayChannel::SelfChannel,
                "secret transcript",
            )],
        );
        let config_debug = format!("{config:?}");
        assert!(
            !config_debug.contains("secret transcript"),
            "{config_debug}"
        );
        let mut bridge = start(config);
        let debug = format!("{bridge:?}");
        assert!(!debug.contains(bridge.session_token().expose()), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        bridge.stop().expect("stop");
    }

    // -- Mailbox unit tests (explicit clocks, no sockets) --

    fn mailbox() -> Mailbox {
        Mailbox::new(OverlayPresentationSnapshot::default()).expect("mailbox")
    }

    #[test]
    fn mailbox_rejects_stale_revisions_and_coalesces_pending() {
        let mut mailbox = mailbox();
        let admitted = mailbox
            .admit_scene(snapshot(1), HashMap::new(), 10.0)
            .expect("admit");
        assert_eq!(admitted.receipt.outcome, DeliveryOutcome::Admitted);
        assert!(admitted.writer_required);

        let stale = mailbox
            .admit_scene(snapshot(1), HashMap::new(), 10.0)
            .expect("stale");
        assert_eq!(stale.receipt.outcome, DeliveryOutcome::SupersededProduct);
        assert_eq!(stale.receipt.cause, Some("stale_revision"));
        assert!(!stale.writer_required);

        let superseding = mailbox
            .admit_scene(snapshot(2), HashMap::new(), 10.0)
            .expect("supersede");
        assert_eq!(superseding.receipt.outcome, DeliveryOutcome::Admitted);
        assert!(mailbox.delivery_receipts.iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::SupersededProduct
                && receipt.cause == Some("newer_scene")
                && receipt.scene_revision == Some(1)
        }));
        let taken = mailbox.take_scene_for_write().expect("scene");
        assert_eq!(taken.snapshot.revision, 2);
        assert!(mailbox.take_scene_for_write().is_none());
    }

    #[test]
    fn mailbox_oversized_scene_falls_back_to_the_safety_snapshot() {
        let mut mailbox = mailbox();
        let huge = snapshot_with_blocks(
            1,
            vec![block(
                "peer:0:1",
                OverlayChannel::Peer,
                &"x".repeat(SCENE_BYTE_LIMIT + 1024),
            )],
        );
        let admission = mailbox
            .admit_scene(huge, HashMap::new(), 10.0)
            .expect("admit");
        assert_eq!(admission.receipt.outcome, DeliveryOutcome::DeliveryRejected);
        assert_eq!(admission.receipt.cause, Some("scene_payload_exhausted"));
        assert!(admission.writer_required);
        assert_eq!(mailbox.snapshot.revision, 1);
        assert!(mailbox.snapshot.blocks.is_empty());
        let taken = mailbox.take_scene_for_write().expect("safety scene");
        assert_eq!(taken.snapshot.revision, 1);
        assert!(taken.snapshot.blocks.is_empty());
        assert!(taken.message.len() < SCENE_BYTE_LIMIT);
    }

    #[test]
    fn control_slots_reserve_shutdown_and_bound_overflow() {
        let mut mailbox = mailbox();
        for index in 0..CONTROL_SLOT_LIMIT {
            assert!(mailbox.enqueue_control(&format!("control-{index}"), "{}".to_string(), false));
        }
        // The terminal shutdown evicts the oldest non-shutdown control.
        assert!(mailbox.enqueue_control(SHUTDOWN_CONTROL_KEY, SHUTDOWN_MESSAGE.to_string(), true));
        assert_eq!(mailbox.pending_controls.len(), CONTROL_SLOT_LIMIT);
        assert!(
            mailbox
                .pending_controls
                .iter()
                .any(|control| control.key == SHUTDOWN_CONTROL_KEY)
        );
        // Non-terminal controls no longer fit beside the reserved shutdown.
        assert!(!mailbox.enqueue_control("one-too-many", "{}".to_string(), false));
        // Shutdown is taken first; the rest drains FIFO.
        let first = mailbox.take_control(1).expect("shutdown");
        assert_eq!(first.key, SHUTDOWN_CONTROL_KEY);
        let second = mailbox.take_control(1).expect("control");
        assert_eq!(second.key, "control-1");
    }

    #[test]
    fn take_control_gates_on_the_startup_barrier_except_shutdown() {
        let mut mailbox = mailbox();
        assert!(mailbox.enqueue_control("health_challenge", "{}".to_string(), false));
        mailbox.startup_barrier_epoch = Some(7);
        assert!(mailbox.take_control(7).is_none());
        // Other epochs are not gated.
        let control = mailbox.take_control(8).expect("control");
        assert_eq!(control.key, "health_challenge");

        assert!(mailbox.enqueue_control("health_challenge", "{}".to_string(), false));
        assert!(mailbox.enqueue_control(SHUTDOWN_CONTROL_KEY, SHUTDOWN_MESSAGE.to_string(), true));
        let shutdown = mailbox.take_control(7).expect("shutdown");
        assert_eq!(shutdown.key, SHUTDOWN_CONTROL_KEY);
    }

    #[test]
    fn replay_replaces_the_pending_scene_with_the_current_one() {
        let mut mailbox = mailbox();
        mailbox
            .admit_scene(snapshot(1), HashMap::new(), 10.0)
            .expect("admit");
        mailbox.replay_required = true;
        let replayed = mailbox.take_scene_for_write().expect("replay");
        assert_eq!(replayed.snapshot.revision, 1);
        assert!(!mailbox.replay_required);
        assert!(mailbox.pending_scene.is_none());
    }

    #[test]
    fn revalidated_scene_message_passes_through_without_expirations() {
        let mut mailbox = mailbox();
        let envelope = make_scene(
            &snapshot_with_blocks(3, vec![block("peer:0:1", OverlayChannel::Peer, "kept")]),
            &HashMap::new(),
        )
        .expect("scene");
        let message = mailbox
            .revalidated_scene_message(&envelope, 10.0)
            .expect("message");
        assert_eq!(message, envelope.message);
        assert!(mailbox.delivery_receipts.is_empty());
    }

    #[test]
    fn revalidated_scene_message_prunes_expired_blocks() {
        let mut mailbox = mailbox();
        let mut expirations = HashMap::new();
        expirations.insert("peer:0:1".to_string(), 5.0);
        let envelope = make_scene(
            &snapshot_with_blocks(
                3,
                vec![
                    block("peer:0:1", OverlayChannel::Peer, "expired"),
                    block("peer:0:2", OverlayChannel::Peer, "kept"),
                ],
            ),
            &expirations,
        )
        .expect("scene");
        let message = mailbox
            .revalidated_scene_message(&envelope, 10.0)
            .expect("message");
        let parsed: Value = serde_json::from_str(&message).expect("json");
        assert_eq!(parsed["payload"]["revision"], 3);
        assert_eq!(
            parsed["payload"]["blocks"]
                .as_array()
                .expect("blocks")
                .len(),
            1
        );
        assert_eq!(parsed["payload"]["blocks"][0]["id"], "peer:0:2");
        assert!(mailbox.delivery_receipts.iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::SendTimePruned
                && receipt.cause == Some("expired_blocks")
                && receipt.scene_revision == Some(3)
        }));
    }

    #[test]
    fn revalidated_scene_message_rearms_the_self_scene_retry() {
        let mut mailbox = mailbox();
        let mut self_block = block("self:1", OverlayChannel::SelfChannel, "live self");
        self_block.block_variant = OverlayBlockVariant::ActiveSelf;
        let snapshot = OverlayPresentationSnapshot {
            revision: 7,
            blocks: vec![
                self_block,
                block("peer:0:2", OverlayChannel::Peer, "peer text"),
            ],
            native_fresh_render_generations: Some(NativeFreshRenderGenerations {
                self_generation: Some(3),
                peer: None,
            }),
            native_fresh_render_targets: Some(NativeFreshRenderTargets {
                self_target: Some("self:1".to_string()),
                peer: None,
            }),
            native_quiet_tail_episodes: Some(NativeQuietTailEpisodes {
                self_episode: Some(NativeQuietTailEpisode {
                    phase: NativeQuietTailPhase::Stream,
                    generation: 1,
                }),
                peer: None,
            }),
            ..OverlayPresentationSnapshot::default()
        };
        let mut expirations = HashMap::new();
        expirations.insert("self:1".to_string(), 5.0);
        let envelope = make_scene(&snapshot, &expirations).expect("scene");
        let message = mailbox
            .revalidated_scene_message(&envelope, 10.0)
            .expect("message");
        let parsed: Value = serde_json::from_str(&message).expect("json");
        assert_eq!(
            parsed["payload"]["blocks"]
                .as_array()
                .expect("blocks")
                .len(),
            1
        );
        assert_eq!(parsed["payload"]["blocks"][0]["id"], "peer:0:2");
        // The removed SELF block rearms the whole-scene retry target.
        assert_eq!(
            parsed["payload"]["native_fresh_render_targets"]["self"],
            NATIVE_SELF_SCENE_TARGET
        );
        assert_eq!(
            parsed["payload"]["native_fresh_render_generations"]["self"],
            4
        );
        assert_eq!(
            parsed["payload"]["native_quiet_tail_episodes"]["self"]["phase"],
            "final"
        );
        assert_eq!(
            parsed["payload"]["native_quiet_tail_episodes"]["self"]["generation"],
            2
        );
        assert!(mailbox.delivery_receipts.iter().any(|receipt| {
            receipt.outcome == DeliveryOutcome::SendTimePruned
                && receipt.cause == Some("expired_self_scene_rearmed")
        }));
    }

    #[test]
    fn presenter_clear_for_detach_is_admitted_where_reset_scene_would_be_stale() {
        let mut presenter = OverlayPresenter::new(OverlayPresenterConfig::default());
        for id in 1..=2u64 {
            presenter.apply_self_final(
                SelfFinalUpdate {
                    utterance_id: id,
                    text: format!("turn {id}"),
                    source_language: "en".to_string(),
                    translation: TranslationOutcome::Disabled,
                },
                10.0 + id as f64,
            );
        }
        assert_eq!(presenter.snapshot().revision, 2);
        let mut mailbox = Mailbox::new(presenter.snapshot().clone()).expect("mailbox");

        // The monotonic clear is admitted for a live child.
        assert!(presenter.clear_for_detach());
        let admission = mailbox
            .admit_scene(presenter.snapshot().clone(), HashMap::new(), 12.0)
            .expect("admit");
        assert_eq!(admission.receipt.outcome, DeliveryOutcome::Admitted);
        assert_eq!(admission.receipt.scene_revision, Some(3));

        // A revision-0 reset would be rejected as stale.
        presenter.reset_scene();
        let admission = mailbox
            .admit_scene(presenter.snapshot().clone(), HashMap::new(), 13.0)
            .expect("admit");
        assert_eq!(
            admission.receipt.outcome,
            DeliveryOutcome::SupersededProduct
        );
        assert_eq!(admission.receipt.cause, Some("stale_revision"));
    }

    // -- Session health unit tests (explicit clocks) --

    fn health() -> SessionHealth {
        SessionHealth::new(
            "overlay-test".to_string(),
            1,
            Duration::from_secs(1),
            Duration::from_secs(3),
            Duration::from_secs(2),
        )
    }

    #[test]
    fn challenge_window_is_bounded_at_cap_plus_one() {
        let mut health = health();
        for challenge_id in 1..=5 {
            health.record_challenge(challenge_id, 100.0);
        }
        assert_eq!(
            health.challenges.keys().copied().collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
    }

    #[test]
    fn only_challenged_current_status_clears_the_acceptance_deadline() {
        let mut health = health();
        health.native_acceptance_revision = Some(7);
        health.native_acceptance_deadline = Some(102.0);
        let status = json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1,
            "health_challenge_id": 5,
            "latest_applied_revision": 7
        });
        // An unchallenged status does not clear the deadline.
        let event = health.handle_owner_status(&status, 100.0).expect("status");
        assert!(!event.health_challenge_validated);
        assert_eq!(health.native_acceptance_deadline, Some(102.0));
        // A validated current challenge does.
        health.record_challenge(5, 100.0);
        let event = health.handle_owner_status(&status, 100.0).expect("status");
        assert!(event.health_challenge_validated);
        assert_eq!(event.health_challenge_issued_at, Some(100.0));
        assert_eq!(health.native_acceptance_deadline, None);
    }

    #[test]
    fn post_startup_unaccepted_scene_keeps_its_two_second_deadline() {
        let mut health = health();
        health.begin(100.0);
        health.record_scene_written(1, 100.0);
        health.record_challenge(1, 100.0);
        let mut status = json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1,
            "health_challenge_id": 1,
            "latest_applied_revision": 1
        });
        let event = health.handle_owner_status(&status, 100.0).expect("status");
        assert!(event.health_challenge_validated);
        assert_eq!(health.native_acceptance_deadline, None);

        health.record_scene_written(2, 101.0);
        assert_eq!(health.native_acceptance_deadline, Some(103.0));
        health.record_challenge(2, 102.999);
        status["health_challenge_id"] = json!(2);
        // The applied revision is still 1 < 2: the deadline survives.
        let event = health
            .handle_owner_status(&status, 102.999)
            .expect("status");
        assert!(event.health_challenge_validated);
        assert_eq!(health.native_acceptance_deadline, Some(103.0));
        // A newer write does not extend the first unaccepted deadline.
        health.record_scene_written(3, 102.999);
        assert_eq!(health.failure_due(102.999), None);
        assert_eq!(health.failure_due(103.0), Some("native_acceptance_timeout"));
        // The failure latches.
        assert_eq!(health.failure_due(104.0), None);
    }

    #[test]
    fn owner_health_failure_lapses_and_latches() {
        let mut health = health();
        health.begin(100.0);
        assert_eq!(health.failure_due(102.999), None);
        assert_eq!(health.failure_due(103.0), Some("native_owner_unresponsive"));
        assert_eq!(health.failure_due(104.0), None);
    }

    #[test]
    fn auth_validation_pins_token_contract_capabilities_and_identity() {
        let health = health();
        let valid = json!({
            "type": "auth",
            "session_token": "token",
            "contract_version": 16,
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1,
            "capabilities": {
                "execution_contract": {"version": 1, "revision": "r2"},
                "native_presentation_retry": {"version": 2, "ownership": "exclusive"},
                "speaker_identity_presentation": {
                    "version": 2,
                    "policy": "immutable_first_readable_style"
                }
            }
        });
        assert!(health.validate_auth(&valid, "token", false));
        assert!(!health.validate_auth(&valid, "token", true));
        assert!(!health.validate_auth(&valid, "other", false));
        for (key, value) in [
            ("contract_version", json!(15)),
            ("overlay_instance_id", json!("overlay-other")),
            ("runtime_generation", json!(2)),
            ("runtime_generation", json!("1")),
            ("session_token", json!("wrong")),
            ("type", json!("hello")),
        ] {
            let mut auth = valid.clone();
            auth[key] = value;
            assert!(!health.validate_auth(&auth, "token", false), "{key}");
        }
        let mut consumed = health;
        consumed.token_consumed = true;
        assert!(!consumed.validate_auth(&valid, "token", false));
    }

    #[test]
    fn owner_status_identity_mismatches_are_refused() {
        let mut health = health();
        for status in [
            json!({"type": "owner_status", "overlay_instance_id": "other", "runtime_generation": 1}),
            json!({"type": "owner_status", "overlay_instance_id": "overlay-test", "runtime_generation": 2}),
            json!({"type": "owner_status", "overlay_instance_id": "overlay-test"}),
        ] {
            assert!(health.handle_owner_status(&status, 100.0).is_err());
        }
    }

    // -- Projection unit tests --

    #[test]
    fn owner_status_projection_allowlists_metadata() {
        let message = json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1,
            "health_challenge_id": 3,
            "classification": "healthy_idle",
            "latest_applied_revision": 9,
            "latest_handoff_revision": null,
            "current_covered_handoff": true,
            "confirmed_hide": false,
            "desired_visible": true,
            "observed_runtime_visible": null,
            "due_elapsed_ms": 12,
            "in_flight_stage": "render_returned",
            "primary_failure_reason": "gpu_stalled",
            "cleanup_failure_reason": "not-a-reason",
            "diagnostic_dropped": 0,
            "reliable_delivery_failures": "many",
            "rejected_records": 1,
            "unexpected_key": "dropped",
            "transcript_text": "never forwarded"
        });
        let event = project_owner_status(&message);
        assert_eq!(event.classification, "healthy_idle");
        assert_eq!(event.latest_applied_revision, Some(9));
        assert_eq!(event.latest_handoff_revision, None);
        assert_eq!(event.current_covered_handoff, Some(true));
        assert_eq!(event.in_flight_stage.as_deref(), Some("render_returned"));
        assert_eq!(event.primary_failure_reason.as_deref(), Some("gpu_stalled"));
        assert_eq!(event.cleanup_failure_reason.as_deref(), Some("unknown"));
        assert_eq!(event.diagnostic_dropped, Some(0));
        assert_eq!(event.reliable_delivery_failures, None);
        // Two unknown keys, one invalid reason, one invalid counter, plus
        // the child's own rejected_records base of 1.
        assert_eq!(event.rejected_records, 1 + 4);
        let encoded = serde_json::to_string(&event).expect("encode");
        assert!(!encoded.contains("never forwarded"), "{encoded}");

        let invalid = project_owner_status(&json!({
            "type": "owner_status",
            "classification": "not-a-classification",
            "latest_applied_revision": "nine",
            "in_flight_stage": "not-a-stage"
        }));
        assert_eq!(invalid.classification, "unknown");
        assert_eq!(invalid.latest_applied_revision, None);
        assert_eq!(invalid.in_flight_stage, None);
        assert!(invalid.rejected_records >= 3);
    }

    #[test]
    fn failure_projection_sanitizes_reasons_and_counts_rejects() {
        let message = json!({
            "type": "startup_error",
            "overlay_instance_id": "overlay-test",
            "runtime_generation": 1,
            "failure_reason": "steamvr_not_running",
            "primary_failure_reason": "render_failed",
            "cleanup_failure_reason": "bogus",
            "exit_code": 20,
            "errno": null,
            "winerror": "bad",
            "startup_phase": "startup",
            "stage": "not-a-stage",
            "cleanup_stage": "process_wait",
            "evidence_state": "retained",
            "diagnostic_dropped": 3,
            "reliable_delivery_failures": 0,
            "evidence": {"hwnd": 1},
            "exception_class": "RuntimeError",
            "unknown_key": true
        });
        let event = project_child_failure(&message, ChildFailureKind::Startup);
        assert_eq!(event.kind, ChildFailureKind::Startup);
        assert_eq!(event.failure_reason, "steamvr_not_running");
        assert_eq!(
            event.primary_failure_reason.as_deref(),
            Some("render_failed")
        );
        assert_eq!(event.cleanup_failure_reason.as_deref(), Some("unknown"));
        assert_eq!(event.exit_code, Some(20));
        assert_eq!(event.errno, None);
        assert_eq!(event.winerror, None);
        assert_eq!(event.startup_phase.as_deref(), Some("startup"));
        assert_eq!(event.stage, None);
        assert_eq!(event.cleanup_stage.as_deref(), Some("process_wait"));
        assert_eq!(event.evidence_state.as_deref(), Some("retained"));
        // cleanup reason, winerror, stage, evidence, exception class, and
        // the unknown key are all rejected.
        assert_eq!(event.rejected_records, 6);

        let unknown_reason = project_child_failure(
            &json!({"type": "runtime_error", "failure_reason": "boom"}),
            ChildFailureKind::Runtime,
        );
        assert_eq!(unknown_reason.failure_reason, "unknown");
        assert_eq!(unknown_reason.rejected_records, 1);
    }
}
