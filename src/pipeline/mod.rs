//! Full composition root for the speaker-attributed prototype pipeline.
//!
//! Composes the verified Sortformer (`DiarizationPort`), transcribe.cpp STT
//! (`SpeechToTextPort`), and out-of-process voice-detect.cpp (`EmbeddingPort`)
//! adapters with bounded PCM history, resource admission, exact-family
//! [`IdentityResolver`], and immutable join-by-`UtteranceId` events.
//!
//! Microphone/loopback capture and translation providers plug in through their
//! ports; this module never implements them and never performs hidden model
//! downloads.

mod admission;
mod assembler;
mod history;
mod identity;
mod jobs;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::adapters::sortformer::{SortformerError, SortformerPort};
use crate::adapters::stt::{SttRuntimeConfig, TranscribeSttAdapter};
use crate::adapters::voice_detect::{
    SpeakerRegistry, VoiceDetectConfig, VoiceDetectHelper, resolve_voice_detect_helper,
};
use crate::domain::{SpeakerAttribution, StreamId, UtteranceId};
use crate::paths::AppPaths;
use crate::ports::{
    AudioInputPort, AudioStream, AudioStreamConfig, CancellationToken, DiarizationConfig,
    DiarizationSession, EmbeddingPort, PCM_SAMPLE_RATE_HZ, PipelineEvent, PipelineLaunchConfig,
    PipelineRuntime, PortError, SpeechToTextPort,
};
use crate::settings::{AppSettings, AudioSourceConfig, ModelArtifactSpec};

use self::admission::{DEFAULT_MAX_IN_FLIGHT, ResourceAdmission};
use self::assembler::{AssemblyAction, ReadyUtterance, UtteranceAssembler};
use self::history::PcmHistory;
use self::jobs::{DispatchPorts, JobMessage, JobSupervisor};

pub use self::admission::AdmissionConfig;
pub use self::identity::{
    DEFAULT_MIN_CONFIDENT_MS, DEFAULT_MIN_SIMILARITY, IdentityResolution, IdentityResolver,
};

/// Upper bound on events emitted per Sortformer push before failing honestly.
const MAX_BATCH_EVENTS: usize = 256;

/// Factory for a per-run embedding port so every run owns and tears down its
/// own supervised native helper lifecycle (or a deterministic test fake).
pub trait EmbeddingFactory: Send + Sync {
    fn create(&self) -> Result<Arc<dyn EmbeddingPort>, PortError>;
}

impl<F> EmbeddingFactory for F
where
    F: Fn() -> Result<Arc<dyn EmbeddingPort>, PortError> + Send + Sync,
{
    fn create(&self) -> Result<Arc<dyn EmbeddingPort>, PortError> {
        self()
    }
}

/// Production embedding factory spawning a supervised voice-detect.cpp helper
/// per pipeline run. The native child is only launched lazily on first embed.
#[derive(Clone, Debug)]
pub struct VoiceDetectFactory {
    pub config: VoiceDetectConfig,
}

impl EmbeddingFactory for VoiceDetectFactory {
    fn create(&self) -> Result<Arc<dyn EmbeddingPort>, PortError> {
        let helper = VoiceDetectHelper::spawn(self.config.clone())
            .map_err(|error| PortError::Unavailable(error.to_string()))?;
        Ok(Arc::new(helper))
    }
}

/// Verified adapters and policy injected at the composition root.
pub struct PipelineDependencies {
    pub diarization: Arc<dyn crate::ports::DiarizationPort>,
    pub stt: Arc<dyn SpeechToTextPort>,
    pub embeddings: Arc<dyn EmbeddingFactory>,
    pub audio_input: Option<Arc<dyn AudioInputPort>>,
    pub registry: Arc<SpeakerRegistry>,
    pub admission: AdmissionConfig,
    pub identity_threshold: f32,
    pub min_confident_ms: u64,
}

impl std::fmt::Debug for PipelineDependencies {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PipelineDependencies")
            .field("has_audio_input", &self.audio_input.is_some())
            .field("registry_len", &self.registry.len())
            .field("admission", &self.admission)
            .field("identity_threshold", &self.identity_threshold)
            .finish_non_exhaustive()
    }
}

