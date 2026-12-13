//! GUI-local state: the published snapshot, the intent outbox, and visual
//! state only.
//!
//! The fields are private to this module on purpose. View modules
//! (`super::control`, `super::diagnostics`, `super::views`) are siblings, so
//! the compiler — not convention — keeps them from reaching the session,
//! settings, or probe worker: they can read the immutable [`UiSnapshot`] and
//! call [`GuiState::emit`], which only appends to the outbox. [`GuiState::pump`]
//! (driven by the app `poll`) is the single place queued intents cross into
//! the application boundary.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use rune::{TextEdit, Waker, WindowHandle};

use crate::application::{
    CaptureEvent, DeleteState, ImportState, MAX_MANUAL_TEXT_CHARS, ModelProgress, ModelState,
    PreparationError, ProbeKind, ProbeReport, ProbeState, ProviderSlotSnapshot,
    ProviderSlotsSnapshot, UiIntent, UiSession, UiSnapshot,
};
use crate::capture_runtime::CaptureClient;
use crate::domain::ProviderSlot;
use crate::logging::LogMode;
use crate::model_catalog::ModelRole;
use crate::model_import::{DeleteOutcome, ImportOutcome};
use crate::secret::SecretString;
use crate::self_output::ManualTextRequest;
use crate::settings::{ProviderProtocol, ProviderSettings};

/// Runs one probe off the UI thread. Injected by the composition root: the
/// real binary supervises `hex-vrc-probe`, tests use an instant fake.
pub type ProbeExecutor = Arc<dyn Fn(ProbeKind) -> Result<ProbeReport, String> + Send + Sync>;

/// Runs one model preparation off the UI thread: the catalog id, the shared
/// cancellation flag, and a progress callback in; a typed completion out.
/// Injected by the composition root: the real binary downloads with exact
/// size + SHA-256 verification, tests use an instant fake. No network is
/// touched unless this executor does it.
pub type PrepareExecutor = Arc<
    dyn Fn(&str, &AtomicBool, &mut dyn FnMut(ModelProgress)) -> Result<(), PreparationError>
        + Send
        + Sync,
>;

/// Runs one explicit GGUF import off the UI thread: the selected role and
/// display name in, the catalog outcome out. The composition root's executor
/// owns the injected native file-picker port and CPU role validator; views
/// never open dialogs or touch the filesystem. Shares the preparation worker's
/// one-job bound and cancellation flag.
pub type ImportExecutor =
    Arc<dyn Fn(ModelRole, &str, &AtomicBool) -> Result<ImportOutcome, String> + Send + Sync>;

/// Runs one explicit model deletion off the UI thread. The composition root
/// owns the catalog store and portable paths; views only arm/confirm and emit
/// the typed intent.
pub type DeleteExecutor =
    Arc<dyn Fn(&str, &AtomicBool) -> Result<DeleteOutcome, String> + Send + Sync>;

enum ModelJob {
    Prepare { id: String, generation: u64 },
    Import { role: ModelRole, name: String },
    Delete(String),
}

enum ModelJobResult {
    Prepared(Result<(), PreparationError>),
    Imported(Result<ImportOutcome, String>),
    Deleted(Result<DeleteOutcome, String>),
}

enum ModelJobEvent {
    Progress(u64, ModelProgress),
    Finished(ModelJobResult),
}

/// Applies a persisted logging mode to the running process logger. Injected
/// by the composition root, which owns the `Logging` adapter; views never see
/// it and never touch logging themselves. A failure is published as an honest
/// error — the settings transaction already succeeded, so nothing is rolled
/// back and nothing claims otherwise.
pub type LogModeApplier = Arc<dyn Fn(LogMode) -> Result<(), String> + Send + Sync>;

/// The five native windows of the Rune app (`docs/gui.md`): the compact
/// primary Control window and the four child windows opened from it.
///
/// The windows are independent in the window manager (no owner, transient,
/// modal, or always-on-top coupling); they only share one [`GuiState`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum WindowKey {
    /// The primary window; closing it ends the application.
    #[default]
    Control,
    Transcription,
    Settings,
    ModelCatalog,
    Diagnostics,
}

impl WindowKey {
    /// Every window, primary first.
    pub const ALL: [Self; 5] = [
        Self::Control,
        Self::Transcription,
        Self::Settings,
        Self::ModelCatalog,
        Self::Diagnostics,
    ];

    /// The four child windows opened from Control.
    pub const CHILDREN: [Self; 4] = [
        Self::Transcription,
        Self::Settings,
        Self::ModelCatalog,
        Self::Diagnostics,
    ];

