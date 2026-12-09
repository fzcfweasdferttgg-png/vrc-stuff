//! OpenVR overlay bridge protocol v16: launch manifest, presentation wire
//! types, bridge messages, capability contracts, child exit-code reasons, and
//! the pinned `openvr_api.dll` identity.
//!
//! Port of PuriPuly Heart's `core/overlay/protocol.py`, `core/overlay/manifest.py`,
//! `core/overlay/openvr_vendor.py`, and the wire shape of
//! `native/overlay/src/manifest.rs`, `native/overlay/src/state.rs`,
//! `native/overlay/src/bridge.rs`, and `native/overlay/src/runtime.rs`
//! (AGPL-3.0-or-later, local reference revision
//! `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - The launch manifest rejects unknown fields and any `contract_version`
//!   other than 16 before the child starts.
//! - The presentation snapshot is the only scene payload; optionals are
//!   omitted (never `null`) exactly like PuriPuly's `to_dict`, and unknown
//!   `speaker_style` values degrade to `gray` on read.
//! - `active_self` blocks require channel `self` and `active_peer` blocks
//!   require channel `peer`; occupant keys are non-empty.
//! - Bridge messages keep PuriPuly's exact `type` tags and capability
//!   contracts (`execution_contract` v1/r2, `native_presentation_retry` v2
//!   exclusive, `speaker_identity_presentation` v2 immutable_first_readable_style).
//! - Child exit codes and failure reasons match the native overlay runtime.
//! - The reused child loads a vendored `openvr_api.dll` pinned to the
//!   ValveSoftware/openvr v2.15.6 SHA-256; nothing is bundled here.
//!
//! Deliberate deviations and bounds:
//!
//! - The per-launch session token never appears in `Debug` output (hex-vrc's
//!   secret rules; stricter than PuriPuly's dataclass repr).
//! - Validation errors are one [`OverlayProtocolError`] type instead of
//!   Python's `ValueError` messages; the message text still names the field.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The only bridge/manifest contract version this protocol speaks.
pub const OVERLAY_CONTRACT_VERSION: u32 = 16;

/// Snapshot target meaning "the whole SELF scene", never a single block.
pub const NATIVE_SELF_SCENE_TARGET: &str = "scene:self";

/// Speaker identity palette order (PuriPuly `SPEAKER_IDENTITY_STYLES`).
pub const SPEAKER_IDENTITY_STYLES: [SpeakerStyle; 4] = [
    SpeakerStyle::Gold,
    SpeakerStyle::Cyan,
    SpeakerStyle::Coral,
    SpeakerStyle::Blue,
];

// Capability contracts (PuriPuly `core/overlay/manifest.py`).
pub const OVERLAY_EXECUTION_CONTRACT_VERSION: u32 = 1;
pub const OVERLAY_EXECUTION_CONTRACT_REVISION: &str = "r2";
pub const OVERLAY_NATIVE_RETRY_CONTRACT_VERSION: u32 = 2;
pub const OVERLAY_NATIVE_RETRY_CONTRACT_OWNERSHIP: &str = "exclusive";
pub const OVERLAY_SPEAKER_IDENTITY_CONTRACT_VERSION: u32 = 2;
pub const OVERLAY_SPEAKER_IDENTITY_CONTRACT_POLICY: &str = "immutable_first_readable_style";

// Vendored OpenVR runtime identity (PuriPuly `core/overlay/openvr_vendor.py`).
pub const OPENVR_VENDOR_REPOSITORY_REF: &str = "ValveSoftware/openvr@v2.15.6";
pub const OPENVR_VENDOR_DLL_URL: &str =
    "https://raw.githubusercontent.com/ValveSoftware/openvr/v2.15.6/bin/win64/openvr_api.dll";
pub const OPENVR_VENDOR_LICENSE_URL: &str =
    "https://raw.githubusercontent.com/ValveSoftware/openvr/v2.15.6/LICENSE";
pub const OPENVR_VENDOR_DLL_SHA256: &str =
    "bab8ac6ef64e68a9ca53315b0014d131088584b2efdfa6db511d67ec03cfcb4a";
pub const OPENVR_VENDOR_SHA256_LINE: &str =
    "bab8ac6ef64e68a9ca53315b0014d131088584b2efdfa6db511d67ec03cfcb4a *openvr_api.dll";
pub const OPENVR_RUNTIME_DLL_FILE_NAME: &str = "openvr_api.dll";

/// Child process exit codes (PuriPuly `native/overlay/src/runtime.rs`
/// `StartupError::exit_code`).
pub mod exit_code {
    /// Manifest, bridge, disconnect, and unknown failures.
    pub const GENERIC_FAILURE: i32 = 1;
    /// The manifest contract version does not match the child.
    pub const CONTRACT_MISMATCH: i32 = 10;
    /// The bridge rejected the per-launch session token.
    pub const BRIDGE_AUTH_FAILED: i32 = 12;
    /// SteamVR missing/not running, no HMD, or OpenVR init failure.
    pub const OPENVR_STARTUP_FAILED: i32 = 20;
    /// Renderer or GPU readiness failures, render/OpenVR runtime failures.
    pub const RENDERER_STARTUP_FAILED: i32 = 21;
}

