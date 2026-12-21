//! Testable application model: typed intents in, immutable snapshots out.

mod intent;
mod notice;
mod snapshot;
mod transcript;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use thiserror::Error;

pub use intent::AppIntent;
pub use notice::{AppNotice, NoticeCode};
pub use snapshot::{
    AppSnapshot, AudioSnapshot, ModelRoleInstall, PipelinePhase, PipelineSnapshot,
    ProviderSnapshot, SettingsSnapshot, SpeakerLabel, SpeakerSummary, UtteranceRow,
};
pub use transcript::{TranscriptEntry, TranscriptStore};

use crate::adapters::models::whisper_large_v3_turbo_q8_0;
use crate::adapters::sortformer::model::nemotron_3_diarization_q8_0;
use crate::adapters::voice_detect::ecapa_tdnn_spec;
use crate::domain::{EncoderFamily, SpeakerSlot, StreamId};
use crate::paths::AppPaths;
use crate::ports::{
    AudioDeviceInfo, AudioInputPort, CancellationToken, ModelArtifactStatus, ModelCatalogPort,
    PipelineEvent, PipelineLaunchConfig, PipelineRuntime, PortError,
};
use crate::settings::{
    AppSettings, AudioSourceConfig, ModelRole, ModelSourceHost, ProviderSettings, ProviderSlot,
    SecretsStore, SettingsError, SettingsStore,
};

