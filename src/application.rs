//! Application command boundary shared by every frontend.
//!
//! The Rune GUI, the CLI, and the future local API all drive the application
//! through the same two types: an immutable [`UiSnapshot`] out and a typed
//! [`UiIntent`] in. [`UiSession`] is the only place intent validation,
//! settings transactions, and pipeline state rules live, so a rule can never
//! drift between frontends. Frontends render the snapshot and emit intents;
//! they never mutate settings, own workers, or decide routing.
//!
//! The session deliberately owns no capture, model, provider, or overlay
//! lifecycle. Start/Stop and probe execution are validated state transitions
//! here; the composition root observes the published state and runs the real
//! adapters, then publishes their results back through the `publish_*`
//! methods. That keeps the boundary testable with no GUI, microphone, model,
//! network, SteamVR, or Windows API.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::domain::{AudioSource, ComputeBackend, DeviceSummary, ProviderSlot};
use crate::locale::UiLanguage;
use crate::logging::LogMode;
pub use crate::model_catalog::ModelProgress;
pub use crate::model_catalog::ModelRole;
use crate::model_catalog::{InferenceProvider, ModelCapability, ModelDefinition, ModelTier};
use crate::model_download::DownloadError;
use crate::model_import::{DeleteOutcome, ImportOutcome, SharedCatalog, validate_import_name};
use crate::secret::{SecretString, SecretsStore, sibling_secrets_path};
use crate::settings::{
    ModelAssignment, ProviderSettings, Settings, SettingsStore, validate_device_id,
};
use crate::translation_providers::provider_config;
use std::fmt;

/// Newest transcript entries kept for the Control view; older ones drop off.
pub const MAX_TRANSCRIPTS: usize = 50;
/// Newest errors kept for the Control view.
pub const MAX_ERRORS: usize = 20;
/// Newest diagnostic log lines kept for the Diagnostics view.
pub const MAX_LOG_LINES: usize = 100;
/// Maximum length of one manual self-text submission, counted in Unicode
/// scalar values (`char`s), never bytes. Matches the composer input limit.
pub const MAX_MANUAL_TEXT_CHARS: usize = 2_000;

/// One selectable language in the adjustable registry.
///
/// The registry is data, not a frozen hardcoded list: the initial set reuses
/// PuriPuly Heart's union of its STT and translation language metadata, and
/// later model capability metadata extends it without touching intent rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LanguageInfo {
    /// ISO 639-1 code, plus `zh-CN`/`zh-TW` for the Chinese variants.
    pub code: &'static str,
    /// English display name, as in PuriPuly Heart's registry.
    pub name: &'static str,
}

/// The initial adjustable language registry (PuriPuly Heart's union set).
pub const SUPPORTED_LANGUAGES: &[LanguageInfo] = &[
    LanguageInfo {
        code: "ar",
        name: "Arabic",
    },
    LanguageInfo {
        code: "bg",
        name: "Bulgarian",
    },
    LanguageInfo {
        code: "ca",
        name: "Catalan",
    },
    LanguageInfo {
        code: "cs",
        name: "Czech",
    },
    LanguageInfo {
        code: "da",
        name: "Danish",
    },
    LanguageInfo {
        code: "de",
        name: "German",
    },
    LanguageInfo {
        code: "el",
        name: "Greek",
    },
    LanguageInfo {
        code: "en",
        name: "English",
    },
    LanguageInfo {
        code: "es",
        name: "Spanish",
    },
    LanguageInfo {
        code: "et",
        name: "Estonian",
    },
    LanguageInfo {
        code: "fi",
        name: "Finnish",
    },
    LanguageInfo {
        code: "fr",
        name: "French",
    },
    LanguageInfo {
        code: "hi",
        name: "Hindi",
    },
    LanguageInfo {
        code: "hu",
        name: "Hungarian",
    },
    LanguageInfo {
        code: "id",
        name: "Indonesian",
    },
    LanguageInfo {
        code: "it",
        name: "Italian",
    },
    LanguageInfo {
        code: "ja",
        name: "Japanese",
    },
    LanguageInfo {
        code: "ko",
        name: "Korean",
    },
    LanguageInfo {
        code: "lt",
        name: "Lithuanian",
    },
    LanguageInfo {
        code: "lv",
        name: "Latvian",
    },
    LanguageInfo {
        code: "ms",
        name: "Malay",
    },
    LanguageInfo {
        code: "nl",
        name: "Dutch",
    },
    LanguageInfo {
        code: "no",
        name: "Norwegian",
    },
    LanguageInfo {
        code: "pl",
        name: "Polish",
    },
    LanguageInfo {
        code: "pt",
        name: "Portuguese",
    },
    LanguageInfo {
        code: "ro",
        name: "Romanian",
    },
    LanguageInfo {
        code: "ru",
        name: "Russian",
    },
    LanguageInfo {
        code: "sk",
        name: "Slovak",
    },
    LanguageInfo {
        code: "sv",
        name: "Swedish",
    },
    LanguageInfo {
        code: "th",
        name: "Thai",
    },
    LanguageInfo {
        code: "tr",
        name: "Turkish",
    },
    LanguageInfo {
        code: "uk",
        name: "Ukrainian",
    },
    LanguageInfo {
        code: "vi",
        name: "Vietnamese",
    },
    LanguageInfo {
        code: "zh-CN",
        name: "Chinese (Simplified)",
    },
    LanguageInfo {
        code: "zh-TW",
        name: "Chinese (Traditional)",
    },
];

/// Normalize a user- or settings-supplied code the way PuriPuly Heart does:
/// trim, unify separators, and canonicalize the Chinese variants.
pub fn normalize_language_code(code: &str) -> String {
    let normalized = code.trim().replace('_', "-");
    match normalized.to_ascii_lowercase().as_str() {
        "zh-cn" => "zh-CN".to_owned(),
        "zh-tw" => "zh-TW".to_owned(),
        _ => normalized,
    }
}

/// The registry entry for `code`, if it is selectable.
pub fn language_info(code: &str) -> Option<&'static LanguageInfo> {
    let normalized = normalize_language_code(code);
    SUPPORTED_LANGUAGES
        .iter()
        .find(|info| info.code == normalized)
}

/// Whether `code` selects a registry language.
pub fn is_supported_language(code: &str) -> bool {
    language_info(code).is_some()
}

/// The capture lifecycle as the Control view renders it. `Stopped` and
/// `Failed` are the only resting states: `Starting`/`Stopping` are
/// transitions the composition root's capture runtime drives to completion,
/// and `Failed` is a run that ended without a requested stop (see
/// [`CaptureEvent`]). The state is in-memory only; a process restart always
/// begins `Stopped`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineState {
    #[default]
    Stopped,
    /// A Start intent was validated; the capture runtime is loading the model
    /// and starting the helper.
    Starting,
    /// Capture is up and transcribing.
    Running,
    /// A Stop intent was validated; the capture runtime is tearing down.
    Stopping,
    /// The run could not start or ended abnormally; the reason is in the
    /// error list. Start is allowed again from here.
    Failed,
}

impl PipelineState {
    /// Whether the pipeline is admitting or tearing down work, so channel and
    /// source-language changes are locked.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }
}

/// Typed feedback from the composition root's capture runtime — the only way
/// worker state and results enter the session. The runtime produces these;
/// the session's [`UiSession::apply_capture_event`] is the single place their
/// state rules live, so a late or duplicated event can never corrupt the
/// lifecycle. Transcripts and log lines follow the same privacy rules as the
/// rest of the snapshot: never credentials, payloads, or raw audio.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureEvent {
    /// Capture is up: the model loaded and the helper started.
    Started,
    /// The run could not start (model, VAD, helper, resolution, or
    /// translation configuration). The reason is sanitized.
    StartFailed(String),
    /// Teardown after a requested stop completed.
    Stopped,
    /// The run ended abnormally (source failure, target exit, or worker
    /// loss). The reason is sanitized.
    Failed(String),
    /// One completed self or peer transcript.
    Transcript(TranscriptEntry),
    /// One sanitized diagnostic line for the Diagnostics view.
    Log(LogLevel, String),
    /// One sanitized error that did not end the run (for example a VAD/ASR
    /// failure on one utterance; completed transcripts are still published).
    Error(String),
    /// A validated manual self-text submission finished processing; its
    /// transcript (with source and any translation or translation error) has
    /// been published.
    ManualTextCompleted,
    /// A validated manual self-text submission could not be processed at all
    /// (for example the capture worker exited). The reason is sanitized.
    ManualTextFailed(String),
}

/// Pending state of the manual self-text composer. At most one submission is
/// in flight; duplicates are rejected until a completion or failure outcome
/// arrives.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManualTextState {
    #[default]
    Idle,
    /// Validated and handed to the composition root's capture worker.
    Pending,
}

impl ManualTextState {
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }
}

/// One speech channel as the Control and Settings views render it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChannelSnapshot {
    pub enabled: bool,
    /// Manually selected source language; `None` until one is chosen.
    pub source_language: Option<String>,
    /// Selected ASR model id; `None` resolves to the default Whisper model.
    pub model: Option<String>,
    pub backend: ComputeBackend,
    /// Persistent Vulkan PCI device id; `None` is automatic (and always
    /// `None` when `backend` is `Cpu`).
    pub device_id: Option<String>,
}

impl ChannelSnapshot {
    /// The resolved ASR model id for this channel.
    pub fn effective_model(&self) -> &str {
        self.model.as_deref().unwrap_or("whisper-large-v3-turbo")
    }
}

/// One VAD channel assignment as the Settings view renders it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VadChannelSnapshot {
    /// Selected VAD model id; `None` resolves to the default Silero 6.2 model.
    pub model: Option<String>,
    pub backend: ComputeBackend,
    /// Persistent Vulkan PCI device id; `None` is automatic (and always
    /// `None` when `backend` is `Cpu`).
    pub device_id: Option<String>,
}

impl VadChannelSnapshot {
    /// The resolved VAD model id for this channel.
    pub fn effective_model(&self) -> &str {
        self.model.as_deref().unwrap_or("silero-vad-v6.2")
    }
}

/// Readiness of one translation provider slot, computed locally without any
/// network request. `Ready` means the nonsecret configuration passes the
/// adapter's validation and the named plaintext secret entry is non-empty.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderReadiness {
    #[default]
    NotConfigured,
    Ready,
    Unusable,
}

/// One translation provider slot as the Settings view renders it. Only
/// nonsecret settings and the boolean presence of the secret are exposed.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderSlotSnapshot {
    pub config: Option<ProviderSettings>,
    pub secret_configured: bool,
    pub readiness: ProviderReadiness,
    /// Sanitized configuration/readiness problem; never a secret value or URL.
    pub problem: Option<String>,
}

/// Primary and backup provider slots as rendered by the Settings window.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderSlotsSnapshot {
    pub primary: ProviderSlotSnapshot,
    pub backup: ProviderSlotSnapshot,
}

/// Translation stage as the Control and Settings views render it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranslationSnapshot {
    pub enabled: bool,
    pub self_target: String,
    pub peer_target: String,
    pub providers: ProviderSlotsSnapshot,
}

/// One completed transcript line in the Control view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub source: AudioSource,
    pub text: String,
    /// Translated text, when translation produced one.
    pub translation: Option<String>,
    /// Target language of `translation`.
    pub target_language: Option<String>,
    /// Translation failure shown in place of a translation; the untranslated
    /// text is never silently routed onward.
    pub error: Option<String>,
}

/// One error line in the Control view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiError {
    pub message: String,
}

/// Which diagnostics probe to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeKind {
    /// Lightweight local diagnostics; no models or VRChat required.
    System,
    /// Explicit full peer capture smoke.
    Capture,
}

/// Probe execution state in the Diagnostics view.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeState {
    #[default]
    Idle,
    /// Validated and waiting for the composition root to execute it.
    Running {
        kind: ProbeKind,
    },
    Completed {
        kind: ProbeKind,
        /// One-line human summary of the structured report.
        summary: String,
        /// Portable path of the machine-readable JSON report, when written.
        report_path: Option<String>,
    },
    Failed {
        kind: ProbeKind,
        message: String,
    },
}

/// Severity of one diagnostic log line.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

/// One diagnostic log line in the Diagnostics view. Never a transcript,
/// credential, or payload; the same privacy rules as file logging apply.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub level: LogLevel,
    pub message: String,
}

/// The honest state of one catalog model. `Verified` is only ever published
/// after the exact byte count and SHA-256 passed; a file merely existing at
/// the install path is `Unverified`, never `Verified`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelState {
    /// Nothing is known beyond the catalog definition: no inventory was
    /// injected, or the file was never inspected this session.
    #[default]
    Unknown,
    /// The composition root inspected the install path and found no file.
    NotInstalled,
    /// A file exists at the install path, but its bytes have not passed
    /// exact size + SHA-256 verification this session.
    Unverified,
    /// A preparation (download + verify, or re-verify) is in flight.
    Preparing,
    /// Exact size + SHA-256 verification passed this session.
    Verified,
    /// The last preparation failed; the reason is sanitized.
    Failed(String),
}

/// One catalog model as the Model catalog window renders it. Built-ins come
/// from the pinned definitions; imported entries come from the shared catalog.
/// The state is the session's honest knowledge about the installed artifact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    /// Stable built-in string id or content-derived imported id.
    pub id: String,
    /// Display name (built-in technical name or user-chosen imported name).
    pub name: String,
    pub role: ModelRole,
    /// Explicit inference provider resolved from the catalog record.
    pub provider: InferenceProvider,
    /// Typed assignable capability (ASR or causal streaming VAD).
    #[serde(default)]
    pub capability: ModelCapability,
    /// Default shortlist vs extended quantization/version choice.
    #[serde(default)]
    pub tier: ModelTier,
    /// Upstream GGUF architecture for built-ins (`whisper`, `silero`,
    /// `firered`); `None` for user-imported records.
    #[serde(default)]
    pub architecture: Option<String>,
    /// The exact pinned byte count of the artifact.
    pub bytes: u64,
    /// `true` for the pinned download definitions, `false` for imports.
    pub builtin: bool,
    pub state: ModelState,
    /// Coalesced byte progress, present only while `state` is `Preparing`.
    #[serde(default)]
    pub progress: Option<ModelProgress>,
}

/// The catalog definitions as fresh snapshot entries, all `Unknown` until the
/// composition root injects an inventory or a preparation completes.
fn initial_model_entries() -> Vec<ModelEntry> {
    crate::model_catalog::DEFINITIONS
        .iter()
        .map(|definition| ModelEntry {
            id: definition.id.to_owned(),
            name: definition.display_name.to_owned(),
            role: definition.role,
            provider: definition.provider,
            capability: definition.capability,
            tier: definition.tier,
            architecture: Some(definition.architecture.to_owned()),
            bytes: definition.bytes,
            builtin: true,
            state: ModelState::Unknown,
            progress: None,
        })
        .collect()
}

/// Display name for a built-in catalog id, or the id itself for imports and
/// unknown ids.
pub fn model_display_name(id: &str) -> &str {
    ModelDefinition::display_name_for(id)
}

/// Typed preparation failure: cancellation restores the prior honest state
/// instead of surfacing as a failed download.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreparationError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for PreparationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "model preparation was cancelled"),
            Self::Failed(reason) => write!(formatter, "{reason}"),
        }
    }
}

impl From<DownloadError> for PreparationError {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Cancelled => Self::Cancelled,
            other => Self::Failed(other.to_string()),
        }
    }
}