/// Lowercase hex SHA-256 of `bytes`, matching PuriPuly's `_sha256_file` output.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Whether `bytes` are exactly the pinned vendored `openvr_api.dll`.
pub fn openvr_runtime_dll_matches(bytes: &[u8]) -> bool {
    sha256_hex(bytes) == OPENVR_VENDOR_DLL_SHA256
}

/// A protocol validation failure (PuriPuly raises `ValueError`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayProtocolError(String);

impl OverlayProtocolError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for OverlayProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OverlayProtocolError {}

/// The per-launch bridge session token. Serialized transparently; never
/// shown in `Debug` output (preflight: random tokens are never logged).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionToken(String);

impl SessionToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The raw token, only for the auth handshake.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SessionToken(<redacted>)")
    }
}

/// The overlay launch manifest (`OverlayLaunchManifest` /
/// `native/overlay/src/manifest.rs` `OverlayManifest`). Unknown fields are
/// rejected so a stale launcher cannot smuggle runtime options.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayManifest {
    pub contract_version: u32,
    pub app_version: String,
    pub overlay_instance_id: String,
    pub bridge_url: String,
    pub session_token: SessionToken,
    pub parent_pid: u32,
    pub startup_deadline_ms: u32,
    pub log_dir: String,
    pub log_level: String,
    pub locale: String,
}

impl fmt::Debug for OverlayManifest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OverlayManifest")
            .field("contract_version", &self.contract_version)
            .field("app_version", &self.app_version)
            .field("overlay_instance_id", &self.overlay_instance_id)
            .field("bridge_url", &self.bridge_url)
            .field("session_token", &self.session_token)
            .field("parent_pid", &self.parent_pid)
            .field("startup_deadline_ms", &self.startup_deadline_ms)
            .field("log_dir", &self.log_dir)
            .field("log_level", &self.log_level)
            .field("locale", &self.locale)
            .finish()
    }
}

impl OverlayManifest {
    /// Parse and contract-check a manifest exactly like the native child:
    /// unknown fields fail deserialization, then `contract_version` must be
    /// [`OVERLAY_CONTRACT_VERSION`].
    pub fn from_json(json: &str) -> Result<Self, OverlayProtocolError> {
        let manifest: Self = serde_json::from_str(json)
            .map_err(|error| OverlayProtocolError::new(format!("manifest invalid: {error}")))?;
        manifest.validate_contract()?;
        Ok(manifest)
    }

    pub fn validate_contract(&self) -> Result<(), OverlayProtocolError> {
        if self.contract_version != OVERLAY_CONTRACT_VERSION {
            return Err(OverlayProtocolError::new(format!(
                "expected contract_version={} but received {}",
                OVERLAY_CONTRACT_VERSION, self.contract_version
            )));
        }
        Ok(())
    }

    /// The child's first bridge message, byte-compatible with the native
    /// overlay's auth payload (runtime generation is always 1).
    pub fn auth_message(&self) -> OverlayChildMessage {
        OverlayChildMessage::Auth {
            session_token: self.session_token.clone(),
            contract_version: OVERLAY_CONTRACT_VERSION,
            overlay_instance_id: self.overlay_instance_id.clone(),
            runtime_generation: 1,
            capabilities: OverlayCapabilities::v16(),
        }
    }
}

/// Overlay text channel.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum OverlayChannel {
    #[serde(rename = "self")]
    SelfChannel,
    #[serde(rename = "peer")]
    Peer,
}

impl OverlayChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelfChannel => "self",
            Self::Peer => "peer",
        }
    }
}

/// Presentation block variant. `ActiveSelf`/`ActivePeer` are reserved for the
/// later low-latency increments; the final-only presenter emits `Finalized`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayBlockVariant {
    ActiveSelf,
    // Reserved compatibility/fallback variant: normal product peer rows become
    // primary-visible only when translation arrives, never source-only active.
    ActivePeer,
    #[default]
    Finalized,
}

/// Peer speaker presentation style. Unknown wire values degrade to `gray`
/// (PuriPuly `_optional_speaker_style`); hex-vrc has no diarization, so every
/// peer row is `gray`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerStyle {
    Gray,
    Gold,
    Cyan,
    Coral,
    Blue,
}

impl SpeakerStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Gold => "gold",
            Self::Cyan => "cyan",
            Self::Coral => "coral",
            Self::Blue => "blue",
        }
    }
}

impl<'de> Deserialize<'de> for SpeakerStyle {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some("gold") => Self::Gold,
            Some("cyan") => Self::Cyan,
            Some("coral") => Self::Coral,
            Some("blue") => Self::Blue,
            _ => Self::Gray,
        })
    }
}

/// Snapshot calibration (PuriPuly `OverlayPresentationCalibration` defaults).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayPresentationCalibration {
    #[serde(default = "default_anchor")]
    pub anchor: String,
    #[serde(default)]
    pub offset_x: f32,
    #[serde(default = "default_offset_y")]
    pub offset_y: f32,
    #[serde(default = "default_distance")]
    pub distance: f32,
    #[serde(default = "default_text_scale")]
    pub text_scale: f32,
    #[serde(default = "default_background_alpha")]
    pub background_alpha: f32,
}

impl Default for OverlayPresentationCalibration {
    fn default() -> Self {
        Self {
            anchor: default_anchor(),
            offset_x: 0.0,
            offset_y: default_offset_y(),
            distance: default_distance(),
            text_scale: default_text_scale(),
            background_alpha: default_background_alpha(),
        }
    }
}

