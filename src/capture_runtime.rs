//! The composition root's capture runtime: typed Start/Stop intents drive
//! the real peer path — native helper → [`PeerCaptureAdapter`] →
//! [`PeerPipeline`] — on one owned worker thread, and every result flows
//! back to the application session as typed [`CaptureEvent`]s.
//!
//! The GUI boundary is structural (`docs/architecture.md`): views and
//! [`UiSession`](crate::application::UiSession) never own capture, model,
//! provider, or overlay lifecycle. This module is the other half of that
//! boundary. The composition root builds one [`CaptureRuntime`] with a
//! [`PeerRunFactory`] and hands the UI its [`CaptureClient`] — the single
//! owner of the bounded channel ends, not cloneable — and the client
//! reconciles the worker with the session's published pipeline state:
//!
//! - `Starting` sends one bounded `Start` command carrying a
//!   [`PeerRunConfig`] read from the published snapshot; `Stopping` sends one
//!   `Stop`. Repeated syncs never queue a duplicate, so Start/Stop are
//!   idempotent and there is never more than one worker or one run.
//! - The worker builds the run (verified VAD, shared ASR acquire, optional
//!   translation stage) before capture starts, so a model failure never
//!   captures audio. It then polls capture, feeds the pipeline, and
//!   publishes transcripts, sanitized errors, and lifecycle outcomes over a
//!   bounded channel; a full channel backpressures the worker, and a
//!   disconnected UI tears the run down. Every successfully published event
//!   wakes the UI through the installed [`WakeFn`] so a resting window pumps
//!   immediately; backpressure retries never wake.
//! - Teardown is bounded and lossless: the helper stop drains its stop-time
//!   tail into the chunk queue (existing adapter contract), the pipeline is
//!   flushed, and auxiliary workers (the VRChat scene tailer) are shut down
//!   before `Stopped` is published. The worst-case wait is the existing
//!   helper stop timeout plus one in-flight ASR inference (the runtime's
//!   inference timeout); nothing blocks forever.
//!
//! Translation follows the existing peer policy exactly: disabled means no
//! stage, no provider, no network, and no VRChat log is ever read; enabled
//! builds the peer [`TranslationStage`](crate::self_pipeline::TranslationStage)
//! from the portable settings/secrets files with the shared in-memory
//! history, attaches the read-only scene seam only when providers are
//! actually configured, and publishes sanitized errors. Peer output is never
//! routed to OSC.
//!
//! The shared [`AsrRuntimes`] registry is injected by the composition root,
//! so a later self channel acquiring the same `ModelKey` shares the loaded
//! model instead of duplicating it.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::application::{CaptureEvent, LogLevel, PipelineState, TranscriptEntry, UiSnapshot};
use crate::asr_runtime::{AsrHandle, AsrRuntimes, model_key};
use crate::domain::{AudioChunk, AudioSource};
use crate::paths::AppPaths;
use crate::peer_capture::{PeerCaptureAdapter, PeerPoll, PeerRunEnd};
use crate::peer_native::{
    NativePeerFactory, NativeProcessSnapshotPort, detect_platform_support, peer_helper_path,
};
use crate::peer_pipeline::{PeerPipeline, PeerPipelineError, PeerTranscript};
use crate::peer_resolver::PeerResolver;
use crate::prompt::InputChannel;
use crate::scene_log::{SceneLogConfig, SceneLogWorker, default_vrchat_log_directory};
use crate::self_pipeline::default_vad_path;
use crate::transcribe::BackendSelection;
use crate::translation_history::TranslationHistory;
use crate::translation_providers::{
    OptionalProviders, build_translation_stage, load_optional_translation_providers,
};
use crate::vad_runtime::{VadGatingConfig, VadModel, VadSessionEngine};

/// Bound of the command channel: one queued command is enough because the
/// session gates transitions, so a second Start or Stop is never valid while
/// one is outstanding.
const COMMAND_CHANNEL_CAPACITY: usize = 1;

/// Bound of the event channel. A full channel backpressures the worker
/// instead of growing without limit; the UI drains it every pump.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// How long the idle worker waits between shutdown checks.
const IDLE_POLL: Duration = Duration::from_millis(50);

/// How often the running worker polls capture and stop requests, matching
/// the CLI smoke's poll interval.
const RUN_POLL: Duration = Duration::from_millis(10);

/// The catalog id of the first ASR artifact (Whisper large-v3-turbo), used
/// when the peer channel has no model selected. Must match
/// `model_catalog::ModelDefinition::by_id`.
pub const DEFAULT_ASR_MODEL: &str = "whisper-large-v3-turbo";

/// The start failure reported when only the self channel is enabled: this
/// increment wires the peer path, and pretending to capture the microphone
/// would be worse than a clear error.
const PEER_ONLY_MESSAGE: &str =
    "self capture is not wired in this build yet; enable the peer channel to capture VRChat audio";