/// In-flight or completed outcome of an explicit GGUF import. Carries no
/// source path or filename.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImportState {
    #[default]
    Idle,
    Importing {
        role: ModelRole,
        name: String,
    },
    Imported {
        id: String,
        already_exists: bool,
    },
    Failed(String),
}

/// In-flight or completed outcome of an explicit model deletion. Built-in
/// deletion removes only the installed artifact; imported deletion removes
/// both the artifact and its catalog record after the Settings assignment
/// check.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeleteState {
    #[default]
    Idle,
    Deleting {
        id: String,
    },
    Deleted {
        id: String,
    },
    Failed {
        id: String,
        reason: String,
    },
}

/// The typed result of applying one [`UiIntent`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IntentOutcome {
    /// The intent was applied and the settings transaction persisted.
    Saved { intent: UiIntent },
    /// The intent was applied; nothing needed persistence.
    Applied { intent: UiIntent },
    /// The intent was applied but persisting failed, so the settings were
    /// rolled back to their previous complete state.
    Reverted { intent: UiIntent, reason: String },
    /// The intent failed validation; nothing changed.
    Rejected { intent: UiIntent, reason: String },
    /// A secret-bearing intent was persisted. Only the slot is recorded: the
    /// secret-bearing intent itself never enters a snapshot, Debug output,
    /// or CLI JSON.
    SecretSaved { slot: ProviderSlot },
    /// A secret-bearing intent failed validation or persistence; redacted to
    /// its slot for the same reason.
    SecretFailed { slot: ProviderSlot, reason: String },
}

impl IntentOutcome {
    /// Whether the intent changed application state.
    pub fn is_applied(&self) -> bool {
        matches!(
            self,
            Self::Saved { .. } | Self::Applied { .. } | Self::SecretSaved { .. }
        )
    }

    /// The rejection or rollback reason, when there is one.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Reverted { reason, .. }
            | Self::Rejected { reason, .. }
            | Self::SecretFailed { reason, .. } => Some(reason),
            Self::Saved { .. } | Self::Applied { .. } | Self::SecretSaved { .. } => None,
        }
    }
}

/// Everything a frontend may render. Immutable once published: a frontend
/// clones it and never reaches behind it into settings, workers, or adapters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiSnapshot {
    /// Monotonic publication counter; a frontend can detect stale frames.
    pub revision: u64,
    pub pipeline: PipelineState,
    pub self_channel: ChannelSnapshot,
    pub peer_channel: ChannelSnapshot,
    pub self_vad: VadChannelSnapshot,
    pub peer_vad: VadChannelSnapshot,
    /// Compute devices enumerated by the composition root and injected into
    /// the session. Application and views never enumerate native devices.
    pub devices: Vec<DeviceSummary>,
    pub translation: TranslationSnapshot,
    pub overlay_enabled: bool,
    pub ui_language: UiLanguage,
    /// The persisted logging mode; the composition root applies changes to
    /// the process logger after the settings transaction succeeds.
    pub log_mode: LogMode,
    pub transcripts: Vec<TranscriptEntry>,
    pub errors: Vec<UiError>,
    pub models: Vec<ModelEntry>,
    /// Honest in-flight or completed explicit GGUF import state.
    pub import: ImportState,
    /// In-flight or completed explicit model deletion state.
    pub delete: DeleteState,
    /// Read-only fallback warning when the imported catalog file could not be
    /// loaded safely; never contains file contents or source paths.
    pub catalog_warning: Option<String>,
    pub probe: ProbeState,
    pub logs: Vec<LogEntry>,
    /// Honest in-flight state of the manual self-text composer. The draft
    /// text itself is GUI-local and never enters the snapshot.
    pub manual_text: ManualTextState,
    /// Settings-load warning (repaired fields, read-only fallback), if any.
    pub settings_warning: Option<String>,
    /// Plaintext `secrets.json` load warning (read-only refusal after an
    /// invalid read), if any. Never contains a secret value.
    pub secrets_warning: Option<String>,
    /// Typed result of the most recently applied intent.
    pub last_outcome: Option<IntentOutcome>,
}

impl UiSnapshot {
    /// Whether a model download/re-verification or GGUF import is in flight.
    pub fn import_is_busy(&self) -> bool {
        matches!(self.import, ImportState::Importing { .. })
            || matches!(self.delete, DeleteState::Deleting { .. })
            || self.models.iter().any(|m| m.state == ModelState::Preparing)
    }
}

/// One typed command from any frontend.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiIntent {
    SetSelfEnabled(bool),
    SetPeerEnabled(bool),
    /// Set or clear (`None`) a channel's manually selected source language.
    SetSourceLanguage {
        source: AudioSource,
        language: Option<String>,
    },
    SetTargetLanguage {
        source: AudioSource,
        language: String,
    },
    SetTranslationEnabled(bool),
    SetOverlayEnabled(bool),
    SetUiLanguage(UiLanguage),
    /// Select a channel's ASR model from the catalog. `None` is the documented
    /// default: the pinned Whisper large-v3-turbo. Only catalog ASR models are
    /// accepted, and changes are rejected while the pipeline is active.
    SetAsrModel {
        source: AudioSource,
        model: Option<String>,
    },
    /// Set a channel's ASR compute backend. Switching to CPU clears any
    /// Vulkan device id; switching to Vulkan defaults to automatic selection
    /// unless a device is already saved. Locked while the pipeline is active.
    SetAsrBackend {
        source: AudioSource,
        backend: ComputeBackend,
    },
    /// Set a channel's persistent Vulkan device id (`None` = automatic).
    /// Rejected on CPU and while the pipeline is active.
    SetAsrDevice {
        source: AudioSource,
        device_id: Option<String>,
    },
    /// Select a channel's VAD model (`None` = pinned Silero VAD 6.2).
    /// Only catalog VAD models are accepted; locked while active.
    SetVadModel {
        source: AudioSource,
        model: Option<String>,
    },
    /// Set a channel's independent VAD compute backend. Switching to CPU
    /// clears any Vulkan device id. Locked while the pipeline is active.
    SetVadBackend {
        source: AudioSource,
        backend: ComputeBackend,
    },
    /// Set a channel's persistent Vulkan VAD device id (`None` = automatic).
    /// Rejected on CPU and while the pipeline is active.
    SetVadDevice {
        source: AudioSource,
        device_id: Option<String>,
    },
    /// Persist a logging mode. The composition root applies the change to the
    /// process logger after the transaction succeeds; a runtime application
    /// failure is published as an error without rolling the setting back.
    SetLogMode(LogMode),
    /// Persist one slot's validated nonsecret provider configuration. The
    /// other slot is untouched; no network request is made.
    SaveProviderConfig {
        slot: ProviderSlot,
        config: ProviderSettings,
    },
    /// Remove one slot's nonsecret configuration without touching the other
    /// slot or deleting named entries from `secrets.json`.
    RemoveProviderConfig {
        slot: ProviderSlot,
    },
    /// Atomically write one plaintext API key into `secrets.json`. The
    /// outcome is always redacted to `SecretSaved`/`SecretFailed { slot }`,
    /// and API keys are never accepted on CLI commands.
    SetProviderSecret {
        slot: ProviderSlot,
        secret_name: String,
        api_key: SecretString,
    },
    Start,
    Stop,
    /// Explicitly download and verify one catalog model from a pinned host
    /// mapping (exact size + SHA-256). Never automatic: only this intent
    /// starts a preparation, and at most one runs at a time.
    PrepareModel {
        id: String,
    },
    /// Cancel the active preparation for `id`. Cancellation is distinct from
    /// failure and restores the honest prior install state.
    CancelPreparation {
        id: String,
    },
    /// Delete one catalog model: built-ins remove only their installed
    /// artifact; imported models remove both artifact and catalog record, and
    /// are rejected while assigned to any ASR/VAD channel.
    DeleteModel {
        id: String,
    },
    /// Explicitly import a user-picked GGUF into `var/models` as `role` with
    /// the chosen display `name`. The native file picker runs in the
    /// composition root's worker port; no path travels in the intent or
    /// snapshot. Shares the one-job bound with [`UiIntent::PrepareModel`].
    ImportGguf {
        role: ModelRole,
        name: String,
    },
    RunProbe {
        kind: ProbeKind,
    },
    ClearTranscripts,
    /// Submit manual self text. Bypasses microphone/VAD/ASR and works while
    /// capture is stopped or the self channel toggle is off, but always uses
    /// the manually selected self source language and the shared self
    /// translation/output policy. Peer manual input does not exist.
    SubmitManualText {
        text: String,
    },
}

/// The application command processor: the single owner of intent validation,
/// settings transactions, and pipeline/probe state rules.
pub struct UiSession {
    store: SettingsStore,
    secrets_store: SecretsStore,
    settings: Settings,
    self_enabled: bool,
    peer_enabled: bool,
    pipeline: PipelineState,
    transcripts: VecDeque<TranscriptEntry>,
    errors: VecDeque<UiError>,
    models: Vec<ModelEntry>,
    catalog: Option<SharedCatalog>,
    import: ImportState,
    delete: DeleteState,
    /// Monotonic generation of the latest prepare/cancel transition, so a
    /// stale worker completion can never overwrite a newer preparation.
    preparation_generation: u64,
    /// `(generation, model id, prior state)` for the active preparation.
    active_preparation: Option<(u64, String, ModelState)>,
    devices: Vec<DeviceSummary>,
    probe: ProbeState,
    logs: VecDeque<LogEntry>,
    manual_text: ManualTextState,
    revision: u64,
    last_outcome: Option<IntentOutcome>,
}

impl UiSession {
    /// Open a session over an injected settings store. The store is built by
    /// the composition root (real portable paths in the app, a temporary
    /// directory in tests); the session never discovers paths itself.
    pub fn new(store: SettingsStore) -> Self {
        let secrets_store = SecretsStore::load(&sibling_secrets_path(&store));
        let settings = store.settings().clone();
        Self {
            store,
            secrets_store,
            settings,
            self_enabled: true,
            peer_enabled: true,
            pipeline: PipelineState::Stopped,
            transcripts: VecDeque::new(),
            errors: VecDeque::new(),
            models: initial_model_entries(),
            catalog: None,
            import: ImportState::Idle,
            delete: DeleteState::Idle,
            preparation_generation: 0,
            active_preparation: None,
            devices: Vec::new(),
            probe: ProbeState::Idle,
            logs: VecDeque::new(),
            manual_text: ManualTextState::Idle,
            revision: 0,
            last_outcome: None,
        }
    }

    /// Inject the composition root's explicitly located secrets store (the
    /// portable `var/data_user/secrets.json` beside `settings.json`).
    pub fn with_secrets_store(mut self, secrets_store: SecretsStore) -> Self {
        self.secrets_store = secrets_store;
        self
    }

    /// Inject the shared imported-model catalog owned by the composition root.
    pub fn with_catalog_store(mut self, catalog: SharedCatalog) -> Self {
        self.catalog = Some(catalog);
        self.sync_catalog_models();
        self
    }