fn default_anchor() -> String {
    "head_locked".to_string()
}

fn default_offset_y() -> f32 {
    -0.45
}

fn default_distance() -> f32 {
    1.1
}

fn default_text_scale() -> f32 {
    1.0
}

fn default_background_alpha() -> f32 {
    0.24
}

fn default_true() -> bool {
    true
}

/// One rendered caption block on the wire (`OverlayPresentationBlock`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayPresentationBlock {
    pub id: String,
    pub occupant_key: String,
    pub appearance_seq: u64,
    pub channel: OverlayChannel,
    pub block_variant: OverlayBlockVariant,
    pub primary_text: String,
    #[serde(default)]
    pub secondary_text: String,
    #[serde(default = "default_true")]
    pub secondary_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_wall_clock_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_turn_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_order: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_style: Option<SpeakerStyle>,
}

impl OverlayPresentationBlock {
    /// PuriPuly `OverlayPresentationBlock.from_dict` invariants.
    pub fn validate(&self) -> Result<(), OverlayProtocolError> {
        match (self.block_variant, self.channel) {
            (OverlayBlockVariant::ActiveSelf, channel)
                if channel != OverlayChannel::SelfChannel =>
            {
                return Err(OverlayProtocolError::new(
                    "active_self blocks require channel='self'",
                ));
            }
            (OverlayBlockVariant::ActivePeer, channel) if channel != OverlayChannel::Peer => {
                return Err(OverlayProtocolError::new(
                    "active_peer blocks require channel='peer'",
                ));
            }
            _ => {}
        }
        if self.occupant_key.trim().is_empty() {
            return Err(OverlayProtocolError::new(
                "occupant_key must be a non-empty string",
            ));
        }
        if let Some(scope) = &self.publication_scope
            && scope.trim().is_empty()
        {
            return Err(OverlayProtocolError::new(
                "publication_scope must be a non-empty string",
            ));
        }
        Ok(())
    }
}

/// Per-channel fresh-render generations (`native_fresh_render_generations`).
/// Unused by the final-only presenter; part of the v16 wire contract.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeFreshRenderGenerations {
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    pub self_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<u64>,
}

impl NativeFreshRenderGenerations {
    fn is_empty(&self) -> bool {
        self.self_generation.is_none() && self.peer.is_none()
    }
}

/// Per-channel fresh-render targets (`native_fresh_render_targets`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeFreshRenderTargets {
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    pub self_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

impl NativeFreshRenderTargets {
    fn is_empty(&self) -> bool {
        self.self_target.is_none() && self.peer.is_none()
    }

    /// PuriPuly `NativeFreshRenderTargets.__post_init__` invariants.
    pub fn validate(&self) -> Result<(), OverlayProtocolError> {
        for target in [&self.self_target, &self.peer].into_iter().flatten() {
            if target.trim().is_empty() {
                return Err(OverlayProtocolError::new(
                    "native fresh render target must be a non-empty string",
                ));
            }
        }
        if self.peer.as_deref() == Some(NATIVE_SELF_SCENE_TARGET) {
            return Err(OverlayProtocolError::new(
                "SELF scene coverage cannot target the PEER retry channel",
            ));
        }
        Ok(())
    }
}

/// Quiet-tail episode phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeQuietTailPhase {
    Stream,
    Final,
}

/// One quiet-tail retry episode (`native_quiet_tail_episodes` entry).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeQuietTailEpisode {
    pub phase: NativeQuietTailPhase,
    pub generation: u64,
}

/// Per-channel quiet-tail episodes.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeQuietTailEpisodes {
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    pub self_episode: Option<NativeQuietTailEpisode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<NativeQuietTailEpisode>,
}

impl NativeQuietTailEpisodes {
    fn is_empty(&self) -> bool {
        self.self_episode.is_none() && self.peer.is_none()
    }
}

/// Semantic retirement frontier (`semantic_retirement_frontiers` entry).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SemanticRetirementFrontier {
    pub scope: String,
    pub generation: u64,
    pub order: u64,
    pub index: u64,
}

impl SemanticRetirementFrontier {
    pub fn validate(&self) -> Result<(), OverlayProtocolError> {
        if self.scope.trim().is_empty() {
            return Err(OverlayProtocolError::new(
                "semantic retirement frontier scope must be non-empty",
            ));
        }
        Ok(())
    }
}

/// The scene payload (`OverlayPresentationSnapshot`). Serialization matches
/// PuriPuly's `to_dict`: optionals are omitted, empty frontier lists and a
/// false speaker divider are omitted, and all-`None` retry objects are
/// dropped (see [`Self::normalize`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OverlayPresentationSnapshot {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub calibration: OverlayPresentationCalibration,
    #[serde(default)]
    pub blocks: Vec<OverlayPresentationBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_fresh_render_generations: Option<NativeFreshRenderGenerations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_fresh_render_targets: Option<NativeFreshRenderTargets>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_quiet_tail_episodes: Option<NativeQuietTailEpisodes>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub semantic_retirement_frontiers: Vec<SemanticRetirementFrontier>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub speaker_divider: bool,
}