/// Build the production dependencies rooted at the portable `var/` directory.
/// Models are never bundled and no network access occurs here.
pub fn build_default_dependencies(
    paths: &AppPaths,
    audio_input: Option<Box<dyn AudioInputPort>>,
) -> Result<PipelineDependencies, PortError> {
    let native_dir = paths.installation_root.join("native");
    let sortformer = SortformerPort::portable(&native_dir, &paths.models_dir)
        .map_err(|error: SortformerError| PortError::Unavailable(error.to_string()))?;
    let stt = TranscribeSttAdapter::new(
        &paths.models_dir,
        SttRuntimeConfig {
            queue_capacity: DEFAULT_MAX_IN_FLIGHT,
            ..Default::default()
        },
    )?;
    let voice_config = VoiceDetectConfig::new(
        resolve_voice_detect_helper(&native_dir),
        paths.models_dir.clone(),
    );
    let registry = SpeakerRegistry::load(&paths.registry_dir.join("speakers.json"))
        .map_err(|error| PortError::Backend(format!("speaker registry load failed: {error}")))?;

    Ok(PipelineDependencies {
        diarization: Arc::new(sortformer),
        stt: Arc::new(stt),
        embeddings: Arc::new(VoiceDetectFactory {
            config: voice_config,
        }),
        audio_input: audio_input.map(Arc::from),
        registry: Arc::new(registry),
        admission: AdmissionConfig::default(),
        identity_threshold: DEFAULT_MIN_SIMILARITY,
        min_confident_ms: DEFAULT_MIN_CONFIDENT_MS,
    })
}

/// Construct the full composed pipeline runtime for the desktop binary / MCP.
pub fn build_pipeline_runtime(
    paths: &AppPaths,
    audio_input: Option<Box<dyn AudioInputPort>>,
) -> Result<SpeakerPipelineRuntime, PortError> {
    let dependencies = build_default_dependencies(paths, audio_input)?;
    Ok(SpeakerPipelineRuntime::new(paths, dependencies))
}

/// Full [`PipelineRuntime`] composing Sortformer, STT, and voice embeddings.
pub struct SpeakerPipelineRuntime {
    fixtures_dir: PathBuf,
    models_dir: PathBuf,
    dependencies: Arc<PipelineDependencies>,
    active: Option<ActiveRun>,
}

struct ActiveRun {
    cancelled: CancellationToken,
    shutdown_timeout: Duration,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SpeakerPipelineRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SpeakerPipelineRuntime")
            .field("fixtures_dir", &self.fixtures_dir)
            .field("models_dir", &self.models_dir)
            .field("dependencies", &self.dependencies)
            .field("running", &self.active.is_some())
            .finish()
    }
}

impl SpeakerPipelineRuntime {
    pub fn new(paths: &AppPaths, dependencies: PipelineDependencies) -> Self {
        Self {
            fixtures_dir: paths.fixtures_dir.clone(),
            models_dir: paths.models_dir.clone(),
            dependencies: Arc::new(dependencies),
            active: None,
        }
    }