/// Everything one peer run needs, read from the published snapshot when the
/// session enters `Starting`. Source language stays manually selected; the
/// translation stage is built only when the snapshot says translation is
/// enabled, so a disabled translation never starts a provider or network
/// path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerRunConfig {
    pub peer_enabled: bool,
    pub self_enabled: bool,
    pub source_language: String,
    /// Catalog artifact id; `None` resolves to [`DEFAULT_ASR_MODEL`].
    pub model: Option<String>,
    pub translation: Option<PeerTranslationConfig>,
}

/// The opt-in peer translation configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerTranslationConfig {
    pub target_language: String,
}

impl PeerRunConfig {
    fn from_snapshot(snapshot: &UiSnapshot) -> Self {
        Self {
            peer_enabled: snapshot.peer_channel.enabled,
            self_enabled: snapshot.self_channel.enabled,
            source_language: snapshot
                .peer_channel
                .source_language
                .clone()
                .unwrap_or_default(),
            model: snapshot.peer_channel.model.clone(),
            translation: snapshot.translation.enabled.then(|| PeerTranslationConfig {
                target_language: snapshot.translation.peer_target.clone(),
            }),
        }
    }
}

/// One command to the capture worker.
enum CaptureCommand {
    Start(PeerRunConfig),
    Stop,
}

/// One built peer run: the capture adapter plus the pipeline, driven by the
/// worker. The trait keeps the runtime testable with scripted fakes and
/// keeps concrete adapters out of the worker loop.
pub trait PeerRun: Send {
    /// Nonblocking capture poll: drain helper events into chunks.
    fn poll(&mut self) -> PeerPoll;
    /// Feed one chunk through resampling, VAD, and ASR.
    fn push_chunk(&mut self, chunk: AudioChunk) -> Result<Vec<PeerTranscript>, PeerPipelineError>;
    /// Stop capture; the helper's stop-time tail lands in the chunk queue.
    fn stop(&mut self) -> Option<PeerRunEnd>;
    /// Drain queued chunks, including the stop-time tail.
    fn take(&mut self) -> Vec<AudioChunk>;
    /// End of stream: flush the resampler and seal the open utterance.
    fn flush(&mut self) -> Result<Vec<PeerTranscript>, PeerPipelineError>;
    /// Stop auxiliary workers (the scene tailer). Bounded.
    fn shutdown(&mut self);
}

/// Builds one peer run from the published configuration. The production
/// factory ([`native_peer_factory`]) loads the verified VAD, acquires the
/// shared ASR handle, and wires the native helper; tests inject scripted
/// fakes. A failure here is a start failure: capture never began.
pub type PeerRunFactory = Box<dyn FnMut(&PeerRunConfig) -> Result<Box<dyn PeerRun>, String> + Send>;

/// The wake callback a UI installs so a published event rouses a resting
/// window. Defined generically (the Rune `Waker` is exactly this shape) so
/// default non-GUI builds never see a windowing type.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// The shared wake slot: the client installs the UI's waker after the
/// runtime exists, and the worker reads it on every successful publish. The
/// lock is never held across the callback.
pub type WakeSlot = Arc<Mutex<Option<WakeFn>>>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The worker's publish path: the bounded event channel, the shutdown flag,
/// and the wake slot. Publishing wakes the UI only after a successful send,
/// never on a backpressure retry, so a full channel cannot spin the window.
struct EventSink {
    events: SyncSender<CaptureEvent>,
    shutdown: Arc<AtomicBool>,
    wake: WakeSlot,
}