    /// Rune's window key: `"main"` for the primary window, a stable technical
    /// key for each child (also selectable with headless `--window KEY`).
    pub const fn key(self) -> &'static str {
        match self {
            Self::Control => "main",
            Self::Transcription => "transcription",
            Self::Settings => "settings",
            Self::ModelCatalog => "catalog",
            Self::Diagnostics => "diagnostics",
        }
    }

    /// Resolve a Rune window key back to its window identity.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|window| window.key() == key)
    }

    /// Stable technical native title; dynamic title localization is not
    /// applied so an already-open native window never relabels unexpectedly.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Control => "Hex VRC",
            Self::Transcription => "Transcription",
            Self::Settings => "Settings",
            Self::ModelCatalog => "Model catalog",
            Self::Diagnostics => "Diagnostics",
        }
    }

    /// Initial logical content size: compact Control, larger Transcription
    /// and Model catalog, medium Settings and Diagnostics.
    pub const fn size(self) -> (f32, f32) {
        match self {
            Self::Control => (480.0, 780.0),
            Self::Transcription => (720.0, 520.0),
            Self::Settings => (640.0, 640.0),
            Self::ModelCatalog => (760.0, 600.0),
            Self::Diagnostics => (680.0, 520.0),
        }
    }

    /// Logical minimum content size.
    pub const fn min_size(self) -> (f32, f32) {
        match self {
            Self::Control => (420.0, 520.0),
            Self::Transcription => (480.0, 320.0),
            Self::Settings => (480.0, 400.0),
            Self::ModelCatalog => (560.0, 400.0),
            Self::Diagnostics => (480.0, 360.0),
        }
    }

    /// Dense index for GUI-local per-window arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::Control => 0,
            Self::Transcription => 1,
            Self::Settings => 2,
            Self::ModelCatalog => 3,
            Self::Diagnostics => 4,
        }
    }
}

/// Which menu is open, if any. Purely visual state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Menu {
    SelfSource,
    SelfTarget,
    PeerSource,
    PeerTarget,
    SelfModel,
    PeerModel,
    SelfBackend,
    SelfDevice,
    PeerBackend,
    PeerDevice,
    SelfVadModel,
    SelfVadBackend,
    SelfVadDevice,
    PeerVadModel,
    PeerVadBackend,
    PeerVadDevice,
    ImportRole,
    PrimaryProviderProtocol,
    BackupProviderProtocol,
    LogMode,
    UiLocale,
}

/// GUI-local editing draft for one translation provider slot. The nonsecret
/// fields live only while the Settings window is open; `api_key` is a secure
/// `TextEdit` cleared immediately after queueing a save and when Settings
/// closes, and never enters `UiSnapshot`.
pub struct ProviderDraft {
    pub protocol: ProviderProtocol,
    pub base_url: TextEdit,
    pub model: TextEdit,
    pub max_tokens: TextEdit,
    pub timeout_ms: TextEdit,
    pub secret_name: TextEdit,
    pub api_key: TextEdit,
    /// Set when a numeric field cannot be parsed as a positive integer so the
    /// view can show a localized input hint without emitting a partial intent.
    pub invalid_number: bool,
}

impl ProviderDraft {
    fn from_settings(settings: &ProviderSettings) -> Self {
        Self {
            protocol: settings.protocol,
            base_url: TextEdit::new(&settings.base_url),
            model: TextEdit::new(&settings.model),
            max_tokens: TextEdit::new(settings.max_tokens.to_string()),
            timeout_ms: TextEdit::new(settings.timeout_ms.to_string()),
            secret_name: TextEdit::new(&settings.secret),
            api_key: TextEdit::new("").secure(),
            invalid_number: false,
        }
    }

    fn for_slot(slot: ProviderSlot) -> Self {
        Self::from_settings(&ProviderSettings::for_slot(slot))
    }

    fn clear_secret(&mut self) {
        self.api_key.replace_text("");
    }

    fn from_snapshot(snapshot: &ProviderSlotSnapshot, slot: ProviderSlot) -> Self {
        match &snapshot.config {
            Some(config) => Self::from_settings(config),
            None => Self::for_slot(slot),
        }
    }
}

fn provider_drafts_from(providers: &ProviderSlotsSnapshot) -> [ProviderDraft; 2] {
    [
        ProviderDraft::from_snapshot(&providers.primary, ProviderSlot::Primary),
        ProviderDraft::from_snapshot(&providers.backup, ProviderSlot::Backup),
    ]
}

/// Role validator used only by the deterministic `fixture()` seed; real
/// imports always use the composition root's CPU transcribe.cpp validator.
struct FixtureRoleValidator;

impl crate::model_import::GgufRoleValidator for FixtureRoleValidator {
    fn validate_role(
        &self,
        _path: &std::path::Path,
        _role: ModelRole,
        _cancelled: &AtomicBool,
    ) -> Result<crate::model_catalog::InferenceProvider, String> {
        Ok(crate::model_catalog::InferenceProvider::TranscribeCpp)
    }
}

/// The Rune app's state: an application session behind a one-way boundary,
/// the last published snapshot, queued intents, and local visual state.
pub struct GuiState {
    session: UiSession,
    snapshot: UiSnapshot,
    outbox: Vec<UiIntent>,
    /// Open popup per native window, so a select in one window never leaks
    /// its dropdown into another window's layer.
    open_menus: [Option<Menu>; 5],
    /// GUI-local visual registry of open child native windows. Only used to
    /// focus/reuse an already-open child instead of queuing a duplicate key;
    /// cleared by the child's `on_close` so closing drops the child and
    /// allows a clean reopen.
    child_handles: [Option<WindowHandle>; 4],
    probe_executor: Option<ProbeExecutor>,
    probe_rx: Option<Receiver<Result<ProbeReport, String>>>,
    prepare_executor: Option<PrepareExecutor>,
    import_executor: Option<ImportExecutor>,
    delete_executor: Option<DeleteExecutor>,
    /// The single in-flight model job (download/re-verify, import, or delete);
    /// all share one slot and one cancellation flag so at most one worker runs.
    model_job_rx: Option<(ModelJob, Receiver<ModelJobEvent>)>,
    model_job_cancel: Arc<AtomicBool>,
    /// Per-window/per-model armed-delete presentation state. First click arms
    /// locally; only the second (confirm) click emits `UiIntent::DeleteModel`.
    armed_deletes: BTreeSet<(WindowKey, String)>,
    /// GUI-local import form draft (role + display name); never persisted or
    /// logged, and the chosen file path never enters `GuiState`.
    import_role: ModelRole,
    import_name: TextEdit,
    log_mode_applier: Option<LogModeApplier>,
    capture: Option<CaptureClient>,
    waker: Option<Waker>,
    /// GUI-local manual self-text draft. Never persisted, never logged, and
    /// never part of `UiSnapshot`; cleared only when the boundary accepts
    /// `SubmitManualText`, never on rejection.
    manual_draft: TextEdit,
    /// GUI-local provider drafts for the Settings window. Synced once when
    /// the window opens so later snapshot publications never clobber typing.
    provider_drafts: [ProviderDraft; 2],
    provider_drafts_synced: bool,
}