    fn open_audio(
        &self,
        launch: &PipelineLaunchConfig,
        cancelled: &CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        let source = &launch.settings.audio.source;
        let fixture_path = match source {
            AudioSourceConfig::WavFixture { fixture_name } => {
                let path = self.fixtures_dir.join(fixture_name);
                if !path.is_file() {
                    return Err(PortError::InvalidConfiguration(format!(
                        "WAV fixture {fixture_name} was not found under var/fixtures"
                    )));
                }
                Some(path)
            }
            AudioSourceConfig::Microphone { .. } | AudioSourceConfig::SystemLoopback { .. } => None,
        };
        let config = AudioStreamConfig {
            stream_id: launch.stream_id,
            source: source.clone(),
            fixture_path,
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        config.validate()?;
        if let Some(audio_input) = &self.dependencies.audio_input {
            return audio_input.open_stream(config, cancelled.clone());
        }
        match &config.fixture_path {
            Some(path) => Ok(Box::new(
                crate::adapters::sortformer::runtime::WavFixtureStream::open(
                    path,
                    launch.stream_id,
                    cancelled.clone(),
                )?,
            )),
            None => Err(PortError::Unavailable(
                "no microphone/loopback audio adapter is configured in this build".to_owned(),
            )),
        }
    }
}

impl PipelineRuntime for SpeakerPipelineRuntime {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        if self.active.is_some() {
            return Err(PortError::InvalidConfiguration(
                "the speaker pipeline is already running".to_owned(),
            ));
        }
        if config.stream_id == StreamId(0) {
            return Err(PortError::InvalidConfiguration(
                "StreamId(0) is reserved for process-wide lifecycle events".to_owned(),
            ));
        }
        let admission = ResourceAdmission::new(&config.settings, self.dependencies.admission)?;
        let cancelled = CancellationToken::new();
        // Open and verify the Sortformer model + helper synchronously so
        // startup failures (including Vulkan fallback) fail before Running.
        let session = self.dependencies.diarization.create_session(
            DiarizationConfig {
                stream_id: config.stream_id,
                model: config.settings.models.diarization.clone().ok_or_else(|| {
                    PortError::InvalidConfiguration("missing diarization model".into())
                })?,
                backend: admission.backend(),
                vulkan_device: admission.vulkan_device(),
            },
            cancelled.clone(),
        )?;
        let audio = self.open_audio(&config, &cancelled)?;
        let embedder = self.dependencies.embeddings.create()?;
        verify_configured_artifacts(&self.models_dir, &config.settings)?;

        let shutdown_timeout = Duration::from_millis(config.settings.native.shutdown_timeout_ms);
        let worker_timeout = Duration::from_millis(config.settings.native.worker_timeout_ms);
        let queue_capacity = config.settings.native.queue_capacity;
        let dependencies = Arc::clone(&self.dependencies);
        let worker_cancel = cancelled.clone();
        let stream_id = config.stream_id;

        let worker = thread::Builder::new()
            .name("speaker-pipeline".to_owned())
            .spawn(move || {
                let mut context = match RunContext::new(
                    stream_id,
                    &config.settings,
                    session,
                    audio,
                    embedder,
                    &dependencies,
                    admission,
                    events.clone(),
                    worker_cancel,
                    worker_timeout,
                    queue_capacity,
                ) {
                    Ok(context) => context,
                    Err(error) => {
                        let _ = events.send(PipelineEvent::Error {
                            stream_id,
                            message: error.to_string(),
                        });
                        let _ = events.send(PipelineEvent::Stopped { stream_id });
                        return;
                    }
                };
                context.run();
                drop(context);
                let _ = events.send(PipelineEvent::Stopped { stream_id });
            })
            .map_err(|error| {
                PortError::Backend(format!("could not start pipeline worker: {error}"))
            })?;

        self.active = Some(ActiveRun {
            cancelled,
            shutdown_timeout,
            worker: Some(worker),
        });
        Ok(())
    }

    /// Cancel the active run and wait up to `shutdown_timeout_ms` for the
    /// coordinator to finish. If a broken native call outlives the deadline,
    /// detach rather than hanging the caller; any late events carry the old
    /// `StreamId` and are discarded by `AppCore`.
    fn stop(&mut self) -> Result<(), PortError> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        active.cancelled.cancel();
        let Some(worker) = active.worker.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + active.shutdown_timeout;
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if worker.is_finished() {
            let _ = worker.join();
        } else {
            drop(worker);
        }
        Ok(())
    }
}

impl Drop for SpeakerPipelineRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn verify_configured_artifacts(
    models_dir: &std::path::Path,
    settings: &AppSettings,
) -> Result<(), PortError> {
    let stt = settings
        .models
        .stt
        .as_ref()
        .ok_or_else(|| PortError::InvalidConfiguration("missing STT model".to_owned()))?;
    let embeddings =
        settings.models.embeddings.as_ref().ok_or_else(|| {
            PortError::InvalidConfiguration("missing embeddings model".to_owned())
        })?;
    for spec in [stt, embeddings] {
        spec.validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        if !models_dir.join(&spec.local_filename).is_file() {
            return Err(PortError::Unavailable(format!(
                "the {} model is not prepared under var/models yet; download it explicitly first",
                spec.id
            )));
        }
    }
    Ok(())
}