    /// Re-read imported records from the shared catalog, preserving the honest
    /// state already tracked for each known id and adding new imports as
    /// `Unknown` until an inventory or import completion reports them.
    fn sync_catalog_models(&mut self) {
        let Some(catalog) = &self.catalog else {
            return;
        };
        for record in catalog.records() {
            if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == record.id) {
                entry.name = record.name;
                entry.role = record.role;
                entry.provider = record.provider;
                entry.capability = record.role.into();
                entry.tier = ModelTier::Extended;
                entry.architecture = None;
                entry.bytes = record.bytes;
                entry.builtin = false;
            } else {
                self.models.push(ModelEntry {
                    id: record.id,
                    name: record.name,
                    role: record.role,
                    provider: record.provider,
                    capability: record.role.into(),
                    tier: ModelTier::Extended,
                    architecture: None,
                    bytes: record.bytes,
                    builtin: false,
                    state: ModelState::Unknown,
                    progress: None,
                });
            }
        }
    }

    fn model_for_role(&self, id: &str, role: ModelRole) -> Result<(), String> {
        if let Some(definition) = ModelDefinition::by_id(id) {
            if definition.role != role {
                return Err(format!("{id} is not {} model", role.article_noun()));
            }
            return Ok(());
        }
        if let Some(catalog) = &self.catalog {
            catalog.for_role(id, role).map(|_| ())
        } else {
            Err(format!("unknown model: {id}"))
        }
    }

    /// Read-only access to the plaintext secrets store for composition roots
    /// and diagnostics. Views only receive `ProviderSlotSnapshot` booleans.
    pub fn secrets_store(&self) -> &SecretsStore {
        &self.secrets_store
    }

    /// Publish the current immutable snapshot.
    pub fn snapshot(&self) -> UiSnapshot {
        let providers = &self.settings.translation.providers;
        UiSnapshot {
            revision: self.revision,
            pipeline: self.pipeline,
            self_channel: channel_snapshot(
                &self.settings.transcription.self_channel,
                self.self_enabled,
            ),
            peer_channel: channel_snapshot(
                &self.settings.transcription.peer_channel,
                self.peer_enabled,
            ),
            self_vad: vad_snapshot(&self.settings.vad.self_channel),
            peer_vad: vad_snapshot(&self.settings.vad.peer_channel),
            devices: self.devices.clone(),
            translation: TranslationSnapshot {
                enabled: self.settings.translation.enabled,
                self_target: self.settings.translation.self_target_language.clone(),
                peer_target: self.settings.translation.peer_target_language.clone(),
                providers: ProviderSlotsSnapshot {
                    primary: self.provider_slot_snapshot(providers.primary.as_ref()),
                    backup: self.provider_slot_snapshot(providers.backup.as_ref()),
                },
            },
            overlay_enabled: self.settings.overlay.enabled,
            ui_language: self.settings.ui.language,
            log_mode: self.settings.logging.mode,
            transcripts: self.transcripts.iter().cloned().collect(),
            errors: self.errors.iter().cloned().collect(),
            models: self.models.clone(),
            import: self.import.clone(),
            delete: self.delete.clone(),
            catalog_warning: self.catalog.as_ref().and_then(|catalog| catalog.warning()),
            probe: self.probe.clone(),
            logs: self.logs.iter().cloned().collect(),
            manual_text: self.manual_text,
            settings_warning: self.store.warning().map(str::to_owned),
            secrets_warning: self.secrets_store.warning().map(str::to_owned),
            last_outcome: self.last_outcome.clone(),
        }
    }

    fn provider_slot_snapshot(&self, config: Option<&ProviderSettings>) -> ProviderSlotSnapshot {
        let Some(config) = config else {
            return ProviderSlotSnapshot {
                secret_configured: false,
                ..ProviderSlotSnapshot::default()
            };
        };
        let secret_configured = self.secrets_store.is_configured(&config.secret);
        match provider_config(config, self.secrets_store.secrets()) {
            Ok(_) => ProviderSlotSnapshot {
                config: Some(config.clone()),
                secret_configured,
                readiness: ProviderReadiness::Ready,
                problem: None,
            },
            Err(problem) => ProviderSlotSnapshot {
                config: Some(config.clone()),
                secret_configured,
                readiness: ProviderReadiness::Unusable,
                problem: Some(problem),
            },
        }
    }

    /// The settings this session would persist; read-only for frontends.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Inject the composition root's enumerated compute devices. Application
    /// and views never enumerate native devices themselves; devices without a
    /// persistent `device_id` stay informational and are never indexed.
    pub fn publish_devices(&mut self, mut devices: Vec<DeviceSummary>) {
        devices.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .then_with(|| b.device_id.is_some().cmp(&a.device_id.is_some()))
                .then_with(|| a.device_id.cmp(&b.device_id))
                .then_with(|| a.name.cmp(&b.name))
        });
        devices.dedup_by(|a, b| {
            a.kind == b.kind && a.device_id.is_some() && a.device_id == b.device_id
        });
        self.devices = devices;
        self.revision += 1;
    }

    /// Validate one intent, perform its transaction, and record the typed
    /// result. This is the only mutation entry point for frontends.
    pub fn apply(&mut self, intent: UiIntent) -> IntentOutcome {
        let outcome = match &intent {
            UiIntent::SetSelfEnabled(enabled) => self.set_channel_enabled(true, *enabled, &intent),
            UiIntent::SetPeerEnabled(enabled) => self.set_channel_enabled(false, *enabled, &intent),
            UiIntent::SetSourceLanguage { source, language } => {
                self.set_source_language(*source, language.clone(), &intent)
            }
            UiIntent::SetTargetLanguage { source, language } => {
                self.set_target_language(*source, language, &intent)
            }
            UiIntent::SetTranslationEnabled(enabled) => {
                self.settings.translation.enabled = *enabled;
                self.persist(intent.clone())
            }
            UiIntent::SetOverlayEnabled(enabled) => {
                self.settings.overlay.enabled = *enabled;
                self.persist(intent.clone())
            }
            UiIntent::SetUiLanguage(language) => {
                self.settings.ui.language = *language;
                self.persist(intent.clone())
            }
            UiIntent::SetAsrModel { source, model } => {
                self.set_model(ModelRole::Asr, *source, model.clone(), &intent)
            }
            UiIntent::SetAsrBackend { source, backend } => {
                self.set_backend(ModelRole::Asr, *source, *backend, &intent)
            }
            UiIntent::SetAsrDevice { source, device_id } => {
                self.set_device(ModelRole::Asr, *source, device_id.clone(), &intent)
            }
            UiIntent::SetVadModel { source, model } => {
                self.set_model(ModelRole::Vad, *source, model.clone(), &intent)
            }
            UiIntent::SetVadBackend { source, backend } => {
                self.set_backend(ModelRole::Vad, *source, *backend, &intent)
            }
            UiIntent::SetVadDevice { source, device_id } => {
                self.set_device(ModelRole::Vad, *source, device_id.clone(), &intent)
            }
            UiIntent::SetLogMode(mode) => {
                self.settings.logging.mode = *mode;
                self.persist(intent.clone())
            }
            UiIntent::SaveProviderConfig { slot, config } => {
                self.save_provider_config(*slot, config.clone(), &intent)
            }
            UiIntent::RemoveProviderConfig { slot } => self.remove_provider_config(*slot, &intent),
            UiIntent::SetProviderSecret {
                slot,
                secret_name,
                api_key,
            } => self.set_provider_secret(*slot, secret_name, api_key),
            UiIntent::Start => self.start(&intent),
            UiIntent::Stop => self.stop(&intent),
            UiIntent::PrepareModel { id } => self.prepare_model(id, &intent),
            UiIntent::CancelPreparation { id } => self.cancel_preparation(id, &intent),
            UiIntent::DeleteModel { id } => self.delete_model(id, &intent),
            UiIntent::ImportGguf { role, name } => self.import_gguf(*role, name, &intent),
            UiIntent::RunProbe { kind } => self.run_probe(*kind, &intent),
            UiIntent::ClearTranscripts => {
                self.transcripts.clear();
                IntentOutcome::Applied {
                    intent: intent.clone(),
                }
            }
            UiIntent::SubmitManualText { text } => self.submit_manual_text(text, &intent),
        };
        if outcome.is_applied() {
            self.revision += 1;
        }
        self.last_outcome = Some(outcome.clone());
        outcome
    }

    fn set_channel_enabled(
        &mut self,
        is_self: bool,
        enabled: bool,
        intent: &UiIntent,
    ) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "stop the pipeline before changing channels".to_owned(),
            };
        }
        if is_self {
            self.self_enabled = enabled;
        } else {
            self.peer_enabled = enabled;
        }
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    fn set_source_language(
        &mut self,
        source: AudioSource,
        language: Option<String>,
        intent: &UiIntent,
    ) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "stop the pipeline before changing source languages".to_owned(),
            };
        }
        let normalized = match language {
            Some(code) => match language_info(&code) {
                Some(info) => Some(info.code.to_owned()),
                None => {
                    return IntentOutcome::Rejected {
                        intent: intent.clone(),
                        reason: format!("unsupported source language: {code}"),
                    };
                }
            },
            None => None,
        };
        let channel = match source {
            AudioSource::SelfSource => &mut self.settings.transcription.self_channel,
            AudioSource::Peer => &mut self.settings.transcription.peer_channel,
        };
        channel.language = normalized;
        self.persist(intent.clone())
    }

    fn set_target_language(
        &mut self,
        source: AudioSource,
        language: &str,
        intent: &UiIntent,
    ) -> IntentOutcome {
        let Some(info) = language_info(language) else {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: format!("unsupported target language: {language}"),
            };
        };
        match source {
            AudioSource::SelfSource => {
                self.settings.translation.self_target_language = info.code.to_owned();
            }
            AudioSource::Peer => {
                self.settings.translation.peer_target_language = info.code.to_owned();
            }
        }
        self.persist(intent.clone())
    }

    fn assignment_for(&mut self, role: ModelRole, source: AudioSource) -> &mut ModelAssignment {
        match (role, source) {
            (ModelRole::Asr, AudioSource::SelfSource) => {
                &mut self.settings.transcription.self_channel.assignment
            }
            (ModelRole::Asr, AudioSource::Peer) => {
                &mut self.settings.transcription.peer_channel.assignment
            }
            (ModelRole::Vad, AudioSource::SelfSource) => &mut self.settings.vad.self_channel,
            (ModelRole::Vad, AudioSource::Peer) => &mut self.settings.vad.peer_channel,
        }
    }

    fn set_model(
        &mut self,
        role: ModelRole,
        source: AudioSource,
        model: Option<String>,
        intent: &UiIntent,
    ) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: format!("stop the pipeline before changing {} models", role.label()),
            };
        }
        let normalized = match model {
            // `None` resolves to the role's pinned default model.
            None => None,
            Some(id) => match self.model_for_role(&id, role) {
                Ok(()) => Some(id),
                Err(reason) => {
                    return IntentOutcome::Rejected {
                        intent: intent.clone(),
                        reason,
                    };
                }
            },
        };
        self.assignment_for(role, source).model = normalized;
        self.persist(intent.clone())
    }

    fn set_backend(
        &mut self,
        role: ModelRole,
        source: AudioSource,
        backend: ComputeBackend,
        intent: &UiIntent,
    ) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "stop the pipeline before changing compute backends".to_owned(),
            };
        }
        let assignment = self.assignment_for(role, source);
        assignment.backend = backend;
        if backend == ComputeBackend::Cpu {
            assignment.device_id = None;
        }
        self.persist(intent.clone())
    }

    fn set_device(
        &mut self,
        role: ModelRole,
        source: AudioSource,
        device_id: Option<String>,
        intent: &UiIntent,
    ) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "stop the pipeline before changing compute devices".to_owned(),
            };
        }
        if self.assignment_for(role, source).backend != ComputeBackend::Vulkan {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "select the Vulkan backend before choosing a Vulkan device".to_owned(),
            };
        }
        if let Some(device_id) = &device_id
            && let Err(reason) = validate_device_id(device_id)
        {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason,
            };
        }
        self.assignment_for(role, source).device_id = device_id;
        self.persist(intent.clone())
    }

    /// Validate and atomically persist one provider slot's nonsecret
    /// configuration. The other slot is untouched, and no network request
    /// is made; edited settings and secrets apply on the next provider load.
    fn save_provider_config(
        &mut self,
        slot: ProviderSlot,
        config: ProviderSettings,
        intent: &UiIntent,
    ) -> IntentOutcome {
        let normalized = ProviderSettings {
            base_url: config.base_url.trim().to_owned(),
            model: config.model.trim().to_owned(),
            ..config
        };
        if let Err(reason) = normalized.validate() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason,
            };
        }
        *self.settings.translation.providers.slot_mut(slot) = Some(normalized);
        self.persist(intent.clone())
    }

    fn remove_provider_config(&mut self, slot: ProviderSlot, intent: &UiIntent) -> IntentOutcome {
        *self.settings.translation.providers.slot_mut(slot) = None;
        self.persist(intent.clone())
    }

    /// Persist one plaintext API key into `secrets.json`. Every return path
    /// uses a redacted outcome variant so the secret-bearing intent can never
    /// enter `UiSnapshot`, `last_outcome`, CLI JSON, or Debug output.
    fn set_provider_secret(
        &mut self,
        slot: ProviderSlot,
        secret_name: &str,
        api_key: &SecretString,
    ) -> IntentOutcome {
        let Some(config) = self.settings.translation.providers.get(slot) else {
            return IntentOutcome::SecretFailed {
                slot,
                reason: "save a valid provider configuration before setting its API key".to_owned(),
            };
        };
        if let Err(reason) = config.validate() {
            return IntentOutcome::SecretFailed { slot, reason };
        }
        if secret_name != config.secret {
            return IntentOutcome::SecretFailed {
                slot,
                reason: "the secret name does not match the provider configuration".to_owned(),
            };
        }
        match self.secrets_store.set(secret_name, api_key.clone()) {
            Ok(()) => IntentOutcome::SecretSaved { slot },
            Err(reason) => IntentOutcome::SecretFailed { slot, reason },
        }
    }

    /// Publish a redacted secret-update failure when a paired provider
    /// configuration save in the same GUI batch was rejected or reverted.
    /// The plaintext key is never passed here and never written to disk.
    pub fn reject_provider_secret(&mut self, slot: ProviderSlot, reason: impl Into<String>) {
        self.last_outcome = Some(IntentOutcome::SecretFailed {
            slot,
            reason: reason.into(),
        });
    }

    fn start(&mut self, intent: &UiIntent) -> IntentOutcome {
        match self.pipeline {
            PipelineState::Stopped | PipelineState::Failed => {}
            PipelineState::Starting | PipelineState::Running => {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: "the pipeline is already starting or running".to_owned(),
                };
            }
            PipelineState::Stopping => {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: "the pipeline is stopping".to_owned(),
                };
            }
        }
        if !self.self_enabled && !self.peer_enabled {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "enable the self or peer channel before starting".to_owned(),
            };
        }
        for (enabled, channel, name) in [
            (
                self.self_enabled,
                &self.settings.transcription.self_channel,
                "self",
            ),
            (
                self.peer_enabled,
                &self.settings.transcription.peer_channel,
                "peer",
            ),
        ] {
            if enabled && channel.language.is_none() {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: format!("select a {name} source language before starting"),
                };
            }
            if enabled
                && let Err(reason) = channel
                    .assignment
                    .validate_with(ModelRole::Asr, |id, role| self.model_for_role(id, role))
            {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: format!("invalid {name} ASR assignment: {reason}"),
                };
            }
            if enabled
                && let Some(id) = &channel.assignment.model
                && let Err(reason) = self.installed_model_check(id, ModelRole::Asr)
            {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: format!("invalid {name} ASR assignment: {reason}"),
                };
            }
        }
        for (enabled, assignment, name) in [
            (self.self_enabled, &self.settings.vad.self_channel, "self"),
            (self.peer_enabled, &self.settings.vad.peer_channel, "peer"),
        ] {
            if enabled
                && let Err(reason) = assignment
                    .validate_with(ModelRole::Vad, |id, role| self.model_for_role(id, role))
            {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: format!("invalid {name} VAD assignment: {reason}"),
                };
            }
            if enabled
                && let Some(id) = &assignment.model
                && let Err(reason) = self.installed_model_check(id, ModelRole::Vad)
            {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason: format!("invalid {name} VAD assignment: {reason}"),
                };
            }
        }
        // The transition is only validated here; the composition root's
        // capture runtime observes `Starting` and publishes the outcome.
        self.pipeline = PipelineState::Starting;
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    fn stop(&mut self, intent: &UiIntent) -> IntentOutcome {
        match self.pipeline {
            PipelineState::Starting | PipelineState::Running => {
                self.pipeline = PipelineState::Stopping;
                IntentOutcome::Applied {
                    intent: intent.clone(),
                }
            }
            PipelineState::Stopping => IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "the pipeline is already stopping".to_owned(),
            },
            PipelineState::Stopped | PipelineState::Failed => IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "the pipeline is not running".to_owned(),
            },
        }
    }

    /// Validate one manual self-text submission. It never requires an ASR
    /// model, microphone, or the self capture toggle, and is allowed in every
    /// pipeline state (active capture accepts manual commands too), but it
    /// always requires the manually selected self source language and allows
    /// at most one submission in flight.
    fn submit_manual_text(&mut self, text: &str, intent: &UiIntent) -> IntentOutcome {
        if self.manual_text.is_pending() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "a manual text submission is already in flight".to_owned(),
            };
        }
        if self.settings.transcription.self_channel.language.is_none() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "select a self source language before sending manual text".to_owned(),
            };
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "manual text cannot be empty".to_owned(),
            };
        }
        if trimmed.chars().count() > MAX_MANUAL_TEXT_CHARS {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: format!("manual text must be at most {MAX_MANUAL_TEXT_CHARS} characters"),
            };
        }
        self.manual_text = ManualTextState::Pending;
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    fn run_probe(&mut self, kind: ProbeKind, intent: &UiIntent) -> IntentOutcome {
        if matches!(self.probe, ProbeState::Running { .. }) {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "a probe is already running".to_owned(),
            };
        }
        self.probe = ProbeState::Running { kind };
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    /// Validate an explicit model preparation. The boundary rejects unknown
    /// catalog ids and enforces the one-job bound; the transition to
    /// `Preparing` is all that happens here — the composition root's worker
    /// observes the state and publishes the result through
    /// [`UiSession::finish_model_preparation`].
    fn prepare_model(&mut self, id: &str, intent: &UiIntent) -> IntentOutcome {
        if !self.models.iter().any(|entry| entry.id == id) {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: format!("unknown model: {id}"),
            };
        }
        if self
            .models
            .iter()
            .any(|entry| entry.state == ModelState::Preparing)
            || matches!(self.import, ImportState::Importing { .. })
            || matches!(self.delete, DeleteState::Deleting { .. })
        {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "a model preparation is already running".to_owned(),
            };
        }
        self.preparation_generation += 1;
        let generation = self.preparation_generation;
        if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id) {
            let previous = entry.state.clone();
            entry.state = ModelState::Preparing;
            entry.progress = Some(ModelProgress {
                completed_bytes: 0,
                total_bytes: entry.bytes,
                verifying: false,
            });
            self.active_preparation = Some((generation, id.to_owned(), previous));
        }
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    /// Cancel the active preparation for `id`: restore the honest prior state
    /// immediately and advance the generation so the winding-down worker's
    /// late completion cannot overwrite a newer preparation.
    fn cancel_preparation(&mut self, id: &str, intent: &UiIntent) -> IntentOutcome {
        let Some((generation, active_id, previous)) = self.active_preparation.take() else {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "no preparation is running for this model".to_owned(),
            };
        };
        if active_id != id || generation != self.preparation_generation {
            self.active_preparation = Some((generation, active_id, previous));
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "no preparation is running for this model".to_owned(),
            };
        }
        if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id) {
            entry.state = previous;
            entry.progress = None;
        }
        self.preparation_generation += 1;
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    /// Validate an explicit model deletion request. Imported models assigned
    /// to any self/peer ASR or VAD channel are rejected with a sanitized
    /// reassignment instruction so Settings never points at a deleted record.
    fn delete_model(&mut self, id: &str, intent: &UiIntent) -> IntentOutcome {
        if self.pipeline.is_active() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "stop the pipeline before deleting a model".to_owned(),
            };
        }
        let Some(entry) = self.models.iter().find(|entry| entry.id == id) else {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: format!("unknown model: {id}"),
            };
        };
        if matches!(self.import, ImportState::Importing { .. })
            || matches!(self.delete, DeleteState::Deleting { .. })
            || self
                .models
                .iter()
                .any(|entry| entry.state == ModelState::Preparing)
        {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "wait for the active model job to finish before deleting".to_owned(),
            };
        }
        if !entry.builtin && self.model_is_assigned(id) {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason:
                    "reassign self/peer ASR or VAD in Settings before deleting the imported model"
                        .to_owned(),
            };
        }
        self.delete = DeleteState::Deleting { id: id.to_owned() };
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    fn model_is_assigned(&self, id: &str) -> bool {
        [
            &self.settings.transcription.self_channel.assignment,
            &self.settings.transcription.peer_channel.assignment,
            &self.settings.vad.self_channel,
            &self.settings.vad.peer_channel,
        ]
        .into_iter()
        .any(|assignment| assignment.model.as_deref() == Some(id))
    }

    /// Reject a saved imported model whose file is missing or unsafe (a
    /// symlink/reparse point) before the pipeline transitions to `Starting`,
    /// so capture never substitutes or silently ignores the selection.
    fn installed_model_check(&self, id: &str, role: ModelRole) -> Result<(), String> {
        let Some(catalog) = &self.catalog else {
            return Ok(());
        };
        let Some(record) = catalog.find(id) else {
            return Ok(());
        };
        if record.role != role {
            return Err(format!("{id} is not {} model", role.article_noun()));
        }
        if catalog.installed_state(&record) == ModelState::NotInstalled {
            return Err(format!(
                "the imported {} model file is missing or unsafe; re-import it in Model catalog",
                role.label()
            ));
        }
        Ok(())
    }

    /// Validate an explicit GGUF import request. The native file picker and
    /// CPU role validation run on the composition root's single model worker;
    /// at most one preparation or import may be in flight at a time.
    fn import_gguf(&mut self, role: ModelRole, name: &str, intent: &UiIntent) -> IntentOutcome {
        let Some(catalog) = &self.catalog else {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "the model catalog is not wired in this build".to_owned(),
            };
        };
        if !catalog.is_writable() {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason:
                    "the model catalog could not be read safely; refusing to overwrite the file"
                        .to_owned(),
            };
        }
        if self
            .models
            .iter()
            .any(|entry| entry.state == ModelState::Preparing)
            || matches!(self.import, ImportState::Importing { .. })
        {
            return IntentOutcome::Rejected {
                intent: intent.clone(),
                reason: "a model preparation is already running".to_owned(),
            };
        }
        let normalized = match validate_import_name(name) {
            Ok(name) => name,
            Err(reason) => {
                return IntentOutcome::Rejected {
                    intent: intent.clone(),
                    reason,
                };
            }
        };
        self.import = ImportState::Importing {
            role,
            name: normalized,
        };
        IntentOutcome::Applied {
            intent: intent.clone(),
        }
    }

    /// Complete the running import with the worker's sanitized result and
    /// refresh the catalog entries from the shared store. Both a fresh/repair
    /// `Imported` and a verified `AlreadyExists` passed exact destination
    /// verification in the worker; the catalog's symlink-safe state check
    /// ensures a vanished or replaced file never inherits a stale `Verified`.
    pub fn finish_model_import(&mut self, result: Result<ImportOutcome, String>) {
        if !matches!(self.import, ImportState::Importing { .. }) {
            return;
        }
        self.sync_catalog_models();
        match result {
            Ok(outcome) => {
                if let Some(record) = outcome.record() {
                    let id = record.id.clone();
                    let already_exists = matches!(outcome, ImportOutcome::AlreadyExists(_));
                    let state = self
                        .catalog
                        .as_ref()
                        .map_or(ModelState::Unknown, |catalog| {
                            catalog.verified_state(record)
                        });
                    if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id) {
                        entry.state = state;
                    }
                    self.import = ImportState::Imported { id, already_exists };
                } else {
                    self.import = ImportState::Idle;
                }
            }
            Err(reason) => {
                self.import = ImportState::Failed(reason);
            }
        }
        self.revision += 1;
    }

    /// Publish the composition root's model inventory. The root inspects
    /// install paths itself (application code never touches the filesystem)
    /// and reports only honest resting states: a missing file is
    /// `NotInstalled`, a present but unverified file is `Unverified` — never
    /// `Verified`, which only a completed preparation can publish. Unknown
    /// ids and entries with a preparation in flight are left untouched.
    /// Later observations are asymmetric: `NotInstalled` retracts an earlier
    /// verification because the artifact is gone, while `Unverified` and
    /// `Unknown` are not counter-evidence and preserve it. A fresh inventory
    /// may replace an earlier preparation failure with the observed state.
    pub fn publish_model_inventory(&mut self, inventory: &[(String, ModelState)]) {
        for (id, state) in inventory {
            if matches!(
                state,
                ModelState::Preparing | ModelState::Verified | ModelState::Failed(_)
            ) {
                continue;
            }
            if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == *id)
                && entry.state != ModelState::Preparing
                && !(entry.state == ModelState::Verified && *state != ModelState::NotInstalled)
            {
                entry.state = state.clone();
            }
        }
        self.revision += 1;
    }

    /// The active preparation's `(model id, generation)`, used by the GUI
    /// worker pump to tag progress and completion messages.
    #[cfg(any(feature = "gui", test))]
    pub(crate) fn active_preparation_id(&self) -> Option<(&str, u64)> {
        self.active_preparation
            .as_ref()
            .map(|(generation, id, _)| (id.as_str(), *generation))
    }

    /// Publish coalesced byte progress for the active preparation generation.
    pub fn publish_model_progress(&mut self, id: &str, generation: u64, progress: ModelProgress) {
        if generation != self.preparation_generation {
            return;
        }
        if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id)
            && entry.state == ModelState::Preparing
        {
            entry.progress = Some(progress);
            self.revision += 1;
        }
    }

    /// Complete the running preparation with the worker's sanitized result.
    /// A result from a stale generation (after cancel or restart) is ignored,
    /// so a late worker message can never overwrite newer catalog state.
    pub fn finish_model_preparation(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<(), PreparationError>,
    ) {
        if generation != self.preparation_generation {
            return;
        }
        if !matches!(&self.active_preparation, Some((active_gen, active_id, _)) if *active_gen == generation && active_id == id)
        {
            return;
        }
        let Some((_, _, previous)) = self.active_preparation.take() else {
            return;
        };
        let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        if entry.state != ModelState::Preparing {
            return;
        }
        entry.progress = None;
        entry.state = match result {
            Ok(()) => ModelState::Verified,
            Err(PreparationError::Cancelled) => previous,
            Err(PreparationError::Failed(reason)) => ModelState::Failed(reason),
        };
        self.revision += 1;
    }

    /// Complete an explicit model deletion. Built-ins transition to
    /// `NotInstalled` while keeping their definition and Settings id valid;
    /// imported records are removed from the snapshot after the catalog
    /// transaction commits.
    pub fn finish_model_deletion(&mut self, id: &str, result: Result<DeleteOutcome, String>) {
        if !matches!(&self.delete, DeleteState::Deleting { id: active } if active == id) {
            return;
        }
        match result {
            Ok(_) => {
                let builtin = self
                    .models
                    .iter()
                    .find(|entry| entry.id == id)
                    .is_some_and(|entry| entry.builtin);
                if builtin {
                    if let Some(entry) = self.models.iter_mut().find(|entry| entry.id == id) {
                        entry.state = ModelState::NotInstalled;
                        entry.progress = None;
                    }
                } else {
                    self.models.retain(|entry| entry.id != id);
                }
                self.delete = DeleteState::Deleted { id: id.to_owned() };
            }
            Err(reason) => {
                self.delete = DeleteState::Failed {
                    id: id.to_owned(),
                    reason,
                };
            }
        }
        self.revision += 1;
    }

    /// Persist the working settings, rolling back on failure so a failed save
    /// never leaves the session ahead of the file.
    fn persist(&mut self, intent: UiIntent) -> IntentOutcome {
        let previous = self.store.settings().clone();
        self.store.replace(self.settings.clone());
        match self.store.save() {
            Ok(()) => IntentOutcome::Saved { intent },
            Err(error) => {
                self.settings = previous.clone();
                self.store.replace(previous);
                IntentOutcome::Reverted {
                    intent,
                    reason: format!("settings could not be saved: {error}"),
                }
            }
        }
    }

    /// Publish one completed transcript from the pipeline. Bounded: the
    /// oldest entry drops when the Control view is full.
    pub fn publish_transcript(&mut self, entry: TranscriptEntry) {
        push_bounded(&mut self.transcripts, entry, MAX_TRANSCRIPTS);
        self.revision += 1;
    }

    /// Publish one error for the Control view. Bounded like transcripts.
    pub fn publish_error(&mut self, message: impl Into<String>) {
        push_bounded(
            &mut self.errors,
            UiError {
                message: message.into(),
            },
            MAX_ERRORS,
        );
        self.revision += 1;
    }

    /// Publish one diagnostic log line for the Diagnostics view. Bounded.
    pub fn publish_log(&mut self, level: LogLevel, message: impl Into<String>) {
        push_bounded(
            &mut self.logs,
            LogEntry {
                level,
                message: message.into(),
            },
            MAX_LOG_LINES,
        );
        self.revision += 1;
    }

    /// Complete the running probe with the composition root's result. A
    /// result that arrives with no probe running is ignored, so a late child
    /// cannot resurrect stale state.
    pub fn finish_probe(&mut self, result: Result<ProbeReport, String>) {
        let ProbeState::Running { kind } = self.probe else {
            return;
        };
        self.probe = match result {
            Ok(report) => ProbeState::Completed {
                kind,
                summary: report.summary,
                report_path: report.report_path,
            },
            Err(message) => ProbeState::Failed { kind, message },
        };
        self.revision += 1;
    }

    /// Apply one typed capture outcome from the composition root's capture
    /// runtime. This is the only way worker state enters the session; the
    /// transition rules below ignore late or duplicated events so a stale
    /// worker can never resurrect or corrupt the lifecycle.
    pub fn apply_capture_event(&mut self, event: CaptureEvent) {
        match event {
            CaptureEvent::Started => self.publish_capture_started(),
            CaptureEvent::StartFailed(reason) => self.publish_capture_start_failed(reason),
            CaptureEvent::Stopped => self.publish_capture_stopped(),
            CaptureEvent::Failed(reason) => self.publish_capture_failed(reason),
            CaptureEvent::Transcript(entry) => self.publish_transcript(entry),
            CaptureEvent::Log(level, message) => self.publish_log(level, message),
            CaptureEvent::Error(message) => self.publish_error(message),
            CaptureEvent::ManualTextCompleted => {
                if self.manual_text.is_pending() {
                    self.manual_text = ManualTextState::Idle;
                    self.revision += 1;
                }
            }
            CaptureEvent::ManualTextFailed(reason) => {
                if self.manual_text.is_pending() {
                    self.manual_text = ManualTextState::Idle;
                    self.publish_error(reason);
                }
            }
        }
    }

    /// The capture runtime reports capture is up. A start that finishes while
    /// a stop is queued stays `Stopping`: the queued stop tears the run down.
    pub fn publish_capture_started(&mut self) {
        if self.pipeline == PipelineState::Starting {
            self.pipeline = PipelineState::Running;
            self.revision += 1;
        }
    }

    /// The capture runtime could not start the run (model, VAD, helper,
    /// resolution, or translation configuration). A start that fails while a
    /// stop is queued completes the stop instead: the run never started.
    pub fn publish_capture_start_failed(&mut self, reason: impl Into<String>) {
        match self.pipeline {
            PipelineState::Starting => {
                self.pipeline = PipelineState::Failed;
                self.publish_error(reason);
            }
            PipelineState::Stopping => {
                self.pipeline = PipelineState::Stopped;
                self.publish_error(reason);
            }
            _ => {}
        }
    }

    /// The capture runtime finished teardown after a requested stop.
    pub fn publish_capture_stopped(&mut self) {
        if self.pipeline == PipelineState::Stopping {
            self.pipeline = PipelineState::Stopped;
            self.revision += 1;
        }
    }

    /// The run ended abnormally (source failure, target exit, or worker
    /// loss). A failure that lands while a stop is in flight still completes
    /// the stop — the run is over either way — with the reason published.
    pub fn publish_capture_failed(&mut self, reason: impl Into<String>) {
        match self.pipeline {
            PipelineState::Starting | PipelineState::Running => {
                self.pipeline = PipelineState::Failed;
                self.publish_error(reason);
            }
            PipelineState::Stopping => {
                self.pipeline = PipelineState::Stopped;
                self.publish_error(reason);
            }
            _ => {}
        }
    }
}