impl OverlayPresentationSnapshot {
    /// PuriPuly `__post_init__`: retry objects with no channel set are
    /// dropped entirely so they never reach the wire.
    pub fn normalize(&mut self) {
        if self
            .native_fresh_render_generations
            .as_ref()
            .is_some_and(NativeFreshRenderGenerations::is_empty)
        {
            self.native_fresh_render_generations = None;
        }
        if self
            .native_fresh_render_targets
            .as_ref()
            .is_some_and(NativeFreshRenderTargets::is_empty)
        {
            self.native_fresh_render_targets = None;
        }
        if self
            .native_quiet_tail_episodes
            .as_ref()
            .is_some_and(NativeQuietTailEpisodes::is_empty)
        {
            self.native_quiet_tail_episodes = None;
        }
    }

    pub fn validate(&self) -> Result<(), OverlayProtocolError> {
        for block in &self.blocks {
            block.validate()?;
        }
        if let Some(targets) = &self.native_fresh_render_targets {
            targets.validate()?;
        }
        for frontier in &self.semantic_retirement_frontiers {
            frontier.validate()?;
        }
        Ok(())
    }

    /// Parse a snapshot payload the way PuriPuly's `from_dict` does: parse,
    /// drop empty retry objects, then validate.
    pub fn from_json(json: &str) -> Result<Self, OverlayProtocolError> {
        let mut snapshot: Self = serde_json::from_str(json)
            .map_err(|error| OverlayProtocolError::new(format!("snapshot invalid: {error}")))?;
        snapshot.normalize();
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub fn to_json(&self) -> Result<String, OverlayProtocolError> {
        let mut normalized = self.clone();
        normalized.normalize();
        serde_json::to_string(&normalized)
            .map_err(|error| OverlayProtocolError::new(format!("snapshot encode failed: {error}")))
    }
}

/// The v16 capability contracts advertised in `auth` and `overlay_ready`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OverlayCapabilities {
    pub execution_contract: ExecutionContractCapability,
    pub native_presentation_retry: NativeRetryCapability,
    pub speaker_identity_presentation: SpeakerIdentityCapability,
}