struct RunContext {
    stream_id: StreamId,
    session: Box<dyn DiarizationSession>,
    audio: Box<dyn AudioStream>,
    embedder: Arc<dyn EmbeddingPort>,
    stt: Arc<dyn SpeechToTextPort>,
    stt_model: ModelArtifactSpec,
    embedding_model: ModelArtifactSpec,
    source_language: Option<String>,
    admission: Arc<ResourceAdmission>,
    history: PcmHistory,
    assembler: UtteranceAssembler,
    jobs: JobSupervisor,
    identity: IdentityResolver,
    events: mpsc::Sender<PipelineEvent>,
    cancelled: CancellationToken,
    worker_timeout: Duration,
    max_batch_events: usize,
    utterance_meta: BTreeMap<UtteranceId, (SpeakerAttribution, u64)>,
    stt_done: BTreeSet<UtteranceId>,
    identity_done: BTreeSet<UtteranceId>,
}

impl RunContext {
    #[allow(clippy::too_many_arguments)]
    fn new(
        stream_id: StreamId,
        settings: &AppSettings,
        session: Box<dyn DiarizationSession>,
        audio: Box<dyn AudioStream>,
        embedder: Arc<dyn EmbeddingPort>,
        dependencies: &Arc<PipelineDependencies>,
        admission: Arc<ResourceAdmission>,
        events: mpsc::Sender<PipelineEvent>,
        cancelled: CancellationToken,
        worker_timeout: Duration,
        queue_capacity: usize,
    ) -> Result<Self, PortError> {
        let stt_model = settings
            .models
            .stt
            .clone()
            .ok_or_else(|| PortError::InvalidConfiguration("missing STT model".to_owned()))?;
        let embedding_model = settings.models.embeddings.clone().ok_or_else(|| {
            PortError::InvalidConfiguration("missing embeddings model".to_owned())
        })?;
        let family = embedding_model.encoder_family.clone().ok_or_else(|| {
            PortError::InvalidConfiguration("embedding model lacks encoder_family".to_owned())
        })?;
        let identity = IdentityResolver::new(
            Arc::clone(&dependencies.registry),
            family,
            dependencies.identity_threshold,
            dependencies.min_confident_ms,
        )?;
        let source_language = (!settings.translation.source_language.trim().is_empty())
            .then(|| settings.translation.source_language.clone());
        Ok(Self {
            stream_id,
            session,
            audio,
            embedder,
            stt: Arc::clone(&dependencies.stt),
            stt_model,
            embedding_model,
            source_language,
            admission,
            history: PcmHistory::new(settings.audio.history_ms)?,
            assembler: UtteranceAssembler::new(stream_id, settings.limits.max_utterance_ms)?,
            jobs: JobSupervisor::new(queue_capacity),
            identity,
            events,
            cancelled,
            worker_timeout,
            max_batch_events: MAX_BATCH_EVENTS,
            utterance_meta: BTreeMap::new(),
            stt_done: BTreeSet::new(),
            identity_done: BTreeSet::new(),
        })
    }

    fn run(&mut self) {
        if self
            .emit(PipelineEvent::Started {
                stream_id: self.stream_id,
            })
            .is_err()
        {
            return;
        }
        if let Err(error) = self.run_loop()
            && error != PortError::Cancelled
        {
            let _ = self.emit(PipelineEvent::Error {
                stream_id: self.stream_id,
                message: error.to_string(),
            });
        }
        self.jobs.cancel_all();
        let drain_deadline = Instant::now() + self.worker_timeout.min(Duration::from_secs(2));
        while !self.jobs.is_idle() && Instant::now() < drain_deadline {
            self.drain_job_messages_during_shutdown();
            self.jobs.reap_finished();
            if !self.jobs.is_idle() {
                thread::sleep(Duration::from_millis(2));
            }
        }
        self.jobs.reap_finished();
        self.drain_job_messages_during_shutdown();
    }