impl GuiState {
    /// Wrap an application session built by the composition root.
    pub fn new(session: UiSession) -> Self {
        let snapshot = session.snapshot();
        let mut manual_draft = TextEdit::new("");
        manual_draft.set_max_len(Some(MAX_MANUAL_TEXT_CHARS));
        let provider_drafts = provider_drafts_from(&snapshot.translation.providers);
        let mut import_name = TextEdit::new("");
        import_name.set_max_len(Some(crate::model_import::MAX_IMPORT_NAME_CHARS));
        Self {
            session,
            snapshot,
            outbox: Vec::new(),
            open_menus: [None; 5],
            child_handles: std::array::from_fn(|_| None),
            probe_executor: None,
            probe_rx: None,
            prepare_executor: None,
            import_executor: None,
            delete_executor: None,
            model_job_rx: None,
            model_job_cancel: Arc::new(AtomicBool::new(false)),
            armed_deletes: BTreeSet::new(),
            import_role: ModelRole::Asr,
            import_name,
            log_mode_applier: None,
            capture: None,
            waker: None,
            manual_draft,
            provider_drafts,
            provider_drafts_synced: true,
        }
    }

    /// A fresh temporary settings root, unique per call: parallel tests share
    /// the process, and a shared file would let one test's persisted intents
    /// leak into another test's fixture.
    fn fixture_root(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "hex-vrc-gui-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    /// Deterministic seeded state for headless snapshots and tests: both
    /// source languages chosen, a few transcripts, an error, log lines, and a
    /// completed system probe. Settings persist into a unique temporary
    /// directory, never the user's portable root.
    pub fn fixture() -> Self {
        let root = Self::fixture_root("fixture");
        let store = crate::settings::SettingsStore::load(&root.join("settings.json"));
        let mut session = UiSession::new(store);
        // Fixtures pin English so snapshots and scripts are independent of the
        // host's system locale; the locale tests set their own language.
        session.apply(UiIntent::SetUiLanguage(crate::locale::UiLanguage::English));
        session.apply(UiIntent::RunProbe {
            kind: ProbeKind::System,
        });
        session.finish_probe(Ok(ProbeReport {
            summary: "system probe completed: 4 devices, Vulkan available".to_owned(),
            report_path: Some("logs/probe-report.json".to_owned()),
        }));
        session.apply(UiIntent::SetSourceLanguage {
            source: crate::domain::AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetSourceLanguage {
            source: crate::domain::AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        // The default peer target follows the host's system locale; pin both
        // targets so fixtures are deterministic everywhere.
        session.apply(UiIntent::SetTargetLanguage {
            source: crate::domain::AudioSource::SelfSource,
            language: "en".to_owned(),
        });
        session.apply(UiIntent::SetTargetLanguage {
            source: crate::domain::AudioSource::Peer,
            language: "ko".to_owned(),
        });
        session.publish_transcript(crate::application::TranscriptEntry {
            source: crate::domain::AudioSource::SelfSource,
            text: "Hello everyone, welcome to the stream.".to_owned(),
            translation: Some("안녕하세요, 스트림에 오신 것을 환영합니다.".to_owned()),
            target_language: Some("ko".to_owned()),
            error: None,
        });
        session.publish_transcript(crate::application::TranscriptEntry {
            source: crate::domain::AudioSource::Peer,
            text: "오늘 같이 게임할 사람 있어요?".to_owned(),
            translation: Some("Anyone up for a game today?".to_owned()),
            target_language: Some("en".to_owned()),
            error: None,
        });
        session.publish_error("peer translation timed out; the overlay showed the error");
        session.publish_log(
            crate::application::LogLevel::Info,
            "session opened over the portable root",
        );
        session.publish_log(
            crate::application::LogLevel::Warn,
            "settings contained a repaired field",
        );
        session.publish_log(
            crate::application::LogLevel::Debug,
            "snapshot publication is bounded",
        );
        // A deterministic catalog: one model absent, one verified, driven
        // through the real intent + preparation-result path so the fixture
        // can never claim a state the boundary would not publish.
        session.publish_model_inventory(&[
            (
                "whisper-large-v3-turbo".to_owned(),
                crate::application::ModelState::NotInstalled,
            ),
            (
                "silero-vad-v6.2".to_owned(),
                crate::application::ModelState::Unverified,
            ),
        ]);
        session.apply(UiIntent::PrepareModel {
            id: "silero-vad-v6.2".to_owned(),
        });
        let generation = session.active_preparation_id().map_or(0, |(_, g)| g);
        session.finish_model_preparation("silero-vad-v6.2", generation, Ok(()));
        // Seed one imported ASR entry through the real catalog import path so
        // headless snapshots and scripts exercise imported cards and Settings
        // assignment without hardware, network, or a real model.
        let catalog = crate::model_import::CatalogStore::load(
            root.join("model_catalog.json"),
            root.join("models"),
        );
        let source = root.join("fixture-custom-asr.gguf");
        if let Ok(()) = std::fs::write(&source, b"GGUF-fixture-import")
            && let Ok(imported) = catalog.import(
                &crate::model_import::ImportRequest {
                    source: &source,
                    role: ModelRole::Asr,
                    name: "Fixture Custom ASR",
                    imported_at: "2026-12-11T00:00:00Z",
                },
                &FixtureRoleValidator,
                &AtomicBool::new(false),
            )
        {
            session = session.with_catalog_store(catalog);
            session.finish_model_import(Ok(imported));
            session.publish_model_inventory(&[(
                "whisper-large-v3-turbo".to_owned(),
                crate::application::ModelState::NotInstalled,
            )]);
        }
        // Deterministic fake enumerated Vulkan devices so headless snapshots
        // and scripts exercise multi-GPU choice without hardware or drivers.
        session.publish_devices(vec![
            crate::domain::DeviceSummary {
                name: "Fake GPU 0".to_owned(),
                description: "Fixture Radeon RX 7900 XTX".to_owned(),
                kind: "vulkan".to_owned(),
                device_type: "gpu".to_owned(),
                device_id: Some("0000:03:00.0".to_owned()),
                memory_total: 24 * 1024 * 1024 * 1024,
                memory_free: 22 * 1024 * 1024 * 1024,
            },
            crate::domain::DeviceSummary {
                name: "Fake GPU 1".to_owned(),
                description: "Fixture GeForce RTX 4090".to_owned(),
                kind: "vulkan".to_owned(),
                device_type: "gpu".to_owned(),
                device_id: Some("0000:09:00.0".to_owned()),
                memory_total: 24 * 1024 * 1024 * 1024,
                memory_free: 20 * 1024 * 1024 * 1024,
            },
        ]);
        Self::new(session)
    }

    /// A session with no seeded content, over a unique temporary settings
    /// file; the `empty` scene and tests use it. English is pinned so tests
    /// are independent of the host's system locale.
    pub fn bare() -> Self {
        let root = Self::fixture_root("bare");
        let store = crate::settings::SettingsStore::load(&root.join("settings.json"));
        let mut session = UiSession::new(store);
        session.apply(UiIntent::SetUiLanguage(crate::locale::UiLanguage::English));
        Self::new(session)
    }

    /// Inject the probe executor the composition root owns.
    pub fn with_probe_executor(mut self, executor: ProbeExecutor) -> Self {
        self.probe_executor = Some(executor);
        self
    }

    /// Inject the model preparation executor the composition root owns.
    pub fn with_prepare_executor(mut self, executor: PrepareExecutor) -> Self {
        self.prepare_executor = Some(executor);
        self
    }

    /// Inject the explicit GGUF import executor the composition root owns.
    pub fn with_import_executor(mut self, executor: ImportExecutor) -> Self {
        self.import_executor = Some(executor);
        self
    }

    /// Inject the explicit model delete executor the composition root owns.
    pub fn with_delete_executor(mut self, executor: DeleteExecutor) -> Self {
        self.delete_executor = Some(executor);
        self
    }

    pub fn is_delete_armed(&self, window: WindowKey, id: &str) -> bool {
        self.armed_deletes.contains(&(window, id.to_owned()))
    }

    pub fn arm_delete(&mut self, window: WindowKey, id: &str) {
        if self.snapshot.import_is_busy() {
            return;
        }
        self.armed_deletes.insert((window, id.to_owned()));
    }

    pub fn cancel_delete(&mut self, window: WindowKey, id: &str) {
        self.armed_deletes.remove(&(window, id.to_owned()));
    }

    pub fn confirm_delete(&mut self, window: WindowKey, id: &str) {
        if self.armed_deletes.remove(&(window, id.to_owned())) {
            self.emit(UiIntent::DeleteModel { id: id.to_owned() });
        }
    }

    pub fn import_role(&self) -> ModelRole {
        self.import_role
    }

    pub fn set_import_role(&mut self, role: ModelRole) {
        self.import_role = role;
    }

    pub fn import_name(&self) -> &TextEdit {
        &self.import_name
    }

    pub fn import_name_mut(&mut self) -> &mut TextEdit {
        &mut self.import_name
    }

    /// Emit the explicit import intent for the current local draft; the
    /// boundary validates and runs the single model worker.
    pub fn request_import(&mut self) {
        let name = self.import_name.text.trim().to_owned();
        if name.is_empty() || self.snapshot.import_is_busy() {
            return;
        }
        self.emit(UiIntent::ImportGguf {
            role: self.import_role,
            name,
        });
    }

    /// Inject the logging-mode applier the composition root owns. The real
    /// binary forwards to the process `Logging` handle; tests record calls.
    pub fn with_log_mode_applier(mut self, applier: LogModeApplier) -> Self {
        self.log_mode_applier = Some(applier);
        self
    }

    /// Inject the capture client the composition root owns. The client only
    /// carries bounded channel ends; the capture runtime owns the worker.
    pub fn with_capture_client(mut self, client: CaptureClient) -> Self {
        if let Some(waker) = &self.waker {
            client.set_waker(waker.clone());
        }
        self.capture = Some(client);
        self
    }

    /// Attach a capture client after construction; headless scenes and tests
    /// use this to wire the synchronous fake.
    pub fn set_capture_client(&mut self, client: CaptureClient) {
        if let Some(waker) = &self.waker {
            client.set_waker(waker.clone());
        }
        self.capture = Some(client);
    }

    /// The last published immutable snapshot; the only application data views
    /// may render.
    pub fn snapshot(&self) -> &UiSnapshot {
        &self.snapshot
    }

    /// The GUI-local manual self-text editor buffer.
    pub fn manual_draft(&self) -> &TextEdit {
        &self.manual_draft
    }

    /// Mutable access for Rune's `TextArea::on_edit` binding only.
    pub fn manual_draft_mut(&mut self) -> &mut TextEdit {
        &mut self.manual_draft
    }

    /// Whether the manual composer can submit right now: at most one
    /// submission in flight, and a non-blank draft. Shared by the view's
    /// disabled/focus state and the Enter handler; `UiSession` remains
    /// the authoritative boundary (missing source language, length cap, etc.).
    pub fn can_submit_manual(&self) -> bool {
        !self.snapshot.manual_text.is_pending() && !self.manual_draft.text.trim().is_empty()
    }

    /// Queue the current GUI-local draft as a typed `SubmitManualText` intent.
    /// Empty drafts and duplicate clicks/Ctrl+Enter while pending are no-ops
    /// here; the draft is cleared only after the boundary accepts the intent.
    pub fn submit_manual_draft(&mut self) {
        if !self.can_submit_manual() {
            return;
        }
        let text = self.manual_draft.text.trim().to_owned();
        self.emit(UiIntent::SubmitManualText { text });
    }

    /// Keep interactive typing/paste within the composer's 2,000-scalar
    /// budget (Rune's `TextArea` does not forward `max_len` to its inner
    /// editor). The application boundary still validates independently.
    pub fn clamp_manual_draft(&mut self) {
        if self.manual_draft.text.chars().count() > MAX_MANUAL_TEXT_CHARS {
            let bounded: String = self
                .manual_draft
                .text
                .chars()
                .take(MAX_MANUAL_TEXT_CHARS)
                .collect();
            self.manual_draft.replace_text(bounded);
        }
    }

    /// The GUI-local editing draft for one provider slot.
    pub fn provider_draft(&self, slot: ProviderSlot) -> &ProviderDraft {
        &self.provider_drafts[slot.index()]
    }

    /// Mutable access for the Settings window's `TextInput::on_edit` bindings.
    pub fn provider_draft_mut(&mut self, slot: ProviderSlot) -> &mut ProviderDraft {
        &mut self.provider_drafts[slot.index()]
    }

    /// Initialize drafts from the published snapshot once when Settings opens.
    /// While the window stays open, user edits are never overwritten by
    /// unrelated snapshot publications from other windows.
    pub(crate) fn sync_provider_drafts(&mut self) {
        if !self.provider_drafts_synced {
            self.provider_drafts = provider_drafts_from(&self.snapshot.translation.providers);
            self.provider_drafts_synced = true;
        }
    }

    /// Clear both transient API-key editors (used on Settings close and drop).
    pub fn clear_provider_secrets(&mut self) {
        for draft in &mut self.provider_drafts {
            draft.clear_secret();
        }
    }

    /// Queue a validated whole-slot save from the local draft. If a new API
    /// key was typed, queue its secret write too and immediately wipe the
    /// transient editor buffer — even before the boundary runs.
    pub fn save_provider_draft(&mut self, slot: ProviderSlot) {
        let intents = {
            let draft = &mut self.provider_drafts[slot.index()];
            let max_tokens = draft
                .max_tokens
                .text
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0);
            let timeout_ms = draft
                .timeout_ms
                .text
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0);
            let (Some(max_tokens), Some(timeout_ms)) = (max_tokens, timeout_ms) else {
                draft.invalid_number = true;
                return;
            };
            draft.invalid_number = false;
            let config = ProviderSettings {
                protocol: draft.protocol,
                base_url: draft.base_url.text.trim().to_owned(),
                model: draft.model.text.trim().to_owned(),
                max_tokens,
                timeout_ms,
                secret: draft.secret_name.text.trim().to_owned(),
            };
            let mut intents = vec![UiIntent::SaveProviderConfig {
                slot,
                config: config.clone(),
            }];
            if !draft.api_key.text.is_empty() {
                let api_key = SecretString::new(std::mem::take(&mut draft.api_key.text));
                draft.api_key.replace_text("");
                intents.push(UiIntent::SetProviderSecret {
                    slot,
                    secret_name: config.secret,
                    api_key,
                });
            }
            intents
        };
        self.outbox.extend(intents);
    }

    /// Queue removal of one slot's configuration and reset its local draft.
    pub fn remove_provider_draft(&mut self, slot: ProviderSlot) {
        self.emit(UiIntent::RemoveProviderConfig { slot });
        self.provider_drafts[slot.index()] = ProviderDraft::for_slot(slot);
    }

    pub fn open_menu(&self, window: WindowKey) -> Option<Menu> {
        self.open_menus[window.index()]
    }

    /// Open `menu` in `window`, or close it when it is already open (a
    /// Select's toggle). Other windows' popups are untouched.
    pub fn toggle_menu(&mut self, window: WindowKey, menu: Menu) {
        let slot = &mut self.open_menus[window.index()];
        *slot = if *slot == Some(menu) {
            None
        } else {
            Some(menu)
        };
    }

    pub fn close_menu(&mut self, window: WindowKey) {
        self.open_menus[window.index()] = None;
    }

    /// The tracked handle of an open child window, if one is open.
    pub(crate) fn child_handle(&self, window: WindowKey) -> Option<WindowHandle> {
        let index = child_index(window)?;
        self.child_handles[index].clone()
    }

    /// Record a newly opened child window so repeated open requests focus it.
    pub(crate) fn register_child(&mut self, window: WindowKey, handle: WindowHandle) {
        if let Some(index) = child_index(window) {
            self.child_handles[index] = Some(handle);
        }
    }

    /// Drop the registry entry when a child closes so the same key can open
    /// again cleanly later.
    pub(crate) fn forget_child(&mut self, window: WindowKey) {
        if let Some(index) = child_index(window) {
            self.child_handles[index] = None;
            self.close_menu(window);
            if window == WindowKey::Settings {
                // Never leave a typed plaintext key in a closed window's
                // editing buffer, and re-sync nonsecret fields on next open.
                self.clear_provider_secrets();
                self.provider_drafts_synced = false;
            }
        }
    }

    /// Which child windows currently have an open native window.
    pub fn open_children(&self) -> Vec<WindowKey> {
        WindowKey::CHILDREN
            .into_iter()
            .filter(|window| self.child_handle(*window).is_some())
            .collect()
    }

    /// Publish an updated file-presence inventory from the composition root.
    pub fn publish_model_inventory(&mut self, inventory: &[(String, ModelState)]) {
        self.session.publish_model_inventory(inventory);
        self.snapshot = self.session.snapshot();
    }

    /// Queue one intent for the application boundary. This is the only
    /// mutation a view handler can perform.
    pub fn emit(&mut self, intent: UiIntent) {
        self.outbox.push(intent);
    }

    /// Intents emitted by views but not yet applied; tests assert the
    /// boundary with this.
    pub fn pending_intents(&self) -> usize {
        self.outbox.len()
    }

    /// Store the primary app waker so background workers can wake a resting
    /// window: the probe worker uses it directly, and the capture client
    /// forwards it to the capture worker's publish path. Only the primary
    /// `AppSpec::setup` installs this; shared child specs have no setup hook.
    pub fn set_waker(&mut self, waker: Waker) {
        if let Some(client) = &self.capture {
            client.set_waker(waker.clone());
        }
        self.waker = Some(waker);
    }

    /// Drain the outbox through the application boundary, collect finished
    /// capture outcomes, probe results, and model preparation results,
    /// reconcile the capture worker with the published state, and start a
    /// validated probe or preparation on its worker. Returns true when a new
    /// snapshot was published. Called from the app `poll` only.
    pub(crate) fn pump(&mut self) -> bool {
        self.sync_provider_drafts();
        let mut changed = false;
        // A provider slot's secret write is paired with its preceding config
        // save: if that config save is rejected or reverted, the key must not
        // be written even when an older valid config still exists on disk.
        let mut provider_config_errors: [Option<String>; 2] = [None, None];
        for intent in std::mem::take(&mut self.outbox) {
            if let UiIntent::SetProviderSecret { slot, .. } = &intent
                && let Some(reason) = provider_config_errors[slot.index()].take()
            {
                self.session.reject_provider_secret(*slot, reason);
                changed = true;
                continue;
            }
            let saved_provider_slot = match &intent {
                UiIntent::SaveProviderConfig { slot, .. } => Some(*slot),
                _ => None,
            };
            // A logging-mode change reaches the process logger only after its
            // settings transaction succeeded; the applier is the composition
            // root's narrow port, never view I/O. An application failure is
            // published honestly — the persisted setting stays, and nothing
            // claims a rollback that did not happen.
            let log_mode = match &intent {
                UiIntent::SetLogMode(mode) => Some(*mode),
                _ => None,
            };
            let manual_text = match &intent {
                UiIntent::SubmitManualText { text } => Some(text.clone()),
                _ => None,
            };
            let cancelling_preparation = matches!(intent, UiIntent::CancelPreparation { .. });
            let outcome = self.session.apply(intent);
            if cancelling_preparation && outcome.is_applied() {
                self.model_job_cancel.store(true, Ordering::SeqCst);
            }
            if let Some(slot) = saved_provider_slot {
                provider_config_errors[slot.index()] = if outcome.is_applied() {
                    None
                } else {
                    Some(
                        outcome
                            .reason()
                            .unwrap_or("provider configuration could not be saved")
                            .to_owned(),
                    )
                };
            }
            if let Some(text) = manual_text
                && outcome.is_applied()
            {
                // The boundary accepted the submission: clear the GUI-local
                // draft and hand the validated text to the single capture
                // worker with the snapshot's current self language/target.
                self.manual_draft.replace_text("");
                if let Some(client) = &mut self.capture {
                    let snapshot = self.session.snapshot();
                    if let Some(source_language) = snapshot.self_channel.source_language {
                        client.submit_manual(ManualTextRequest {
                            text,
                            source_language,
                            translation_target: snapshot
                                .translation
                                .enabled
                                .then_some(snapshot.translation.self_target),
                        });
                    }
                }
            }
            if let (Some(mode), true) = (log_mode, outcome.is_applied())
                && let Some(applier) = &self.log_mode_applier
                && let Err(reason) = applier(mode)
            {
                self.session.publish_error(format!(
                    "the logging mode was saved but could not be applied: {reason}"
                ));
            }
            changed = true;
        }
        if let Some(client) = &mut self.capture {
            // Outcomes first, so the sync below sees the settled state and
            // the outstanding-command flags reset before the next transition.
            for event in client.drain() {
                self.session.apply_capture_event(event);
                changed = true;
            }
            if client.worker_gone() && self.session.snapshot().pipeline.is_active() {
                // The worker died with a run in flight; never wait on it.
                self.session.apply_capture_event(CaptureEvent::Failed(
                    "the capture worker exited unexpectedly".to_owned(),
                ));
                changed = true;
            }
            if client.worker_gone() && self.session.snapshot().manual_text.is_pending() {
                // The worker died before completing a manual submission.
                self.session
                    .apply_capture_event(CaptureEvent::ManualTextFailed(
                        "the capture worker exited unexpectedly".to_owned(),
                    ));
                changed = true;
            }
            client.sync(&self.session.snapshot());
        } else if self.session.snapshot().manual_text.is_pending() {
            // A pure view fixture with no capture runtime wired settles the
            // validated submission instead of leaving it pending forever.
            self.session
                .apply_capture_event(CaptureEvent::ManualTextFailed(
                    "manual text output is not wired in this build".to_owned(),
                ));
            changed = true;
        }
        if let Some(rx) = &self.probe_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.probe_rx = None;
                    self.session.finish_probe(result);
                    changed = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.probe_rx = None;
                    self.session
                        .finish_probe(Err("the probe worker exited without a result".to_owned()));
                    changed = true;
                }
            }
        }
        if self.probe_rx.is_none()
            && let ProbeState::Running { kind } = self.session.snapshot().probe
        {
            match &self.probe_executor {
                Some(executor) => {
                    let executor = Arc::clone(executor);
                    let (tx, rx) = mpsc::channel();
                    let waker = self.waker.clone();
                    let spawned = std::thread::Builder::new()
                        .name("hex-vrc-gui-probe".to_owned())
                        .spawn(move || {
                            let result = executor(kind);
                            let _ = tx.send(result);
                            if let Some(waker) = waker {
                                waker();
                            }
                        });
                    match spawned {
                        Ok(_) => self.probe_rx = Some(rx),
                        Err(error) => self.session.finish_probe(Err(format!(
                            "the probe worker could not start: {error}"
                        ))),
                    }
                }
                None => {
                    // No executor is wired (a pure view fixture): settle the
                    // validated request instead of leaving it running.
                    self.session
                        .finish_probe(Err("probe execution is not wired in this build".to_owned()));
                }
            }
            changed = true;
        }
        if let Some((job, rx)) = self.model_job_rx.take() {
            let mut latest_progress = None;
            let mut finished: Option<Option<ModelJobResult>> = None;
            loop {
                match rx.try_recv() {
                    Ok(ModelJobEvent::Progress(generation, progress)) => {
                        // Coalesce queued progress updates: apply only the newest.
                        latest_progress = Some((generation, progress));
                    }
                    Ok(ModelJobEvent::Finished(result)) => {
                        finished = Some(Some(result));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = Some(None);
                        break;
                    }
                }
            }
            if let Some((generation, progress)) = latest_progress
                && let ModelJob::Prepare { id, .. } = &job
            {
                self.session
                    .publish_model_progress(id, generation, progress);
                changed = true;
            }
            match finished {
                Some(Some(result)) => {
                    match (job, result) {
                        (
                            ModelJob::Prepare { id, generation },
                            ModelJobResult::Prepared(result),
                        ) => {
                            self.session
                                .finish_model_preparation(&id, generation, result);
                        }
                        (ModelJob::Import { .. }, ModelJobResult::Imported(result)) => {
                            self.session.finish_model_import(result);
                        }
                        (ModelJob::Delete(id), ModelJobResult::Deleted(result)) => {
                            self.session.finish_model_deletion(&id, result);
                        }
                        // A mismatched result kind can never complete a job.
                        _ => {}
                    }
                    changed = true;
                }
                Some(None) => {
                    match job {
                        ModelJob::Prepare { id, generation } => {
                            self.session.finish_model_preparation(
                                &id,
                                generation,
                                Err(PreparationError::Failed(
                                    "the preparation worker exited without a result".to_owned(),
                                )),
                            )
                        }
                        ModelJob::Import { .. } => self.session.finish_model_import(Err(
                            "the import worker exited without a result".to_owned(),
                        )),
                        ModelJob::Delete(id) => self.session.finish_model_deletion(
                            &id,
                            Err("the delete worker exited without a result".to_owned()),
                        ),
                    }
                    changed = true;
                }
                None => {
                    self.model_job_rx = Some((job, rx));
                }
            }
        }
        if self.model_job_rx.is_none() {
            let snapshot = self.session.snapshot();
            let preparing = snapshot
                .models
                .iter()
                .find(|model| model.state == ModelState::Preparing)
                .and_then(|model| {
                    self.session
                        .active_preparation_id()
                        .and_then(|(id, generation)| {
                            (id == model.id).then(|| ModelJob::Prepare {
                                id: model.id.clone(),
                                generation,
                            })
                        })
                });
            let importing = match &snapshot.import {
                ImportState::Importing { role, name } => Some(ModelJob::Import {
                    role: *role,
                    name: name.clone(),
                }),
                _ => None,
            };
            let deleting = match &snapshot.delete {
                DeleteState::Deleting { id } => Some(ModelJob::Delete(id.clone())),
                _ => None,
            };
            if let Some(job) = preparing.or(importing).or(deleting) {
                match &job {
                    ModelJob::Prepare { id, generation } => match &self.prepare_executor {
                        Some(executor) => {
                            let executor = Arc::clone(executor);
                            let (tx, rx) = mpsc::channel();
                            let waker = self.waker.clone();
                            // A fresh job never inherits a stale cancellation.
                            self.model_job_cancel.store(false, Ordering::SeqCst);
                            let cancel = Arc::clone(&self.model_job_cancel);
                            let worker_id = id.clone();
                            let generation = *generation;
                            let spawned = std::thread::Builder::new()
                                .name("hex-vrc-gui-prepare".to_owned())
                                .spawn(move || {
                                    let mut on_progress = |progress: ModelProgress| {
                                        if !cancel.load(Ordering::Acquire) {
                                            let _ = tx.send(ModelJobEvent::Progress(
                                                generation, progress,
                                            ));
                                        }
                                    };
                                    let result = ModelJobResult::Prepared(executor(
                                        &worker_id,
                                        &cancel,
                                        &mut on_progress,
                                    ));
                                    let _ = tx.send(ModelJobEvent::Finished(result));
                                    if let Some(waker) = waker {
                                        waker();
                                    }
                                });
                            match spawned {
                                Ok(_) => self.model_job_rx = Some((job, rx)),
                                Err(error) => self.session.finish_model_preparation(
                                    id,
                                    generation,
                                    Err(PreparationError::Failed(format!(
                                        "the preparation worker could not start: {error}"
                                    ))),
                                ),
                            }
                        }
                        None => {
                            self.session.finish_model_preparation(
                                id,
                                *generation,
                                Err(PreparationError::Failed(
                                    "model preparation is not wired in this build".to_owned(),
                                )),
                            );
                        }
                    },
                    ModelJob::Import { role, name } => match &self.import_executor {
                        Some(executor) => {
                            let executor = Arc::clone(executor);
                            let (tx, rx) = mpsc::channel();
                            let waker = self.waker.clone();
                            self.model_job_cancel.store(false, Ordering::SeqCst);
                            let cancel = Arc::clone(&self.model_job_cancel);
                            let (worker_role, worker_name) = (*role, name.clone());
                            let spawned = std::thread::Builder::new()
                                .name("hex-vrc-gui-import".to_owned())
                                .spawn(move || {
                                    let result = ModelJobResult::Imported(executor(
                                        worker_role,
                                        &worker_name,
                                        &cancel,
                                    ));
                                    let _ = tx.send(ModelJobEvent::Finished(result));
                                    if let Some(waker) = waker {
                                        waker();
                                    }
                                });
                            match spawned {
                                Ok(_) => self.model_job_rx = Some((job, rx)),
                                Err(error) => self.session.finish_model_import(Err(format!(
                                    "the import worker could not start: {error}"
                                ))),
                            }
                        }
                        None => {
                            self.session.finish_model_import(Err(
                                "GGUF import is not wired in this build".to_owned(),
                            ));
                        }
                    },
                    ModelJob::Delete(id) => match &self.delete_executor {
                        Some(executor) => {
                            let executor = Arc::clone(executor);
                            let (tx, rx) = mpsc::channel();
                            let waker = self.waker.clone();
                            self.model_job_cancel.store(false, Ordering::SeqCst);
                            let cancel = Arc::clone(&self.model_job_cancel);
                            let worker_id = id.clone();
                            let spawned = std::thread::Builder::new()
                                .name("hex-vrc-gui-delete".to_owned())
                                .spawn(move || {
                                    let result =
                                        ModelJobResult::Deleted(executor(&worker_id, &cancel));
                                    let _ = tx.send(ModelJobEvent::Finished(result));
                                    if let Some(waker) = waker {
                                        waker();
                                    }
                                });
                            match spawned {
                                Ok(_) => self.model_job_rx = Some((job, rx)),
                                Err(error) => self.session.finish_model_deletion(
                                    id,
                                    Err(format!("the delete worker could not start: {error}")),
                                ),
                            }
                        }
                        None => {
                            self.session.finish_model_deletion(
                                id,
                                Err("model deletion is not wired in this build".to_owned()),
                            );
                        }
                    },
                }
                changed = true;
            }
        }
        if changed {
            self.snapshot = self.session.snapshot();
        }
        changed
    }
}

/// Index of a child window in `child_handles`, or `None` for Control.
fn child_index(window: WindowKey) -> Option<usize> {
    match window {
        WindowKey::Control => None,
        WindowKey::Transcription => Some(0),
        WindowKey::Settings => Some(1),
        WindowKey::ModelCatalog => Some(2),
        WindowKey::Diagnostics => Some(3),
    }
}

impl Drop for GuiState {
    /// Signal cancellation to any in-flight model preparation. The detached
    /// worker may briefly outlive the window: it observes the flag between
    /// streamed chunks and exits on its own shortly after, the staging file
    /// is crash-safe by design, and process exit reaps the thread. Joining
    /// here could block the UI on a stalled read, so teardown stays
    /// signal-only.
    fn drop(&mut self) {
        self.model_job_cancel.store(true, Ordering::SeqCst);
        self.clear_provider_secrets();
    }
}