/// The composition root's answer to a executed probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeReport {
    pub summary: String,
    pub report_path: Option<String>,
}

fn channel_snapshot(
    channel: &crate::settings::ChannelTranscriptionSettings,
    enabled: bool,
) -> ChannelSnapshot {
    ChannelSnapshot {
        enabled,
        source_language: channel.language.clone(),
        model: channel.assignment.model.clone(),
        backend: channel.assignment.backend,
        device_id: channel.assignment.device_id.clone(),
    }
}

fn vad_snapshot(assignment: &ModelAssignment) -> VadChannelSnapshot {
    VadChannelSnapshot {
        model: assignment.model.clone(),
        backend: assignment.backend,
        device_id: assignment.device_id.clone(),
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, max: usize) {
    while queue.len() >= max {
        queue.pop_front();
    }
    queue.push_back(item);
}

/// Parse one CLI command into the same [`UiIntent`] the GUI emits, so the
/// command line and the window share one rule set instead of duplicating it.
///
/// Grammar: `start`, `stop`, `self on|off`, `peer on|off`, `translation
/// on|off`, `overlay on|off`, `source-language self|peer CODE|none`,
/// `target-language self|peer CODE`, `ui-language CODE`, `asr-model self|peer
/// ID|none`, `asr-backend self|peer cpu|vulkan`, `asr-device self|peer ID|auto`,
/// `vad-model self|peer ID|none`, `vad-backend self|peer cpu|vulkan`,
/// `vad-device self|peer ID|auto`, `log-mode quiet|normal|debug`,
/// `prepare-model ID`, `probe system|capture`, `clear-transcripts`.
pub fn parse_command(arguments: &[&str]) -> Result<UiIntent, String> {
    let on_off = |value: Option<&&str>| -> Result<bool, String> {
        match value.map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == "on" => Ok(true),
            Some(v) if v == "off" => Ok(false),
            _ => Err("expected on or off".to_owned()),
        }
    };
    let source = |value: Option<&&str>| -> Result<AudioSource, String> {
        match value.map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == "self" => Ok(AudioSource::SelfSource),
            Some(v) if v == "peer" => Ok(AudioSource::Peer),
            _ => Err("expected self or peer".to_owned()),
        }
    };
    match *arguments {
        ["start"] => Ok(UiIntent::Start),
        ["stop"] => Ok(UiIntent::Stop),
        ["self", value] => Ok(UiIntent::SetSelfEnabled(on_off(Some(&value))?)),
        ["peer", value] => Ok(UiIntent::SetPeerEnabled(on_off(Some(&value))?)),
        ["translation", value] => Ok(UiIntent::SetTranslationEnabled(on_off(Some(&value))?)),
        ["overlay", value] => Ok(UiIntent::SetOverlayEnabled(on_off(Some(&value))?)),
        ["source-language", which, code] => {
            let language = if code.eq_ignore_ascii_case("none") {
                None
            } else {
                Some((*code).to_owned())
            };
            Ok(UiIntent::SetSourceLanguage {
                source: source(Some(&which))?,
                language,
            })
        }
        ["target-language", which, code] => Ok(UiIntent::SetTargetLanguage {
            source: source(Some(&which))?,
            language: (*code).to_owned(),
        }),
        ["ui-language", code] => {
            let language = match code.trim().to_ascii_lowercase().as_str() {
                "en" | "en-us" => UiLanguage::English,
                "ko" | "ko-kr" => UiLanguage::Korean,
                "ja" | "ja-jp" => UiLanguage::Japanese,
                "zh-cn" | "zh-hans-cn" => UiLanguage::SimplifiedChinese,
                "ru" | "ru-ru" => UiLanguage::Russian,
                _ => return Err(format!("unsupported UI locale: {code}")),
            };
            Ok(UiIntent::SetUiLanguage(language))
        }
        ["asr-model", which, id] => {
            let model = if id.eq_ignore_ascii_case("none") {
                None
            } else {
                Some((*id).to_owned())
            };
            Ok(UiIntent::SetAsrModel {
                source: source(Some(&which))?,
                model,
            })
        }
        ["asr-backend", which, backend] => Ok(UiIntent::SetAsrBackend {
            source: source(Some(&which))?,
            backend: parse_backend(backend)?,
        }),
        ["asr-device", which, id] => Ok(UiIntent::SetAsrDevice {
            source: source(Some(&which))?,
            device_id: parse_device_arg(id),
        }),
        ["vad-model", which, id] => {
            let model = if id.eq_ignore_ascii_case("none") {
                None
            } else {
                Some((*id).to_owned())
            };
            Ok(UiIntent::SetVadModel {
                source: source(Some(&which))?,
                model,
            })
        }
        ["vad-backend", which, backend] => Ok(UiIntent::SetVadBackend {
            source: source(Some(&which))?,
            backend: parse_backend(backend)?,
        }),
        ["vad-device", which, id] => Ok(UiIntent::SetVadDevice {
            source: source(Some(&which))?,
            device_id: parse_device_arg(id),
        }),
        ["log-mode", mode] => {
            let mode = mode.parse::<LogMode>()?;
            Ok(UiIntent::SetLogMode(mode))
        }
        ["prepare-model", id] => Ok(UiIntent::PrepareModel {
            id: (*id).to_owned(),
        }),
        ["cancel-preparation", id] => Ok(UiIntent::CancelPreparation {
            id: (*id).to_owned(),
        }),
        ["delete-model", id] => Ok(UiIntent::DeleteModel {
            id: (*id).to_owned(),
        }),
        ["probe", kind] => {
            let kind = match kind.to_ascii_lowercase().as_str() {
                "system" => ProbeKind::System,
                "capture" => ProbeKind::Capture,
                _ => return Err("expected system or capture".to_owned()),
            };
            Ok(UiIntent::RunProbe { kind })
        }
        ["clear-transcripts"] => Ok(UiIntent::ClearTranscripts),
        _ => Err(format!(
            "unsupported command: {} (expected start, stop, self on|off, peer on|off, \
             translation on|off, overlay on|off, source-language self|peer CODE|none, \
             target-language self|peer CODE, ui-language CODE, asr-model self|peer ID|none, \
             asr-backend self|peer cpu|vulkan, asr-device self|peer ID|auto, \
             vad-model self|peer ID|none, vad-backend self|peer cpu|vulkan, \
             vad-device self|peer ID|auto, log-mode quiet|normal|debug, prepare-model ID, \
             cancel-preparation ID, delete-model ID, probe system|capture, clear-transcripts)",
            arguments.join(" ")
        )),
    }
}