impl EventSink {
    /// Send one outcome; false means the UI is gone or shutting down and the
    /// worker must tear down and exit. A full channel is the bounded
    /// backpressure: the UI drains every pump, so the retry succeeds almost
    /// immediately, and the shutdown check keeps teardown bounded even when
    /// the receiver stopped draining without disconnecting.
    fn publish(&self, event: CaptureEvent) -> bool {
        let mut event = event;
        loop {
            match self.events.try_send(event) {
                Ok(()) => {
                    self.wake();
                    return true;
                }
                Err(TrySendError::Full(returned)) => {
                    event = returned;
                    if self.shutdown.load(Ordering::SeqCst) {
                        return false;
                    }
                    thread::sleep(PUBLISH_RETRY);
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }

    /// Invoke the installed waker, if any. The slot lock is held only to
    /// clone the callback, never across the call.
    fn wake(&self) {
        let waker = lock(&self.wake).clone();
        if let Some(waker) = waker {
            waker();
        }
    }
}

/// The composition-root owner of the capture worker. Dropping it signals
/// shutdown and joins the worker, so no capture outlives the runtime.
pub struct CaptureRuntime {
    worker: Option<JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
}

impl CaptureRuntime {
    /// Spawn the worker over `factory` and return the runtime plus the UI
    /// side's client. The only fallible step is the thread spawn.
    pub fn new(factory: PeerRunFactory) -> io::Result<(Self, CaptureClient)> {
        let (command_tx, command_rx) = mpsc::sync_channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let shutdown = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let wake: WakeSlot = Arc::new(Mutex::new(None));
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_alive = Arc::clone(&alive);
        let worker_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("hex-vrc-capture".to_owned())
            .spawn(move || {
                // A drop guard, so a panicking worker still reports its exit.
                let _guard = AliveGuard(worker_alive);
                let sink = EventSink {
                    events: event_tx,
                    shutdown: worker_shutdown,
                    wake: worker_wake,
                };
                worker_main(factory, command_rx, sink);
            })?;
        Ok((
            Self {
                worker: Some(worker),
                shutdown,
            },
            CaptureClient {
                backend: Backend::Worker {
                    commands: command_tx,
                    events: event_rx,
                },
                alive,
                wake,
                start_outstanding: false,
                stop_outstanding: false,
            },
        ))
    }
}

/// Marks the worker's liveness flag on exit, including a panic unwind.
struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Drop for CaptureRuntime {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The UI side's handle to the capture runtime: it reconciles the worker
/// with the session's published pipeline state and drains typed outcomes.
/// It owns no worker, channel, or adapter beyond the bounded channel ends.
pub struct CaptureClient {
    backend: Backend,
    /// Shared with the worker: false once the worker thread exited, so the
    /// pump can fail a run instead of waiting on a dead worker.
    alive: Arc<AtomicBool>,
    /// Shared with the worker: the UI's wake callback, installed after the
    /// runtime exists (the window's waker is only available then).
    wake: WakeSlot,
    /// A Start command was sent for the current `Starting` state; syncs
    /// until the run settles never queue a duplicate.
    start_outstanding: bool,
    /// A Stop command was sent for the current `Stopping` state.
    stop_outstanding: bool,
}

enum Backend {
    /// The real worker: bounded command and event channels.
    Worker {
        commands: SyncSender<CaptureCommand>,
        events: Receiver<CaptureEvent>,
    },
    /// A synchronous fake for headless scenes and GUI tests: commands queue
    /// their outcomes locally with no worker, capture, model, or helper.
    Fake {
        on_start: Vec<CaptureEvent>,
        queued: VecDeque<CaptureEvent>,
    },
}

impl CaptureClient {
    /// Install the UI's wake callback. The worker invokes it after every
    /// successfully published event, so a resting window pumps immediately
    /// instead of waiting for the next frame or input.
    pub fn set_waker(&self, waker: WakeFn) {
        *lock(&self.wake) = Some(waker);
    }

    /// Reconcile the worker with the session's published pipeline state.
    /// Called from the app pump after drained outcomes were applied, so the
    /// outstanding-command flags reset before the next transition. Repeated
    /// calls are idempotent: at most one Start and one Stop are ever in
    /// flight, and a full command channel is retried on the next pump.
    pub fn sync(&mut self, snapshot: &UiSnapshot) {
        match snapshot.pipeline {
            PipelineState::Starting if !self.start_outstanding => {
                self.start_outstanding = true;
                match &mut self.backend {
                    Backend::Worker { commands, .. } => {
                        let config = PeerRunConfig::from_snapshot(snapshot);
                        match commands.try_send(CaptureCommand::Start(config)) {
                            Ok(()) => {}
                            // A queued command from the previous cycle is
                            // still draining; retry on the next pump.
                            Err(TrySendError::Full(_)) => self.start_outstanding = false,
                            // The worker is gone; the pump's worker-gone
                            // check publishes the failure.
                            Err(TrySendError::Disconnected(_)) => {}
                        }
                    }
                    Backend::Fake { on_start, queued } => {
                        queued.extend(on_start.iter().cloned());
                    }
                }
            }
            PipelineState::Stopping if !self.stop_outstanding => {
                self.stop_outstanding = true;
                match &mut self.backend {
                    Backend::Worker { commands, .. } => {
                        match commands.try_send(CaptureCommand::Stop) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => self.stop_outstanding = false,
                            Err(TrySendError::Disconnected(_)) => {}
                        }
                    }
                    Backend::Fake { queued, .. } => queued.push_back(CaptureEvent::Stopped),
                }
            }
            PipelineState::Stopped | PipelineState::Failed => {
                self.start_outstanding = false;
                self.stop_outstanding = false;
            }
            _ => {}
        }
    }

    /// Drain every outcome the worker published since the last pump.
    pub fn drain(&mut self) -> Vec<CaptureEvent> {
        match &mut self.backend {
            Backend::Worker { events, .. } => {
                let mut drained = Vec::new();
                while let Ok(event) = events.try_recv() {
                    drained.push(event);
                }
                drained
            }
            Backend::Fake { queued, .. } => queued.drain(..).collect(),
        }
    }

    /// Whether the worker exited. The pump turns this into a failure outcome
    /// so the session never waits on a dead worker.
    pub fn worker_gone(&self) -> bool {
        !self.alive.load(Ordering::SeqCst)
    }
}

/// A synchronous capture client for headless scenes and GUI tests: Start
/// queues `on_start` (typically `Started`, a transcript, or a failure) and
/// Stop queues `Stopped`. No worker, capture, model, or helper is involved.
pub fn fake_client(on_start: Vec<CaptureEvent>) -> CaptureClient {
    CaptureClient {
        backend: Backend::Fake {
            on_start,
            queued: VecDeque::new(),
        },
        alive: Arc::new(AtomicBool::new(true)),
        wake: Arc::new(Mutex::new(None)),
        start_outstanding: false,
        stop_outstanding: false,
    }
}

/// How long a blocked publish waits between shutdown checks.
const PUBLISH_RETRY: Duration = Duration::from_millis(20);

/// The worker thread: one run at a time, commands only between runs, so
/// there is never a duplicate worker or a second concurrent run.
fn worker_main(mut factory: PeerRunFactory, commands: Receiver<CaptureCommand>, sink: EventSink) {
    while !sink.shutdown.load(Ordering::SeqCst) {
        match commands.recv_timeout(IDLE_POLL) {
            Ok(CaptureCommand::Start(config)) => {
                if sink.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if !config.peer_enabled {
                    if !sink.publish(CaptureEvent::StartFailed(PEER_ONLY_MESSAGE.to_owned())) {
                        break;
                    }
                    continue;
                }
                match factory(&config) {
                    Ok(mut run) => {
                        if !sink.publish(CaptureEvent::Started) {
                            // The UI is gone: tear the fresh run down and exit.
                            run.stop();
                            run.shutdown();
                            break;
                        }
                        if !run_capture(&mut *run, &commands, &sink) {
                            break;
                        }
                    }
                    Err(reason) => {
                        if !sink.publish(CaptureEvent::StartFailed(reason)) {
                            break;
                        }
                    }
                }
            }
            // A stop with no active run is a clean end: the session may have
            // queued it before the start reached this worker, so acknowledge
            // it instead of leaving the session waiting in `Stopping`.
            Ok(CaptureCommand::Stop) => {
                if !sink.publish(CaptureEvent::Stopped) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// One capture run: poll, feed the pipeline, and publish until a stop is
/// requested or the run ends, then tear down losslessly. Returns false when
/// the UI is gone (a send failed) so the worker exits after teardown.
fn run_capture(
    run: &mut dyn PeerRun,
    commands: &Receiver<CaptureCommand>,
    sink: &EventSink,
) -> bool {
    let mut stop_requested = false;
    let mut run_end = None;
    while !stop_requested && !sink.shutdown.load(Ordering::SeqCst) {
        while let Ok(command) = commands.try_recv() {
            match command {
                CaptureCommand::Stop => stop_requested = true,
                // The session gates duplicate starts; one is never queued
                // behind an active run.
                CaptureCommand::Start(_) => {}
            }
        }
        if stop_requested || sink.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let poll = run.poll();
        for chunk in poll.chunks {
            if !push_chunk(run, chunk, sink) {
                return false;
            }
        }
        if poll.run_end.is_some() {
            run_end = poll.run_end;
            break;
        }
        thread::sleep(RUN_POLL);
    }
    // Teardown mirrors the bounded CLI smoke: drain what arrived between the
    // last poll and the stop, stop the helper (its stop-time tail lands in
    // the queue), drain that tail, then flush the pipeline. Captured audio
    // is never discarded silently.
    let poll = run.poll();
    for chunk in poll.chunks {
        if !push_chunk(run, chunk, sink) {
            return false;
        }
    }
    if run_end.is_none() {
        run_end = poll.run_end;
    }
    let stop_end = run.stop();
    for chunk in run.take() {
        if !push_chunk(run, chunk, sink) {
            return false;
        }
    }
    if run_end.is_none() {
        run_end = stop_end;
    }
    match run.flush() {
        Ok(transcripts) => {
            for transcript in transcripts {
                if !sink.publish(transcript_event(transcript)) {
                    return false;
                }
            }
        }
        Err(error) => {
            for transcript in error.completed {
                if !sink.publish(transcript_event(transcript)) {
                    return false;
                }
            }
            if !sink.publish(CaptureEvent::Error(error.error)) {
                return false;
            }
        }
    }
    run.shutdown();
    if stop_requested || sink.shutdown.load(Ordering::SeqCst) {
        // A requested stop is a clean end even when the drained tail carried
        // a run end; the tail is noted, not reported as a failure.
        if let Some(end) = run_end
            && !sink.publish(CaptureEvent::Log(LogLevel::Info, run_end_message(&end)))
        {
            return false;
        }
        sink.publish(CaptureEvent::Stopped)
    } else {
        match run_end {
            Some(end) => sink.publish(CaptureEvent::Failed(run_end_message(&end))),
            None => sink.publish(CaptureEvent::Stopped),
        }
    }
}

/// Feed one chunk through the pipeline, publishing completed transcripts
/// and sanitized errors. A pipeline failure never ends the run: completed
/// utterances are preserved and the error is reported beside them, matching
/// the CLI smoke's semantics. False means the UI is gone.
fn push_chunk(run: &mut dyn PeerRun, chunk: AudioChunk, sink: &EventSink) -> bool {
    match run.push_chunk(chunk) {
        Ok(transcripts) => transcripts
            .into_iter()
            .all(|transcript| sink.publish(transcript_event(transcript))),
        Err(error) => {
            error
                .completed
                .into_iter()
                .all(|transcript| sink.publish(transcript_event(transcript)))
                && sink.publish(CaptureEvent::Error(error.error))
        }
    }
}

/// Map one immutable peer transcript to the Control view's entry. A
/// translation failure rides beside the source text as a sanitized error;
/// the untranslated text is never substituted for a missing translation.
fn transcript_event(transcript: PeerTranscript) -> CaptureEvent {
    let (translation, target_language, error) = match &transcript.translation {
        Some(Ok(translation)) => (
            Some(translation.text.clone()),
            Some(translation.target_language.clone()),
            None,
        ),
        Some(Err(error)) => (None, None, Some(error.to_string())),
        None => (None, None, None),
    };
    CaptureEvent::Transcript(TranscriptEntry {
        source: AudioSource::Peer,
        text: transcript.report.text,
        translation,
        target_language,
        error,
    })
}

/// The sanitized reason a run ended on its own. Helper reasons are already
/// sanitized wire messages; no audio, transcript, or credential is included.
fn run_end_message(end: &PeerRunEnd) -> String {
    match end {
        PeerRunEnd::TargetExited { .. } => {
            "the VRChat process exited; peer capture ended".to_owned()
        }
        PeerRunEnd::SourceFailure { reason, .. } => format!("peer capture failed: {reason}"),
    }
}

/// The production [`PeerRunFactory`]: verified artifact loading, the shared
/// ASR registry, the native helper, and the opt-in translation/scene seam,
/// all resolved from the portable [`AppPaths`]. The shared
/// [`TranslationHistory`] lives here so every run — and a later self stage —
/// sees one bounded in-memory context.
pub fn native_peer_factory(paths: AppPaths, runtimes: Arc<AsrRuntimes>) -> PeerRunFactory {
    let history = TranslationHistory::new();
    Box::new(move |config| build_native_run(&paths, &runtimes, &history, config))
}

/// Build one real peer run. The model loads before capture starts, so audio
/// is never captured for a model that cannot transcribe it; every failure
/// here is a start failure with a sanitized reason.
fn build_native_run(
    paths: &AppPaths,
    runtimes: &AsrRuntimes,
    history: &TranslationHistory,
    config: &PeerRunConfig,
) -> Result<Box<dyn PeerRun>, String> {
    let artifact = config
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_ASR_MODEL.to_owned());
    // CPU is the always-available baseline; backend/device selection arrives
    // with the Settings window. The key is what a later self channel shares.
    let key = model_key(artifact, &BackendSelection::Cpu);
    let transcriber = runtimes
        .acquire(&key)
        .map_err(|error| format!("the ASR model could not be prepared: {error}"))?;
    let vad = VadModel::load_verified(&default_vad_path(&paths.models_dir))
        .map_err(|error| format!("the VAD model could not be loaded: {error}"))?;
    let gating = vad
        .open_gating(VadGatingConfig::peer_capture())
        .map_err(|error| format!("the peer VAD session could not start: {error}"))?;

    let helper = peer_helper_path(&paths.native_dir);
    let (translation, scene_worker) = match &config.translation {
        // Translation disabled: no stage, no provider, no network, and no
        // VRChat log is read.
        None => (None, None),
        Some(translation) => {
            let loaded = match load_optional_translation_providers(paths)? {
                OptionalProviders::Ready(loaded) => *loaded,
                OptionalProviders::NotConfigured => {
                    return Err(
                        "translation is enabled but no providers are configured under \
                         translation.providers in settings.json"
                            .to_owned(),
                    );
                }
                OptionalProviders::Unusable(problems) => {
                    return Err(format!(
                        "translation is enabled but no usable translation provider exists: {}",
                        problems.join("; ")
                    ));
                }
            };
            for problem in &loaded.problems {
                log::warn!("ignoring translation provider ({problem})");
            }
            let stage = build_translation_stage(
                loaded,
                &config.source_language,
                &translation.target_language,
                InputChannel::Peer,
            )
            .with_history(history.clone());
            // The scene seam is best-effort and only exists because
            // translation is configured: a tailer that cannot start leaves
            // the stage without a participant count, never failing the run.
            let (stage, worker) = match default_vrchat_log_directory() {
                Some(log_directory) => {
                    let snapshots = NativeProcessSnapshotPort::new(helper.clone());
                    match SceneLogWorker::start(SceneLogConfig::new(log_directory), snapshots) {
                        Ok(worker) => (stage.with_scene_provider(worker.provider()), Some(worker)),
                        Err(error) => {
                            log::warn!("the VRChat scene tailer could not start: {error}");
                            (stage, None)
                        }
                    }
                }
                None => (stage, None),
            };
            (Some(stage), worker)
        }
    };

    let resolver = PeerResolver::new(
        NativeProcessSnapshotPort::new(helper.clone()),
        detect_platform_support(),
    );
    let adapter = PeerCaptureAdapter::new(resolver, NativePeerFactory::new(helper));
    let pipeline = PeerPipeline::new(gating, transcriber, config.source_language.clone());
    let pipeline = match translation {
        Some(stage) => pipeline.with_translation(stage),
        None => pipeline,
    };
    Ok(Box::new(NativePeerRun {
        adapter,
        pipeline,
        scene_worker,
    }))
}

/// The real peer run: native helper capture plus the peer pipeline, with
/// the optional scene tailer owned alongside.
struct NativePeerRun {
    adapter: PeerCaptureAdapter<NativeProcessSnapshotPort, NativePeerFactory>,
    pipeline: PeerPipeline<VadSessionEngine, AsrHandle>,
    scene_worker: Option<SceneLogWorker>,
}

impl PeerRun for NativePeerRun {
    fn poll(&mut self) -> PeerPoll {
        self.adapter.poll()
    }

    fn push_chunk(&mut self, chunk: AudioChunk) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
        self.pipeline.push_chunk(chunk)
    }

    fn stop(&mut self) -> Option<PeerRunEnd> {
        self.adapter.stop()
    }

    fn take(&mut self) -> Vec<AudioChunk> {
        self.adapter.take()
    }

    fn flush(&mut self) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
        self.pipeline.flush()
    }

    fn shutdown(&mut self) {
        if let Some(worker) = &mut self.scene_worker {
            worker.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::application::{UiIntent, UiSession};
    use crate::settings::SettingsStore;
    use crate::transcribe::TranscriptionReport;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-capture-runtime-{label}-{}",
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

    /// Shared observations for a fake factory and its runs.
    #[derive(Default)]
    struct Probe {
        configs: Mutex<Vec<PeerRunConfig>>,
        builds: AtomicUsize,
        polls: AtomicUsize,
        stopped: AtomicBool,
        shutdown: AtomicBool,
    }

    /// A scripted peer run: each poll pops one scripted [`PeerPoll`], then
    /// idles; every pushed chunk completes one transcript.
    struct FakeRun {
        probe: Arc<Probe>,
        polls: VecDeque<PeerPoll>,
        next_utterance: u64,
    }

    impl FakeRun {
        fn new(probe: Arc<Probe>, polls: Vec<PeerPoll>) -> Self {
            Self {
                probe,
                polls: polls.into(),
                next_utterance: 1,
            }
        }
    }

    fn chunk(epoch: u64) -> AudioChunk {
        AudioChunk {
            source: AudioSource::Peer,
            capture_epoch: epoch,
            first_sample: 0,
            sample_rate: 48_000,
            discontinuity: false,
            samples: vec![0.5; 960],
        }
    }

    impl PeerRun for FakeRun {
        fn poll(&mut self) -> PeerPoll {
            self.probe.polls.fetch_add(1, Ordering::SeqCst);
            self.polls.pop_front().unwrap_or(PeerPoll {
                chunks: Vec::new(),
                run_end: None,
            })
        }

        fn push_chunk(
            &mut self,
            chunk: AudioChunk,
        ) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
            let utterance_id = self.next_utterance;
            self.next_utterance += 1;
            Ok(vec![PeerTranscript {
                utterance_id,
                capture_epoch: chunk.capture_epoch,
                report: TranscriptionReport {
                    text: format!("peer:{}", chunk.samples.len()),
                    detected_language: Some("ko".to_owned()),
                    audio_seconds: chunk.samples.len() as f64 / 48_000.0,
                    decode_seconds: 0.0,
                    real_time_factor: 0.0,
                },
                translation: None,
            }])
        }

        fn stop(&mut self) -> Option<PeerRunEnd> {
            self.probe.stopped.store(true, Ordering::SeqCst);
            None
        }

        fn take(&mut self) -> Vec<AudioChunk> {
            Vec::new()
        }

        fn flush(&mut self) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
            Ok(Vec::new())
        }

        fn shutdown(&mut self) {
            self.probe.shutdown.store(true, Ordering::SeqCst);
        }
    }

    /// A factory that builds one [`FakeRun`] per start and records configs.
    fn fake_factory(probe: Arc<Probe>, polls: Vec<PeerPoll>) -> PeerRunFactory {
        let polls = Mutex::new(polls);
        Box::new(move |config| {
            probe.configs.lock().unwrap().push(config.clone());
            probe.builds.fetch_add(1, Ordering::SeqCst);
            let polls = std::mem::take(&mut *polls.lock().unwrap());
            Ok(Box::new(FakeRun::new(Arc::clone(&probe), polls)))
        })
    }

    /// One pump of the GUI loop: drain worker outcomes into the session,
    /// then reconcile the worker with the published state.
    fn pump(session: &mut UiSession, client: &mut CaptureClient) {
        for event in client.drain() {
            session.apply_capture_event(event);
        }
        client.sync(&session.snapshot());
    }

    fn pump_until(
        session: &mut UiSession,
        client: &mut CaptureClient,
        condition: impl Fn(&UiSnapshot) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pump(session, client);
            if condition(&session.snapshot()) {
                return true;
            }
            assert!(Instant::now() < deadline, "the pipeline did not settle");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// A session with the peer channel ready to start: self disabled, peer
    /// source language chosen.
    fn peer_session(label: &str) -> (TestDirectory, UiSession) {
        let directory = TestDirectory::new(label);
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        let mut session = UiSession::new(store);
        session.apply(UiIntent::SetSelfEnabled(false));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        (directory, session)
    }

    #[test]
    fn start_runs_the_peer_path_and_stop_tears_it_down() {
        let (_directory, mut session) = peer_session("lifecycle");
        let probe = Arc::new(Probe::default());
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![PeerPoll {
                chunks: vec![chunk(1)],
                run_end: None,
            }],
        );
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();

        session.apply(UiIntent::Start);
        assert_eq!(session.snapshot().pipeline, PipelineState::Starting);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
        let configs = probe.configs.lock().unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].source_language, "ko");
        assert!(configs[0].peer_enabled);
        assert_eq!(configs[0].translation, None);
        drop(configs);

        // The scripted chunk became a published peer transcript.
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            !snapshot.transcripts.is_empty()
        }));
        let transcripts = &session.snapshot().transcripts;
        assert_eq!(transcripts.len(), 1);
        assert_eq!(transcripts[0].source, AudioSource::Peer);
        assert_eq!(transcripts[0].text, "peer:960");

        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        assert!(probe.stopped.load(Ordering::SeqCst));
        assert!(probe.shutdown.load(Ordering::SeqCst));
        drop(runtime);
    }

    #[test]
    fn a_published_event_wakes_the_installed_waker() {
        let (_directory, mut session) = peer_session("wake");
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        client.set_waker({
            let wakes = Arc::clone(&wakes);
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        });

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        assert!(
            wakes.load(Ordering::SeqCst) >= 1,
            "the Started event invoked the wake callback"
        );
        let after_start = wakes.load(Ordering::SeqCst);
        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        assert!(
            wakes.load(Ordering::SeqCst) > after_start,
            "the Stopped event invoked the wake callback"
        );
        drop(runtime);
    }

    #[test]
    fn start_is_idempotent_and_never_duplicates_the_run() {
        let (_directory, mut session) = peer_session("idempotent");
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();

        session.apply(UiIntent::Start);
        assert!(matches!(
            session.apply(UiIntent::Start),
            crate::application::IntentOutcome::Rejected { .. }
        ));
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        // Syncing while Running and a repeated Start intent change nothing.
        session.apply(UiIntent::Start);
        for _ in 0..5 {
            pump(&mut session, &mut client);
        }
        assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
        assert_eq!(probe.configs.lock().unwrap().len(), 1);
        drop(runtime);
    }

    #[test]
    fn a_source_failure_fails_the_run_and_keeps_transcripts() {
        let (_directory, mut session) = peer_session("source-failure");
        let probe = Arc::new(Probe::default());
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![
                PeerPoll {
                    chunks: vec![chunk(1)],
                    run_end: None,
                },
                PeerPoll {
                    chunks: Vec::new(),
                    run_end: Some(PeerRunEnd::SourceFailure {
                        instance_id: "100:5".to_owned(),
                        reason: "wasapi glitch".to_owned(),
                    }),
                },
            ],
        );
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Failed
        }));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.transcripts.len(), 1, "the transcript survived");
        assert!(
            snapshot
                .errors
                .iter()
                .any(|error| error.message.contains("wasapi glitch")),
            "the sanitized reason was published: {:?}",
            snapshot.errors
        );
        assert!(probe.stopped.load(Ordering::SeqCst));
        drop(runtime);
    }

    #[test]
    fn a_model_failure_before_capture_fails_the_start() {
        let (_directory, mut session) = peer_session("model-failure");
        let builds = Arc::new(AtomicUsize::new(0));
        let factory: PeerRunFactory = {
            let builds = Arc::clone(&builds);
            Box::new(move |_config| {
                builds.fetch_add(1, Ordering::SeqCst);
                Err("the ASR model could not be prepared: artifact is not verified".to_owned())
            })
        };
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Failed
        }));
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        // No run was ever built, so capture never started.
        let snapshot = session.snapshot();
        assert!(snapshot.transcripts.is_empty());
        assert!(
            snapshot
                .errors
                .iter()
                .any(|error| error.message.contains("could not be prepared"))
        );
        // A retry is allowed from Failed and fails the same way.
        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Failed
        }));
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        drop(runtime);
    }

    #[test]
    fn a_process_restart_always_begins_stopped() {
        let (directory, mut session) = peer_session("restart");
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        // Simulate the process exit: the client and runtime go away.
        drop(client);
        drop(runtime);

        // A new session over the same settings file: the manual source
        // language persisted, but the pipeline state is in-memory only.
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        let mut restarted = UiSession::new(store);
        assert_eq!(restarted.snapshot().pipeline, PipelineState::Stopped);
        assert_eq!(
            restarted.snapshot().peer_channel.source_language.as_deref(),
            Some("ko")
        );
        let probe_after = Arc::new(Probe::default());
        let (_runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe_after), vec![])).unwrap();
        pump(&mut restarted, &mut client);
        assert_eq!(restarted.snapshot().pipeline, PipelineState::Stopped);
        assert_eq!(
            probe_after.builds.load(Ordering::SeqCst),
            0,
            "no capture resurrects across a restart"
        );
    }

    #[test]
    fn translation_configuration_follows_the_published_snapshot() {
        let (_directory, mut session) = peer_session("translation-config");
        session.apply(UiIntent::SetTargetLanguage {
            source: AudioSource::Peer,
            language: "en".to_owned(),
        });
        session.apply(UiIntent::SetTranslationEnabled(true));
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        let configs = probe.configs.lock().unwrap();
        assert_eq!(
            configs[0].translation,
            Some(PeerTranslationConfig {
                target_language: "en".to_owned(),
            })
        );
        drop(configs);
        drop(runtime);
    }

    #[test]
    fn a_start_without_the_peer_channel_fails_cleanly() {
        let directory = TestDirectory::new("peer-only");
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        let mut session = UiSession::new(store);
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Failed
        }));
        assert_eq!(probe.builds.load(Ordering::SeqCst), 0);
        assert!(
            session
                .snapshot()
                .errors
                .iter()
                .any(|error| error.message.contains("peer channel"))
        );
        drop(runtime);
    }

    #[test]
    fn a_stop_applied_before_the_start_reaches_the_worker_completes() {
        let (_directory, mut session) = peer_session("stop-before-start");
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
        // Both intents land before the first sync: the worker only ever sees
        // the stop, acknowledges it, and the session settles Stopped.
        session.apply(UiIntent::Start);
        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        assert_eq!(probe.builds.load(Ordering::SeqCst), 0);
        drop(runtime);
    }

    /// A gate that holds the factory inside the build until released.
    struct Gate {
        released: AtomicBool,
    }

    impl Gate {
        fn wait(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.released.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "the gate was never released");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_stop_during_the_model_load_still_tears_down() {
        let (_directory, mut session) = peer_session("stop-while-starting");
        let probe = Arc::new(Probe::default());
        let gate = Arc::new(Gate {
            released: AtomicBool::new(false),
        });
        let factory: PeerRunFactory = {
            let probe = Arc::clone(&probe);
            let gate = Arc::clone(&gate);
            Box::new(move |config| {
                probe.configs.lock().unwrap().push(config.clone());
                probe.builds.fetch_add(1, Ordering::SeqCst);
                gate.wait();
                Ok(Box::new(FakeRun::new(Arc::clone(&probe), vec![])))
            })
        };
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();

        session.apply(UiIntent::Start);
        pump(&mut session, &mut client); // sync sends Start; the worker builds.
        let deadline = Instant::now() + Duration::from_secs(5);
        while probe.builds.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the build never started");
            thread::sleep(Duration::from_millis(1));
        }
        // The stop lands while the model is still loading.
        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        pump(&mut session, &mut client); // sync sends Stop.
        gate.release();
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        assert!(probe.stopped.load(Ordering::SeqCst));
        assert!(probe.shutdown.load(Ordering::SeqCst));
        drop(runtime);
    }

    #[test]
    fn dropping_the_runtime_is_bounded_even_when_the_ui_stopped_draining() {
        let (_directory, mut session) = peer_session("bounded-teardown");
        let probe = Arc::new(Probe::default());
        // One poll floods the event channel past its capacity; the client
        // never drains, so the worker blocks in publish until shutdown
        // releases it.
        let chunks = (0..100).map(|_| chunk(1)).collect();
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![PeerPoll {
                chunks,
                run_end: None,
            }],
        );
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        client.set_waker({
            let wakes = Arc::clone(&wakes);
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        });
        session.apply(UiIntent::Start);
        pump(&mut session, &mut client); // sync sends Start.
        // The channel fills after exactly its capacity in successful
        // publishes; the worker then blocks in backpressure.
        let deadline = Instant::now() + Duration::from_secs(5);
        while wakes.load(Ordering::SeqCst) < EVENT_CHANNEL_CAPACITY {
            assert!(Instant::now() < deadline, "the channel never filled");
            thread::sleep(Duration::from_millis(1));
        }
        let at_full = wakes.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            at_full,
            "backpressure retries never wake the window"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(runtime);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "runtime teardown was bounded"
        );
        drop(client);
    }

    #[test]
    fn the_fake_client_drives_scenes_without_a_worker() {
        let (_directory, mut session) = peer_session("fake-client");
        let mut client = fake_client(vec![
            CaptureEvent::Started,
            CaptureEvent::Transcript(TranscriptEntry {
                source: AudioSource::Peer,
                text: "fake peer text".to_owned(),
                translation: None,
                target_language: None,
                error: None,
            }),
        ]);
        session.apply(UiIntent::Start);
        pump(&mut session, &mut client);
        pump(&mut session, &mut client);
        assert_eq!(session.snapshot().pipeline, PipelineState::Running);
        assert_eq!(session.snapshot().transcripts.len(), 1);
        session.apply(UiIntent::Stop);
        pump(&mut session, &mut client);
        pump(&mut session, &mut client);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);
        assert!(!client.worker_gone());
    }
}