    fn run_loop(&mut self) -> Result<(), PortError> {
        loop {
            self.cancelled.check()?;
            self.process_job_messages()?;
            self.jobs.reap_finished();
            self.check_job_timeouts()?;
            self.assembler
                .set_audio_end_ms(self.history.current_end_ms());
            self.dispatch_ready()?;

            match self.audio.read_frame() {
                Ok(Some(frame)) => {
                    frame.validate()?;
                    if frame.stream_id != self.stream_id {
                        return Err(PortError::InvalidConfiguration(
                            "audio frame stream_id does not match the active run".to_owned(),
                        ));
                    }
                    self.history.push(&frame.samples)?;
                    let events = self.session.push_audio(frame)?;
                    if events.len() > self.max_batch_events {
                        return Err(PortError::Backend(
                            "Sortformer exceeded the bounded event batch".to_owned(),
                        ));
                    }
                    self.assembler.ingest(events)?;
                    self.assembler
                        .set_audio_end_ms(self.history.current_end_ms());
                    self.dispatch_ready()?;
                }
                Ok(None) => {
                    let final_events = self.session.finish()?;
                    if final_events.len() > self.max_batch_events {
                        return Err(PortError::Backend(
                            "Sortformer flush exceeded the bounded event batch".to_owned(),
                        ));
                    }
                    self.assembler.ingest(final_events)?;
                    self.assembler
                        .set_audio_end_ms(self.history.current_end_ms());
                    let flushing = self.assembler.flush();
                    self.apply_assembly_actions(flushing)?;
                    let deadline = Instant::now() + self.worker_timeout;
                    let mut drained_messages = Vec::new();
                    let drained = self
                        .jobs
                        .wait_idle_until(deadline, |message| drained_messages.push(message));
                    for message in drained_messages {
                        self.handle_job_message(message)?;
                    }
                    if !drained {
                        self.jobs.cancel_all();
                        return Err(PortError::Timeout(
                            "timed out waiting for STT/embedding jobs at end of stream".to_owned(),
                        ));
                    }
                    return Ok(());
                }
                Err(PortError::Cancelled) if self.cancelled.is_cancelled() => {
                    return Err(PortError::Cancelled);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn dispatch_ready(&mut self) -> Result<(), PortError> {
        let actions = self.assembler.drain_ready(false);
        self.apply_assembly_actions(actions)
    }

    fn apply_assembly_actions(&mut self, actions: Vec<AssemblyAction>) -> Result<(), PortError> {
        for action in actions {
            match action {
                AssemblyAction::Detected { id, span } => {
                    self.emit(PipelineEvent::UtteranceDetected {
                        stream_id: self.stream_id,
                        id,
                        span,
                    })?;
                }
                AssemblyAction::Attribution { id, attribution } => {
                    self.emit(PipelineEvent::AttributionUpdated {
                        stream_id: self.stream_id,
                        id,
                        attribution,
                    })?;
                }
                AssemblyAction::Ready(ready) => self.dispatch_one(&ready)?,
            }
        }
        Ok(())
    }

    fn dispatch_one(&mut self, ready: &ReadyUtterance) -> Result<(), PortError> {
        let pcm = self.history.slice(ready.span)?;
        let permit = self.acquire_permit()?;
        self.utterance_meta.insert(
            ready.id,
            (ready.attribution.clone(), ready.span.duration_ms()),
        );
        if ready.attribution.is_overlapping() {
            self.identity_done.insert(ready.id);
        }
        self.jobs.dispatch(
            ready,
            pcm,
            DispatchPorts {
                stt_model: &self.stt_model,
                embedding_model: &self.embedding_model,
                source_language: self.source_language.clone(),
                permit,
                admission: &self.admission,
                stt: &self.stt,
                embeddings: &self.embedder,
                cancelled: &self.cancelled,
            },
        )
    }

    /// Wait for an admission slot while continuing to drain and reap finished
    /// jobs so a full gate can never deadlock against its own completions.
    fn acquire_permit(&mut self) -> Result<admission::AdmissionPermit, PortError> {
        let deadline = Instant::now() + self.worker_timeout;
        loop {
            self.cancelled.check()?;
            if let Ok(permit) = self.admission.try_acquire() {
                return Ok(permit);
            }
            self.process_job_messages()?;
            self.jobs.reap_finished();
            if Instant::now() >= deadline {
                return Err(PortError::Timeout(
                    "timed out waiting for GPU/CPU resource admission".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn check_job_timeouts(&mut self) -> Result<(), PortError> {
        let expired = self.jobs.expire(self.worker_timeout);
        if let Some(id) = expired.first() {
            return Err(PortError::Timeout(format!(
                "STT/embedding job for utterance {id} timed out"
            )));
        }
        Ok(())
    }

    fn drain_job_messages_during_shutdown(&mut self) {
        if self.cancelled.is_cancelled() {
            // User-requested cancellation deliberately discards late results.
            // Do not turn that expected discard into a new runtime error.
            let _ = self.jobs.drain();
            return;
        }
        if let Err(error) = self.process_job_messages() {
            let _ = self.emit(PipelineEvent::Error {
                stream_id: self.stream_id,
                message: error.to_string(),
            });
        }
    }

    fn process_job_messages(&mut self) -> Result<(), PortError> {
        let mut first_error = None;
        for message in self.jobs.drain() {
            let result = self.handle_job_message(message);
            if first_error.is_none() {
                first_error = result.err();
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn handle_job_message(&mut self, message: JobMessage) -> Result<(), PortError> {
        if !self.jobs.accept_fresh(&message) {
            return Ok(());
        }
        let utterance_id = message.utterance_id();
        if self.stt_done.contains(&utterance_id) && self.identity_done.contains(&utterance_id) {
            return Ok(());
        }
        match message {
            JobMessage::Stt { result, .. } => match result {
                Ok(stt) => {
                    self.stt_done.insert(utterance_id);
                    self.emit(PipelineEvent::SttCompleted {
                        stream_id: self.stream_id,
                        id: utterance_id,
                        text: stt.text,
                    })?;
                }
                Err(PortError::Cancelled) if self.cancelled.is_cancelled() => {}
                Err(error) => return Err(error),
            },
            JobMessage::Embedding { result, .. } => match result {
                Ok(embedding) => {
                    self.handle_embedding(utterance_id, &embedding)?;
                }
                Err(PortError::Cancelled) if self.cancelled.is_cancelled() => {}
                Err(error) => return Err(error),
            },
        }
        Ok(())
    }

    fn handle_embedding(
        &mut self,
        utterance_id: UtteranceId,
        embedding: &crate::ports::VoiceEmbedding,
    ) -> Result<(), PortError> {
        if embedding.encoder_family == *self.identity.expected_family() {
            self.emit(PipelineEvent::EmbeddingCompleted {
                stream_id: self.stream_id,
                embedding: embedding.clone(),
            })?;
        }
        let (attribution, duration_ms) = self
            .utterance_meta
            .get(&utterance_id)
            .cloned()
            .ok_or_else(|| {
                PortError::Backend(format!(
                    "embedding arrived for unknown utterance {utterance_id}"
                ))
            })?;
        let resolution = self
            .identity
            .resolve(embedding, &attribution, duration_ms)?;
        match resolution {
            IdentityResolution::Matched(speaker) => {
                self.identity_done.insert(utterance_id);
                self.emit(PipelineEvent::IdentityMatched {
                    stream_id: self.stream_id,
                    id: utterance_id,
                    speaker,
                })?;
            }
            IdentityResolution::Unresolved {
                slot,
                best_confidence,
            } => {
                self.identity_done.insert(utterance_id);
                self.emit(PipelineEvent::IdentityUnresolved {
                    stream_id: self.stream_id,
                    id: utterance_id,
                    slot,
                    best_confidence,
                })?;
            }
            IdentityResolution::FamilyRejected { slot } => {
                self.identity_done.insert(utterance_id);
                self.emit(PipelineEvent::IdentityUnresolved {
                    stream_id: self.stream_id,
                    id: utterance_id,
                    slot,
                    best_confidence: None,
                })?;
            }
            IdentityResolution::OverlapPreserved => {}
        }
        Ok(())
    }

    fn emit(&self, event: PipelineEvent) -> Result<(), PortError> {
        self.cancelled.check()?;
        // `AppCore` owns an unbounded event channel drained by `poll`; `send`
        // is non-blocking and fails immediately once the receiver is gone.
        self.events.send(event).map_err(|_| PortError::Cancelled)
    }
}

#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
mod tests;