/// Maximum number of runtime events applied in one GUI poll tick.
pub const MAX_EVENTS_PER_POLL: usize = 64;
/// Maximum number of bounded user-facing notices retained in memory.
pub const MAX_NOTICES: usize = 32;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("invalid pipeline state: {1}")]
    InvalidState(NoticeCode, String),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Runtime(#[from] PortError),
    #[error("path resolution failed: {0}")]
    Io(#[from] std::io::Error),
}

impl AppError {
    pub fn invalid(code: NoticeCode, message: impl Into<String>) -> Self {
        Self::InvalidState(code, message.into())
    }

    pub fn notice_code(&self) -> NoticeCode {
        match self {
            Self::InvalidState(code, _) => *code,
            Self::Settings(error) => error.notice_code(),
            Self::Runtime(error) => error.notice_code(),
            Self::Io(_) => NoticeCode::OperationFailed,
        }
    }
}

pub struct AppCore {
    paths: AppPaths,
    settings: SettingsStore,
    secrets: SecretsStore,
    runtime: Box<dyn PipelineRuntime>,
    audio_input: Option<Box<dyn AudioInputPort>>,
    phase: PipelinePhase,
    pipeline_error: Option<AppNotice>,
    active_stream: Option<StreamId>,
    stopping_deadline: Option<Instant>,
    next_stream_id: u64,
    transcript: TranscriptStore,
    microphones: Vec<AudioDeviceInfo>,
    event_tx: mpsc::Sender<PipelineEvent>,
    event_rx: mpsc::Receiver<PipelineEvent>,
    model_catalog: Option<Arc<dyn ModelCatalogPort>>,
    catalog_tx: mpsc::Sender<(ModelRole, Result<ModelArtifactStatus, PortError>)>,
    catalog_rx: mpsc::Receiver<(ModelRole, Result<ModelArtifactStatus, PortError>)>,
    model_installs: Vec<ModelRoleInstall>,
    notices: VecDeque<AppNotice>,
    revision: u64,
    #[cfg(test)]
    accepted_events: Vec<PipelineEvent>,
}

impl std::fmt::Debug for AppCore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppCore")
            .field("paths", &self.paths)
            .field("settings", &self.settings)
            .field("secrets", &self.secrets)
            .field("phase", &self.phase)
            .field("active_stream", &self.active_stream)
            .field("transcript", &self.transcript)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl AppCore {
    pub fn new(
        paths: AppPaths,
        settings: SettingsStore,
        secrets: SecretsStore,
        runtime: Box<dyn PipelineRuntime>,
    ) -> Self {
        Self::with_audio_input(paths, settings, secrets, runtime, None)
    }

    pub fn with_audio_input(
        paths: AppPaths,
        settings: SettingsStore,
        secrets: SecretsStore,
        runtime: Box<dyn PipelineRuntime>,
        audio_input: Option<Box<dyn AudioInputPort>>,
    ) -> Self {
        let mut notices = VecDeque::new();
        if let Some(warning) = settings.warning() {
            let code = if settings.is_writable() {
                NoticeCode::SettingsRecovered
            } else {
                NoticeCode::SettingsReadOnly
            };
            notices.push_back(AppNotice::new(code, format!("settings: {warning}")));
        }
        if let Some(warning) = secrets.warning() {
            notices.push_back(AppNotice::new(
                NoticeCode::SecretsInvalid,
                format!("secrets: {warning}"),
            ));
        }
        let transcript = TranscriptStore::new(
            settings.settings().limits.max_transcript_rows,
            configured_encoder_family(settings.settings()),
        );
        let (event_tx, event_rx) = mpsc::channel();
        let (catalog_tx, catalog_rx) = mpsc::channel();
        let mut core = Self {
            paths,
            settings,
            secrets,
            runtime,
            audio_input,
            phase: PipelinePhase::Idle,
            pipeline_error: None,
            active_stream: None,
            stopping_deadline: None,
            next_stream_id: 1,
            transcript,
            microphones: Vec::new(),
            event_tx,
            event_rx,
            model_catalog: None,
            catalog_tx,
            catalog_rx,
            model_installs: [
                ModelRole::Diarization,
                ModelRole::SpeechToText,
                ModelRole::Embeddings,
            ]
            .into_iter()
            .map(|role| ModelRoleInstall {
                role,
                install: None,
                preparing: false,
            })
            .collect(),
            notices,
            revision: 0,
            #[cfg(test)]
            accepted_events: Vec::new(),
        };
        core.refresh_model_install_states();
        core
    }

    /// Attach an explicit model catalog for on-demand, verified downloads.
    #[must_use]
    pub fn with_model_catalog(mut self, catalog: Arc<dyn ModelCatalogPort>) -> Self {
        self.model_catalog = Some(catalog);
        self.refresh_model_install_states();
        self
    }

    fn refresh_model_install_states(&mut self) {
        let models = self.settings.settings().models.clone();
        for entry in &mut self.model_installs {
            let spec = match entry.role {
                ModelRole::Diarization => models.diarization.clone(),
                ModelRole::SpeechToText => models.stt.clone(),
                ModelRole::Embeddings => models.embeddings.clone(),
            };
            entry.install = match (&self.model_catalog, spec) {
                (Some(catalog), Some(spec)) => {
                    catalog.verify(&spec).ok().map(|status| status.state)
                }
                _ => None,
            };
        }
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn snapshot(&self) -> AppSnapshot {
        let settings = self.settings.settings();
        let providers = [
            (ProviderSlot::Primary, settings.translation.primary.as_ref()),
            (ProviderSlot::Backup, settings.translation.backup.as_ref()),
        ]
        .into_iter()
        .map(|(slot, provider)| provider_snapshot(slot, provider, &self.secrets))
        .collect();

        let mut speakers: BTreeMap<SpeakerSlot, SpeakerSummary> = BTreeMap::new();
        let utterances = self
            .transcript
            .entries()
            .map(|entry| {
                let attribution = &entry.utterance.attribution;
                if let Some(slot) = attribution.slot() {
                    let summary = speakers.entry(slot).or_insert_with(|| SpeakerSummary {
                        slot,
                        label: SpeakerLabel::from(attribution),
                        last_confidence: attribution.confidence(),
                        overlapping: false,
                        utterance_count: 0,
                    });
                    summary.label = SpeakerLabel::from(attribution);
                    summary.last_confidence = attribution.confidence();
                    summary.utterance_count += 1;
                }
                UtteranceRow {
                    id: entry.utterance.id,
                    stream_id: entry.utterance.stream_id,
                    span: entry.utterance.span,
                    speaker_label: SpeakerLabel::from(attribution),
                    confidence: attribution.confidence(),
                    overlapping: attribution.is_overlapping(),
                    uncertain: attribution.is_uncertain(),
                    source_text: entry.utterance.source_text.clone().unwrap_or_default(),
                    translated_text: entry.utterance.translated_text.clone(),
                    joined: entry.joined,
                }
            })
            .collect();

        let (can_start, can_stop) = match self.phase {
            PipelinePhase::Idle | PipelinePhase::Failed => (true, false),
            PipelinePhase::Starting | PipelinePhase::Running => (false, true),
            PipelinePhase::Stopping => (false, false),
        };

        AppSnapshot {
            revision: self.revision,
            pipeline: PipelineSnapshot {
                phase: self.phase,
                active_stream: self.active_stream,
                error: self.pipeline_error.clone(),
                backend_label: settings.native.selected_device_label(),
                can_start,
                can_stop,
            },
            audio: AudioSnapshot {
                source: settings.audio.source.clone(),
                microphones: self.microphones.clone(),
            },
            settings: SettingsSnapshot {
                schema_version: settings.schema_version,
                settings: settings.clone(),
                providers,
                model_installs: self.model_installs.clone(),
                settings_writable: self.settings.is_writable(),
                secrets_writable: self.secrets.is_writable(),
            },
            speakers: speakers.into_values().collect(),
            utterances,
            notices: self.notices.iter().cloned().collect(),
        }
    }

    pub fn dispatch(&mut self, intent: AppIntent) -> Result<(), AppError> {
        let result = match intent {
            AppIntent::StartPipeline => self.start_pipeline(),
            AppIntent::StopPipeline => self.stop_pipeline(),
            AppIntent::SelectAudioSource(source) => self.select_audio_source(source),
            AppIntent::RefreshAudioDevices => self.refresh_audio_devices(),
            AppIntent::UpdateSettings(next) => self.update_settings(next),
            AppIntent::SelectDefaultModels => {
                let embeddings =
                    ecapa_tdnn_spec(ModelSourceHost::HuggingFace).map_err(AppError::Runtime)?;
                self.settings.update(|saved| {
                    saved.models.diarization =
                        Some(nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace));
                    saved.models.stt =
                        Some(whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace));
                    saved.models.embeddings = Some(embeddings);
                    Ok(())
                })?;
                self.refresh_model_install_states();
                self.bump();
                Ok(())
            }
            AppIntent::PrepareModel { role, host } => self.prepare_model(role, host),
            AppIntent::SetUiLanguage(language) => {
                self.settings.update(|saved| {
                    saved.ui.language = language;
                    Ok(())
                })?;
                self.bump();
                Ok(())
            }
            AppIntent::SetProviderSecret { secret_name, value } => {
                self.update_secret(|store| store.set(&secret_name, value))
            }
            AppIntent::ClearProviderSecret { secret_name } => {
                self.update_secret(|store| store.remove(&secret_name))
            }
            AppIntent::DismissNotice(index) => {
                self.notices.remove(index);
                self.bump();
                Ok(())
            }
            AppIntent::RetryTranslation(id) => Err(AppError::invalid(
                NoticeCode::TranslationAdapterUnavailable,
                format!(
                    "translation adapter is not integrated in this foundation build yet ({id})"
                ),
            )),
        };
        if let Err(error) = &result {
            self.push_notice(AppNotice::new(error.notice_code(), error.to_string()));
        }
        result
    }

    /// Drain up to [`MAX_EVENTS_PER_POLL`] pending runtime events.
    pub fn poll(&mut self) -> usize {
        let mut processed = 0;
        while processed < MAX_EVENTS_PER_POLL {
            match self.event_rx.try_recv() {
                Ok(event) => {
                    self.apply_event(event);
                    processed += 1;
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        self.check_shutdown_watchdog();
        self.poll_catalog_result();
        processed
    }

    fn prepare_model(&mut self, role: ModelRole, host: ModelSourceHost) -> Result<(), AppError> {
        let catalog = self.model_catalog.clone().ok_or_else(|| {
            AppError::invalid(
                NoticeCode::PipelineUnavailable,
                "model catalog is not attached in this build",
            )
        })?;
        let Some(entry) = self
            .model_installs
            .iter_mut()
            .find(|entry| entry.role == role)
        else {
            return Err(AppError::invalid(
                NoticeCode::SettingsInvalid,
                "unknown model role",
            ));
        };
        if entry.preparing {
            return Err(AppError::invalid(
                NoticeCode::AlreadyActive,
                format!("{role:?} model download is already in progress"),
            ));
        }
        let configured = match role {
            ModelRole::Diarization => self.settings.settings().models.diarization.clone(),
            ModelRole::SpeechToText => self.settings.settings().models.stt.clone(),
            ModelRole::Embeddings => self.settings.settings().models.embeddings.clone(),
        };
        let spec = match configured {
            Some(spec) => spec,
            None => default_spec_for_role(role, host)?,
        };
        if spec.role != role {
            return Err(AppError::invalid(
                NoticeCode::SettingsInvalid,
                format!("configured model {} has the wrong role", spec.id),
            ));
        }
        entry.preparing = true;
        self.bump();
        let result_tx = self.catalog_tx.clone();
        std::thread::Builder::new()
            .name(format!("model-download-{role:?}"))
            .spawn(move || {
                let result = catalog.prepare(&spec, host, CancellationToken::new());
                let _ = result_tx.send((role, result));
            })
            .map_err(|_| {
                if let Some(entry) = self
                    .model_installs
                    .iter_mut()
                    .find(|entry| entry.role == role)
                {
                    entry.preparing = false;
                }
                AppError::invalid(
                    NoticeCode::OperationFailed,
                    "could not start the model download worker",
                )
            })?;
        Ok(())
    }

    fn poll_catalog_result(&mut self) {
        let mut changed = false;
        while let Ok((role, result)) = self.catalog_rx.try_recv() {
            changed = true;
            if let Some(entry) = self
                .model_installs
                .iter_mut()
                .find(|entry| entry.role == role)
            {
                entry.preparing = false;
            }
            match result {
                Ok(status) => {
                    if let Err(error) = self.settings.update(|saved| {
                        match role {
                            ModelRole::Diarization if saved.models.diarization.is_none() => {
                                saved.models.diarization = Some(status.spec.clone());
                            }
                            ModelRole::SpeechToText if saved.models.stt.is_none() => {
                                saved.models.stt = Some(status.spec.clone());
                            }
                            ModelRole::Embeddings if saved.models.embeddings.is_none() => {
                                saved.models.embeddings = Some(status.spec.clone());
                            }
                            _ => {}
                        }
                        Ok(())
                    }) {
                        self.push_notice(AppNotice::new(error.notice_code(), error.to_string()));
                    }
                }
                Err(error) => {
                    self.push_notice(AppNotice::new(error.notice_code(), error.to_string()));
                }
            }
        }
        if changed {
            self.refresh_model_install_states();
            self.bump();
        }
    }

    /// Fail honestly if an asynchronous runtime never confirms `Stopped`
    /// within the configured `NativeSettings::shutdown_timeout_ms` bound.
    fn check_shutdown_watchdog(&mut self) {
        if self.phase != PipelinePhase::Stopping {
            return;
        }
        let Some(deadline) = self.stopping_deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        let timeout_ms = self.settings.settings().native.shutdown_timeout_ms;
        let message =
            format!("pipeline shutdown timed out after {timeout_ms} ms without a Stopped event");
        self.phase = PipelinePhase::Failed;
        self.active_stream = None;
        self.stopping_deadline = None;
        self.pipeline_error = Some(AppNotice::new(NoticeCode::ShutdownTimeout, message.clone()));
        self.push_notice(AppNotice::new(NoticeCode::ShutdownTimeout, message));
        self.bump();
    }

    pub fn event_sender(&self) -> mpsc::Sender<PipelineEvent> {
        self.event_tx.clone()
    }

    #[cfg(test)]
    pub fn accepted_events_for_test(&self) -> &[PipelineEvent] {
        &self.accepted_events
    }

    pub fn apply_event(&mut self, event: PipelineEvent) {
        let event_stream = match &event {
            PipelineEvent::Started { stream_id }
            | PipelineEvent::UtteranceDetected { stream_id, .. }
            | PipelineEvent::AttributionUpdated { stream_id, .. }
            | PipelineEvent::SttCompleted { stream_id, .. }
            | PipelineEvent::EmbeddingCompleted { stream_id, .. }
            | PipelineEvent::IdentityMatched { stream_id, .. }
            | PipelineEvent::IdentityUnresolved { stream_id, .. }
            | PipelineEvent::TranslationCompleted { stream_id, .. }
            | PipelineEvent::Error { stream_id, .. }
            | PipelineEvent::Stopped { stream_id } => *stream_id,
        };
        if !self.accepts_event(&event, event_stream) {
            return;
        }
        #[cfg(test)]
        self.accepted_events.push(event.clone());
        match event {
            PipelineEvent::Started { stream_id } => {
                if self.phase == PipelinePhase::Starting {
                    self.phase = PipelinePhase::Running;
                    self.active_stream = Some(stream_id);
                }
            }
            PipelineEvent::UtteranceDetected {
                stream_id,
                id,
                span,
            } => {
                self.transcript.register_detected(id, stream_id, span);
            }
            PipelineEvent::AttributionUpdated {
                id, attribution, ..
            } => {
                self.transcript.apply_attribution(id, attribution);
            }
            PipelineEvent::SttCompleted { id, text, .. } => {
                self.transcript.apply_stt(id, text);
            }
            PipelineEvent::EmbeddingCompleted { embedding, .. } => {
                self.transcript.apply_embedding(&embedding);
            }
            PipelineEvent::IdentityMatched { id, speaker, .. } => {
                self.transcript.apply_identity(id, speaker);
            }
            PipelineEvent::IdentityUnresolved {
                id,
                slot,
                best_confidence,
                ..
            } => {
                if let Err(error) =
                    self.transcript
                        .apply_identity_unresolved(id, slot, best_confidence)
                {
                    self.push_notice(AppNotice::new(
                        NoticeCode::InvalidIdentityConfidence,
                        format!(
                            "discarded invalid identity resolution for utterance {id}: {error}"
                        ),
                    ));
                }
            }
            PipelineEvent::TranslationCompleted { id, text, .. } => {
                self.transcript.apply_translation(id, text);
            }
            PipelineEvent::Error { message, .. } => {
                self.phase = PipelinePhase::Failed;
                self.active_stream = None;
                self.stopping_deadline = None;
                self.pipeline_error =
                    Some(AppNotice::new(NoticeCode::RuntimeFailed, message.clone()));
                self.push_notice(AppNotice::new(NoticeCode::RuntimeFailed, message));
            }
            PipelineEvent::Stopped { .. } => {
                self.phase = PipelinePhase::Idle;
                self.active_stream = None;
                self.stopping_deadline = None;
            }
        }
        self.bump();
    }

    /// Accept run events only when `stream_id` matches the exact active run
    /// generation (including during `Stopping`). `StreamId(0)` is never a
    /// wildcard: it is accepted only for a process-wide `Error` while
    /// `Starting` or `Running`.
    fn accepts_event(&self, event: &PipelineEvent, stream_id: StreamId) -> bool {
        if matches!(event, PipelineEvent::Error { .. })
            && stream_id == StreamId(0)
            && matches!(self.phase, PipelinePhase::Starting | PipelinePhase::Running)
        {
            return self.active_stream.is_some();
        }
        self.active_stream == Some(stream_id)
    }

    fn start_pipeline(&mut self) -> Result<(), AppError> {
        if !matches!(self.phase, PipelinePhase::Idle | PipelinePhase::Failed) {
            return Err(AppError::invalid(
                NoticeCode::AlreadyActive,
                "pipeline is already starting, running, or stopping",
            ));
        }
        let settings = self.settings.settings().clone();
        if let AudioSourceConfig::WavFixture { fixture_name } = &settings.audio.source {
            let path = self.paths.fixture_path(fixture_name)?;
            if !path.is_file() {
                return Err(AppError::invalid(
                    NoticeCode::FixtureMissing,
                    format!("WAV fixture {fixture_name} was not found under var/fixtures"),
                ));
            }
        }
        if matches!(
            settings.audio.source,
            AudioSourceConfig::SystemLoopback { .. }
        ) && self.audio_input.is_none()
        {
            return Err(AppError::invalid(
                NoticeCode::AudioAdapterUnavailable,
                "system loopback requires the native audio input adapter",
            ));
        }
        if let Err(error) = settings.validate_for_diarization_start() {
            let notice = AppNotice::new(error.notice_code(), error.to_string());
            self.phase = PipelinePhase::Failed;
            self.pipeline_error = Some(notice);
            return Err(error.into());
        }

        let stream_id = StreamId(self.next_stream_id);
        self.next_stream_id = self.next_stream_id.saturating_add(1);
        self.transcript.clear();
        self.phase = PipelinePhase::Starting;
        self.pipeline_error = None;
        self.active_stream = Some(stream_id);
        self.stopping_deadline = None;
        self.bump();

        let config = PipelineLaunchConfig {
            stream_id,
            settings: settings.clone(),
        };
        match self.runtime.start(config, self.event_tx.clone()) {
            Ok(()) => {
                if self.phase == PipelinePhase::Starting {
                    self.phase = PipelinePhase::Running;
                }
                self.bump();
                Ok(())
            }
            Err(error) => {
                self.phase = PipelinePhase::Failed;
                self.active_stream = None;
                self.pipeline_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
                self.bump();
                Err(error.into())
            }
        }
    }

    fn stop_pipeline(&mut self) -> Result<(), AppError> {
        if !matches!(self.phase, PipelinePhase::Starting | PipelinePhase::Running) {
            return Err(AppError::invalid(
                NoticeCode::NotRunning,
                "pipeline is not currently running",
            ));
        }
        let timeout_ms = self.settings.settings().native.shutdown_timeout_ms;
        self.phase = PipelinePhase::Stopping;
        self.stopping_deadline = Some(Instant::now() + Duration::from_millis(timeout_ms));
        self.bump();
        match self.runtime.stop() {
            Ok(()) => {
                // Drain any synchronous final results and `Stopped`. If the
                // runtime shuts down asynchronously, `active_stream` is kept
                // until the matching `Stopped` event arrives or the watchdog
                // expires on a later `poll`.
                self.poll();
                self.bump();
                Ok(())
            }
            Err(error) => {
                self.phase = PipelinePhase::Failed;
                self.active_stream = None;
                self.stopping_deadline = None;
                self.pipeline_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
                self.bump();
                Err(error.into())
            }
        }
    }

    fn select_audio_source(&mut self, source: AudioSourceConfig) -> Result<(), AppError> {
        if matches!(
            self.phase,
            PipelinePhase::Starting | PipelinePhase::Running | PipelinePhase::Stopping
        ) {
            return Err(AppError::invalid(
                NoticeCode::StopBeforeSourceChange,
                "stop the pipeline before changing the audio source",
            ));
        }
        source.validate()?;
        self.settings.update(|settings| {
            settings.audio.source = source;
            Ok(())
        })?;
        self.bump();
        Ok(())
    }

    fn refresh_audio_devices(&mut self) -> Result<(), AppError> {
        let Some(audio_input) = self.audio_input.as_ref() else {
            self.microphones.clear();
            self.bump();
            return Err(AppError::invalid(
                NoticeCode::AudioAdapterUnavailable,
                "native microphone enumeration (CPAL adapter) is not integrated in this foundation build yet",
            ));
        };
        let devices = audio_input.list_microphones()?;
        self.microphones = devices;
        self.bump();
        Ok(())
    }

    fn update_settings(&mut self, next: Box<AppSettings>) -> Result<(), AppError> {
        self.settings.update(|current| {
            *current = *next;
            Ok(())
        })?;
        self.transcript.reconfigure(
            self.settings.settings().limits.max_transcript_rows,
            configured_encoder_family(self.settings.settings()),
        );
        self.refresh_model_install_states();
        self.bump();
        Ok(())
    }

    fn update_secret<F>(&mut self, action: F) -> Result<(), AppError>
    where
        F: FnOnce(&mut SecretsStore) -> Result<(), SettingsError>,
    {
        action(&mut self.secrets)?;
        self.bump();
        Ok(())
    }

    fn push_notice(&mut self, notice: AppNotice) {
        if self.notices.len() >= MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(notice);
    }

    fn bump(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }
}

fn default_spec_for_role(
    role: ModelRole,
    host: ModelSourceHost,
) -> Result<crate::settings::ModelArtifactSpec, AppError> {
    match role {
        ModelRole::Diarization => Ok(nemotron_3_diarization_q8_0(host)),
        ModelRole::SpeechToText => Ok(whisper_large_v3_turbo_q8_0(host)),
        ModelRole::Embeddings => ecapa_tdnn_spec(host).map_err(AppError::Runtime),
    }
}

fn configured_encoder_family(settings: &AppSettings) -> Option<EncoderFamily> {
    settings
        .models
        .embeddings
        .as_ref()
        .and_then(|spec| spec.encoder_family.clone())
}

fn provider_snapshot(
    slot: ProviderSlot,
    provider: Option<&ProviderSettings>,
    secrets: &SecretsStore,
) -> ProviderSnapshot {
    if let Some(config) = provider {
        ProviderSnapshot {
            slot,
            protocol: config.protocol,
            base_url: config.base_url.clone(),
            model: config.model.clone(),
            secret_name: config.secret_name.clone(),
            secret_configured: secrets.is_configured(&config.secret_name),
            validation_error: config.validate().err().map(|error| error.notice_code()),
        }
    } else {
        let draft = ProviderSettings::for_slot(slot);
        ProviderSnapshot {
            slot,
            protocol: draft.protocol,
            base_url: String::new(),
            model: String::new(),
            secret_name: draft.secret_name,
            secret_configured: false,
            validation_error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::domain::{IdentityId, RegisteredSpeaker, SpeakerAttribution, TimeSpan, UtteranceId};
    use crate::ports::{PipelineEvent, VoiceEmbedding};
    use crate::settings::{ComputeBackend, ModelArtifactSpec, ModelRole, SecretString};
    use std::path::Path;
    use tempfile::tempdir;

    #[derive(Default)]
    struct FakeRuntime {
        start_error: Option<PortError>,
        last_config: Option<PipelineLaunchConfig>,
        events: Option<mpsc::Sender<PipelineEvent>>,
        stream_id: Option<StreamId>,
        auto_stopped: bool,
    }

    impl PipelineRuntime for FakeRuntime {
        fn start(
            &mut self,
            config: PipelineLaunchConfig,
            events: mpsc::Sender<PipelineEvent>,
        ) -> Result<(), PortError> {
            if let Some(error) = &self.start_error {
                return Err(error.clone());
            }
            self.stream_id = Some(config.stream_id);
            self.events = Some(events);
            self.last_config = Some(config);
            Ok(())
        }

        fn stop(&mut self) -> Result<(), PortError> {
            if self.auto_stopped
                && let (Some(events), Some(stream_id)) = (&self.events, self.stream_id)
            {
                events
                    .send(PipelineEvent::Stopped { stream_id })
                    .map_err(|_| PortError::Cancelled)?;
            }
            Ok(())
        }
    }

    struct FakeAudioInput;

    impl AudioInputPort for FakeAudioInput {
        fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
            Ok(vec![AudioDeviceInfo {
                id: "mic-1".to_owned(),
                name: "Virtual Mix".to_owned(),
                is_default: true,
            }])
        }

        fn open_stream(
            &self,
            _config: crate::ports::AudioStreamConfig,
            _cancellation: crate::ports::CancellationToken,
        ) -> Result<Box<dyn crate::ports::AudioStream>, PortError> {
            Err(PortError::Unavailable("not needed in unit test".to_owned()))
        }
    }

    fn model_spec(role: ModelRole) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: format!("test-{role:?}"),
            role,
            repository: "owner/models".to_owned(),
            revision: "b".repeat(40),
            remote_path: "model.gguf".to_owned(),
            local_filename: format!("{role:?}.gguf"),
            byte_size: 100,
            sha256: "c".repeat(64),
            encoder_family: (role == ModelRole::Embeddings)
                .then(|| EncoderFamily::new("campplus-200k").unwrap()),
        }
    }

    fn ready_settings() -> AppSettings {
        let mut settings = AppSettings::default();
        settings.native.backend = ComputeBackend::Cpu;
        settings.models.diarization = Some(model_spec(ModelRole::Diarization));
        settings.models.stt = Some(model_spec(ModelRole::SpeechToText));
        settings.models.embeddings = Some(model_spec(ModelRole::Embeddings));
        settings
    }

    fn test_core(
        root: &Path,
        runtime: FakeRuntime,
        audio: Option<Box<dyn AudioInputPort>>,
        settings: AppSettings,
    ) -> AppCore {
        let paths = AppPaths::under_var_root(root.join("var"));
        paths.ensure_directories().unwrap();
        let settings_path = paths.settings_file.clone();
        let mut store = SettingsStore::load(&settings_path);
        store
            .update(|current| {
                *current = settings;
                Ok(())
            })
            .unwrap();
        let secrets = SecretsStore::load(&paths.secrets_file);
        AppCore::with_audio_input(paths, store, secrets, Box::new(runtime), audio)
    }

    #[test]
    fn unavailable_runtime_reports_real_error_instead_of_fake_running() {
        let dir = tempdir().unwrap();
        let paths = AppPaths::under_var_root(dir.path().join("var"));
        paths.ensure_directories().unwrap();
        let mut store = SettingsStore::load(&paths.settings_file);
        store
            .update(|s| {
                *s = ready_settings();
                Ok(())
            })
            .unwrap();
        let secrets = SecretsStore::load(&paths.secrets_file);
        let mut core = AppCore::new(
            paths,
            store,
            secrets,
            Box::new(crate::ports::UnavailablePipelineRuntime),
        );

        assert!(core.dispatch(AppIntent::StartPipeline).is_err());
        let snapshot = core.snapshot();
        assert_eq!(snapshot.pipeline.phase, PipelinePhase::Failed);
        assert!(!snapshot.pipeline.can_stop);
        assert!(
            snapshot
                .pipeline
                .error
                .as_ref()
                .unwrap()
                .detail
                .contains("not integrated")
        );
        assert_eq!(snapshot.utterances, []);
    }

    #[test]
    fn start_requires_explicit_device_and_verified_models() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                start_error: None,
                last_config: None,
                auto_stopped: true,
                ..Default::default()
            },
            None,
            AppSettings::default(),
        );
        assert!(core.dispatch(AppIntent::StartPipeline).is_err());
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Failed);
    }

    #[test]
    fn system_loopback_requires_consent_and_native_audio_adapter() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                start_error: None,
                last_config: None,
                auto_stopped: true,
                ..Default::default()
            },
            None,
            ready_settings(),
        );
        let err = core
            .dispatch(AppIntent::SelectAudioSource(
                AudioSourceConfig::SystemLoopback {
                    device_name: None,
                    consent_acknowledged: false,
                },
            ))
            .unwrap_err();
        assert_eq!(err.notice_code(), NoticeCode::LoopbackConsentRequired);

        core.dispatch(AppIntent::SelectAudioSource(
            AudioSourceConfig::SystemLoopback {
                device_name: None,
                consent_acknowledged: true,
            },
        ))
        .unwrap();
        let err = core.dispatch(AppIntent::StartPipeline).unwrap_err();
        assert_eq!(err.notice_code(), NoticeCode::AudioAdapterUnavailable);
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Idle);
    }

    #[test]
    fn start_join_and_stop_lifecycle_with_fake_runtime() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                start_error: None,
                last_config: None,
                auto_stopped: true,
                ..Default::default()
            },
            Some(Box::new(FakeAudioInput)),
            ready_settings(),
        );
        core.dispatch(AppIntent::RefreshAudioDevices).unwrap();
        assert_eq!(core.snapshot().audio.microphones[0].name, "Virtual Mix");

        core.dispatch(AppIntent::StartPipeline).unwrap();
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Running);
        let stream = core.snapshot().pipeline.active_stream.unwrap();

        let family = EncoderFamily::new("campplus-200k").unwrap();
        core.apply_event(PipelineEvent::UtteranceDetected {
            id: UtteranceId(1),
            stream_id: stream,
            span: TimeSpan::new(0, 900).unwrap(),
        });
        core.apply_event(PipelineEvent::AttributionUpdated {
            stream_id: stream,
            id: UtteranceId(1),
            attribution: SpeakerAttribution::SlotOnly {
                slot: SpeakerSlot::new(0).unwrap(),
            },
        });
        core.apply_event(PipelineEvent::IdentityMatched {
            stream_id: stream,
            id: UtteranceId(1),
            speaker: RegisteredSpeaker::new(
                SpeakerSlot::new(0).unwrap(),
                IdentityId(42),
                "Alice",
                family.clone(),
                0.94,
            )
            .unwrap(),
        });
        core.apply_event(PipelineEvent::EmbeddingCompleted {
            stream_id: stream,
            embedding: VoiceEmbedding {
                utterance_id: UtteranceId(1),
                encoder_family: family,
                vector: vec![0.1, 0.2, 0.3],
            },
        });
        core.apply_event(PipelineEvent::SttCompleted {
            stream_id: stream,
            id: UtteranceId(1),
            text: "good morning".to_owned(),
        });
        core.apply_event(PipelineEvent::TranslationCompleted {
            stream_id: stream,
            id: UtteranceId(1),
            text: "おはよう".to_owned(),
        });

        let snapshot = core.snapshot();
        assert_eq!(snapshot.speakers.len(), 1);
        assert_eq!(
            snapshot.speakers[0].label,
            SpeakerLabel::Registered("Alice".to_owned())
        );
        assert_eq!(snapshot.utterances.len(), 1);
        assert!(snapshot.utterances[0].joined);
        assert_eq!(snapshot.utterances[0].source_text, "good morning");
        assert_eq!(
            snapshot.utterances[0].translated_text.as_deref(),
            Some("おはよう")
        );

        core.dispatch(AppIntent::StopPipeline).unwrap();
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Idle);
    }

    #[test]
    fn restart_after_stop_ignores_stale_events_from_old_run() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                auto_stopped: false,
                ..Default::default()
            },
            None,
            ready_settings(),
        );
        core.dispatch(AppIntent::StartPipeline).unwrap();
        let first_run = core.snapshot().pipeline.active_stream.unwrap();
        core.apply_event(PipelineEvent::UtteranceDetected {
            stream_id: first_run,
            id: UtteranceId(1),
            span: TimeSpan::new(0, 500).unwrap(),
        });
        core.dispatch(AppIntent::StopPipeline).unwrap();
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Stopping);

        // StreamId(0) must never act as a wildcard while Stopping.
        core.apply_event(PipelineEvent::Stopped {
            stream_id: StreamId(0),
        });
        core.apply_event(PipelineEvent::Error {
            stream_id: StreamId(0),
            message: "late zero-stream error".to_owned(),
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Stopping);
        assert_eq!(core.snapshot().pipeline.active_stream, Some(first_run));

        core.apply_event(PipelineEvent::Stopped {
            stream_id: first_run,
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Idle);
        core.apply_event(PipelineEvent::Error {
            stream_id: StreamId(0),
            message: "idle zero-stream error".to_owned(),
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Idle);

        core.dispatch(AppIntent::StartPipeline).unwrap();
        let second_run = core.snapshot().pipeline.active_stream.unwrap();
        assert_ne!(first_run, second_run);
        assert_eq!(core.snapshot().utterances, []);

        // StreamId(0) and stale run-1 lifecycle events must not clear run 2.
        core.apply_event(PipelineEvent::Stopped {
            stream_id: StreamId(0),
        });
        core.apply_event(PipelineEvent::Started {
            stream_id: StreamId(0),
        });
        core.apply_event(PipelineEvent::Stopped {
            stream_id: first_run,
        });
        core.apply_event(PipelineEvent::UtteranceDetected {
            stream_id: first_run,
            id: UtteranceId(1),
            span: TimeSpan::new(600, 900).unwrap(),
        });
        core.apply_event(PipelineEvent::SttCompleted {
            stream_id: first_run,
            id: UtteranceId(1),
            text: "stale transcript".to_owned(),
        });
        core.apply_event(PipelineEvent::Error {
            stream_id: first_run,
            message: "stale worker error".to_owned(),
        });
        let snapshot = core.snapshot();
        assert_eq!(snapshot.pipeline.phase, PipelinePhase::Running);
        assert_eq!(snapshot.pipeline.active_stream, Some(second_run));
        assert_eq!(snapshot.utterances, []);

        core.apply_event(PipelineEvent::UtteranceDetected {
            stream_id: second_run,
            id: UtteranceId(1),
            span: TimeSpan::new(0, 400).unwrap(),
        });
        core.apply_event(PipelineEvent::SttCompleted {
            stream_id: second_run,
            id: UtteranceId(1),
            text: "current run".to_owned(),
        });
        core.apply_event(PipelineEvent::IdentityUnresolved {
            stream_id: second_run,
            id: UtteranceId(1),
            slot: SpeakerSlot::new(0).unwrap(),
            best_confidence: Some(0.4),
        });
        let snapshot = core.snapshot();
        assert_eq!(snapshot.utterances.len(), 1);
        assert_eq!(snapshot.utterances[0].source_text, "current run");
        assert!(snapshot.utterances[0].joined);
        assert!(snapshot.utterances[0].uncertain);
    }

    #[test]
    fn shutdown_watchdog_fails_honestly_when_runtime_never_emits_stopped() {
        let dir = tempdir().unwrap();
        let mut settings = ready_settings();
        settings.native.shutdown_timeout_ms = 100;
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                auto_stopped: false,
                ..Default::default()
            },
            None,
            settings,
        );
        core.dispatch(AppIntent::StartPipeline).unwrap();
        let first_run = core.snapshot().pipeline.active_stream.unwrap();
        core.dispatch(AppIntent::StopPipeline).unwrap();
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Stopping);

        core.poll();
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Stopping);

        let mut timed_out = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(10));
            core.poll();
            if core.snapshot().pipeline.phase == PipelinePhase::Failed {
                timed_out = true;
                break;
            }
        }
        assert!(
            timed_out,
            "watchdog must bound Stopping when Stopped never arrives"
        );
        let snapshot = core.snapshot();
        assert_eq!(snapshot.pipeline.active_stream, None);
        assert!(snapshot.pipeline.can_start);
        assert!(!snapshot.pipeline.can_stop);
        assert!(
            snapshot
                .pipeline
                .error
                .as_ref()
                .unwrap()
                .detail
                .contains("shutdown timed out after 100 ms")
        );

        // Late Stopped from the timed-out run must not resurrect or clear state.
        core.apply_event(PipelineEvent::Stopped {
            stream_id: first_run,
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Failed);

        core.dispatch(AppIntent::StartPipeline).unwrap();
        let second_run = core.snapshot().pipeline.active_stream.unwrap();
        assert_ne!(first_run, second_run);
        core.apply_event(PipelineEvent::Stopped {
            stream_id: first_run,
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Running);
        assert_eq!(core.snapshot().pipeline.active_stream, Some(second_run));
    }

    #[test]
    fn process_wide_error_zero_is_accepted_only_while_running() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                auto_stopped: true,
                ..Default::default()
            },
            None,
            ready_settings(),
        );
        core.dispatch(AppIntent::StartPipeline).unwrap();
        core.apply_event(PipelineEvent::Error {
            stream_id: StreamId(0),
            message: "helper process exited".to_owned(),
        });
        assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Failed);
        assert_eq!(
            core.snapshot()
                .pipeline
                .error
                .as_ref()
                .map(|notice| notice.detail.as_str()),
            Some("helper process exited")
        );
    }

    #[test]
    fn invalid_identity_unresolved_confidence_does_not_resolve_or_join() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                auto_stopped: true,
                ..Default::default()
            },
            None,
            ready_settings(),
        );
        core.dispatch(AppIntent::StartPipeline).unwrap();
        let stream = core.snapshot().pipeline.active_stream.unwrap();
        core.apply_event(PipelineEvent::UtteranceDetected {
            stream_id: stream,
            id: UtteranceId(1),
            span: TimeSpan::new(0, 400).unwrap(),
        });
        core.apply_event(PipelineEvent::SttCompleted {
            stream_id: stream,
            id: UtteranceId(1),
            text: "still pending".to_owned(),
        });
        core.apply_event(PipelineEvent::IdentityUnresolved {
            stream_id: stream,
            id: UtteranceId(1),
            slot: SpeakerSlot::new(0).unwrap(),
            best_confidence: Some(f32::NAN),
        });
        let snapshot = core.snapshot();
        assert!(!snapshot.utterances[0].joined);
        assert_eq!(snapshot.utterances[0].speaker_label, SpeakerLabel::Unknown);
        assert!(
            snapshot
                .notices
                .iter()
                .any(|notice| notice.detail.contains("invalid identity resolution"))
        );

        core.apply_event(PipelineEvent::IdentityUnresolved {
            stream_id: stream,
            id: UtteranceId(1),
            slot: SpeakerSlot::new(0).unwrap(),
            best_confidence: Some(0.0),
        });
        let snapshot = core.snapshot();
        assert!(snapshot.utterances[0].joined);
        assert_eq!(
            snapshot.utterances[0].speaker_label,
            SpeakerLabel::Uncertain(SpeakerSlot::new(0).unwrap())
        );
    }

    #[test]
    fn settings_and_secret_transactions_roll_back_and_never_leak() {
        let dir = tempdir().unwrap();
        let mut core = test_core(
            dir.path(),
            FakeRuntime {
                start_error: None,
                last_config: None,
                auto_stopped: true,
                ..Default::default()
            },
            None,
            ready_settings(),
        );
        let mut next = core.snapshot().settings.settings.clone();
        next.native.queue_capacity = 0;
        assert!(
            core.dispatch(AppIntent::UpdateSettings(Box::new(next)))
                .is_err()
        );
        assert_eq!(core.snapshot().settings.settings.native.queue_capacity, 32);

        let mut provider = ProviderSettings::for_slot(ProviderSlot::Primary);
        provider.base_url = "https://api.openai.com/v1".to_owned();
        provider.model = "gpt-4o-mini".to_owned();
        let mut with_provider = ready_settings();
        with_provider.translation.primary = Some(provider);
        core.dispatch(AppIntent::UpdateSettings(Box::new(with_provider)))
            .unwrap();

        core.dispatch(AppIntent::SetProviderSecret {
            secret_name: "translation.primary".to_owned(),
            value: SecretString::new("sk-top-secret"),
        })
        .unwrap();
        let snapshot = core.snapshot();
        assert!(snapshot.settings.providers[0].secret_configured);
        let debug = format!("{snapshot:?}");
        assert!(!debug.contains("sk-top-secret"));
    }
}