fn parse_backend(value: &str) -> Result<ComputeBackend, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "cpu" => Ok(ComputeBackend::Cpu),
        "vulkan" => Ok(ComputeBackend::Vulkan),
        other => Err(format!(
            "unsupported compute backend: {other} (expected cpu or vulkan)"
        )),
    }
}

fn parse_device_arg(value: &str) -> Option<String> {
    if value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(value.to_owned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::locale::UiLanguage;
    use std::path::{Path, PathBuf};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-application-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn session(label: &str) -> (TestDirectory, UiSession) {
        let directory = TestDirectory::new(label);
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        (directory, UiSession::new(store))
    }

    #[test]
    fn language_registry_is_the_puripuly_union_and_normalizes_chinese() {
        assert_eq!(SUPPORTED_LANGUAGES.len(), 35);
        assert_eq!(normalize_language_code(" zh_cn "), "zh-CN");
        assert_eq!(normalize_language_code("ZH-tw"), "zh-TW");
        assert!(is_supported_language("ko"));
        assert!(is_supported_language("zh-CN"));
        assert!(!is_supported_language("tlh"));
        assert_eq!(language_info("ja").map(|info| info.name), Some("Japanese"));
    }

    #[test]
    fn source_language_changes_persist_and_reload() {
        let (directory, mut session) = session("source-language");
        let outcome = session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("ko".to_owned()),
        });
        assert!(matches!(outcome, IntentOutcome::Saved { .. }));
        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert_eq!(
            reloaded
                .settings()
                .transcription
                .self_channel
                .language
                .as_deref(),
            Some("ko")
        );
    }

    #[test]
    fn unsupported_languages_are_rejected_without_touching_settings() {
        let (_directory, mut session) = session("reject-language");
        let before = session.snapshot();
        let outcome = session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("tlh".to_owned()),
        });
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected rejection");
        };
        assert!(reason.contains("tlh"));
        assert_eq!(session.snapshot().peer_channel, before.peer_channel);
    }

    #[test]
    fn start_requires_an_enabled_channel_with_a_source_language() {
        let (_directory, mut session) = session("start-rules");
        let outcome = session.apply(UiIntent::Start);
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected rejection");
        };
        assert!(reason.contains("self source language"));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);

        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        assert!(matches!(
            session.apply(UiIntent::Start),
            IntentOutcome::Applied { .. }
        ));
        assert_eq!(session.snapshot().pipeline, PipelineState::Starting);
        session.publish_capture_started();
        assert_eq!(session.snapshot().pipeline, PipelineState::Running);
    }

    #[test]
    fn start_and_stop_reject_impossible_transitions() {
        let (_directory, mut session) = session("transitions");
        assert!(matches!(
            session.apply(UiIntent::Stop),
            IntentOutcome::Rejected { .. }
        ));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        assert!(matches!(
            session.apply(UiIntent::Start),
            IntentOutcome::Rejected { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::Stop),
            IntentOutcome::Applied { .. }
        ));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        assert!(matches!(
            session.apply(UiIntent::Stop),
            IntentOutcome::Rejected { .. }
        ));
        session.publish_capture_stopped();
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);
    }

    #[test]
    fn capture_outcomes_drive_the_lifecycle_and_ignore_late_events() {
        let (_directory, mut session) = session("capture-outcomes");
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));

        // A start failure lands in Failed with the reason published, and
        // Start is allowed again from there.
        session.apply(UiIntent::Start);
        session.apply_capture_event(CaptureEvent::StartFailed("model missing".to_owned()));
        assert_eq!(session.snapshot().pipeline, PipelineState::Failed);
        assert_eq!(
            session
                .snapshot()
                .errors
                .last()
                .map(|error| error.message.as_str()),
            Some("model missing")
        );
        assert!(matches!(
            session.apply(UiIntent::Start),
            IntentOutcome::Applied { .. }
        ));

        // Started while Stopping stays Stopping: the queued stop wins.
        session.apply(UiIntent::Stop);
        session.apply_capture_event(CaptureEvent::Started);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        session.apply_capture_event(CaptureEvent::Stopped);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);

        // Late outcomes with no run in flight are ignored.
        session.apply_capture_event(CaptureEvent::Started);
        session.apply_capture_event(CaptureEvent::Stopped);
        session.apply_capture_event(CaptureEvent::Failed("late".to_owned()));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);

        // A failure while Stopping completes the stop with the reason kept.
        session.apply(UiIntent::Start);
        session.apply_capture_event(CaptureEvent::Started);
        session.apply(UiIntent::Stop);
        session.apply_capture_event(CaptureEvent::Failed("target exited".to_owned()));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);
        assert_eq!(
            session
                .snapshot()
                .errors
                .last()
                .map(|error| error.message.as_str()),
            Some("target exited")
        );
    }

    #[test]
    fn channels_and_source_languages_are_locked_while_running() {
        let (_directory, mut session) = session("locked-while-running");
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        assert!(matches!(
            session.apply(UiIntent::SetPeerEnabled(true)),
            IntentOutcome::Rejected { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::SetSourceLanguage {
                source: AudioSource::SelfSource,
                language: Some("ko".to_owned()),
            }),
            IntentOutcome::Rejected { .. }
        ));
        // Translation and overlay stay adjustable while running; they apply
        // at the next segment rather than restarting the pipeline.
        assert!(matches!(
            session.apply(UiIntent::SetTranslationEnabled(true)),
            IntentOutcome::Saved { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::SetOverlayEnabled(true)),
            IntentOutcome::Saved { .. }
        ));
    }

    #[test]
    fn transcripts_errors_and_logs_are_bounded() {
        let (_directory, mut session) = session("bounded");
        for index in 0..(MAX_TRANSCRIPTS + 10) {
            session.publish_transcript(TranscriptEntry {
                source: AudioSource::SelfSource,
                text: format!("line {index}"),
                translation: None,
                target_language: None,
                error: None,
            });
        }
        for index in 0..(MAX_ERRORS + 5) {
            session.publish_error(format!("error {index}"));
        }
        for index in 0..(MAX_LOG_LINES + 5) {
            session.publish_log(LogLevel::Info, format!("log {index}"));
        }
        let snapshot = session.snapshot();
        assert_eq!(snapshot.transcripts.len(), MAX_TRANSCRIPTS);
        assert_eq!(snapshot.transcripts[0].text, "line 10");
        assert_eq!(snapshot.errors.len(), MAX_ERRORS);
        assert_eq!(snapshot.logs.len(), MAX_LOG_LINES);
    }

    #[test]
    fn the_catalog_lists_models_with_role_provider_and_exact_bytes() {
        let (_directory, session) = session("catalog-initial");
        let models = &session.snapshot().models;
        assert_eq!(models.len(), 14);
        assert_eq!(models[0].id, "whisper-large-v3-turbo");
        assert_eq!(models[0].role, ModelRole::Asr);
        assert_eq!(models[0].capability, ModelCapability::Asr);
        assert_eq!(models[0].provider, InferenceProvider::TranscribeCpp);
        assert_eq!(models[0].bytes, 886_381_824);
        assert_eq!(models[1].id, "silero-vad-v6.2");
        assert_eq!(models[1].role, ModelRole::Vad);
        assert_eq!(models[1].provider, InferenceProvider::TranscribeCpp);
        assert_eq!(models[1].bytes, crate::vad::PURIPULY_VAD_BYTES);
        assert_eq!(models[2].id, "firered-stream-vad-q8_0");
        assert_eq!(models[2].role, ModelRole::Vad);
        assert_eq!(models[2].provider, InferenceProvider::VadCpp);
        assert_eq!(models[2].bytes, 733_408);
        assert_eq!(models[2].name, "FireRed Stream-VAD Q8_0 (vad.cpp)");
        assert!(
            models[..3]
                .iter()
                .all(|entry| entry.tier == ModelTier::Default)
        );
        assert!(
            models[3..]
                .iter()
                .all(|entry| entry.tier == ModelTier::Extended)
        );
        assert!(
            models[3..]
                .iter()
                .all(|entry| entry.provider == InferenceProvider::VadCpp
                    && entry.capability == ModelCapability::VadStream)
        );
        // Nothing is claimed before an inventory or a preparation: file
        // existence alone could never publish Verified.
        assert!(
            models
                .iter()
                .all(|model| model.state == ModelState::Unknown)
        );
    }

    #[test]
    fn the_injected_inventory_reports_presence_but_never_verification() {
        let (_directory, mut session) = session("catalog-inventory");
        session.publish_model_inventory(&[
            (
                "whisper-large-v3-turbo".to_owned(),
                ModelState::NotInstalled,
            ),
            ("silero-vad-v6.2".to_owned(), ModelState::Unverified),
            // Unknown ids and non-resting states are ignored.
            ("unknown-model".to_owned(), ModelState::NotInstalled),
            ("whisper-large-v3-turbo".to_owned(), ModelState::Verified),
            ("silero-vad-v6.2".to_owned(), ModelState::Preparing),
        ]);
        let models = &session.snapshot().models;
        assert_eq!(models[0].state, ModelState::NotInstalled);
        assert_eq!(models[1].state, ModelState::Unverified);

        // An inventory never overwrites a preparation in flight.
        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: "whisper-large-v3-turbo".to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
        session.publish_model_inventory(&[(
            "whisper-large-v3-turbo".to_owned(),
            ModelState::NotInstalled,
        )]);
        assert_eq!(
            session.snapshot().models[0].state,
            ModelState::Preparing,
            "the running preparation survived the late inventory"
        );
    }

    #[test]
    fn late_inventory_requires_counter_evidence_to_retract_verification() {
        let (_directory, mut session) = session("catalog-late-inventory");
        let id = "whisper-large-v3-turbo".to_owned();
        session.apply(UiIntent::PrepareModel { id: id.clone() });
        session.finish_model_preparation(
            &id,
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        assert_eq!(session.snapshot().models[0].state, ModelState::Verified);

        // Presence without a fresh hash, or no observation, cannot retract
        // exact verification completed earlier in this session.
        for state in [ModelState::Unverified, ModelState::Unknown] {
            session.publish_model_inventory(&[(id.clone(), state)]);
            assert_eq!(session.snapshot().models[0].state, ModelState::Verified);
        }

        // Actual absence is counter-evidence: the verified artifact is gone.
        session.publish_model_inventory(&[(id.clone(), ModelState::NotInstalled)]);
        assert_eq!(session.snapshot().models[0].state, ModelState::NotInstalled);

        // A past attempt's error does not mask a fresh presence observation.
        session.apply(UiIntent::PrepareModel { id: id.clone() });
        session.finish_model_preparation(
            &id,
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Err(PreparationError::Failed("download failed".to_owned())),
        );
        session.publish_model_inventory(&[(id, ModelState::Unverified)]);
        assert_eq!(session.snapshot().models[0].state, ModelState::Unverified);
    }

    #[test]
    fn model_preparation_is_explicit_validated_and_bounded_to_one_job() {
        let (_directory, mut session) = session("catalog-prepare");
        let outcome = session.apply(UiIntent::PrepareModel {
            id: "unknown-model".to_owned(),
        });
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected rejection");
        };
        assert!(reason.contains("unknown model"));
        assert!(
            session
                .snapshot()
                .models
                .iter()
                .all(|model| model.state == ModelState::Unknown)
        );

        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: "whisper-large-v3-turbo".to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
        assert_eq!(
            session.snapshot().models[0].state,
            ModelState::Preparing,
            "the intent only validates; the worker does the download"
        );

        // A duplicate request for the same model and any request for another
        // model are both rejected while the one job runs.
        for id in ["whisper-large-v3-turbo", "silero-vad-v6.2"] {
            let outcome = session.apply(UiIntent::PrepareModel { id: id.to_owned() });
            let IntentOutcome::Rejected { reason, .. } = outcome else {
                panic!("expected rejection for {id}");
            };
            assert!(reason.contains("already running"), "{id}: {reason}");
        }

        session.finish_model_preparation(
            "whisper-large-v3-turbo",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        assert_eq!(session.snapshot().models[0].state, ModelState::Verified);

        // A failure publishes the sanitized reason and allows a retry.
        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: "silero-vad-v6.2".to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
        session.finish_model_preparation(
            "silero-vad-v6.2",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Err(PreparationError::Failed(
                "model download was cancelled".to_owned(),
            )),
        );
        let snapshot = session.snapshot();
        let ModelState::Failed(reason) = &snapshot.models[1].state else {
            panic!("expected a failed state");
        };
        assert_eq!(reason, "model download was cancelled");
        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: "silero-vad-v6.2".to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
        assert_eq!(session.snapshot().models[1].state, ModelState::Preparing);
    }

    #[test]
    fn stale_or_foreign_preparation_results_are_ignored() {
        let (_directory, mut session) = session("catalog-stale");
        // No preparation in flight: any result is ignored.
        session.finish_model_preparation(
            "whisper-large-v3-turbo",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        session.finish_model_preparation(
            "silero-vad-v6.2",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Err(PreparationError::Failed("late".to_owned())),
        );
        assert!(
            session
                .snapshot()
                .models
                .iter()
                .all(|model| model.state == ModelState::Unknown)
        );

        // A result for a different model than the one preparing is ignored.
        session.apply(UiIntent::PrepareModel {
            id: "whisper-large-v3-turbo".to_owned(),
        });
        session.finish_model_preparation(
            "silero-vad-v6.2",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        assert_eq!(session.snapshot().models[0].state, ModelState::Preparing);
        assert_eq!(session.snapshot().models[1].state, ModelState::Unknown);
        session.finish_model_preparation(
            "whisper-large-v3-turbo",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        assert_eq!(session.snapshot().models[0].state, ModelState::Verified);

        // A late duplicate after completion cannot resurrect stale state.
        session.finish_model_preparation(
            "whisper-large-v3-turbo",
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Err(PreparationError::Failed("late".to_owned())),
        );
        assert_eq!(session.snapshot().models[0].state, ModelState::Verified);
    }

    #[test]
    fn a_probe_runs_once_and_finishes_through_the_published_result() {
        let (_directory, mut session) = session("probe");
        assert!(matches!(
            session.apply(UiIntent::RunProbe {
                kind: ProbeKind::System
            }),
            IntentOutcome::Applied { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::RunProbe {
                kind: ProbeKind::Capture
            }),
            IntentOutcome::Rejected { .. }
        ));
        session.finish_probe(Ok(ProbeReport {
            summary: "system probe ok".to_owned(),
            report_path: Some("logs/probe.json".to_owned()),
        }));
        let ProbeState::Completed { summary, .. } = session.snapshot().probe else {
            panic!("expected a completed probe");
        };
        assert_eq!(summary, "system probe ok");
        // A late duplicate result cannot resurrect stale state.
        session.finish_probe(Err("late".to_owned()));
        assert!(matches!(
            session.snapshot().probe,
            ProbeState::Completed { .. }
        ));
    }

    #[test]
    fn cli_commands_and_gui_intents_share_one_rule_set() {
        // Every CLI command parses to the intent the GUI emits for the same
        // action, and applying either produces the same outcome and snapshot.
        let cases: &[(&[&str], UiIntent)] = &[
            (&["start"], UiIntent::Start),
            (&["stop"], UiIntent::Stop),
            (&["self", "off"], UiIntent::SetSelfEnabled(false)),
            (&["peer", "on"], UiIntent::SetPeerEnabled(true)),
            (
                &["translation", "on"],
                UiIntent::SetTranslationEnabled(true),
            ),
            (&["overlay", "off"], UiIntent::SetOverlayEnabled(false)),
            (
                &["source-language", "self", "ko"],
                UiIntent::SetSourceLanguage {
                    source: AudioSource::SelfSource,
                    language: Some("ko".to_owned()),
                },
            ),
            (
                &["source-language", "peer", "none"],
                UiIntent::SetSourceLanguage {
                    source: AudioSource::Peer,
                    language: None,
                },
            ),
            (
                &["target-language", "peer", "ja"],
                UiIntent::SetTargetLanguage {
                    source: AudioSource::Peer,
                    language: "ja".to_owned(),
                },
            ),
            (
                &["ui-language", "ru"],
                UiIntent::SetUiLanguage(UiLanguage::Russian),
            ),
            (
                &["asr-model", "peer", "whisper-large-v3-turbo"],
                UiIntent::SetAsrModel {
                    source: AudioSource::Peer,
                    model: Some("whisper-large-v3-turbo".to_owned()),
                },
            ),
            (
                &["asr-model", "self", "none"],
                UiIntent::SetAsrModel {
                    source: AudioSource::SelfSource,
                    model: None,
                },
            ),
            (
                &["asr-backend", "peer", "vulkan"],
                UiIntent::SetAsrBackend {
                    source: AudioSource::Peer,
                    backend: ComputeBackend::Vulkan,
                },
            ),
            (
                &["asr-device", "peer", "0000:03:00.0"],
                UiIntent::SetAsrDevice {
                    source: AudioSource::Peer,
                    device_id: Some("0000:03:00.0".to_owned()),
                },
            ),
            (
                &["vad-model", "self", "silero-vad-v6.2"],
                UiIntent::SetVadModel {
                    source: AudioSource::SelfSource,
                    model: Some("silero-vad-v6.2".to_owned()),
                },
            ),
            (
                &["vad-backend", "self", "vulkan"],
                UiIntent::SetVadBackend {
                    source: AudioSource::SelfSource,
                    backend: ComputeBackend::Vulkan,
                },
            ),
            (
                &["vad-device", "self", "auto"],
                UiIntent::SetVadDevice {
                    source: AudioSource::SelfSource,
                    device_id: None,
                },
            ),
            (
                &["log-mode", "debug"],
                UiIntent::SetLogMode(crate::logging::LogMode::Debug),
            ),
            (
                &["prepare-model", "silero-vad-v6.2"],
                UiIntent::PrepareModel {
                    id: "silero-vad-v6.2".to_owned(),
                },
            ),
            (
                &["probe", "system"],
                UiIntent::RunProbe {
                    kind: ProbeKind::System,
                },
            ),
            (&["clear-transcripts"], UiIntent::ClearTranscripts),
        ];
        for (arguments, expected) in cases {
            let parsed = parse_command(arguments).unwrap();
            assert_eq!(&parsed, expected, "CLI parse of {arguments:?}");

            let (_directory_a, mut from_cli) = session("shared-cli");
            let (_directory_b, mut from_gui) = session("shared-gui");
            let cli_outcome = from_cli.apply(parsed);
            let gui_outcome = from_gui.apply(expected.clone());
            assert_eq!(cli_outcome, gui_outcome, "outcome for {arguments:?}");
            assert_eq!(
                from_cli.snapshot(),
                from_gui.snapshot(),
                "snapshot for {arguments:?}"
            );
        }
        assert!(parse_command(&["teleport"]).is_err());
        assert!(parse_command(&["self", "maybe"]).is_err());
        assert!(parse_command(&["prepare-model"]).is_err());
        assert!(parse_command(&["ui-language", "koo"]).is_err());
        assert!(parse_command(&["log-mode", "everything"]).is_err());
        assert!(parse_command(&["asr-backend", "self", "cuda"]).is_err());
        assert!(parse_command(&["vad-backend", "peer", "onnx"]).is_err());
        assert!(parse_command(&["vad-device", "peer"]).is_err());
        assert_eq!(
            parse_command(&["ui-language", "ru-RU"]).unwrap(),
            UiIntent::SetUiLanguage(UiLanguage::Russian)
        );
    }

    #[test]
    fn manual_text_validates_boundaries_and_settles_deterministically() {
        let (_directory, mut session) = session("manual-text");
        // Self capture is disabled by default here: manual text must not
        // require the self capture toggle or an ASR model.
        session.apply(UiIntent::SetSelfEnabled(false));

        // Missing self source language is rejected even with valid text.
        let outcome = session.apply(UiIntent::SubmitManualText {
            text: "hello".to_owned(),
        });
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected missing-language rejection");
        };
        assert!(reason.contains("self source language"), "{reason}");

        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });

        // Blank or whitespace-only text is rejected.
        for blank in ["", "   \n\t  "] {
            let outcome = session.apply(UiIntent::SubmitManualText {
                text: blank.to_owned(),
            });
            assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
        }

        // The cap counts Unicode scalar values, not UTF-8 bytes: 2,000 CJK
        // characters (6,000 bytes) are accepted, 2,001 are rejected.
        let exact: String = "漢".repeat(MAX_MANUAL_TEXT_CHARS);
        let over: String = "漢".repeat(MAX_MANUAL_TEXT_CHARS + 1);
        assert!(matches!(
            session.apply(UiIntent::SubmitManualText { text: over }),
            IntentOutcome::Rejected { .. }
        ));
        assert_eq!(session.snapshot().manual_text, ManualTextState::Idle);
        assert!(matches!(
            session.apply(UiIntent::SubmitManualText {
                text: format!("  {exact}\n")
            }),
            IntentOutcome::Applied { .. }
        ));
        assert_eq!(session.snapshot().manual_text, ManualTextState::Pending);

        // A duplicate submission while one is pending is rejected.
        let duplicate = session.apply(UiIntent::SubmitManualText {
            text: "second".to_owned(),
        });
        let IntentOutcome::Rejected { reason, .. } = duplicate else {
            panic!("expected duplicate rejection");
        };
        assert!(reason.contains("already in flight"), "{reason}");
        assert_eq!(session.snapshot().manual_text, ManualTextState::Pending);

        // Completion settles the pending state; a late duplicate outcome is
        // ignored and cannot clobber a newer submission.
        session.apply_capture_event(CaptureEvent::ManualTextCompleted);
        assert_eq!(session.snapshot().manual_text, ManualTextState::Idle);
        assert!(matches!(
            session.apply(UiIntent::SubmitManualText {
                text: "next".to_owned()
            }),
            IntentOutcome::Applied { .. }
        ));
        session.apply_capture_event(CaptureEvent::ManualTextCompleted);
        session.apply_capture_event(CaptureEvent::ManualTextCompleted);
        assert_eq!(session.snapshot().manual_text, ManualTextState::Idle);

        // Failure settles the pending state and publishes the sanitized reason.
        session.apply(UiIntent::SubmitManualText {
            text: "another".to_owned(),
        });
        session.apply_capture_event(CaptureEvent::ManualTextFailed(
            "the capture worker exited unexpectedly".to_owned(),
        ));
        assert_eq!(session.snapshot().manual_text, ManualTextState::Idle);
        assert!(
            session
                .snapshot()
                .errors
                .iter()
                .any(|error| error.message.contains("worker exited"))
        );

        // Manual text is accepted while capture is active too.
        session.apply(UiIntent::SetSelfEnabled(true));
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        assert!(matches!(
            session.apply(UiIntent::SubmitManualText {
                text: "during capture".to_owned()
            }),
            IntentOutcome::Applied { .. }
        ));
        session.apply_capture_event(CaptureEvent::ManualTextCompleted);
        assert_eq!(session.snapshot().manual_text, ManualTextState::Idle);
    }

    #[test]
    fn a_failed_save_reverts_the_settings_transaction() {
        let directory = TestDirectory::new("revert");
        let path = directory.path().join("settings.json");
        // An unreadable settings file makes the store refuse to overwrite it.
        std::fs::write(&path, b"not json").unwrap();
        let store = SettingsStore::load(&path);
        let mut session = UiSession::new(store);
        let outcome = session.apply(UiIntent::SetOverlayEnabled(true));
        let IntentOutcome::Reverted { reason, .. } = outcome else {
            panic!("expected a revert");
        };
        assert!(reason.contains("could not be saved"));
        assert!(!session.snapshot().overlay_enabled);
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn asr_model_selection_validates_against_the_catalog() {
        let (directory, mut session) = session("asr-model");
        // A catalog ASR model is accepted and persists for each channel.
        assert!(matches!(
            session.apply(UiIntent::SetAsrModel {
                source: AudioSource::Peer,
                model: Some("whisper-large-v3-turbo".to_owned()),
            }),
            IntentOutcome::Saved { .. }
        ));
        assert_eq!(
            session.snapshot().peer_channel.model.as_deref(),
            Some("whisper-large-v3-turbo")
        );
        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert_eq!(
            reloaded
                .settings()
                .transcription
                .peer_channel
                .assignment
                .model
                .as_deref(),
            Some("whisper-large-v3-turbo")
        );

        // `None` is the documented default Whisper selection and clears back.
        assert!(matches!(
            session.apply(UiIntent::SetAsrModel {
                source: AudioSource::Peer,
                model: None,
            }),
            IntentOutcome::Saved { .. }
        ));
        assert_eq!(session.snapshot().peer_channel.model, None);

        // Unknown ids and non-ASR catalog models are rejected untouched.
        for (model, reason_part) in [
            ("unknown-model", "unknown model"),
            ("silero-vad-v6.2", "not an ASR model"),
        ] {
            let before = session.snapshot();
            let outcome = session.apply(UiIntent::SetAsrModel {
                source: AudioSource::SelfSource,
                model: Some(model.to_owned()),
            });
            let IntentOutcome::Rejected { reason, .. } = outcome else {
                panic!("expected rejection for {model}");
            };
            assert!(reason.contains(reason_part), "{model}: {reason}");
            assert_eq!(session.snapshot().self_channel, before.self_channel);
        }
    }

    #[test]
    fn asr_model_changes_are_locked_while_the_pipeline_is_active() {
        let (_directory, mut session) = session("asr-model-locked");
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        assert_eq!(session.snapshot().pipeline, PipelineState::Starting);
        let outcome = session.apply(UiIntent::SetAsrModel {
            source: AudioSource::SelfSource,
            model: Some("whisper-large-v3-turbo".to_owned()),
        });
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected rejection");
        };
        assert!(reason.contains("stop the pipeline"), "{reason}");
        assert_eq!(session.snapshot().self_channel.model, None);

        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        let outcome = session.apply(UiIntent::SetAsrModel {
            source: AudioSource::SelfSource,
            model: Some("whisper-large-v3-turbo".to_owned()),
        });
        assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
        assert_eq!(session.snapshot().self_channel.model, None);
    }

    #[test]
    fn a_failed_model_save_reverts_the_settings_transaction() {
        let directory = TestDirectory::new("model-revert");
        let path = directory.path().join("settings.json");
        std::fs::write(&path, b"not json").unwrap();
        let store = SettingsStore::load(&path);
        let mut session = UiSession::new(store);
        let outcome = session.apply(UiIntent::SetAsrModel {
            source: AudioSource::SelfSource,
            model: Some("whisper-large-v3-turbo".to_owned()),
        });
        let IntentOutcome::Reverted { reason, .. } = outcome else {
            panic!("expected a revert");
        };
        assert!(reason.contains("could not be saved"));
        assert_eq!(session.snapshot().self_channel.model, None);
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn vad_backend_and_device_intents_validate_roles_devices_and_independence() {
        let (directory, mut session) = session("vad-compute");
        // Default VAD is Silero 6.2 on CPU with no device id.
        assert_eq!(
            session.snapshot().self_vad.effective_model(),
            "silero-vad-v6.2"
        );
        assert_eq!(session.snapshot().self_vad.backend, ComputeBackend::Cpu);
        assert_eq!(session.snapshot().self_vad.device_id, None);

        // Wrong-role and unknown models are rejected without changing state.
        for (model, expected) in [
            ("whisper-large-v3-turbo", "not a VAD model"),
            ("missing-vad", "unknown model"),
        ] {
            let outcome = session.apply(UiIntent::SetVadModel {
                source: AudioSource::SelfSource,
                model: Some(model.to_owned()),
            });
            let IntentOutcome::Rejected { reason, .. } = outcome else {
                panic!("expected rejection for {model}");
            };
            assert!(reason.contains(expected), "{reason}");
        }

        // Choosing a device while on CPU is rejected.
        let outcome = session.apply(UiIntent::SetVadDevice {
            source: AudioSource::SelfSource,
            device_id: Some("0000:03:00.0".to_owned()),
        });
        assert!(matches!(outcome, IntentOutcome::Rejected { .. }));

        // Self VAD can use an explicit Vulkan PCI device independently of peer.
        assert!(matches!(
            session.apply(UiIntent::SetVadBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            }),
            IntentOutcome::Saved { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::SetVadDevice {
                source: AudioSource::SelfSource,
                device_id: Some("0000:03:00.0".to_owned()),
            }),
            IntentOutcome::Saved { .. }
        ));
        // Peer VAD can select Vulkan automatic (None device id).
        session.apply(UiIntent::SetVadBackend {
            source: AudioSource::Peer,
            backend: ComputeBackend::Vulkan,
        });
        assert_eq!(
            session.snapshot().self_vad.device_id.as_deref(),
            Some("0000:03:00.0")
        );
        assert_eq!(session.snapshot().peer_vad.device_id, None);

        // Invalid device ids are rejected.
        for bad in ["", " 0000:01:00.0", "has space", "ctrl\u{7}id"] {
            let outcome = session.apply(UiIntent::SetVadDevice {
                source: AudioSource::Peer,
                device_id: Some(bad.to_owned()),
            });
            assert!(
                matches!(outcome, IntentOutcome::Rejected { .. }),
                "{bad:?} must be rejected"
            );
        }

        // Switching back to CPU clears the persistent device id.
        session.apply(UiIntent::SetVadBackend {
            source: AudioSource::SelfSource,
            backend: ComputeBackend::Cpu,
        });
        assert_eq!(session.snapshot().self_vad.device_id, None);

        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert_eq!(
            reloaded.settings().vad.self_channel.backend,
            ComputeBackend::Cpu
        );
        assert_eq!(reloaded.settings().vad.self_channel.device_id, None);
        assert_eq!(
            reloaded.settings().vad.peer_channel.backend,
            ComputeBackend::Vulkan
        );
        assert_eq!(reloaded.settings().vad.peer_channel.device_id, None);
    }

    #[test]
    fn asr_backend_and_device_intents_persist_and_clear_on_cpu() {
        let (directory, mut session) = session("asr-compute");
        session.apply(UiIntent::SetAsrBackend {
            source: AudioSource::Peer,
            backend: ComputeBackend::Vulkan,
        });
        session.apply(UiIntent::SetAsrDevice {
            source: AudioSource::Peer,
            device_id: Some("0000:09:00.0".to_owned()),
        });
        assert_eq!(
            session.snapshot().peer_channel.device_id.as_deref(),
            Some("0000:09:00.0")
        );
        session.apply(UiIntent::SetAsrBackend {
            source: AudioSource::Peer,
            backend: ComputeBackend::Cpu,
        });
        assert_eq!(session.snapshot().peer_channel.device_id, None);
        assert_eq!(
            session
                .settings()
                .transcription
                .peer_channel
                .assignment
                .device_id,
            None
        );

        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert_eq!(
            reloaded
                .settings()
                .transcription
                .peer_channel
                .assignment
                .backend,
            ComputeBackend::Cpu
        );
    }

    #[test]
    fn all_model_backend_and_device_changes_lock_while_pipeline_is_active() {
        let (_directory, mut session) = session("compute-locked");
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        session.apply_capture_event(CaptureEvent::Started);
        assert_eq!(session.snapshot().pipeline, PipelineState::Running);

        let intents = [
            UiIntent::SetAsrModel {
                source: AudioSource::SelfSource,
                model: None,
            },
            UiIntent::SetAsrBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            },
            UiIntent::SetAsrDevice {
                source: AudioSource::SelfSource,
                device_id: Some("0000:01:00.0".into()),
            },
            UiIntent::SetVadModel {
                source: AudioSource::SelfSource,
                model: None,
            },
            UiIntent::SetVadBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            },
            UiIntent::SetVadDevice {
                source: AudioSource::SelfSource,
                device_id: Some("0000:01:00.0".into()),
            },
        ];
        for intent in intents {
            let outcome = session.apply(intent.clone());
            let IntentOutcome::Rejected { reason, .. } = outcome else {
                panic!("{intent:?} must be rejected while running");
            };
            assert!(reason.contains("stop the pipeline"), "{reason}");
        }
        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        assert!(matches!(
            session.apply(UiIntent::SetVadBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            }),
            IntentOutcome::Rejected { .. }
        ));
    }

    #[test]
    fn failed_backend_and_vad_saves_roll_back_to_the_previous_state() {
        let directory = TestDirectory::new("compute-revert");
        let path = directory.path().join("settings.json");
        std::fs::write(&path, b"not json").unwrap();
        let mut session = UiSession::new(SettingsStore::load(&path));
        for intent in [
            UiIntent::SetAsrBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            },
            UiIntent::SetVadModel {
                source: AudioSource::SelfSource,
                model: Some("silero-vad-v6.2".into()),
            },
            UiIntent::SetVadBackend {
                source: AudioSource::SelfSource,
                backend: ComputeBackend::Vulkan,
            },
        ] {
            let outcome = session.apply(intent);
            assert!(matches!(outcome, IntentOutcome::Reverted { .. }));
        }
        assert_eq!(session.snapshot().self_channel.backend, ComputeBackend::Cpu);
        assert_eq!(session.snapshot().self_vad.model, None);
        assert_eq!(session.snapshot().self_vad.backend, ComputeBackend::Cpu);
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn injected_devices_appear_in_the_snapshot_without_indexing_unidentified_gpus() {
        let (_directory, mut session) = session("devices");
        session.publish_devices(vec![
            DeviceSummary {
                name: "gpu-b".into(),
                description: "GPU B".into(),
                kind: "vulkan".into(),
                device_type: "gpu".into(),
                device_id: Some("0000:09:00.0".into()),
                memory_total: 16,
                memory_free: 15,
            },
            DeviceSummary {
                name: "no-pci-id".into(),
                description: "GPU without PCI id".into(),
                kind: "vulkan".into(),
                device_type: "gpu".into(),
                device_id: None,
                memory_total: 8,
                memory_free: 8,
            },
            DeviceSummary {
                name: "gpu-a".into(),
                description: "GPU A".into(),
                kind: "vulkan".into(),
                device_type: "gpu".into(),
                device_id: Some("0000:03:00.0".into()),
                memory_total: 24,
                memory_free: 20,
            },
        ]);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.devices.len(), 3);
        assert_eq!(
            snapshot.devices[0].device_id.as_deref(),
            Some("0000:03:00.0")
        );
        assert_eq!(
            snapshot.devices[1].device_id.as_deref(),
            Some("0000:09:00.0")
        );
        assert_eq!(snapshot.devices[2].device_id, None);
    }

    #[test]
    fn start_rejects_invalid_hand_edited_assignments_before_transition() {
        let directory = TestDirectory::new("start-invalid-assignment");
        let path = directory.path().join("settings.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "transcription": {
                    "self_channel": { "language": "en", "model": "silero-vad-v6.2" }
                },
                "vad": {
                    "self_channel": { "backend": "vulkan", "device_id": "bad device" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut session = UiSession::new(SettingsStore::load(&path));
        let outcome = session.apply(UiIntent::Start);
        assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);
    }

    #[test]
    fn log_mode_changes_persist_and_reload() {
        let (directory, mut session) = session("log-mode");
        assert_eq!(session.snapshot().log_mode, LogMode::Normal);
        assert!(matches!(
            session.apply(UiIntent::SetLogMode(LogMode::Debug)),
            IntentOutcome::Saved { .. }
        ));
        assert_eq!(session.snapshot().log_mode, LogMode::Debug);
        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert_eq!(reloaded.settings().logging.mode, LogMode::Debug);
        // The mode stays adjustable while the pipeline runs; it applies to the
        // process logger, not to capture.
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::Start);
        assert!(matches!(
            session.apply(UiIntent::SetLogMode(LogMode::Quiet)),
            IntentOutcome::Saved { .. }
        ));
        assert_eq!(session.snapshot().log_mode, LogMode::Quiet);
    }

    fn openai_slot(base_url: &str) -> ProviderSettings {
        ProviderSettings {
            protocol: crate::settings::ProviderProtocol::OpenAiChatCompletions,
            base_url: base_url.to_owned(),
            model: "gpt-translation".to_owned(),
            max_tokens: 300,
            timeout_ms: 5_000,
            secret: "translation_primary".to_owned(),
        }
    }

    fn anthropic_slot(base_url: &str) -> ProviderSettings {
        ProviderSettings {
            protocol: crate::settings::ProviderProtocol::AnthropicMessages,
            base_url: base_url.to_owned(),
            model: "claude-translation".to_owned(),
            max_tokens: 400,
            timeout_ms: 6_000,
            secret: "translation_backup".to_owned(),
        }
    }

    #[test]
    fn provider_config_and_secrets_save_validate_and_remove_independently() {
        let (directory, mut session) = session("providers");
        assert_eq!(
            session.snapshot().translation.providers.primary.readiness,
            ProviderReadiness::NotConfigured
        );
        assert_eq!(
            session.snapshot().translation.providers.backup.readiness,
            ProviderReadiness::NotConfigured
        );

        assert!(matches!(
            session.apply(UiIntent::SaveProviderConfig {
                slot: ProviderSlot::Primary,
                config: openai_slot("https://api.openai.com/v1"),
            }),
            IntentOutcome::Saved { .. }
        ));
        assert!(matches!(
            session.apply(UiIntent::SaveProviderConfig {
                slot: ProviderSlot::Backup,
                config: anthropic_slot("https://api.anthropic.com"),
            }),
            IntentOutcome::Saved { .. }
        ));
        // Without keys in secrets.json, both configured slots are Unusable.
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.translation.providers.primary.readiness,
            ProviderReadiness::Unusable
        );
        assert!(
            snapshot
                .translation
                .providers
                .primary
                .problem
                .as_deref()
                .unwrap()
                .contains("translation_primary")
        );

        // Setting the primary key readies primary without touching backup.
        let outcome = session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "translation_primary".into(),
            api_key: SecretString::new("sk-primary-canary"),
        });
        assert_eq!(
            outcome,
            IntentOutcome::SecretSaved {
                slot: ProviderSlot::Primary
            }
        );
        assert_eq!(
            session.snapshot().translation.providers.primary.readiness,
            ProviderReadiness::Ready
        );
        assert_eq!(
            session.snapshot().translation.providers.backup.readiness,
            ProviderReadiness::Unusable
        );

        // A direct caller cannot save a key under a name the slot does not use.
        let outcome = session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "unrelated-secret".into(),
            api_key: SecretString::new("sk-mismatched-canary"),
        });
        assert!(matches!(outcome, IntentOutcome::SecretFailed { .. }));
        assert!(
            !session
                .secrets_store()
                .secrets()
                .values
                .contains_key("unrelated-secret")
        );
        assert_eq!(
            session
                .secrets_store()
                .secrets()
                .values
                .get("translation_primary")
                .map(SecretString::expose),
            Some("sk-primary-canary")
        );

        // Invalid provider edits are rejected honestly and leave state intact.
        for bad in [
            ProviderSettings {
                base_url: "".into(),
                ..openai_slot("https://api.openai.com/v1")
            },
            ProviderSettings {
                max_tokens: 0,
                ..openai_slot("https://api.openai.com/v1")
            },
            ProviderSettings {
                base_url: "http://example.com".into(),
                ..openai_slot("http://example.com")
            },
            ProviderSettings {
                secret: " padded ".into(),
                ..openai_slot("https://api.openai.com/v1")
            },
        ] {
            let before = session.snapshot().translation;
            let outcome = session.apply(UiIntent::SaveProviderConfig {
                slot: ProviderSlot::Primary,
                config: bad,
            });
            assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
            assert_eq!(session.snapshot().translation, before);
        }

        // Empty keys and invalid secret names are rejected with redacted outcomes.
        let outcome = session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "translation_primary".into(),
            api_key: SecretString::new(""),
        });
        assert!(matches!(outcome, IntentOutcome::SecretFailed { .. }));
        assert_eq!(
            session
                .secrets_store()
                .secrets()
                .values
                .get("translation_primary")
                .map(SecretString::expose),
            Some("sk-primary-canary")
        );

        // Removing backup never disables primary and keeps named secrets.
        assert!(matches!(
            session.apply(UiIntent::RemoveProviderConfig {
                slot: ProviderSlot::Backup
            }),
            IntentOutcome::Saved { .. }
        ));
        assert_eq!(
            session.snapshot().translation.providers.backup.readiness,
            ProviderReadiness::NotConfigured
        );
        assert_eq!(
            session.snapshot().translation.providers.primary.readiness,
            ProviderReadiness::Ready
        );
        let reloaded = SettingsStore::load(&directory.path().join("settings.json"));
        assert!(reloaded.settings().translation.providers.backup.is_none());
        assert_eq!(
            reloaded
                .settings()
                .translation
                .providers
                .primary
                .as_ref()
                .unwrap()
                .model,
            "gpt-translation"
        );

        // A failed settings write rolls the slot edit back atomically.
        std::fs::write(directory.path().join("settings.json"), b"broken").unwrap();
        let outcome = session.apply(UiIntent::RemoveProviderConfig {
            slot: ProviderSlot::Primary,
        });
        assert!(matches!(outcome, IntentOutcome::Reverted { .. }));
        assert_eq!(
            session.snapshot().translation.providers.primary.readiness,
            ProviderReadiness::Ready
        );
    }

    #[test]
    fn provider_secret_canary_never_enters_snapshot_outcome_debug_cli_or_logs() {
        let (_directory, mut session) = session("canary");
        const CANARY: &str = "sk-canary-7f3a9c1e5b2d48f0";
        session.apply(UiIntent::SaveProviderConfig {
            slot: ProviderSlot::Primary,
            config: ProviderSettings {
                secret: "translation_primary".into(),
                ..openai_slot("https://api.openai.com/v1")
            },
        });
        let outcome = session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "translation_primary".into(),
            api_key: SecretString::new(CANARY),
        });
        assert!(outcome.is_applied());
        assert_eq!(outcome.reason(), None);

        let snapshot = session.snapshot();
        let serialized = [
            serde_json::to_string(&snapshot).unwrap(),
            serde_json::to_string(&outcome).unwrap(),
            serde_json::to_string(&session.settings()).unwrap(),
            format!("{snapshot:?}"),
            format!("{outcome:?}"),
            format!("{:?}", session.secrets_store()),
            serde_json::to_string(&snapshot.logs).unwrap(),
            serde_json::to_string(&snapshot.errors).unwrap(),
        ]
        .join("\n");
        assert!(!serialized.contains(CANARY));

        // Even formatting the secret-bearing intent itself is redacted, and
        // no CLI command accepts an API key.
        let intent = UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "translation_primary".into(),
            api_key: SecretString::new(CANARY),
        };
        assert!(!format!("{intent:?}").contains(CANARY));
        assert!(parse_command(&["set-provider-secret", "primary", CANARY]).is_err());
        assert!(parse_command(&["provider-secret", "primary", CANARY]).is_err());

        // Plaintext storage is intentional only in secrets.json.
        let secrets_json = std::fs::read_to_string(session.secrets_store().path()).unwrap();
        assert!(secrets_json.contains(CANARY));
        assert!(
            !std::fs::read_to_string(session.store.path())
                .unwrap()
                .contains(CANARY)
        );
    }

    #[test]
    fn edited_openai_and_anthropic_providers_apply_on_next_translation_load() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn serve_once(response_body: &str) -> (String, std::thread::JoinHandle<(String, String)>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let body = response_body.to_owned();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    bytes.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                let length: usize = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse().ok())
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let read = stream.read(&mut buffer).unwrap();
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
                (
                    headers,
                    String::from_utf8(bytes[header_end..].to_vec()).unwrap(),
                )
            });
            (base_url, handle)
        }

        let directory = TestDirectory::new("next-load");
        let paths = crate::paths::AppPaths::under_root(directory.path().join("var"));
        std::fs::create_dir_all(paths.prompts_dir.parent().unwrap()).unwrap();
        copy_test_prompts(&paths.prompts_dir);
        let mut session = UiSession::new(SettingsStore::load(&paths.settings_file));

        // 1. OpenAI primary edited through the boundary, then loaded for self.
        let (openai_url, openai_server) =
            serve_once(r#"{"choices":[{"finish_reason":"stop","message":{"content":"hello"}}]}"#);
        session.apply(UiIntent::SaveProviderConfig {
            slot: ProviderSlot::Primary,
            config: openai_slot(&openai_url),
        });
        session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Primary,
            secret_name: "translation_primary".into(),
            api_key: SecretString::new("sk-openai-next"),
        });
        let self_stage =
            crate::translation_providers::load_translation_stage(&paths, "ko").unwrap();
        let output = self_stage.translate("안녕하세요").unwrap();
        assert_eq!(output.text, "hello");
        assert_eq!(output.provider, ProviderSlot::Primary);
        let (headers, body) = openai_server.join().unwrap();
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-openai-next")
        );
        assert!(body.contains("gpt-translation"));

        // 2. Anthropic backup edited through the boundary, then loaded for peer.
        let (anthropic_url, anthropic_server) =
            serve_once(r#"{"stop_reason":"end_turn","content":[{"type":"text","text":"world"}]}"#);
        session.apply(UiIntent::SaveProviderConfig {
            slot: ProviderSlot::Backup,
            config: anthropic_slot(&anthropic_url),
        });
        session.apply(UiIntent::SetProviderSecret {
            slot: ProviderSlot::Backup,
            secret_name: "translation_backup".into(),
            api_key: SecretString::new("sk-anthropic-next"),
        });
        let peer_stage =
            crate::translation_providers::load_peer_translation_stage(&paths, "ko").unwrap();
        let output = peer_stage.translate("안녕하세요").unwrap();
        assert_eq!(output.text, "world");
        assert_eq!(output.provider, ProviderSlot::Backup);
        let (headers, body) = anthropic_server.join().unwrap();
        let lower = headers.to_ascii_lowercase();
        assert!(lower.contains("x-api-key: sk-anthropic-next"));
        assert!(lower.contains("anthropic-version:"));
        assert!(body.contains("claude-translation"));
    }

    fn copy_test_prompts(target: &std::path::Path) {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts");
        std::fs::create_dir_all(target).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
            }
        }
    }

    struct AllowAllRoles;

    impl crate::model_import::GgufRoleValidator for AllowAllRoles {
        fn validate_role(
            &self,
            _path: &Path,
            _role: ModelRole,
            _cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<InferenceProvider, String> {
            Ok(InferenceProvider::TranscribeCpp)
        }
    }

    #[test]
    fn imported_models_assign_in_settings_and_missing_files_fail_before_capture() {
        let (directory, mut session) = session("imported-settings");
        let secret_dir = directory.path().join("canary-secret-dir");
        std::fs::create_dir_all(&secret_dir).unwrap();
        let source = secret_dir.join("canary-source.gguf");
        std::fs::write(&source, b"GGUF-imported-settings").unwrap();
        let catalog = crate::model_import::CatalogStore::load(
            directory.path().join("model_catalog.json"),
            directory.path().join("models"),
        );
        let imported = catalog
            .import(
                &crate::model_import::ImportRequest {
                    source: &source,
                    role: ModelRole::Asr,
                    name: "Custom ASR",
                    imported_at: "2026-12-11T00:00:00Z",
                },
                &AllowAllRoles,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        let id = imported.record().unwrap().id.clone();
        session = session.with_catalog_store(catalog.clone());
        session.publish_model_inventory(&catalog.inventory());

        // Settings assignment accepts imported ids for the right role only.
        assert!(
            session
                .apply(UiIntent::SetAsrModel {
                    source: AudioSource::SelfSource,
                    model: Some(id.clone()),
                })
                .is_applied()
        );
        assert!(
            session
                .apply(UiIntent::SetAsrModel {
                    source: AudioSource::Peer,
                    model: Some(id.clone()),
                })
                .is_applied()
        );
        assert!(
            !session
                .apply(UiIntent::SetVadModel {
                    source: AudioSource::SelfSource,
                    model: Some(id.clone()),
                })
                .is_applied()
        );

        // Starting with the verified installed file transitions to Starting.
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".into()),
        });
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("ko".into()),
        });
        assert!(matches!(
            session.apply(UiIntent::Start),
            IntentOutcome::Applied { .. }
        ));
        session.apply(UiIntent::Stop);
        session.apply_capture_event(CaptureEvent::Stopped);

        // Deleting the imported file keeps it visible honestly but fails
        // clearly before capture; no substitute model is chosen.
        std::fs::remove_file(
            catalog
                .find(&id)
                .unwrap()
                .installed_path(catalog.models_dir()),
        )
        .unwrap();
        session.publish_model_inventory(&catalog.inventory());
        let outcome = session.apply(UiIntent::Start);
        assert!(outcome.reason().unwrap().contains("missing"), "{outcome:?}");
        assert_eq!(
            session.snapshot().self_channel.model.as_deref(),
            Some(id.as_str())
        );
        let models = &session.snapshot().models;
        assert_eq!(
            models.iter().find(|m| m.id == id).unwrap().state,
            ModelState::NotInstalled
        );

        // The full source path never enters the snapshot or Debug output.
        let serialized = serde_json::to_string(&session.snapshot()).unwrap();
        assert!(!serialized.contains("canary-secret-dir"));
        assert!(!format!("{:?}", session.snapshot()).contains("canary-secret-dir"));
    }

    #[test]
    fn import_intent_validates_names_and_shares_the_one_job_bound() {
        let (directory, session) = session("import-bound");
        let catalog = crate::model_import::CatalogStore::load(
            directory.path().join("catalog.json"),
            directory.path().join("models"),
        );
        let mut session = session.with_catalog_store(catalog);
        for bad in [
            "",
            "   ",
            "bad\nname",
            &"x".repeat(crate::model_import::MAX_IMPORT_NAME_CHARS + 1),
        ] {
            let outcome = session.apply(UiIntent::ImportGguf {
                role: ModelRole::Asr,
                name: bad.to_owned(),
            });
            assert!(matches!(outcome, IntentOutcome::Rejected { .. }), "{bad:?}");
        }
        assert!(
            session
                .apply(UiIntent::ImportGguf {
                    role: ModelRole::Vad,
                    name: "My VAD".into(),
                })
                .is_applied()
        );
        let outcome = session.apply(UiIntent::PrepareModel {
            id: "whisper-large-v3-turbo".into(),
        });
        assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
        let outcome = session.apply(UiIntent::ImportGguf {
            role: ModelRole::Asr,
            name: "Other".into(),
        });
        assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
        session.finish_model_import(Err("model import was cancelled".into()));
        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: "whisper-large-v3-turbo".into(),
            }),
            IntentOutcome::Applied { .. }
        ));
        assert!(
            !session
                .apply(UiIntent::ImportGguf {
                    role: ModelRole::Asr,
                    name: "Other".into(),
                })
                .is_applied()
        );
    }

    #[test]
    fn finish_model_import_never_preserves_stale_verified_state() {
        let (directory, session) = session("stale-verified");
        let source = directory.path().join("vad.gguf");
        std::fs::write(&source, b"GGUF-stale-verified").unwrap();
        let catalog = crate::model_import::CatalogStore::load(
            directory.path().join("catalog.json"),
            directory.path().join("models"),
        );
        let imported = catalog
            .import(
                &crate::model_import::ImportRequest {
                    source: &source,
                    role: ModelRole::Vad,
                    name: "Stale Check",
                    imported_at: "2026-12-11T00:00:00Z",
                },
                &AllowAllRoles,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        let record = imported.record().unwrap().clone();
        let mut session = session.with_catalog_store(catalog.clone());
        let begin = |session: &mut UiSession| {
            assert!(
                session
                    .apply(UiIntent::ImportGguf {
                        role: ModelRole::Vad,
                        name: "Stale Check".into(),
                    })
                    .is_applied()
            );
        };

        // An AlreadyExists completion with a missing installed file must
        // downgrade a previously Verified entry to NotInstalled, not keep it.
        begin(&mut session);
        session.finish_model_import(Ok(ImportOutcome::Imported(record.clone())));
        assert_eq!(
            session
                .snapshot()
                .models
                .iter()
                .find(|m| m.id == record.id)
                .unwrap()
                .state,
            ModelState::Verified
        );
        std::fs::remove_file(record.installed_path(catalog.models_dir())).unwrap();
        begin(&mut session);
        session.finish_model_import(Ok(ImportOutcome::AlreadyExists(record.clone())));
        assert_eq!(
            session
                .snapshot()
                .models
                .iter()
                .find(|m| m.id == record.id)
                .unwrap()
                .state,
            ModelState::NotInstalled
        );

        // Restoring a verified repair promotes back to Verified.
        std::fs::copy(&source, record.installed_path(catalog.models_dir())).unwrap();
        begin(&mut session);
        session.finish_model_import(Ok(ImportOutcome::Imported(record.clone())));
        assert_eq!(
            session
                .snapshot()
                .models
                .iter()
                .find(|m| m.id == record.id)
                .unwrap()
                .state,
            ModelState::Verified
        );
    }

    #[test]
    fn cancel_preparation_restores_prior_state_and_rejects_stale_completions() {
        let (_directory, mut session) = session("cancel-prepare");
        let id = "silero-vad-v6.2";
        session.publish_model_inventory(&[(id.to_owned(), ModelState::Unverified)]);
        session.apply(UiIntent::PrepareModel { id: id.to_owned() });
        let first_generation = session.active_preparation_id().unwrap().1;
        session.publish_model_progress(
            id,
            first_generation,
            ModelProgress {
                completed_bytes: 500_000,
                total_bytes: 1_241_056,
                verifying: false,
            },
        );
        let progress = session.snapshot().models[1].progress.unwrap();
        assert_eq!(progress.percent(), 40);
        assert!(matches!(
            session.apply(UiIntent::CancelPreparation { id: id.to_owned() }),
            IntentOutcome::Applied { .. }
        ));
        let entry = &session.snapshot().models[1];
        assert_eq!(entry.state, ModelState::Unverified);
        assert_eq!(entry.progress, None);

        // A late completion from the cancelled worker cannot mark Failed/Verified.
        session.finish_model_preparation(
            id,
            first_generation,
            Err(PreparationError::Failed("late failure".to_owned())),
        );
        session.finish_model_preparation(id, first_generation, Ok(()));
        assert_eq!(session.snapshot().models[1].state, ModelState::Unverified);

        // Restarting advances the generation; the new run completes normally.
        session.apply(UiIntent::PrepareModel { id: id.to_owned() });
        let second_generation = session.active_preparation_id().unwrap().1;
        assert!(second_generation > first_generation);
        session.finish_model_preparation(id, first_generation, Err(PreparationError::Cancelled));
        assert_eq!(session.snapshot().models[1].state, ModelState::Preparing);
        session.finish_model_preparation(id, second_generation, Ok(()));
        assert_eq!(session.snapshot().models[1].state, ModelState::Verified);
    }

    #[test]
    fn imported_delete_requires_reassignment_and_builtin_delete_keeps_settings_id() {
        let (directory, mut session) = session("delete-rules");
        let catalog = crate::model_import::CatalogStore::load(
            directory.path().join("model_catalog.json"),
            directory.path().join("models"),
        );
        let source = directory.path().join("custom-vad.gguf");
        std::fs::write(&source, b"GGUF-custom-vad").unwrap();
        let record = catalog
            .import(
                &crate::model_import::ImportRequest {
                    source: &source,
                    role: ModelRole::Vad,
                    name: "Custom VAD",
                    imported_at: "2026-12-13T00:00:00Z",
                },
                &AllowAllRoles,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap()
            .record()
            .unwrap()
            .clone();
        session = session.with_catalog_store(catalog.clone());
        session.apply(UiIntent::SetVadModel {
            source: AudioSource::SelfSource,
            model: Some(record.id.clone()),
        });
        let outcome = session.apply(UiIntent::DeleteModel {
            id: record.id.clone(),
        });
        let IntentOutcome::Rejected { reason, .. } = outcome else {
            panic!("expected assigned imported delete to be rejected");
        };
        assert!(reason.contains("reassign self/peer ASR or VAD"), "{reason}");

        // Unassigning allows deletion; the record and artifact are removed.
        session.apply(UiIntent::SetVadModel {
            source: AudioSource::SelfSource,
            model: None,
        });
        assert!(matches!(
            session.apply(UiIntent::DeleteModel {
                id: record.id.clone(),
            }),
            IntentOutcome::Applied { .. }
        ));
        std::fs::remove_file(record.installed_path(catalog.models_dir())).unwrap();
        session.finish_model_deletion(
            &record.id,
            Ok(DeleteOutcome::Deleted { removed_file: true }),
        );
        assert!(session.snapshot().models.iter().all(|m| m.id != record.id));

        // Built-in deletion keeps the stable catalog/Settings id for redownload.
        let builtin = "firered-stream-vad-q8_0";
        session.apply(UiIntent::SetVadModel {
            source: AudioSource::Peer,
            model: Some(builtin.to_owned()),
        });
        session.finish_model_preparation(
            builtin,
            session.active_preparation_id().map_or(0, |(_, g)| g),
            Ok(()),
        );
        assert!(matches!(
            session.apply(UiIntent::DeleteModel {
                id: builtin.to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
        session.finish_model_deletion(builtin, Ok(DeleteOutcome::Deleted { removed_file: true }));
        let snapshot = session.snapshot();
        let entry = snapshot.models.iter().find(|m| m.id == builtin).unwrap();
        assert_eq!(entry.state, ModelState::NotInstalled);
        assert_eq!(snapshot.peer_vad.model.as_deref(), Some(builtin));
        assert!(matches!(
            session.apply(UiIntent::PrepareModel {
                id: builtin.to_owned(),
            }),
            IntentOutcome::Applied { .. }
        ));
    }
}