impl OverlayCapabilities {
    pub fn v16() -> Self {
        Self {
            execution_contract: ExecutionContractCapability {
                version: OVERLAY_EXECUTION_CONTRACT_VERSION,
                revision: OVERLAY_EXECUTION_CONTRACT_REVISION.to_string(),
            },
            native_presentation_retry: NativeRetryCapability {
                version: OVERLAY_NATIVE_RETRY_CONTRACT_VERSION,
                ownership: OVERLAY_NATIVE_RETRY_CONTRACT_OWNERSHIP.to_string(),
            },
            speaker_identity_presentation: SpeakerIdentityCapability {
                version: OVERLAY_SPEAKER_IDENTITY_CONTRACT_VERSION,
                policy: OVERLAY_SPEAKER_IDENTITY_CONTRACT_POLICY.to_string(),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExecutionContractCapability {
    pub version: u32,
    pub revision: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeRetryCapability {
    pub version: u32,
    pub ownership: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpeakerIdentityCapability {
    pub version: u32,
    pub policy: String,
}

/// Parent -> child bridge messages (`OverlayBridge` writer payloads).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OverlayBridgeCommand {
    Snapshot {
        payload: OverlayPresentationSnapshot,
    },
    Heartbeat,
    HealthChallenge {
        challenge_id: u64,
        overlay_instance_id: String,
        runtime_generation: u64,
    },
    Shutdown,
    AuthError,
}

/// Child -> parent bridge messages (auth, readiness, failure, shutdown, and
/// owner health). Unknown fields are tolerated: the child also emits
/// diagnostic counters this increment does not consume.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OverlayChildMessage {
    Auth {
        session_token: SessionToken,
        contract_version: u32,
        overlay_instance_id: String,
        runtime_generation: u64,
        capabilities: OverlayCapabilities,
    },
    OverlayReady {
        overlay_instance_id: String,
        runtime_generation: u64,
        capabilities: OverlayCapabilities,
    },
    StartupError(OverlayChildFailure),
    RuntimeError(OverlayChildFailure),
    ShutdownComplete {
        overlay_instance_id: String,
        runtime_generation: u64,
    },
    OwnerStatus {
        overlay_instance_id: String,
        runtime_generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        health_challenge_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest_applied_revision: Option<u64>,
    },
}

/// `startup_error`/`runtime_error` payload. Every field is optional on the
/// wire: the child's disconnect path emits only `failure_reason`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OverlayChildFailure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_failure_reason: Option<String>,
}

/// Child failure reasons (`StartupError`/`RuntimeFailure::failure_reason`)
/// with their process exit codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayFailureReason {
    ManifestInvalid,
    ContractMismatch,
    BridgeAuthFailed,
    SteamVrNotInstalled,
    SteamVrNotRunning,
    HmdNotFound,
    OpenVrInitFailed,
    RendererInitFailed,
    GpuReadinessLate,
    GpuReadinessCancelled,
    GpuQueryFailed,
    GpuStalled,
    BridgeFailed,
    RenderFailed,
    OpenVrFailed,
    RuntimeDisconnected,
    Stopped,
    Unknown,
}

impl OverlayFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManifestInvalid => "manifest_invalid",
            Self::ContractMismatch => "contract_mismatch",
            Self::BridgeAuthFailed => "bridge_auth_failed",
            Self::SteamVrNotInstalled => "steamvr_not_installed",
            Self::SteamVrNotRunning => "steamvr_not_running",
            Self::HmdNotFound => "hmd_not_found",
            Self::OpenVrInitFailed => "openvr_init_failed",
            Self::RendererInitFailed => "renderer_init_failed",
            Self::GpuReadinessLate => "gpu_readiness_late",
            Self::GpuReadinessCancelled => "gpu_readiness_cancelled",
            Self::GpuQueryFailed => "gpu_query_failed",
            Self::GpuStalled => "gpu_stalled",
            Self::BridgeFailed => "bridge_failed",
            Self::RenderFailed => "render_failed",
            Self::OpenVrFailed => "openvr_failed",
            Self::RuntimeDisconnected => "runtime_disconnected",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_reason_str(reason: &str) -> Option<Self> {
        Some(match reason {
            "manifest_invalid" => Self::ManifestInvalid,
            "contract_mismatch" => Self::ContractMismatch,
            "bridge_auth_failed" => Self::BridgeAuthFailed,
            "steamvr_not_installed" => Self::SteamVrNotInstalled,
            "steamvr_not_running" => Self::SteamVrNotRunning,
            "hmd_not_found" => Self::HmdNotFound,
            "openvr_init_failed" => Self::OpenVrInitFailed,
            "renderer_init_failed" => Self::RendererInitFailed,
            "gpu_readiness_late" => Self::GpuReadinessLate,
            "gpu_readiness_cancelled" => Self::GpuReadinessCancelled,
            "gpu_query_failed" => Self::GpuQueryFailed,
            "gpu_stalled" => Self::GpuStalled,
            "bridge_failed" => Self::BridgeFailed,
            "render_failed" => Self::RenderFailed,
            "openvr_failed" => Self::OpenVrFailed,
            "runtime_disconnected" => Self::RuntimeDisconnected,
            "stopped" => Self::Stopped,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }

    /// The child process exit code carrying this reason
    /// (`StartupError::exit_code`).
    pub fn exit_code(self) -> i32 {
        match self {
            Self::ContractMismatch => exit_code::CONTRACT_MISMATCH,
            Self::BridgeAuthFailed => exit_code::BRIDGE_AUTH_FAILED,
            Self::SteamVrNotInstalled
            | Self::SteamVrNotRunning
            | Self::HmdNotFound
            | Self::OpenVrInitFailed => exit_code::OPENVR_STARTUP_FAILED,
            Self::RendererInitFailed
            | Self::GpuReadinessLate
            | Self::GpuReadinessCancelled
            | Self::GpuQueryFailed
            | Self::GpuStalled
            | Self::RenderFailed
            | Self::OpenVrFailed => exit_code::RENDERER_STARTUP_FAILED,
            Self::ManifestInvalid
            | Self::BridgeFailed
            | Self::RuntimeDisconnected
            | Self::Stopped
            | Self::Unknown => exit_code::GENERIC_FAILURE,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::{Value, json};

    use super::*;

    fn manifest_json() -> Value {
        json!({
            "contract_version": 16,
            "app_version": "0.1.0",
            "overlay_instance_id": "overlay-instance-1",
            "bridge_url": "ws://127.0.0.1:51234",
            "session_token": "per-launch-secret",
            "parent_pid": 4242,
            "startup_deadline_ms": 15000,
            "log_dir": "var/log",
            "log_level": "info",
            "locale": "en"
        })
    }

    /// Serialize the way the bridge writes (compact string), then reparse:
    /// `serde_json::to_value` widens `f32` calibration fields to their exact
    /// `f64`, while the wire uses the shortest `f32` form.
    fn wire_json<T: Serialize>(value: &T) -> Value {
        serde_json::from_str(&serde_json::to_string(value).expect("encode")).expect("reparse")
    }

    #[test]
    fn manifest_round_trips_and_enforces_the_contract() {
        let manifest = OverlayManifest::from_json(&manifest_json().to_string()).expect("manifest");
        assert_eq!(manifest.contract_version, OVERLAY_CONTRACT_VERSION);
        assert_eq!(manifest.session_token.expose(), "per-launch-secret");
        assert_eq!(
            serde_json::to_value(&manifest).expect("encode"),
            manifest_json()
        );

        let mut mismatched = manifest_json();
        mismatched["contract_version"] = json!(15);
        let error = OverlayManifest::from_json(&mismatched.to_string()).expect_err("mismatch");
        assert_eq!(
            error.to_string(),
            "expected contract_version=16 but received 15"
        );
    }

    #[test]
    fn manifest_rejects_unknown_and_missing_fields() {
        let mut extra = manifest_json();
        extra["desktop_runtime"] = json!(true);
        let error = OverlayManifest::from_json(&extra.to_string()).expect_err("unknown field");
        assert!(error.to_string().contains("desktop_runtime"), "{error}");

        let mut missing = manifest_json();
        missing.as_object_mut().expect("object").remove("locale");
        let error = OverlayManifest::from_json(&missing.to_string()).expect_err("missing field");
        assert!(error.to_string().contains("locale"), "{error}");
    }

    #[test]
    fn manifest_and_auth_debug_output_never_discloses_the_session_token() {
        let manifest = OverlayManifest::from_json(&manifest_json().to_string()).expect("manifest");
        let debug = format!("{manifest:?}");
        assert!(!debug.contains("per-launch-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        let auth = manifest.auth_message();
        let debug = format!("{auth:?}");
        assert!(!debug.contains("per-launch-secret"), "{debug}");
    }

    #[test]
    fn auth_message_matches_the_native_child_payload() {
        let manifest = OverlayManifest::from_json(&manifest_json().to_string()).expect("manifest");
        let auth = serde_json::to_value(manifest.auth_message()).expect("encode");
        assert_eq!(
            auth,
            json!({
                "type": "auth",
                "session_token": "per-launch-secret",
                "contract_version": 16,
                "overlay_instance_id": "overlay-instance-1",
                "runtime_generation": 1,
                "capabilities": {
                    "execution_contract": {"version": 1, "revision": "r2"},
                    "native_presentation_retry": {"version": 2, "ownership": "exclusive"},
                    "speaker_identity_presentation": {
                        "version": 2,
                        "policy": "immutable_first_readable_style"
                    }
                }
            })
        );
    }

    #[test]
    fn bridge_commands_match_the_parent_writer_payloads() {
        assert_eq!(
            serde_json::to_value(OverlayBridgeCommand::Heartbeat).expect("encode"),
            json!({"type": "heartbeat"})
        );
        assert_eq!(
            serde_json::to_value(OverlayBridgeCommand::Shutdown).expect("encode"),
            json!({"type": "shutdown"})
        );
        assert_eq!(
            serde_json::to_value(OverlayBridgeCommand::AuthError).expect("encode"),
            json!({"type": "auth_error"})
        );
        assert_eq!(
            serde_json::to_value(OverlayBridgeCommand::HealthChallenge {
                challenge_id: 7,
                overlay_instance_id: "overlay-instance-1".into(),
                runtime_generation: 1,
            })
            .expect("encode"),
            json!({
                "type": "health_challenge",
                "challenge_id": 7,
                "overlay_instance_id": "overlay-instance-1",
                "runtime_generation": 1
            })
        );
        let command = OverlayBridgeCommand::Snapshot {
            payload: OverlayPresentationSnapshot::default(),
        };
        assert_eq!(
            wire_json(&command),
            json!({
                "type": "snapshot",
                "payload": {
                    "revision": 0,
                    "calibration": {
                        "anchor": "head_locked",
                        "offset_x": 0.0,
                        "offset_y": -0.45,
                        "distance": 1.1,
                        "text_scale": 1.0,
                        "background_alpha": 0.24
                    },
                    "blocks": []
                }
            })
        );
    }

    #[test]
    fn child_messages_parse_the_native_runtime_payloads() {
        let ready: OverlayChildMessage = serde_json::from_value(json!({
            "type": "overlay_ready",
            "overlay_instance_id": "overlay-instance-1",
            "runtime_generation": 1,
            "capabilities": {
                "execution_contract": {"version": 1, "revision": "r2"},
                "native_presentation_retry": {"version": 2, "ownership": "exclusive"},
                "speaker_identity_presentation": {
                    "version": 2,
                    "policy": "immutable_first_readable_style"
                }
            }
        }))
        .expect("ready");
        assert_eq!(
            ready,
            OverlayChildMessage::OverlayReady {
                overlay_instance_id: "overlay-instance-1".into(),
                runtime_generation: 1,
                capabilities: OverlayCapabilities::v16(),
            }
        );

        // The disconnect path emits only a failure reason.
        let disconnected: OverlayChildMessage = serde_json::from_value(
            json!({"type": "runtime_error", "failure_reason": "runtime_disconnected"}),
        )
        .expect("runtime error");
        assert_eq!(
            disconnected,
            OverlayChildMessage::RuntimeError(OverlayChildFailure {
                failure_reason: Some("runtime_disconnected".into()),
                ..OverlayChildFailure::default()
            })
        );

        // The terminal path adds identity, both reason fields, and diagnostic
        // counters this increment tolerates and ignores.
        let terminal: OverlayChildMessage = serde_json::from_value(json!({
            "type": "startup_error",
            "overlay_instance_id": "overlay-instance-1",
            "runtime_generation": 1,
            "failure_reason": "steamvr_not_running",
            "primary_failure_reason": "steamvr_not_running",
            "cleanup_failure_reason": Value::Null,
            "diagnostic_dropped": 0,
            "reliable_delivery_failures": 0,
            "evidence_state": "retained"
        }))
        .expect("startup error");
        let OverlayChildMessage::StartupError(failure) = terminal else {
            panic!("expected startup_error, got {terminal:?}");
        };
        assert_eq!(
            failure.failure_reason.as_deref(),
            Some("steamvr_not_running")
        );
        assert_eq!(
            OverlayFailureReason::from_reason_str("steamvr_not_running"),
            Some(OverlayFailureReason::SteamVrNotRunning)
        );

        let owner: OverlayChildMessage = serde_json::from_value(json!({
            "type": "owner_status",
            "overlay_instance_id": "overlay-instance-1",
            "runtime_generation": 1,
            "health_challenge_id": 3,
            "latest_applied_revision": 9,
            "classification": "healthy_idle",
            "desired_visible": true
        }))
        .expect("owner status");
        assert_eq!(
            owner,
            OverlayChildMessage::OwnerStatus {
                overlay_instance_id: "overlay-instance-1".into(),
                runtime_generation: 1,
                health_challenge_id: Some(3),
                latest_applied_revision: Some(9),
            }
        );

        let complete: OverlayChildMessage = serde_json::from_value(json!({
            "type": "shutdown_complete",
            "overlay_instance_id": "overlay-instance-1",
            "runtime_generation": 1
        }))
        .expect("shutdown complete");
        assert_eq!(
            complete,
            OverlayChildMessage::ShutdownComplete {
                overlay_instance_id: "overlay-instance-1".into(),
                runtime_generation: 1,
            }
        );
    }

    #[test]
    fn failure_reasons_keep_the_native_exit_code_table() {
        let cases = [
            ("manifest_invalid", 1),
            ("contract_mismatch", 10),
            ("bridge_auth_failed", 12),
            ("steamvr_not_installed", 20),
            ("steamvr_not_running", 20),
            ("hmd_not_found", 20),
            ("openvr_init_failed", 20),
            ("renderer_init_failed", 21),
            ("gpu_readiness_late", 21),
            ("gpu_readiness_cancelled", 21),
            ("gpu_query_failed", 21),
            ("gpu_stalled", 21),
            ("bridge_failed", 1),
            ("render_failed", 21),
            ("openvr_failed", 21),
            ("runtime_disconnected", 1),
            ("stopped", 1),
            ("unknown", 1),
        ];
        for (reason, code) in cases {
            let parsed = OverlayFailureReason::from_reason_str(reason).expect("reason");
            assert_eq!(parsed.as_str(), reason);
            assert_eq!(parsed.exit_code(), code, "{reason}");
        }
        assert_eq!(OverlayFailureReason::from_reason_str("bogus"), None);
    }

    #[test]
    fn calibration_defaults_match_puripuly() {
        let calibration: OverlayPresentationCalibration =
            serde_json::from_value(json!({})).expect("calibration");
        assert_eq!(calibration, OverlayPresentationCalibration::default());
        assert_eq!(calibration.anchor, "head_locked");
        assert_eq!(calibration.offset_x, 0.0);
        assert_eq!(calibration.offset_y, -0.45);
        assert_eq!(calibration.distance, 1.1);
        assert_eq!(calibration.text_scale, 1.0);
        assert_eq!(calibration.background_alpha, 0.24);
    }

    fn block_json() -> Value {
        json!({
            "id": "peer:3:7",
            "occupant_key": "peer:3:7",
            "appearance_seq": 2,
            "channel": "peer",
            "block_variant": "finalized",
            "primary_text": "translated",
            "secondary_text": "source",
            "secondary_enabled": true,
            "primary_language": "ko",
            "secondary_language": "en",
            "update_id": "update-1",
            "origin_wall_clock_ms": 1717000000000u64,
            "session_scope": "session-1",
            "source_text_hash": "abc123",
            "source_text_len": 6,
            "logical_turn_key": "turn-1",
            "publication_scope": "peer",
            "publication_generation": 1,
            "publication_order": 4,
            "publication_index": 0,
            "speaker_style": "gray"
        })
    }

    #[test]
    fn presentation_block_round_trips_the_full_python_wire_shape() {
        let snapshot = OverlayPresentationSnapshot::from_json(
            json!({"revision": 3, "blocks": [block_json()]})
                .to_string()
                .as_str(),
        )
        .expect("snapshot");
        let block = &snapshot.blocks[0];
        assert_eq!(block.channel, OverlayChannel::Peer);
        assert_eq!(block.block_variant, OverlayBlockVariant::Finalized);
        assert_eq!(block.speaker_style, Some(SpeakerStyle::Gray));
        assert_eq!(block.source_text_hash.as_deref(), Some("abc123"));
        assert_eq!(block.source_text_len, Some(6));
        assert_eq!(block.publication_order, Some(4));

        let encoded = serde_json::to_value(&snapshot).expect("encode");
        assert_eq!(encoded["revision"], json!(3));
        assert_eq!(encoded["blocks"][0], block_json());
        // Empty retry/frontier state and a false divider are omitted.
        assert!(encoded.get("native_fresh_render_generations").is_none());
        assert!(encoded.get("semantic_retirement_frontiers").is_none());
        assert!(encoded.get("speaker_divider").is_none());
    }

    #[test]
    fn presentation_block_enforces_channel_variant_and_occupant_invariants() {
        let mut wrong_channel = block_json();
        wrong_channel["block_variant"] = json!("active_self");
        let error = OverlayPresentationSnapshot::from_json(
            json!({"blocks": [wrong_channel]}).to_string().as_str(),
        )
        .expect_err("variant/channel");
        assert_eq!(
            error.to_string(),
            "active_self blocks require channel='self'"
        );

        let mut blank_occupant = block_json();
        blank_occupant["occupant_key"] = json!("   ");
        let error = OverlayPresentationSnapshot::from_json(
            json!({"blocks": [blank_occupant]}).to_string().as_str(),
        )
        .expect_err("occupant");
        assert_eq!(error.to_string(), "occupant_key must be a non-empty string");

        let mut bad_channel = block_json();
        bad_channel["channel"] = json!("desktop");
        assert!(
            OverlayPresentationSnapshot::from_json(
                json!({"blocks": [bad_channel]}).to_string().as_str()
            )
            .is_err()
        );

        let mut negative_seq = block_json();
        negative_seq["appearance_seq"] = json!(-1);
        assert!(
            OverlayPresentationSnapshot::from_json(
                json!({"blocks": [negative_seq]}).to_string().as_str()
            )
            .is_err()
        );
    }

    #[test]
    fn unknown_speaker_styles_degrade_to_gray() {
        let mut styled = block_json();
        styled["speaker_style"] = json!("chartreuse");
        let snapshot = OverlayPresentationSnapshot::from_json(
            json!({"blocks": [styled]}).to_string().as_str(),
        )
        .expect("snapshot");
        assert_eq!(snapshot.blocks[0].speaker_style, Some(SpeakerStyle::Gray));

        let mut null_style = block_json();
        null_style["speaker_style"] = Value::Null;
        let snapshot = OverlayPresentationSnapshot::from_json(
            json!({"blocks": [null_style]}).to_string().as_str(),
        )
        .expect("snapshot");
        assert_eq!(snapshot.blocks[0].speaker_style, None);

        for (index, style) in SPEAKER_IDENTITY_STYLES.iter().enumerate() {
            let mut identity = block_json();
            identity["speaker_style"] = json!(style.as_str());
            let snapshot = OverlayPresentationSnapshot::from_json(
                json!({"blocks": [identity]}).to_string().as_str(),
            )
            .expect("snapshot");
            assert_eq!(snapshot.blocks[0].speaker_style, Some(*style), "{index}");
        }
    }

    #[test]
    fn empty_retry_objects_are_normalized_away_and_targets_are_validated() {
        let snapshot = OverlayPresentationSnapshot::from_json(
            json!({
                "native_fresh_render_generations": {},
                "native_fresh_render_targets": {},
                "native_quiet_tail_episodes": {}
            })
            .to_string()
            .as_str(),
        )
        .expect("snapshot");
        assert_eq!(snapshot, OverlayPresentationSnapshot::default());
        assert_eq!(
            snapshot.to_json().expect("encode"),
            "{\"revision\":0,\"calibration\":{\"anchor\":\"head_locked\",\"offset_x\":0.0,\"offset_y\":-0.45,\"distance\":1.1,\"text_scale\":1.0,\"background_alpha\":0.24},\"blocks\":[]}"
        );

        let manually_constructed = OverlayPresentationSnapshot {
            native_fresh_render_generations: Some(NativeFreshRenderGenerations::default()),
            ..OverlayPresentationSnapshot::default()
        };
        assert!(
            !manually_constructed
                .to_json()
                .expect("encode")
                .contains("native_fresh_render_generations")
        );

        let snapshot = OverlayPresentationSnapshot::from_json(
            json!({
                "native_fresh_render_generations": {"self": 2, "peer": 7},
                "native_fresh_render_targets": {"self": "scene:self", "peer": "peer:1:2"},
                "native_quiet_tail_episodes": {
                    "self": {"phase": "final", "generation": 3},
                    "peer": {"phase": "stream", "generation": 1}
                }
            })
            .to_string()
            .as_str(),
        )
        .expect("snapshot");
        let generations = snapshot
            .native_fresh_render_generations
            .expect("generations");
        assert_eq!(generations.self_generation, Some(2));
        assert_eq!(generations.peer, Some(7));
        let episodes = snapshot.native_quiet_tail_episodes.expect("episodes");
        assert_eq!(
            episodes.self_episode,
            Some(NativeQuietTailEpisode {
                phase: NativeQuietTailPhase::Final,
                generation: 3
            })
        );

        let error = OverlayPresentationSnapshot::from_json(
            json!({"native_fresh_render_targets": {"peer": "scene:self"}})
                .to_string()
                .as_str(),
        )
        .expect_err("self scene target on peer channel");
        assert_eq!(
            error.to_string(),
            "SELF scene coverage cannot target the PEER retry channel"
        );

        let error = OverlayPresentationSnapshot::from_json(
            json!({
                "semantic_retirement_frontiers": [
                    {"scope": "  ", "generation": 0, "order": 0, "index": 0}
                ]
            })
            .to_string()
            .as_str(),
        )
        .expect_err("frontier scope");
        assert_eq!(
            error.to_string(),
            "semantic retirement frontier scope must be non-empty"
        );
    }

    #[test]
    fn snapshot_speaker_divider_serializes_only_when_set() {
        let snapshot = OverlayPresentationSnapshot {
            speaker_divider: true,
            ..OverlayPresentationSnapshot::default()
        };
        let encoded = serde_json::to_value(&snapshot).expect("encode");
        assert_eq!(encoded["speaker_divider"], json!(true));
    }

    #[test]
    fn openvr_vendor_identity_is_pinned() {
        assert_eq!(OPENVR_VENDOR_REPOSITORY_REF, "ValveSoftware/openvr@v2.15.6");
        assert_eq!(
            OPENVR_VENDOR_DLL_SHA256.len(),
            64,
            "sha256 must be 64 hex chars"
        );
        assert!(
            OPENVR_VENDOR_DLL_SHA256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(
            OPENVR_VENDOR_SHA256_LINE,
            format!("{OPENVR_VENDOR_DLL_SHA256} *{OPENVR_RUNTIME_DLL_FILE_NAME}")
        );
        // Known-answer check for the hashing helper itself: SHA-256 of the
        // empty input and of "abc" (FIPS 180-4 test vectors).
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(!openvr_runtime_dll_matches(b"abc"));
        assert!(!openvr_runtime_dll_matches(b""));
    }
}
