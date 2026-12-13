//! The composition root's capture runtime: typed Start/Stop intents drive
//! one combined self + peer capture run — default microphone through
//! [`MicCapture`] and/or the native peer helper through [`PeerCaptureAdapter`],
//! feeding independent [`SelfPipeline`] / [`PeerPipeline`] instances — on one
//! owned worker thread. Every result flows back to the application session as
//! typed [`CaptureEvent`]s.
//!
//! The GUI boundary is structural (`docs/architecture.md`): views and
//! [`UiSession`](crate::application::UiSession) never own capture, model,
//! provider, or overlay lifecycle. This module is the other half of that
//! boundary. The composition root builds one [`CaptureRuntime`] with a
//! [`CaptureRunFactory`] and hands the UI its [`CaptureClient`] — the single
//! owner of the bounded channel ends, not cloneable — and the client
//! reconciles the worker with the session's published pipeline state:
//!
//! - `Starting` sends one bounded `Start` command carrying a
//!   [`CaptureRunConfig`] read from the published snapshot; `Stopping` sends
//!   one `Stop`. Repeated syncs never queue a duplicate, so Start/Stop are
//!   idempotent and there is never more than one worker or one run.
//! - The worker prepares every enabled ASR model (sharing equal
//!   [`ModelKey`](crate::domain::ModelKey)s through [`AsrRuntimes`]), one
//!   verified VAD model with independent self/peer gating sessions, and any
//!   opt-in translation stages BEFORE either capture source starts. A failure
//!   in either channel fails `Start` without capturing audio; a source that
//!   fails to open after the other started tears the first one down.
//! - The worker then polls both sources, routes each [`AudioChunk`] by its
//!   `AudioSource`, and publishes transcripts, sanitized errors, diagnostics,
//!   and lifecycle outcomes over a bounded channel; a full channel
//!   backpressures the worker, and a disconnected UI tears the run down.
//!   Every successfully published event wakes the UI through the installed
//!   [`WakeFn`] so a resting window pumps immediately; backpressure retries
//!   never wake.
//! - Teardown is bounded and lossless: the microphone stream worker is
//!   terminated and joined FIRST, then both the microphone queue and the
//!   peer helper's stop-time tail are drained into their pipelines,
//!   resamplers/VAD/ASR are flushed, completed transcripts are published,
//!   and the single VRChat scene tailer (if any) is shut down before
//!   `Stopped` is published.
//!
//! Translation follows the existing policy: disabled means no stage, no
//! provider, no network, and no VRChat log is ever read. Enabled builds only
//! the stages for enabled sources, loading providers and prompt resources at
//! most once per run behind narrow `Arc` handles and sharing one bounded
//! in-memory [`TranslationHistory`]. Peer output is never routed to OSC.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::application::{CaptureEvent, LogLevel, PipelineState, TranscriptEntry, UiSnapshot};
use crate::asr_runtime::{AsrHandle, AsrRuntimes, backend_selection, model_key};
use crate::cpal_input::{DEFAULT_QUEUE_CHUNKS as MIC_QUEUE_CHUNKS, MicCapture, MicFatalKind};
use crate::domain::{AudioChunk, AudioSource, ComputeBackend, ModelKey};
use crate::model_catalog::{ModelDefinition, ModelRole, resolve_model};
use crate::model_import::SharedCatalog;
use crate::paths::AppPaths;
use crate::peer_capture::{
    PeerCaptureAdapter, PeerCaptureHelperFactory, PeerCaptureTarget, PeerPoll, PeerRunEnd,
};
use crate::peer_native::{
    NativePeerFactory, NativeProcessSnapshotPort, detect_platform_support, peer_helper_path,
};
use crate::peer_pipeline::{PeerPipeline, PeerTranscript};
use crate::peer_resolver::{PeerResolver, ProcessSnapshotPort};
use crate::prompt::{InputChannel, PromptSet};
use crate::scene::SceneSnapshotProvider;
use crate::scene_log::{SceneLogConfig, SceneLogWorker, default_vrchat_log_directory};
use crate::self_output::{
    ManualTextProcessor, ManualTextRequest, NoopSelfOutput, SelfOutput, SelfOutputHandler,
};
use crate::self_pipeline::{
    PipelineError, SelfPipeline, TranslationStage, TypingCallback, UtteranceTranscript,
};
use crate::transcribe::BackendSelection;
use crate::translation_history::TranslationHistory;
use crate::translation_providers::{
    LoadedTranslationProviders, OptionalProviders, build_shared_translation_stage,
    load_optional_translation_providers,
};
use crate::vad_cpp::{VadCppModel, VadHelperConfig, resolve_vad_helper};
use crate::vad_runtime::{
    FrameEngine, VAD_LOW_LATENCY_HANGOVER_MS, VadGating, VadGatingConfig, VadModel,
};

/// Bound of the command channel: the session gates Start/Stop transitions to
/// one each and manual text to one in flight, so a handful of queued commands
/// is a strict upper bound. A full channel is retried on the next pump.
const COMMAND_CHANNEL_CAPACITY: usize = 4;

/// Bound of the event channel. A full channel backpressures the worker
/// instead of growing without limit; the UI drains it every pump.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// How long the idle worker waits between shutdown checks.
const IDLE_POLL: Duration = Duration::from_millis(50);

/// How often the running worker polls capture and stop requests, matching
/// the CLI smoke's poll interval.
const RUN_POLL: Duration = Duration::from_millis(10);

/// The catalog id of the first ASR artifact (Whisper large-v3-turbo), used
/// when a channel has no model selected. Must match
/// `model_catalog::ModelDefinition::by_id`.
pub const DEFAULT_ASR_MODEL: &str = "whisper-large-v3-turbo";

/// One enabled channel's configuration, read from the published snapshot.
/// Source language stays manually selected; `translation_target` is `Some`
/// only when translation is enabled in the snapshot. ASR and VAD model and
/// compute selections are independent per channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelRunConfig {
    pub source_language: String,
    /// Catalog ASR artifact id; `None` resolves to [`DEFAULT_ASR_MODEL`].
    pub model: Option<String>,
    pub backend: BackendSelection,
    /// Catalog VAD artifact id; `None` resolves to Silero VAD 6.2.
    pub vad_model: Option<String>,
    pub vad_backend: BackendSelection,
    pub translation_target: Option<String>,
}

/// Everything one combined self + peer run needs, read from the published
/// snapshot when the session enters `Starting`. A `None` channel is disabled:
/// self-only never resolves or starts the peer helper, and peer-only never
/// opens a microphone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureRunConfig {
    pub self_channel: Option<ChannelRunConfig>,
    pub peer_channel: Option<ChannelRunConfig>,
}

impl CaptureRunConfig {
    pub fn from_snapshot(snapshot: &UiSnapshot) -> Self {
        let translation = snapshot.translation.enabled;
        let channel = |enabled: bool,
                       source: &crate::application::ChannelSnapshot,
                       vad: &crate::application::VadChannelSnapshot,
                       target: &str| {
            enabled.then(|| ChannelRunConfig {
                source_language: source.source_language.clone().unwrap_or_default(),
                model: source.model.clone(),
                backend: to_backend_selection(source.backend, source.device_id.as_deref()),
                vad_model: vad.model.clone(),
                vad_backend: to_backend_selection(vad.backend, vad.device_id.as_deref()),
                translation_target: translation.then(|| target.to_owned()),
            })
        };
        Self {
            self_channel: channel(
                snapshot.self_channel.enabled,
                &snapshot.self_channel,
                &snapshot.self_vad,
                &snapshot.translation.self_target,
            ),
            peer_channel: channel(
                snapshot.peer_channel.enabled,
                &snapshot.peer_channel,
                &snapshot.peer_vad,
                &snapshot.translation.peer_target,
            ),
        }
    }
}

fn to_backend_selection(backend: ComputeBackend, device_id: Option<&str>) -> BackendSelection {
    match backend {
        ComputeBackend::Cpu => BackendSelection::Cpu,
        ComputeBackend::Vulkan => BackendSelection::Vulkan {
            device_id: device_id.map(str::to_owned),
        },
    }
}

/// One command to the capture worker. Manual self text and overlay opt-in
/// changes are handled both between runs and inside an active run.
#[derive(Debug)]
enum CaptureCommand {
    Start(Box<CaptureRunConfig>),
    Stop,
    ManualText(ManualTextRequest),
    OutputConfig {
        overlay_enabled: bool,
        locale: String,
    },
}

/// A pipeline failure carrying every utterance completed before the failure.
#[derive(Debug, PartialEq)]
pub struct RunPipelineError {
    pub error: String,
    pub completed: Vec<TranscriptEntry>,
}

/// Outcome of one nonblocking poll across the enabled capture sources.
#[derive(Debug, Default)]
pub struct CapturePoll {
    pub chunks: Vec<AudioChunk>,
    pub peer_end: Option<PeerRunEnd>,
    /// Sanitized, deduplicated fatal microphone failure (for example device
    /// loss or stream invalidation). Ends the run unless Stop was requested.
    pub self_failure: Option<String>,
    /// Sanitized non-fatal diagnostics (for example microphone queue loss).
    pub warnings: Vec<String>,
}

/// Outcome of stopping the enabled capture sources.
#[derive(Debug, Default)]
pub struct CaptureStop {
    pub peer_end: Option<PeerRunEnd>,
    pub self_failure: Option<String>,
    pub warnings: Vec<String>,
}

/// One built capture run: the enabled capture adapters plus their pipelines,
/// driven by the single worker. The trait keeps the runtime testable with
/// scripted fakes and keeps concrete adapters out of the worker loop.
pub trait CaptureRun: Send {
    /// Nonblocking capture poll: drain both sources' bounded queues.
    fn poll(&mut self) -> CapturePoll;
    /// Route one chunk by `AudioChunk::source` through its channel pipeline.
    fn push_chunk(&mut self, chunk: AudioChunk) -> Result<Vec<TranscriptEntry>, RunPipelineError>;
    /// Stop capture; microphone callbacks pause before the stop-time tails
    /// are drained by [`Self::take`].
    fn stop(&mut self) -> CaptureStop;
    /// Drain queued chunks, including the stop-time tails.
    fn take(&mut self) -> Vec<AudioChunk>;
    /// End of stream: flush resamplers and seal open utterances in both
    /// enabled pipelines.
    fn flush(&mut self) -> Result<Vec<TranscriptEntry>, RunPipelineError>;
    /// Completed self utterances from the latest `push_chunk`/`flush`, drained
    /// by the worker into the shared self output owner (OSC + overlay).
    /// Default: no self output (fakes that only return UI entries).
    fn take_self_outputs(&mut self) -> Vec<SelfOutput> {
        Vec::new()
    }
    /// Attach the shared output owner's typing callback to the self
    /// translation stage only (never peer). Default: no-op for fakes.
    fn set_self_typing_callback(&mut self, _callback: Option<TypingCallback>) {}
    /// Stop auxiliary workers (the single scene tailer). Bounded.
    fn shutdown(&mut self);
}

/// Builds one combined capture run from the published configuration. The
/// production factory ([`native_capture_factory`]) prepares models, VAD
/// sessions, and optional translation before opening capture; tests inject
/// scripted fakes. A failure here is a start failure: no capture survives.
pub type CaptureRunFactory =
    Box<dyn FnMut(&CaptureRunConfig) -> Result<Box<dyn CaptureRun>, String> + Send>;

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
    /// Spawn the worker over `factory` with no-op output and an offline
    /// manual handler (existing tests and non-GUI callers).
    pub fn new(factory: CaptureRunFactory) -> io::Result<(Self, CaptureClient)> {
        Self::with_output(
            factory,
            ManualTextProcessor::offline(),
            Box::new(NoopSelfOutput),
        )
    }

    /// Spawn the single worker over `factory`, sharing one manual self-text
    /// handler and one self output owner for both manual submissions and
    /// recognized self speech — including while idle between runs.
    pub fn with_output(
        factory: CaptureRunFactory,
        mut manual: ManualTextProcessor,
        output: Box<dyn SelfOutputHandler>,
    ) -> io::Result<(Self, CaptureClient)> {
        let typing = output.typing_callback();
        manual.set_typing_callback(typing.clone());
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
                worker_main(factory, manual, typing, output, command_rx, sink);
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
                outgoing_manual: None,
                manual_sent: false,
                output_config: None,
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
    /// Validated manual submission waiting for space in the bounded command
    /// channel (at most one; the session rejects duplicates).
    outgoing_manual: Option<ManualTextRequest>,
    /// The manual submission was accepted by the worker's channel and awaits
    /// its `ManualTextCompleted`/`ManualTextFailed` outcome.
    manual_sent: bool,
    /// Last `(overlay_enabled, ui_locale)` pair sent to the worker; a change
    /// in either field (including locale alone) syncs on the next pump.
    output_config: Option<(bool, String)>,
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
        on_manual: Vec<CaptureEvent>,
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

    /// Queue a validated manual self-text submission for the single worker.
    /// At most one is ever outstanding; if the bounded command channel is
    /// full, the next `sync` retries it with bounded backpressure.
    pub fn submit_manual(&mut self, request: ManualTextRequest) {
        if self.manual_sent || self.outgoing_manual.is_some() {
            return;
        }
        self.outgoing_manual = Some(request);
        self.flush_manual();
    }

    fn flush_manual(&mut self) {
        let Some(request) = &self.outgoing_manual else {
            return;
        };
        match &mut self.backend {
            Backend::Worker { commands, .. } => {
                match commands.try_send(CaptureCommand::ManualText(request.clone())) {
                    Ok(()) => {
                        self.outgoing_manual = None;
                        self.manual_sent = true;
                    }
                    // Bounded backpressure: retried on the next pump.
                    Err(TrySendError::Full(_)) => {}
                    // The pump's worker-gone check publishes ManualTextFailed.
                    Err(TrySendError::Disconnected(_)) => {}
                }
            }
            Backend::Fake {
                on_manual, queued, ..
            } => {
                queued.extend(on_manual.iter().cloned());
                self.outgoing_manual = None;
                self.manual_sent = true;
            }
        }
    }

    /// Reconcile the worker with the session's published pipeline state.
    /// Called from the app pump after drained outcomes were applied, so the
    /// outstanding-command flags reset before the next transition. Repeated
    /// calls are idempotent: at most one Start and one Stop are ever in
    /// flight, and a full command channel is retried on the next pump.
    pub fn sync(&mut self, snapshot: &UiSnapshot) {
        if snapshot.manual_text.is_pending() {
            self.flush_manual();
        } else {
            self.outgoing_manual = None;
            self.manual_sent = false;
        }
        let desired_output = (
            snapshot.overlay_enabled,
            snapshot.ui_language.code().to_owned(),
        );
        if self.output_config.as_ref() != Some(&desired_output) {
            match &mut self.backend {
                Backend::Worker { commands, .. } => {
                    match commands.try_send(CaptureCommand::OutputConfig {
                        overlay_enabled: desired_output.0,
                        locale: desired_output.1.clone(),
                    }) {
                        Ok(()) => self.output_config = Some(desired_output),
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                }
                Backend::Fake { .. } => self.output_config = Some(desired_output),
            }
        }
        match snapshot.pipeline {
            PipelineState::Starting if !self.start_outstanding => {
                self.start_outstanding = true;
                match &mut self.backend {
                    Backend::Worker { commands, .. } => {
                        let config = Box::new(CaptureRunConfig::from_snapshot(snapshot));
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
                    Backend::Fake {
                        on_start, queued, ..
                    } => {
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
    fake_client_with_manual(
        on_start,
        vec![CaptureEvent::ManualTextFailed(
            "manual text output is not wired in this test client".to_owned(),
        )],
    )
}

/// Like [`fake_client`], with scripted outcomes for manual self-text
/// submissions (for example `ManualTextCompleted` or a transcript + completed).
pub fn fake_client_with_manual(
    on_start: Vec<CaptureEvent>,
    on_manual: Vec<CaptureEvent>,
) -> CaptureClient {
    CaptureClient {
        backend: Backend::Fake {
            on_start,
            on_manual,
            queued: VecDeque::new(),
        },
        alive: Arc::new(AtomicBool::new(true)),
        wake: Arc::new(Mutex::new(None)),
        start_outstanding: false,
        stop_outstanding: false,
        outgoing_manual: None,
        manual_sent: false,
        output_config: None,
    }
}

/// How long a blocked publish waits between shutdown checks.
const PUBLISH_RETRY: Duration = Duration::from_millis(20);

/// The worker thread: one run at a time, commands only between runs, so
/// there is never a duplicate worker or a second concurrent run. Manual
/// self-text submissions and the shared self output owner are driven here
/// both while idle and inside an active run.
fn worker_main(
    mut factory: CaptureRunFactory,
    mut manual: ManualTextProcessor,
    typing: Option<TypingCallback>,
    mut output: Box<dyn SelfOutputHandler>,
    commands: Receiver<CaptureCommand>,
    sink: EventSink,
) {
    while !sink.shutdown.load(Ordering::SeqCst) {
        match commands.recv_timeout(IDLE_POLL) {
            Ok(CaptureCommand::Start(config)) => {
                if sink.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                match factory(&config) {
                    Ok(mut run) => {
                        // Attach the shared output owner's typing callback to
                        // the self translation stage only (never peer).
                        run.set_self_typing_callback(typing.clone());
                        if !sink.publish(CaptureEvent::Started) {
                            // The UI is gone: tear the fresh run down and exit.
                            let _ = run.stop();
                            run.shutdown();
                            break;
                        }
                        if !run_capture(&mut *run, &mut manual, &mut *output, &commands, &sink) {
                            finish_output(&mut *output, &sink);
                            return;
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
            Ok(CaptureCommand::ManualText(request)) => {
                if !process_manual_text(&request, &mut manual, &mut *output, &sink) {
                    break;
                }
            }
            Ok(CaptureCommand::OutputConfig {
                overlay_enabled,
                locale,
            }) => {
                if !publish_output_errors(output.configure(overlay_enabled, &locale), &sink) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // While idle between runs, OSC pagination and overlay expiry
                // /supervision keep advancing on this same worker.
                if !publish_output_errors(output.poll(), &sink) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    finish_output(&mut *output, &sink);
}

fn publish_output_errors(errors: Vec<String>, sink: &EventSink) -> bool {
    errors
        .into_iter()
        .all(|error| sink.publish(CaptureEvent::Error(error)))
}

fn finish_output(output: &mut dyn SelfOutputHandler, sink: &EventSink) {
    let _ = publish_output_errors(output.shutdown(), sink);
}

/// Process one validated manual self-text submission on the capture worker:
/// translate (or preserve the source), publish the transcript, route through
/// the SAME self output owner as recognized speech, and always settle the
/// session's pending state deterministically.
fn process_manual_text(
    request: &ManualTextRequest,
    manual: &mut ManualTextProcessor,
    output: &mut dyn SelfOutputHandler,
    sink: &EventSink,
) -> bool {
    let (entry, self_output) = manual.handle(request);
    if !sink.publish(CaptureEvent::Transcript(entry)) {
        return false;
    }
    if !publish_output_errors(output.publish(&self_output), sink) {
        return false;
    }
    sink.publish(CaptureEvent::ManualTextCompleted)
}

fn publish_self_outputs(
    outputs: Vec<SelfOutput>,
    output: &mut dyn SelfOutputHandler,
    sink: &EventSink,
) -> bool {
    outputs
        .into_iter()
        .all(|item| publish_output_errors(output.publish(&item), sink))
}

/// One capture run: poll, feed the pipelines, and publish until a stop is
/// requested or the run ends, then tear down losslessly. Returns false when
/// the UI is gone (a send failed) so the worker exits after teardown.
fn run_capture(
    run: &mut dyn CaptureRun,
    manual: &mut ManualTextProcessor,
    output: &mut dyn SelfOutputHandler,
    commands: &Receiver<CaptureCommand>,
    sink: &EventSink,
) -> bool {
    let mut stop_requested = false;
    let mut run_end = None;
    let mut self_failure = None;
    while !stop_requested && !sink.shutdown.load(Ordering::SeqCst) {
        while let Ok(command) = commands.try_recv() {
            match command {
                CaptureCommand::Stop => stop_requested = true,
                // The session gates duplicate starts; one is never queued
                // behind an active run.
                CaptureCommand::Start(_) => {}
                // Active capture accepts manual commands on the same worker
                // and routes them through the same output owner.
                CaptureCommand::ManualText(request) => {
                    if !process_manual_text(&request, manual, output, sink) {
                        return false;
                    }
                }
                CaptureCommand::OutputConfig {
                    overlay_enabled,
                    locale,
                } => {
                    if !publish_output_errors(output.configure(overlay_enabled, &locale), sink) {
                        return false;
                    }
                }
            }
        }
        if stop_requested || sink.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let poll = run.poll();
        if !publish_warnings(&poll.warnings, sink) {
            return false;
        }
        for chunk in poll.chunks {
            if !push_chunk(run, chunk, output, sink) {
                return false;
            }
        }
        if !publish_output_errors(output.poll(), sink) {
            return false;
        }
        if poll.self_failure.is_some() || poll.peer_end.is_some() {
            self_failure = poll.self_failure;
            run_end = poll.peer_end;
            break;
        }
        thread::sleep(RUN_POLL);
    }
    // Teardown is lossless: drain what arrived between the last poll and the
    // stop, terminate both sources (joining the microphone worker before its
    // final drain), drain the stop-time tails, then flush the pipelines.
    let poll = run.poll();
    if !publish_warnings(&poll.warnings, sink) {
        return false;
    }
    for chunk in poll.chunks {
        if !push_chunk(run, chunk, output, sink) {
            return false;
        }
    }
    if self_failure.is_none() {
        self_failure = poll.self_failure;
    }
    if run_end.is_none() {
        run_end = poll.peer_end;
    }
    let stop = run.stop();
    if !publish_warnings(&stop.warnings, sink) {
        return false;
    }
    if self_failure.is_none() {
        self_failure = stop.self_failure;
    }
    for chunk in run.take() {
        if !push_chunk(run, chunk, output, sink) {
            return false;
        }
    }
    if run_end.is_none() {
        run_end = stop.peer_end;
    }
    publish_pipeline_result(run.flush(), sink);
    if !publish_self_outputs(run.take_self_outputs(), output, sink) {
        run.shutdown();
        return false;
    }
    run.shutdown();
    if stop_requested || sink.shutdown.load(Ordering::SeqCst) {
        // A requested stop is a clean end even when a source failed at the
        // same time; the failure is reported beside the clean Stopped state.
        if let Some(reason) = self_failure
            && !sink.publish(CaptureEvent::Error(reason))
        {
            return false;
        }
        if let Some(end) = run_end
            && !sink.publish(CaptureEvent::Log(LogLevel::Info, run_end_message(&end)))
        {
            return false;
        }
        sink.publish(CaptureEvent::Stopped)
    } else if let Some(reason) = self_failure {
        sink.publish(CaptureEvent::Failed(reason))
    } else {
        match run_end {
            Some(end) => sink.publish(CaptureEvent::Failed(run_end_message(&end))),
            None => sink.publish(CaptureEvent::Stopped),
        }
    }
}

fn publish_warnings(warnings: &[String], sink: &EventSink) -> bool {
    warnings
        .iter()
        .all(|warning| sink.publish(CaptureEvent::Log(LogLevel::Warn, warning.clone())))
}

fn publish_pipeline_result(
    result: Result<Vec<TranscriptEntry>, RunPipelineError>,
    sink: &EventSink,
) -> bool {
    match result {
        Ok(transcripts) => transcripts
            .into_iter()
            .all(|transcript| sink.publish(CaptureEvent::Transcript(transcript))),
        Err(error) => {
            error
                .completed
                .into_iter()
                .all(|transcript| sink.publish(CaptureEvent::Transcript(transcript)))
                && sink.publish(CaptureEvent::Error(error.error))
        }
    }
}

/// Feed one chunk through the pipeline selected by its source, publishing
/// completed transcripts and sanitized errors and routing recognized self
/// utterances into the shared self output owner. A pipeline failure never ends
/// the run: completed utterances are preserved and the error is reported
/// beside them, matching the CLI smoke's semantics. False means the UI is
/// gone.
fn push_chunk(
    run: &mut dyn CaptureRun,
    chunk: AudioChunk,
    output: &mut dyn SelfOutputHandler,
    sink: &EventSink,
) -> bool {
    publish_pipeline_result(run.push_chunk(chunk), sink)
        && publish_self_outputs(run.take_self_outputs(), output, sink)
}

/// Map one immutable self utterance to the Control view's entry. A
/// translation failure rides beside the source text as a sanitized error;
/// the untranslated text is never substituted for a missing translation.
pub(crate) fn self_transcript_entry(transcript: &UtteranceTranscript) -> TranscriptEntry {
    let (translation, target_language, error) = match &transcript.translation {
        Some(Ok(translation)) => (
            Some(translation.text.clone()),
            Some(translation.target_language.clone()),
            None,
        ),
        Some(Err(error)) => (None, None, Some(error.to_string())),
        None => (None, None, None),
    };
    TranscriptEntry {
        source: AudioSource::SelfSource,
        text: transcript.report.text.clone(),
        translation,
        target_language,
        error,
    }
}

/// Map one immutable peer transcript to the Control view's entry.
fn peer_transcript_entry(transcript: &PeerTranscript) -> TranscriptEntry {
    let (translation, target_language, error) = match &transcript.translation {
        Some(Ok(translation)) => (
            Some(translation.text.clone()),
            Some(translation.target_language.clone()),
            None,
        ),
        Some(Err(error)) => (None, None, Some(error.to_string())),
        None => (None, None, None),
    };
    TranscriptEntry {
        source: AudioSource::Peer,
        text: transcript.report.text.clone(),
        translation,
        target_language,
        error,
    }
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

/// Microphone poll result: newly drained chunks plus queue/host loss
/// observed since the previous poll or stop.
#[derive(Debug, Default)]
pub struct MicPoll {
    pub chunks: Vec<AudioChunk>,
    pub dropped_chunks: u64,
    pub stream_errors: u64,
    /// Sanitized fatal microphone failure, reported at most once per run.
    pub self_failure: Option<String>,
}

/// Microphone stop result: the stop-time tail plus any remaining loss, any
/// fatal failure not already reported, and any immediate pause diagnostic.
#[derive(Debug, Default)]
pub struct MicStop {
    pub chunks: Vec<AudioChunk>,
    pub dropped_chunks: u64,
    pub stream_errors: u64,
    pub self_failure: Option<String>,
    pub pause_warning: Option<String>,
}

/// The narrow microphone port owned by the combined native run.
pub trait MicrophonePort: Send {
    fn poll(&mut self) -> MicPoll;
    /// Terminate/join callbacks first, then drain buffered chunks including
    /// the tail.
    fn stop(&mut self) -> MicStop;
}

/// Production microphone adapter over [`MicCapture`].
pub struct CpalMicrophone {
    capture: Option<MicCapture>,
    reported_dropped: u64,
    reported_errors: u64,
    reported_fatal: bool,
}

impl CpalMicrophone {
    pub fn open(epoch: u64) -> Result<Self, String> {
        let capture = MicCapture::start_default(epoch, MIC_QUEUE_CHUNKS)
            .map_err(|error| format!("microphone capture could not start: {error}"))?;
        Ok(Self {
            capture: Some(capture),
            reported_dropped: 0,
            reported_errors: 0,
            reported_fatal: false,
        })
    }

    fn report_fatal(&mut self, kind: Option<MicFatalKind>) -> Option<String> {
        let kind = kind?;
        if self.reported_fatal {
            return None;
        }
        self.reported_fatal = true;
        Some(format!("microphone capture failed: {}", kind.message()))
    }
}

fn mic_loss_warning(dropped: u64, errors: u64) -> Option<String> {
    (dropped > 0 || errors > 0).then(|| {
        format!(
            "microphone capture reported {dropped} dropped chunk(s) and {errors} stream error(s); affected audio is marked as a discontinuity"
        )
    })
}

impl MicrophonePort for CpalMicrophone {
    fn poll(&mut self) -> MicPoll {
        let Some(capture) = &self.capture else {
            return MicPoll::default();
        };
        let dropped = capture.dropped_chunks();
        let errors = capture.stream_errors();
        let fatal = capture.fatal_error();
        let poll = MicPoll {
            chunks: capture.drain(),
            dropped_chunks: dropped.saturating_sub(self.reported_dropped),
            stream_errors: errors.saturating_sub(self.reported_errors),
            self_failure: self.report_fatal(fatal),
        };
        self.reported_dropped = dropped;
        self.reported_errors = errors;
        poll
    }

    fn stop(&mut self) -> MicStop {
        let Some(capture) = self.capture.take() else {
            return MicStop::default();
        };
        let outcome = capture.stop();
        let self_failure = self.report_fatal(outcome.fatal_error);
        let stop = MicStop {
            chunks: outcome.chunks,
            dropped_chunks: outcome.dropped_chunks.saturating_sub(self.reported_dropped),
            stream_errors: outcome.stream_errors.saturating_sub(self.reported_errors),
            self_failure,
            pause_warning: outcome.pause_warning,
        };
        self.reported_dropped = outcome.dropped_chunks;
        self.reported_errors = outcome.stream_errors;
        stop
    }
}

/// The narrow peer capture port owned by the combined native run.
pub trait PeerSource: Send {
    fn poll(&mut self) -> PeerPoll;
    fn stop(&mut self) -> Option<PeerRunEnd>;
    fn take(&mut self) -> Vec<AudioChunk>;
}

impl<P, F> PeerSource for PeerCaptureAdapter<P, F>
where
    P: ProcessSnapshotPort + Send + 'static,
    F: PeerCaptureHelperFactory + 'static,
{
    fn poll(&mut self) -> PeerPoll {
        PeerCaptureAdapter::poll(self)
    }

    fn stop(&mut self) -> Option<PeerRunEnd> {
        PeerCaptureAdapter::stop(self)
    }

    fn take(&mut self) -> Vec<AudioChunk> {
        PeerCaptureAdapter::take(self)
    }
}

/// Opens independent VAD gating sessions from one loaded VAD model.
pub trait VadOpener: Send + Sync {
    fn open(&self, source: AudioSource) -> Result<VadGating<Box<dyn FrameEngine + Send>>, String>;
}

enum LoadedVadModel {
    TranscribeCpp(VadModel),
    VadCpp(VadCppModel),
}

impl LoadedVadModel {
    fn open_engine(&self) -> Result<Box<dyn FrameEngine + Send>, String> {
        match self {
            Self::TranscribeCpp(model) => model
                .open_engine()
                .map(|engine| Box::new(engine) as Box<dyn FrameEngine + Send>),
            Self::VadCpp(model) => model
                .open_engine()
                .map(|engine| Box::new(engine) as Box<dyn FrameEngine + Send>)
                .map_err(|error| error.to_string()),
        }
    }
}

struct ModelVadOpener(LoadedVadModel);

impl VadOpener for ModelVadOpener {
    fn open(&self, source: AudioSource) -> Result<VadGating<Box<dyn FrameEngine + Send>>, String> {
        let engine = self.0.open_engine()?;
        let config = match source {
            AudioSource::SelfSource => VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS),
            AudioSource::Peer => VadGatingConfig::peer_capture(),
        };
        VadGating::new(engine, config)
    }
}

/// Owns the VRChat scene tailer behind the translation stage's read-only
/// snapshot provider.
pub trait ScenePort: Send {
    fn provider(&self) -> Arc<dyn SceneSnapshotProvider>;
    fn shutdown(&mut self);
}

struct NativeScene(SceneLogWorker);

impl ScenePort for NativeScene {
    fn provider(&self) -> Arc<dyn SceneSnapshotProvider> {
        self.0.provider()
    }

    fn shutdown(&mut self) {
        self.0.shutdown();
    }
}

/// Monotonic per-factory microphone epoch counter. Every start attempt gets
/// a fresh epoch so audio from an earlier run can never be merged into a
/// restarted capture (`MicCapture::start_default` requires a fresh epoch).
/// Owned by the single capture worker's factory closure; no atomic needed.
#[derive(Clone, Debug)]
struct MicEpochs(u64);

impl MicEpochs {
    fn new() -> Self {
        Self(1)
    }

    fn next(&mut self) -> u64 {
        let epoch = self.0;
        self.0 = self.0.saturating_add(1);
        epoch
    }
}

/// The side-effecting source/VAD/scene constructors used by
/// [`build_native_run_with`]. Production wires the native adapters; tests
/// inject deterministic hardware-free fakes.
pub type VadLoader = Box<dyn FnMut(&ModelKey) -> Result<Box<dyn VadOpener>, String> + Send>;

pub struct CaptureAdapters {
    pub open_microphone: Box<dyn FnMut() -> Result<Box<dyn MicrophonePort>, String> + Send>,
    pub start_peer: Box<dyn FnMut() -> Result<Box<dyn PeerSource>, String> + Send>,
    /// Load and verify one VAD `ModelKey`. Equal self/peer keys are loaded
    /// at most once per run; different keys load separate bounded models.
    pub load_vad: VadLoader,
    pub start_scene: Box<dyn FnMut() -> Option<Box<dyn ScenePort>> + Send>,
}

impl CaptureAdapters {
    fn native(paths: &AppPaths, catalog: Option<SharedCatalog>) -> Self {
        let helper = peer_helper_path(&paths.native_dir);
        let peer_helper = helper.clone();
        let scene_helper = helper.clone();
        let models_dir = paths.models_dir.clone();
        let vad_helper = resolve_vad_helper(&paths.native_dir);
        let vad_catalog = catalog.clone();
        let mut mic_epochs = MicEpochs::new();
        Self {
            open_microphone: Box::new(move || {
                let epoch = mic_epochs.next();
                CpalMicrophone::open(epoch).map(|mic| Box::new(mic) as Box<dyn MicrophonePort>)
            }),
            start_peer: Box::new(move || {
                let resolver = PeerResolver::new(
                    NativeProcessSnapshotPort::new(peer_helper.clone()),
                    detect_platform_support(),
                );
                let mut adapter =
                    PeerCaptureAdapter::new(resolver, NativePeerFactory::new(peer_helper.clone()));
                adapter
                    .start(PeerCaptureTarget::VrchatProcess)
                    .map_err(|error| error.to_string())?;
                Ok(Box::new(adapter) as Box<dyn PeerSource>)
            }),
            load_vad: Box::new(move |key: &ModelKey| {
                let resolved = resolve_model(
                    vad_catalog.as_deref(),
                    &models_dir,
                    &key.artifact,
                    ModelRole::Vad,
                )
                .map_err(|error| format!("the VAD model could not be resolved: {error}"))?;
                let backend = backend_selection(key)
                    .map_err(|error| format!("unsupported VAD backend: {error}"))?;
                let model = match resolved.provider {
                    crate::model_catalog::InferenceProvider::TranscribeCpp => {
                        VadModel::load_verified_on(&resolved.path, &resolved.spec, &backend)
                            .map(LoadedVadModel::TranscribeCpp)
                    }
                    crate::model_catalog::InferenceProvider::VadCpp => {
                        VadCppModel::load_verified_on(
                            &resolved.path,
                            &resolved.spec,
                            &backend,
                            &vad_helper,
                            &VadHelperConfig::default(),
                            &AtomicBool::new(false),
                        )
                        .map(LoadedVadModel::VadCpp)
                        .map_err(|error| error.to_string())
                    }
                }
                .map(ModelVadOpener)
                .map(|opener| Box::new(opener) as Box<dyn VadOpener>);
                model.map_err(|error| format!("the VAD model could not be loaded: {error}"))
            }),
            start_scene: Box::new(move || {
                let log_directory = default_vrchat_log_directory()?;
                let snapshots = NativeProcessSnapshotPort::new(scene_helper.clone());
                match SceneLogWorker::start(SceneLogConfig::new(log_directory), snapshots) {
                    Ok(worker) => Some(Box::new(NativeScene(worker)) as Box<dyn ScenePort>),
                    Err(error) => {
                        log::warn!("the VRChat scene tailer could not start: {error}");
                        None
                    }
                }
            }),
        }
    }
}

/// The production [`CaptureRunFactory`]: verified artifact loading, the
/// shared ASR registry, default microphone capture, the native peer helper,
/// and the opt-in shared translation/scene seam, all resolved from the
/// portable [`AppPaths`].
pub fn native_capture_factory(paths: AppPaths, runtimes: Arc<AsrRuntimes>) -> CaptureRunFactory {
    native_capture_factory_with_history(paths, runtimes, TranslationHistory::new())
}

/// Like [`native_capture_factory`], sharing one [`TranslationHistory`] with
/// the manual self-text handler constructed by the composition root.
pub fn native_capture_factory_with_history(
    paths: AppPaths,
    runtimes: Arc<AsrRuntimes>,
    history: TranslationHistory,
) -> CaptureRunFactory {
    native_capture_factory_with_catalog(paths, runtimes, history, None)
}

/// Like [`native_capture_factory_with_history`], also resolving imported GGUF
/// definitions from the injected shared catalog.
pub fn native_capture_factory_with_catalog(
    paths: AppPaths,
    runtimes: Arc<AsrRuntimes>,
    history: TranslationHistory,
    catalog: Option<SharedCatalog>,
) -> CaptureRunFactory {
    let mut adapters = CaptureAdapters::native(&paths, catalog);
    Box::new(move |config| {
        build_native_run_with(&paths, &runtimes, &history, config, &mut adapters)
    })
}

fn prepare_asr(
    runtimes: &AsrRuntimes,
    channel: Option<&ChannelRunConfig>,
    label: &str,
) -> Result<Option<AsrHandle>, String> {
    let Some(channel) = channel else {
        return Ok(None);
    };
    if channel.source_language.trim().is_empty() {
        return Err(format!("select a {label} source language before starting"));
    }
    let artifact = channel
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_ASR_MODEL.to_owned());
    if let Some(definition) = ModelDefinition::by_id(&artifact)
        && definition.role != ModelRole::Asr
    {
        return Err(format!("{artifact} is not an ASR model"));
    }
    let key: ModelKey = model_key(artifact, &channel.backend);
    runtimes
        .acquire(&key)
        .map(Some)
        .map_err(|error| format!("the {label} ASR model could not be prepared: {error}"))
}

fn load_run_translation(
    paths: &AppPaths,
    config: &CaptureRunConfig,
) -> Result<Option<LoadedTranslationProviders>, String> {
    let enabled = config
        .self_channel
        .as_ref()
        .and_then(|channel| channel.translation_target.as_ref())
        .is_some()
        || config
            .peer_channel
            .as_ref()
            .and_then(|channel| channel.translation_target.as_ref())
            .is_some();
    if !enabled {
        // Translation disabled: no provider load, no network, no scene tailer.
        return Ok(None);
    }
    match load_optional_translation_providers(paths)? {
        OptionalProviders::Ready(loaded) => Ok(Some(*loaded)),
        OptionalProviders::NotConfigured => Err(
            "translation is enabled but no providers are configured under \
             translation.providers in settings.json"
                .to_owned(),
        ),
        OptionalProviders::Unusable(problems) => Err(format!(
            "translation is enabled but no usable translation provider exists: {}",
            problems.join("; ")
        )),
    }
}

/// Build one real combined run. All enabled ASR owners, independent VAD
/// sessions, and optional translation stages are prepared BEFORE either
/// microphone or process capture starts. If starting one source fails after
/// the other started, the first source is stopped before returning the error.
pub fn build_native_run_with(
    paths: &AppPaths,
    runtimes: &AsrRuntimes,
    history: &TranslationHistory,
    config: &CaptureRunConfig,
    adapters: &mut CaptureAdapters,
) -> Result<Box<dyn CaptureRun>, String> {
    if config.self_channel.is_none() && config.peer_channel.is_none() {
        return Err("enable the self or peer channel before starting".to_owned());
    }
    let self_asr = prepare_asr(runtimes, config.self_channel.as_ref(), "self")?;
    let peer_asr = prepare_asr(runtimes, config.peer_channel.as_ref(), "peer")?;

    // Resolve each enabled channel's VAD key from the catalog assignment.
    let vad_key = |channel: &ChannelRunConfig| {
        model_key(
            channel
                .vad_model
                .clone()
                .unwrap_or_else(|| ModelRole::Vad.default_model().to_owned()),
            &channel.vad_backend,
        )
    };
    let self_vad_key = config.self_channel.as_ref().map(vad_key);
    let peer_vad_key = config.peer_channel.as_ref().map(vad_key);
    // Equal {artifact, backend, device} keys share one loaded VAD model while
    // keeping independent gating sessions; different keys load only the
    // required bounded second model/device. Every load happens before capture.
    let (self_vad, peer_vad) = match (&self_vad_key, &peer_vad_key) {
        (Some(self_key), Some(peer_key)) if self_key == peer_key => {
            let opener: Arc<dyn VadOpener> = Arc::from((adapters.load_vad)(self_key)?);
            (Some(Arc::clone(&opener)), Some(opener))
        }
        (self_key, peer_key) => {
            let self_opener = self_key
                .as_ref()
                .map(|key| (adapters.load_vad)(key).map(Arc::from))
                .transpose()?;
            let peer_opener = peer_key
                .as_ref()
                .map(|key| (adapters.load_vad)(key).map(Arc::from))
                .transpose()?;
            (self_opener, peer_opener)
        }
    };
    let self_gating = self_vad
        .as_ref()
        .map(|vad| vad.open(AudioSource::SelfSource))
        .transpose()?;
    let peer_gating = peer_vad
        .as_ref()
        .map(|vad| vad.open(AudioSource::Peer))
        .transpose()?;

    // Providers and prompts load at most once per run; the self and peer
    // stages share the handles plus one bounded history and one scene port.
    let mut scene: Option<Box<dyn ScenePort>> = None;
    let mut self_stage: Option<TranslationStage> = None;
    let mut peer_stage: Option<TranslationStage> = None;
    if let Some(loaded) = load_run_translation(paths, config)? {
        for problem in &loaded.problems {
            log::warn!("ignoring translation provider ({problem})");
        }
        let translator = Arc::new(loaded.translator);
        let prompts: Arc<PromptSet> = Arc::new(loaded.prompts);
        scene = (adapters.start_scene)();
        let scene_provider = scene.as_ref().map(|port| port.provider());
        if let (Some(channel), Some(target)) = (
            config.self_channel.as_ref(),
            config
                .self_channel
                .as_ref()
                .and_then(|channel| channel.translation_target.as_ref()),
        ) {
            let mut stage = build_shared_translation_stage(
                Arc::clone(&translator),
                Arc::clone(&prompts),
                &channel.source_language,
                target,
                InputChannel::SelfUser,
            )
            .with_history(history.clone());
            if let Some(provider) = &scene_provider {
                stage = stage.with_scene_provider(Arc::clone(provider));
            }
            self_stage = Some(stage);
        }
        if let (Some(channel), Some(target)) = (
            config.peer_channel.as_ref(),
            config
                .peer_channel
                .as_ref()
                .and_then(|channel| channel.translation_target.as_ref()),
        ) {
            let mut stage = build_shared_translation_stage(
                Arc::clone(&translator),
                Arc::clone(&prompts),
                &channel.source_language,
                target,
                InputChannel::Peer,
            )
            .with_history(history.clone());
            if let Some(provider) = &scene_provider {
                stage = stage.with_scene_provider(Arc::clone(provider));
            }
            peer_stage = Some(stage);
        }
    }

    let self_pipeline = match (self_asr, self_gating) {
        (Some(asr), Some(gating)) => {
            let pipeline = SelfPipeline::new(gating, asr, config_language(&config.self_channel));
            Some(match self_stage {
                Some(stage) => pipeline.with_translation(stage),
                None => pipeline,
            })
        }
        _ => None,
    };
    let peer_pipeline = match (peer_asr, peer_gating) {
        (Some(asr), Some(gating)) => {
            let pipeline = PeerPipeline::new(gating, asr, config_language(&config.peer_channel));
            Some(match peer_stage {
                Some(stage) => pipeline.with_translation(stage),
                None => pipeline,
            })
        }
        _ => None,
    };

    let peer = match config.peer_channel.as_ref() {
        Some(_) => match (adapters.start_peer)() {
            Ok(peer) => Some(peer),
            Err(error) => {
                if let Some(port) = &mut scene {
                    port.shutdown();
                }
                return Err(error);
            }
        },
        None => None,
    };
    let microphone = match config.self_channel.as_ref() {
        Some(_) => match (adapters.open_microphone)() {
            Ok(microphone) => Some(microphone),
            Err(error) => {
                if let Some(mut peer) = peer {
                    let _ = peer.stop();
                }
                if let Some(port) = &mut scene {
                    port.shutdown();
                }
                return Err(error);
            }
        },
        None => None,
    };

    Ok(Box::new(NativeCaptureRun {
        microphone,
        peer,
        self_pipeline,
        peer_pipeline,
        self_language: config_language(&config.self_channel),
        pending_self: Vec::new(),
        scene,
        stopped_chunks: VecDeque::new(),
    }))
}

fn config_language(channel: &Option<ChannelRunConfig>) -> String {
    channel
        .as_ref()
        .map(|channel| channel.source_language.clone())
        .unwrap_or_default()
}

/// The real combined run: optional microphone and peer capture adapters,
/// independent self/peer pipelines, and the optional single scene tailer.
struct NativeCaptureRun {
    microphone: Option<Box<dyn MicrophonePort>>,
    peer: Option<Box<dyn PeerSource>>,
    self_pipeline: Option<SelfPipeline<Box<dyn FrameEngine + Send>, AsrHandle>>,
    peer_pipeline: Option<PeerPipeline<Box<dyn FrameEngine + Send>, AsrHandle>>,
    self_language: String,
    /// Recognized self utterances awaiting the worker's shared output owner.
    pending_self: Vec<SelfOutput>,
    scene: Option<Box<dyn ScenePort>>,
    stopped_chunks: VecDeque<AudioChunk>,
}

impl NativeCaptureRun {
    fn collect_self(
        &mut self,
        result: Result<Vec<UtteranceTranscript>, PipelineError>,
    ) -> Result<Vec<TranscriptEntry>, RunPipelineError> {
        let (items, failure) = match result {
            Ok(items) => (items, None),
            Err(PipelineError { error, completed }) => (completed, Some(error)),
        };
        let mut entries = Vec::with_capacity(items.len());
        for utterance in &items {
            self.pending_self
                .push(SelfOutput::from_utterance(utterance, &self.self_language));
            entries.push(self_transcript_entry(utterance));
        }
        match failure {
            Some(error) => Err(RunPipelineError {
                error,
                completed: entries,
            }),
            None => Ok(entries),
        }
    }
}

impl CaptureRun for NativeCaptureRun {
    fn poll(&mut self) -> CapturePoll {
        let mut poll = CapturePoll::default();
        if let Some(microphone) = &mut self.microphone {
            let mic = microphone.poll();
            if let Some(warning) = mic_loss_warning(mic.dropped_chunks, mic.stream_errors) {
                poll.warnings.push(warning);
            }
            poll.chunks.extend(mic.chunks);
            poll.self_failure = mic.self_failure;
        }
        if let Some(peer) = &mut self.peer {
            let peer_poll = peer.poll();
            poll.chunks.extend(peer_poll.chunks);
            poll.peer_end = peer_poll.run_end;
        }
        poll
    }

    fn push_chunk(&mut self, chunk: AudioChunk) -> Result<Vec<TranscriptEntry>, RunPipelineError> {
        match chunk.source {
            AudioSource::SelfSource => {
                let Some(pipeline) = &mut self.self_pipeline else {
                    return Err(RunPipelineError {
                        error: "microphone audio arrived while the self channel is disabled".into(),
                        completed: Vec::new(),
                    });
                };
                let result = pipeline.push_chunk(chunk);
                self.collect_self(result)
            }
            AudioSource::Peer => {
                let Some(pipeline) = &mut self.peer_pipeline else {
                    return Err(RunPipelineError {
                        error: "peer audio arrived while the peer channel is disabled".into(),
                        completed: Vec::new(),
                    });
                };
                pipeline
                    .push_chunk(chunk)
                    .map(|items| items.iter().map(peer_transcript_entry).collect())
                    .map_err(|error| RunPipelineError {
                        error: error.error,
                        completed: error.completed.iter().map(peer_transcript_entry).collect(),
                    })
            }
        }
    }

    fn stop(&mut self) -> CaptureStop {
        let mut stop = CaptureStop::default();
        if let Some(mut microphone) = self.microphone.take() {
            let outcome = microphone.stop();
            if let Some(warning) = outcome.pause_warning {
                stop.warnings.push(warning);
            }
            if let Some(warning) = mic_loss_warning(outcome.dropped_chunks, outcome.stream_errors) {
                stop.warnings.push(warning);
            }
            stop.self_failure = outcome.self_failure;
            self.stopped_chunks.extend(outcome.chunks);
        }
        if let Some(peer) = &mut self.peer {
            // Keep the stopped adapter alive until `take`: `PeerCaptureAdapter::stop`
            // drains the helper's stop-time tail into the adapter's own chunk
            // queue, so dropping it here would silently discard that audio.
            stop.peer_end = peer.stop();
        }
        stop
    }

    fn take(&mut self) -> Vec<AudioChunk> {
        let mut chunks: Vec<AudioChunk> = self.stopped_chunks.drain(..).collect();
        if let Some(peer) = &mut self.peer {
            chunks.extend(peer.take());
        }
        chunks
    }

    fn flush(&mut self) -> Result<Vec<TranscriptEntry>, RunPipelineError> {
        let mut completed = Vec::new();
        let mut failures = Vec::new();
        if let Some(pipeline) = &mut self.self_pipeline {
            let flushed = pipeline.flush();
            match self.collect_self(flushed) {
                Ok(items) => completed.extend(items),
                Err(error) => {
                    completed.extend(error.completed);
                    failures.push(format!("self pipeline: {}", error.error));
                }
            }
        }
        if let Some(pipeline) = &mut self.peer_pipeline {
            match pipeline.flush() {
                Ok(items) => completed.extend(items.iter().map(peer_transcript_entry)),
                Err(error) => {
                    completed.extend(error.completed.iter().map(peer_transcript_entry));
                    failures.push(format!("peer pipeline: {}", error.error));
                }
            }
        }
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(RunPipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    fn take_self_outputs(&mut self) -> Vec<SelfOutput> {
        std::mem::take(&mut self.pending_self)
    }

    fn set_self_typing_callback(&mut self, callback: Option<TypingCallback>) {
        if let Some(pipeline) = &mut self.self_pipeline {
            pipeline.set_translation_typing_callback(callback);
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut scene) = self.scene.take() {
            scene.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::application::{UiIntent, UiSession};
    use crate::artifact::ArtifactSpec;
    use crate::asr_runtime::{
        AsrArtifact, AsrArtifactCatalog, AsrEngineLoader, AsrRuntimeConfig, Engine,
    };
    use crate::paths::AppPaths;
    use crate::peer_capture::PeerPoll;
    use crate::peer_resolver::{PlatformSupport, ProcessSnapshot, ScriptedSnapshots};
    use crate::settings::SettingsStore;
    use crate::transcribe::TranscriptionReport;
    use crate::vad_runtime::{FrameEngine, VadError};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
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
        configs: Mutex<Vec<CaptureRunConfig>>,
        builds: AtomicUsize,
        polls: AtomicUsize,
        stopped: AtomicBool,
        shutdown: AtomicBool,
    }

    /// A scripted run: each poll pops one scripted [`CapturePoll`], then
    /// idles; every pushed chunk completes one transcript. `stop` moves the
    /// scripted stop-time tail into `take`.
    struct FakeRun {
        probe: Arc<Probe>,
        polls: VecDeque<CapturePoll>,
        stop_tail: VecDeque<AudioChunk>,
        next_utterance: u64,
    }

    impl FakeRun {
        fn new(probe: Arc<Probe>, polls: Vec<CapturePoll>) -> Self {
            Self {
                probe,
                polls: polls.into(),
                stop_tail: VecDeque::new(),
                next_utterance: 1,
            }
        }

        fn with_stop_tail(mut self, chunks: Vec<AudioChunk>) -> Self {
            self.stop_tail = chunks.into();
            self
        }
    }

    fn chunk(source: AudioSource, epoch: u64) -> AudioChunk {
        AudioChunk {
            source,
            capture_epoch: epoch,
            first_sample: 0,
            sample_rate: 48_000,
            discontinuity: false,
            samples: vec![0.5; 960],
        }
    }

    impl CaptureRun for FakeRun {
        fn poll(&mut self) -> CapturePoll {
            self.probe.polls.fetch_add(1, Ordering::SeqCst);
            self.polls.pop_front().unwrap_or_default()
        }

        fn push_chunk(
            &mut self,
            chunk: AudioChunk,
        ) -> Result<Vec<TranscriptEntry>, RunPipelineError> {
            let utterance_id = self.next_utterance;
            self.next_utterance += 1;
            Ok(vec![TranscriptEntry {
                source: chunk.source,
                text: format!(
                    "{:?}:{}:{}",
                    chunk.source,
                    utterance_id,
                    chunk.samples.len()
                ),
                translation: None,
                target_language: None,
                error: None,
            }])
        }

        fn stop(&mut self) -> CaptureStop {
            self.probe.stopped.store(true, Ordering::SeqCst);
            CaptureStop::default()
        }

        fn take(&mut self) -> Vec<AudioChunk> {
            self.stop_tail.drain(..).collect()
        }

        fn flush(&mut self) -> Result<Vec<TranscriptEntry>, RunPipelineError> {
            Ok(Vec::new())
        }

        fn shutdown(&mut self) {
            self.probe.shutdown.store(true, Ordering::SeqCst);
        }
    }

    /// A factory that builds one [`FakeRun`] per start and records configs.
    fn fake_factory(probe: Arc<Probe>, polls: Vec<CapturePoll>) -> CaptureRunFactory {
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

    fn self_session(label: &str) -> (TestDirectory, UiSession) {
        let directory = TestDirectory::new(label);
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        let mut session = UiSession::new(store);
        session.apply(UiIntent::SetPeerEnabled(false));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        (directory, session)
    }

    #[test]
    fn start_runs_the_peer_path_and_stop_tears_it_down() {
        let (_directory, mut session) = peer_session("lifecycle");
        let probe = Arc::new(Probe::default());
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![CapturePoll {
                chunks: vec![chunk(AudioSource::Peer, 1)],
                ..CapturePoll::default()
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
        assert_eq!(configs[0].self_channel, None);
        let peer = configs[0].peer_channel.as_ref().unwrap();
        assert_eq!(peer.source_language, "ko");
        assert_eq!(peer.translation_target, None);
        drop(configs);

        // The scripted chunk became a published peer transcript.
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            !snapshot.transcripts.is_empty()
        }));
        let transcripts = &session.snapshot().transcripts;
        assert_eq!(transcripts.len(), 1);
        assert_eq!(transcripts[0].source, AudioSource::Peer);
        assert_eq!(transcripts[0].text, "Peer:1:960");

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
    fn self_only_start_runs_the_microphone_path_and_publishes_self_transcripts() {
        let (_directory, mut session) = self_session("self-lifecycle");
        let probe = Arc::new(Probe::default());
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![CapturePoll {
                chunks: vec![chunk(AudioSource::SelfSource, 1)],
                ..CapturePoll::default()
            }],
        );
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        let configs = probe.configs.lock().unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].peer_channel, None);
        assert_eq!(
            configs[0].self_channel.as_ref().unwrap().source_language,
            "en"
        );
        drop(configs);

        assert!(pump_until(&mut session, &mut client, |snapshot| {
            !snapshot.transcripts.is_empty()
        }));
        let transcripts = &session.snapshot().transcripts;
        assert_eq!(transcripts.len(), 1);
        assert_eq!(transcripts[0].source, AudioSource::SelfSource);
        assert_eq!(transcripts[0].text, "SelfSource:1:960");

        session.apply(UiIntent::Stop);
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
            snapshot.pipeline == PipelineState::Running && wakes.load(Ordering::SeqCst) >= 1
        }));
        let after_start = wakes.load(Ordering::SeqCst);
        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
                && wakes.load(Ordering::SeqCst) > after_start
        }));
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
                CapturePoll {
                    chunks: vec![chunk(AudioSource::Peer, 1)],
                    ..CapturePoll::default()
                },
                CapturePoll {
                    chunks: Vec::new(),
                    peer_end: Some(PeerRunEnd::SourceFailure {
                        instance_id: "100:5".to_owned(),
                        reason: "wasapi glitch".to_owned(),
                    }),
                    ..CapturePoll::default()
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
        let factory: CaptureRunFactory = {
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
        let snapshot = session.snapshot();
        assert!(snapshot.transcripts.is_empty());
        assert!(
            snapshot
                .errors
                .iter()
                .any(|error| error.message.contains("could not be prepared"))
        );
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
        drop(client);
        drop(runtime);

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
            configs[0].peer_channel.as_ref().unwrap().translation_target,
            Some("en".to_owned())
        );
        assert_eq!(configs[0].self_channel, None);
        drop(configs);
        drop(runtime);
    }

    #[test]
    fn a_stop_applied_before_the_start_reaches_the_worker_completes() {
        let (_directory, mut session) = peer_session("stop-before-start");
        let probe = Arc::new(Probe::default());
        let (runtime, mut client) =
            CaptureRuntime::new(fake_factory(Arc::clone(&probe), vec![])).unwrap();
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
        entered: AtomicBool,
        released: AtomicBool,
    }

    impl Gate {
        fn wait(&self) {
            self.entered.store(true, Ordering::SeqCst);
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
            entered: AtomicBool::new(false),
            released: AtomicBool::new(false),
        });
        let factory: CaptureRunFactory = {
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
        pump(&mut session, &mut client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while probe.builds.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the build never started");
            thread::sleep(Duration::from_millis(1));
        }
        session.apply(UiIntent::Stop);
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopping);
        pump(&mut session, &mut client);
        gate.release();
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        assert!(probe.stopped.load(Ordering::SeqCst));
        assert!(probe.shutdown.load(Ordering::SeqCst));
        drop(runtime);
    }

    #[test]
    fn a_panicking_worker_marks_the_client_gone_and_drops_cleanly() {
        let (_directory, mut session) = peer_session("worker-panic");
        let factory: CaptureRunFactory = Box::new(|_config| panic!("synthetic factory panic"));
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();
        session.apply(UiIntent::Start);
        pump(&mut session, &mut client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !client.worker_gone() {
            assert!(
                Instant::now() < deadline,
                "the panicking worker never exited"
            );
            thread::sleep(Duration::from_millis(2));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(runtime);
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn dropping_the_runtime_is_bounded_even_when_the_ui_stopped_draining() {
        let (_directory, mut session) = peer_session("bounded-teardown");
        let probe = Arc::new(Probe::default());
        let chunks = (0..100).map(|_| chunk(AudioSource::Peer, 1)).collect();
        let factory = fake_factory(
            Arc::clone(&probe),
            vec![CapturePoll {
                chunks,
                ..CapturePoll::default()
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
        pump(&mut session, &mut client);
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

    // --- Native combined-run integration with hardware-free ports ---

    struct ScriptedVadEngine {
        frame_samples: usize,
        probabilities: VecDeque<f32>,
        scored: Arc<AtomicUsize>,
    }

    impl FrameEngine for ScriptedVadEngine {
        fn frame_samples(&self) -> usize {
            self.frame_samples
        }

        fn score_frame(&mut self, _frame: &[f32]) -> Result<f32, VadError> {
            self.scored.fetch_add(1, Ordering::SeqCst);
            Ok(self.probabilities.pop_front().unwrap_or(0.99))
        }

        fn reset(&mut self) {}
    }

    #[derive(Clone)]
    struct FakeVadOpener {
        self_opened: Arc<AtomicUsize>,
        peer_opened: Arc<AtomicUsize>,
        self_scored: Arc<AtomicUsize>,
        peer_scored: Arc<AtomicUsize>,
        fail: bool,
    }

    impl FakeVadOpener {
        fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let self_opened = Arc::new(AtomicUsize::new(0));
            let peer_opened = Arc::new(AtomicUsize::new(0));
            let self_scored = Arc::new(AtomicUsize::new(0));
            let peer_scored = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    self_opened: Arc::clone(&self_opened),
                    peer_opened: Arc::clone(&peer_opened),
                    self_scored: Arc::clone(&self_scored),
                    peer_scored: Arc::clone(&peer_scored),
                    fail: false,
                },
                self_opened,
                peer_opened,
            )
        }
    }

    impl VadOpener for FakeVadOpener {
        fn open(
            &self,
            source: AudioSource,
        ) -> Result<VadGating<Box<dyn FrameEngine + Send>>, String> {
            if self.fail {
                return Err("scripted VAD session failure".to_owned());
            }
            let (opened, scored) = match source {
                AudioSource::SelfSource => (&self.self_opened, Arc::clone(&self.self_scored)),
                AudioSource::Peer => (&self.peer_opened, Arc::clone(&self.peer_scored)),
            };
            opened.fetch_add(1, Ordering::SeqCst);
            let config = match source {
                AudioSource::SelfSource => VadGatingConfig::self_capture(1),
                AudioSource::Peer => VadGatingConfig::peer_capture(),
            };
            VadGating::new(
                Box::new(ScriptedVadEngine {
                    frame_samples: 512,
                    probabilities: match source {
                        // Speech onset followed by silence so self hangover seals.
                        AudioSource::SelfSource => VecDeque::from([0.99, 0.0]),
                        AudioSource::Peer => VecDeque::new(),
                    },
                    scored,
                }),
                config,
            )
        }
    }

    #[derive(Default)]
    struct FakeSourceState {
        mic_opens: usize,
        peer_starts: usize,
        mic_stops: usize,
        peer_stops: usize,
        mic_poll_chunks: VecDeque<Vec<AudioChunk>>,
        mic_failures: VecDeque<Option<String>>,
        mic_gate: Option<Arc<Gate>>,
        mic_stop_tail: Vec<AudioChunk>,
        mic_stop_failure: Option<String>,
        peer_polls: VecDeque<PeerPoll>,
        peer_take: Vec<AudioChunk>,
        scene_starts: usize,
        scene_shutdowns: usize,
        order: Vec<&'static str>,
    }

    struct FakeMic {
        state: Arc<Mutex<FakeSourceState>>,
        polls: VecDeque<Vec<AudioChunk>>,
        failures: VecDeque<Option<String>>,
        gate: Option<Arc<Gate>>,
        stop_tail: Vec<AudioChunk>,
        stop_failure: Option<String>,
    }

    impl MicrophonePort for FakeMic {
        fn poll(&mut self) -> MicPoll {
            if let Some(gate) = self.gate.take() {
                gate.wait();
            }
            let chunks = self.polls.pop_front().unwrap_or_default();
            let self_failure = self.failures.pop_front().flatten();
            MicPoll {
                chunks,
                self_failure,
                ..MicPoll::default()
            }
        }

        fn stop(&mut self) -> MicStop {
            let mut state = lock(&self.state);
            state.mic_stops += 1;
            state.order.push("mic-stop");
            MicStop {
                chunks: std::mem::take(&mut self.stop_tail),
                self_failure: self.stop_failure.take(),
                ..MicStop::default()
            }
        }
    }

    struct FakePeer {
        state: Arc<Mutex<FakeSourceState>>,
        polls: VecDeque<PeerPoll>,
        tail: Vec<AudioChunk>,
    }

    impl PeerSource for FakePeer {
        fn poll(&mut self) -> PeerPoll {
            self.polls.pop_front().unwrap_or(PeerPoll {
                chunks: Vec::new(),
                run_end: None,
            })
        }

        fn stop(&mut self) -> Option<PeerRunEnd> {
            let mut state = lock(&self.state);
            state.peer_stops += 1;
            state.order.push("peer-stop");
            None
        }

        fn take(&mut self) -> Vec<AudioChunk> {
            std::mem::take(&mut self.tail)
        }
    }

    struct FakeScene {
        state: Arc<Mutex<FakeSourceState>>,
        scene: Arc<dyn SceneSnapshotProvider>,
    }

    impl ScenePort for FakeScene {
        fn provider(&self) -> Arc<dyn SceneSnapshotProvider> {
            Arc::clone(&self.scene)
        }

        fn shutdown(&mut self) {
            lock(&self.state).scene_shutdowns += 1;
        }
    }

    struct TestHarness {
        directory: TestDirectory,
        paths: AppPaths,
        state: Arc<Mutex<FakeSourceState>>,
        load_vad_calls: Arc<AtomicUsize>,
        loader_calls: Arc<AtomicUsize>,
    }

    impl TestHarness {
        fn new(label: &str, artifacts: &[(&str, &[u8])]) -> (Self, Arc<AsrRuntimes>) {
            Self::with_runtimes(label, artifacts, 2)
        }

        fn with_runtimes(
            label: &str,
            artifacts: &[(&str, &[u8])],
            max_runtimes: usize,
        ) -> (Self, Arc<AsrRuntimes>) {
            let directory = TestDirectory::new(label);
            let paths = AppPaths::under_root(directory.path().join("var"));
            let mut resolved = HashMap::new();
            for (id, contents) in artifacts {
                let file = directory.path().join(format!("{id}.gguf"));
                std::fs::write(&file, contents).unwrap();
                resolved.insert(
                    (*id).to_owned(),
                    AsrArtifact {
                        path: file,
                        spec: ArtifactSpec {
                            bytes: contents.len() as u64,
                            sha256: format!("{:x}", Sha256::digest(contents)),
                        },
                    },
                );
            }
            let catalog = Arc::new(MapCatalog(resolved));
            let loader_calls = Arc::new(AtomicUsize::new(0));
            let loader = Arc::new(EchoLoader {
                calls: Arc::clone(&loader_calls),
            });
            let runtimes = Arc::new(
                AsrRuntimes::new(
                    catalog,
                    loader,
                    AsrRuntimeConfig {
                        max_runtimes,
                        ..AsrRuntimeConfig::default()
                    },
                )
                .unwrap(),
            );
            (
                Self {
                    directory,
                    paths,
                    state: Arc::new(Mutex::new(FakeSourceState::default())),
                    load_vad_calls: Arc::new(AtomicUsize::new(0)),
                    loader_calls,
                },
                runtimes,
            )
        }

        fn adapters(&self, fail_mic: bool, fail_peer: bool, fail_vad: bool) -> CaptureAdapters {
            let (vad, _, _) = FakeVadOpener::new();
            let load_vad_calls = Arc::clone(&self.load_vad_calls);
            let load_vad = Box::new(move |_key: &ModelKey| {
                load_vad_calls.fetch_add(1, Ordering::SeqCst);
                if fail_vad {
                    return Err("scripted VAD load failure".to_owned());
                }
                Ok(Box::new(vad.clone()) as Box<dyn VadOpener>)
            });
            let mic_state = Arc::clone(&self.state);
            let mic_tail = lock(&self.state).mic_stop_tail.clone();
            let open_microphone = Box::new(move || {
                if fail_mic {
                    return Err(
                        "microphone capture could not start: no default input device".into(),
                    );
                }
                let mut state = lock(&mic_state);
                state.mic_opens += 1;
                state.order.push("mic-open");
                let polls = std::mem::take(&mut state.mic_poll_chunks);
                let failures = std::mem::take(&mut state.mic_failures);
                let gate = state.mic_gate.take();
                let stop_failure = state.mic_stop_failure.take();
                Ok(Box::new(FakeMic {
                    state: Arc::clone(&mic_state),
                    polls,
                    failures,
                    gate,
                    stop_tail: mic_tail.clone(),
                    stop_failure,
                }) as Box<dyn MicrophonePort>)
            });
            let peer_state = Arc::clone(&self.state);
            let open_peer = Box::new(move || {
                if fail_peer {
                    return Err("VRChat process was not found".to_owned());
                }
                let mut state = lock(&peer_state);
                state.peer_starts += 1;
                state.order.push("peer-start");
                let polls = std::mem::take(&mut state.peer_polls);
                let tail = std::mem::take(&mut state.peer_take);
                Ok(Box::new(FakePeer {
                    state: Arc::clone(&peer_state),
                    polls,
                    tail,
                }) as Box<dyn PeerSource>)
            });
            let scene_state = Arc::clone(&self.state);
            let start_scene = Box::new(move || {
                lock(&scene_state).scene_starts += 1;
                Some(Box::new(FakeScene {
                    state: Arc::clone(&scene_state),
                    scene: Arc::new(crate::scene::SceneSnapshot::UNAVAILABLE),
                }) as Box<dyn ScenePort>)
            });
            CaptureAdapters {
                open_microphone,
                start_peer: open_peer,
                load_vad,
                start_scene,
            }
        }

        fn copy_prompts(&self) {
            fn copy_dir(source: &Path, target: &Path) {
                std::fs::create_dir_all(target).unwrap();
                for entry in std::fs::read_dir(source).unwrap() {
                    let entry = entry.unwrap();
                    let destination = target.join(entry.file_name());
                    if entry.path().is_dir() {
                        copy_dir(&entry.path(), &destination);
                    } else {
                        std::fs::copy(entry.path(), destination).unwrap();
                    }
                }
            }
            copy_dir(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("assets")
                    .join("prompts"),
                &self.paths.prompts_dir,
            );
        }
    }

    struct MapCatalog(HashMap<String, AsrArtifact>);

    impl AsrArtifactCatalog for MapCatalog {
        fn resolve(&self, artifact: &str) -> Result<AsrArtifact, String> {
            self.0
                .get(artifact)
                .cloned()
                .ok_or_else(|| format!("unknown ASR model artifact: {artifact}"))
        }
    }

    struct EchoLoader {
        calls: Arc<AtomicUsize>,
    }

    struct EchoEngine;

    impl crate::self_pipeline::SpeechTranscriber for EchoEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &transcribe_cpp::CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.to_owned()),
                audio_seconds: samples.len() as f64 / 16_000.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    impl AsrEngineLoader for EchoLoader {
        fn load(&self, _path: &Path, _backend: &BackendSelection) -> Result<Engine, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(EchoEngine))
        }
    }

    fn channel_config(
        language: &str,
        model: Option<&str>,
        target: Option<&str>,
    ) -> ChannelRunConfig {
        ChannelRunConfig {
            source_language: language.to_owned(),
            model: model.map(str::to_owned),
            backend: BackendSelection::Cpu,
            vad_model: None,
            vad_backend: BackendSelection::Cpu,
            translation_target: target.map(str::to_owned),
        }
    }

    fn sixteen_khz(source: AudioSource, epoch: u64, frames: usize) -> AudioChunk {
        AudioChunk {
            source,
            capture_epoch: epoch,
            first_sample: 0,
            sample_rate: 16_000,
            discontinuity: false,
            samples: vec![0.5; frames * 512],
        }
    }

    #[test]
    fn native_self_only_prepares_models_before_opening_mic_and_never_starts_peer() {
        let (harness, runtimes) = TestHarness::new("native-self", &[(DEFAULT_ASR_MODEL, b"asr")]);
        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: None,
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        {
            let state = lock(&harness.state);
            assert_eq!(state.mic_opens, 1);
            assert_eq!(state.peer_starts, 0);
            assert_eq!(state.scene_starts, 0);
        }
        let poll = run.poll();
        assert_eq!(poll.chunks.len(), 1);
        let completed = run
            .push_chunk(poll.chunks.into_iter().next().unwrap())
            .unwrap();
        assert_eq!(completed.len(), 1, "self hangover seals after two frames");
        assert_eq!(completed[0].source, AudioSource::SelfSource);
        assert_eq!(completed[0].text, "en:1024");
        let _ = run.stop();
        assert!(run.take().is_empty());
        assert!(run.flush().unwrap().is_empty());
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_simultaneous_self_and_peer_share_equal_asr_and_use_independent_vad() {
        let (harness, runtimes) =
            TestHarness::new("native-both", &[(DEFAULT_ASR_MODEL, b"shared-asr")]);
        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        {
            let state = lock(&harness.state);
            assert_eq!(state.mic_opens, 1);
            assert_eq!(state.peer_starts, 1);
        }
        let poll = run.poll();
        assert_eq!(poll.chunks.len(), 2);
        let mut transcripts = Vec::new();
        for chunk in poll.chunks {
            transcripts.extend(run.push_chunk(chunk).unwrap());
        }
        assert_eq!(
            transcripts.len(),
            1,
            "self seals on hangover, peer stays open"
        );
        assert_eq!(transcripts[0].source, AudioSource::SelfSource);
        assert_eq!(transcripts[0].text, "en:1024");
        assert_eq!(
            harness.loader_calls.load(Ordering::SeqCst),
            1,
            "equal ModelKeys share one loaded ASR owner"
        );
        assert_eq!(harness.load_vad_calls.load(Ordering::SeqCst), 1);

        let _ = run.stop();
        let flushed = run.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].source, AudioSource::Peer);
        assert_eq!(flushed[0].text, "ko:1536");
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_peer_only_never_opens_a_microphone() {
        let (harness, runtimes) = TestHarness::new("native-peer", &[(DEFAULT_ASR_MODEL, b"asr")]);
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: None,
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        {
            let state = lock(&harness.state);
            assert_eq!(state.mic_opens, 0);
            assert_eq!(state.peer_starts, 1);
        }
        let _ = run.stop();
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_preparation_or_admission_failure_starts_no_capture() {
        let (harness, runtimes) = TestHarness::with_runtimes(
            "native-admission",
            &[
                (DEFAULT_ASR_MODEL, b"model-one"),
                ("second-asr", b"model-two"),
            ],
            1,
        );
        // Different keys with max_runtimes = 1: the second key is rejected.
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", Some("second-asr"), None)),
        };
        let error = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .err()
        .unwrap();
        assert!(error.contains("peer ASR model could not be prepared"));
        assert_eq!(harness.load_vad_calls.load(Ordering::SeqCst), 0);
        assert_eq!(lock(&harness.state).peer_starts, 0);
        assert_eq!(lock(&harness.state).mic_opens, 0);

        // Unknown self model also fails before VAD or capture.
        let (harness2, runtimes2) =
            TestHarness::new("native-missing", &[(DEFAULT_ASR_MODEL, b"model-one")]);
        let mut adapters2 = harness2.adapters(false, false, false);
        let config2 = CaptureRunConfig {
            self_channel: Some(channel_config("en", Some("missing"), None)),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        assert!(
            build_native_run_with(
                &harness2.paths,
                &runtimes2,
                &TranslationHistory::new(),
                &config2,
                &mut adapters2,
            )
            .is_err()
        );
        assert_eq!(harness2.load_vad_calls.load(Ordering::SeqCst), 0);
        assert_eq!(lock(&harness2.state).peer_starts, 0);
        assert_eq!(lock(&harness2.state).mic_opens, 0);

        // VAD load failure after ASR acquisition still starts no capture.
        let mut adapters3 = harness2.adapters(false, false, true);
        let config3 = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: None,
        };
        assert!(
            build_native_run_with(
                &harness2.paths,
                &runtimes2,
                &TranslationHistory::new(),
                &config3,
                &mut adapters3,
            )
            .is_err()
        );
        assert_eq!(lock(&harness2.state).mic_opens, 0);
        assert_eq!(lock(&harness2.state).peer_starts, 0);
        runtimes.shutdown(Duration::from_secs(1));
        runtimes2.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_source_start_failure_rolls_back_the_other_source() {
        let (harness, runtimes) =
            TestHarness::new("native-rollback", &[(DEFAULT_ASR_MODEL, b"asr")]);
        let mut adapters = harness.adapters(true, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let error = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .err()
        .unwrap();
        assert!(error.contains("microphone capture could not start"));
        {
            let state = lock(&harness.state);
            assert_eq!(state.peer_starts, 1);
            assert_eq!(state.peer_stops, 1, "the started peer helper was stopped");
            assert_eq!(state.mic_opens, 0);
        }

        let mut adapters = harness.adapters(false, true, false);
        let error = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .err()
        .unwrap();
        assert!(error.contains("VRChat process was not found"));
        assert_eq!(lock(&harness.state).mic_opens, 0);
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn stop_drains_the_microphone_tail_before_flushing_and_stopped() {
        let (_directory, mut session) = self_session("stop-tail");
        let probe = Arc::new(Probe::default());
        let factory: CaptureRunFactory = {
            let probe = Arc::clone(&probe);
            Box::new(move |_config| {
                Ok(Box::new(
                    FakeRun::new(Arc::clone(&probe), vec![])
                        .with_stop_tail(vec![chunk(AudioSource::SelfSource, 1)]),
                ))
            })
        };
        let (runtime, mut client) = CaptureRuntime::new(factory).unwrap();
        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.transcripts.len(), 1);
        assert_eq!(snapshot.transcripts[0].source, AudioSource::SelfSource);
        assert!(probe.stopped.load(Ordering::SeqCst));
        assert!(probe.shutdown.load(Ordering::SeqCst));
        drop(runtime);
    }

    struct RecordedRequest {
        body: serde_json::Value,
    }

    struct FakeProvider {
        url: String,
        records: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: thread::JoinHandle<()>,
    }

    impl FakeProvider {
        fn start(responses: Vec<String>) -> Self {
            Self::start_with_delay(responses, Duration::ZERO)
        }

        fn start_with_delay(responses: Vec<String>, delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let records = Arc::new(Mutex::new(Vec::new()));
            let server_records = Arc::clone(&records);
            let handle = thread::spawn(move || {
                for body in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = read_request(&mut stream);
                    server_records.lock().unwrap().push(request);
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                url: format!("http://{address}"),
                records,
                handle,
            }
        }

        fn finish(self) -> Vec<RecordedRequest> {
            self.handle.join().unwrap();
            std::mem::take(&mut *self.records.lock().unwrap())
        }
    }

    fn read_request(stream: &mut TcpStream) -> RecordedRequest {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0);
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(position) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let content_length = headers
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0);
            bytes.extend_from_slice(&buffer[..read]);
        }
        let body = serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap();
        RecordedRequest { body }
    }

    #[test]
    fn native_translation_maps_per_channel_languages_and_shares_one_provider_and_history() {
        let (harness, runtimes) =
            TestHarness::new("native-translate", &[(DEFAULT_ASR_MODEL, b"asr")]);
        harness.copy_prompts();
        let ok = |text: &str| {
            format!(
                "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                serde_json::to_string(text).unwrap()
            )
        };
        let provider = FakeProvider::start(vec![ok("translated self"), ok("translated peer")]);
        std::fs::create_dir_all(harness.paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &harness.paths.settings_file,
            serde_json::to_vec(&serde_json::json!({
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": provider.url,
                            "model": "test-translator",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &harness.paths.secrets_file,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "values": { "translation_primary": "test-secret" }
            }))
            .unwrap(),
        )
        .unwrap();

        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("ko", None, Some("en"))),
            peer_channel: Some(channel_config("ja", None, Some("ru"))),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        let poll = run.poll();
        let mut entries = Vec::new();
        for chunk in poll.chunks {
            entries.extend(run.push_chunk(chunk).unwrap());
        }
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, AudioSource::SelfSource);
        assert_eq!(entries[0].translation.as_deref(), Some("translated self"));
        assert_eq!(entries[0].target_language.as_deref(), Some("English"));

        let _ = run.stop();
        entries.extend(run.flush().unwrap());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].source, AudioSource::Peer);
        assert_eq!(entries[1].translation.as_deref(), Some("translated peer"));
        assert_eq!(entries[1].target_language.as_deref(), Some("Russian"));
        run.shutdown();
        assert_eq!(lock(&harness.state).scene_starts, 1);
        assert_eq!(lock(&harness.state).scene_shutdowns, 1);

        let requests = provider.finish();
        assert_eq!(requests.len(), 2, "one shared provider served both stages");
        let self_system = requests[0].body["messages"][0]["content"].as_str().unwrap();
        assert!(self_system.contains("Source: Korean"));
        assert!(self_system.contains("Target: English"));
        assert!(self_system.contains("Channel: self"));
        let peer_system = requests[1].body["messages"][0]["content"].as_str().unwrap();
        assert!(peer_system.contains("Source: Japanese"));
        assert!(peer_system.contains("Target: Russian"));
        assert!(peer_system.contains("Channel: peer"));
        assert!(
            requests[1].body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("- [self] \"ko:1024\"")
        );
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn translation_disabled_builds_no_scene_tailer_even_with_translation_config() {
        let (harness, runtimes) =
            TestHarness::new("native-no-translate", &[(DEFAULT_ASR_MODEL, b"asr")]);
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        assert_eq!(lock(&harness.state).scene_starts, 0);
        let _ = run.stop();
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_different_asr_keys_admit_two_owners() {
        let (harness, runtimes) = TestHarness::new(
            "native-two-owners",
            &[
                (DEFAULT_ASR_MODEL, b"model-one"),
                ("second-asr", b"model-two"),
            ],
        );
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", Some("second-asr"), None)),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        assert_eq!(harness.loader_calls.load(Ordering::SeqCst), 2);
        let _ = run.stop();
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn combined_worker_run_publishes_self_and_peer_from_one_lifecycle() {
        let directory = TestDirectory::new("combined-worker");
        let store = SettingsStore::load(&directory.path().join("settings.json"));
        let mut session = UiSession::new(store);
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        let (harness, runtimes) =
            TestHarness::new("combined-worker-hw", &[(DEFAULT_ASR_MODEL, b"shared")]);
        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let mut adapters = harness.adapters(false, false, false);
        let paths = AppPaths::under_root(harness.directory.path().join("var"));
        let history = TranslationHistory::new();
        let (runtime, mut client) = CaptureRuntime::new(Box::new(move |config| {
            build_native_run_with(&paths, &runtimes, &history, config, &mut adapters)
        }))
        .unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
                && snapshot.transcripts.len() == 1
                && snapshot.transcripts[0].source == AudioSource::SelfSource
        }));
        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.transcripts.len(), 2);
        assert_eq!(snapshot.transcripts[0].text, "en:1024");
        assert_eq!(snapshot.transcripts[1].source, AudioSource::Peer);
        assert_eq!(snapshot.transcripts[1].text, "ko:1536");
        assert_eq!(lock(&harness.state).mic_stops, 1);
        assert_eq!(lock(&harness.state).peer_stops, 1);
        drop(runtime);
    }

    #[test]
    fn scripted_snapshots_port_remains_compatible_with_peer_source() {
        let snapshots = ScriptedSnapshots::new(vec![vec![ProcessSnapshot::current_user(
            100,
            None,
            r"C:\Games\VRChat\VRChat.exe",
            5,
        )]]);
        let resolver = PeerResolver::new(snapshots, PlatformSupport::Supported);
        let factory = crate::peer_capture::ScriptedHelperFactory::new(vec![Ok(
            crate::peer_capture::ScriptedStart::new(crate::peer_capture::ScriptedHelper::new(
                vec![],
            )),
        )]);
        let mut adapter = PeerCaptureAdapter::new(resolver, factory);
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let mut source: Box<dyn PeerSource> = Box::new(adapter);
        assert!(source.poll().chunks.is_empty());
        assert_eq!(source.stop(), None);
    }

    #[test]
    fn microphone_epochs_advance_monotonically_from_one_per_factory() {
        let mut epochs = MicEpochs::new();
        assert_eq!(epochs.next(), 1);
        assert_eq!(epochs.next(), 2);
        assert_eq!(epochs.next(), 3);
    }

    /// Helper whose audio arrives only after `stop()` is called: the real
    /// `PeerCaptureAdapter` stop-drain contract. Nothing is pollable while
    /// the run is active; `stop` releases the buffered PCM tail.
    struct StopTailHelper {
        stopped: bool,
        tail: VecDeque<crate::peer_capture::PeerHelperEvent>,
        stopped_flag: Arc<AtomicBool>,
    }

    impl crate::peer_capture::PeerCaptureHelper for StopTailHelper {
        fn poll_event(&mut self) -> Option<crate::peer_capture::PeerHelperEvent> {
            if self.stopped {
                self.tail.pop_front()
            } else {
                None
            }
        }

        fn stop(&mut self) {
            self.stopped = true;
            self.stopped_flag.store(true, Ordering::SeqCst);
        }
    }

    struct StopTailFactory {
        tail_samples: Vec<f32>,
        stopped_flag: Arc<AtomicBool>,
    }

    impl PeerCaptureHelperFactory for StopTailFactory {
        fn start(
            &mut self,
            _identity: &crate::peer_resolver::ResolvedPeerIdentity,
        ) -> Result<
            crate::peer_capture::StartedPeerCapture,
            crate::peer_capture::PeerCaptureStartError,
        > {
            let data = self
                .tail_samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect();
            Ok(crate::peer_capture::StartedPeerCapture {
                helper: Box::new(StopTailHelper {
                    stopped: false,
                    tail: VecDeque::from([crate::peer_capture::PeerHelperEvent::Frame(
                        crate::peer_capture::PeerFrame { data },
                    )]),
                    stopped_flag: Arc::clone(&self.stopped_flag),
                }),
                format: crate::peer_capture::PeerStreamFormat::PREFERRED,
                process_specific: true,
            })
        }
    }

    /// 4,608 mono samples at 48 kHz = 1,536 at 16 kHz = three peer onset
    /// frames, enough for the peer three-frame start commit.
    fn stop_tail_adapter(stopped_flag: Arc<AtomicBool>) -> Box<dyn PeerSource> {
        let mono: Vec<f32> = (0..4_608).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let mut interleaved = Vec::with_capacity(mono.len() * 2);
        for sample in mono {
            interleaved.extend([sample, sample]);
        }
        let snapshots = ScriptedSnapshots::new(vec![vec![ProcessSnapshot::current_user(
            100,
            None,
            r"C:\Games\VRChat\VRChat.exe",
            5,
        )]]);
        let resolver = PeerResolver::new(snapshots, PlatformSupport::Supported);
        let factory = StopTailFactory {
            tail_samples: interleaved,
            stopped_flag,
        };
        let mut adapter = PeerCaptureAdapter::new(resolver, factory);
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        Box::new(adapter)
    }

    #[test]
    fn native_peer_stop_tail_survives_stop_and_take_before_flush() {
        let (harness, runtimes) =
            TestHarness::new("native-peer-stop-tail", &[(DEFAULT_ASR_MODEL, b"asr")]);
        let stopped_flag = Arc::new(AtomicBool::new(false));
        let flag_for_factory = Arc::clone(&stopped_flag);
        let mut adapters = harness.adapters(false, false, false);
        adapters.start_peer =
            Box::new(move || Ok(stop_tail_adapter(Arc::clone(&flag_for_factory))));
        let config = CaptureRunConfig {
            self_channel: None,
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();

        // Active polls see nothing: the helper holds its audio until stopped.
        assert!(run.poll().chunks.is_empty());
        assert!(!stopped_flag.load(Ordering::SeqCst));
        let stop = run.stop();
        assert!(stop.peer_end.is_none());
        assert!(stopped_flag.load(Ordering::SeqCst));

        // take() must still reach the stopped PeerCaptureAdapter's queue.
        let tail = run.take();
        assert_eq!(tail.len(), 1, "the peer stop-time tail was not dropped");
        assert_eq!(tail[0].source, AudioSource::Peer);
        assert!(
            tail[0].discontinuity,
            "first chunk of the peer run resets state"
        );
        assert_eq!(tail[0].samples.len(), 4_608);
        for chunk in tail {
            assert!(run.push_chunk(chunk).unwrap().is_empty());
        }
        let flushed = run.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].source, AudioSource::Peer);
        assert_eq!(flushed[0].text, "ko:1536");
        run.shutdown();
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn worker_stop_publishes_peer_stop_tail_before_stopped() {
        let (_directory, mut session) = peer_session("worker-peer-stop-tail");
        let (harness, runtimes) =
            TestHarness::new("worker-peer-stop-tail-hw", &[(DEFAULT_ASR_MODEL, b"asr")]);
        let stopped_flag = Arc::new(AtomicBool::new(false));
        let flag_for_factory = Arc::clone(&stopped_flag);
        let mut adapters = harness.adapters(false, false, false);
        adapters.start_peer =
            Box::new(move || Ok(stop_tail_adapter(Arc::clone(&flag_for_factory))));
        let paths = AppPaths::under_root(harness.directory.path().join("var"));
        let history = TranslationHistory::new();
        let worker_runtimes = Arc::clone(&runtimes);
        let (runtime, mut client) = CaptureRuntime::new(Box::new(move |config| {
            build_native_run_with(&paths, &worker_runtimes, &history, config, &mut adapters)
        }))
        .unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));
        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped
        }));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.transcripts.len(), 1);
        assert_eq!(snapshot.transcripts[0].source, AudioSource::Peer);
        assert_eq!(snapshot.transcripts[0].text, "ko:1536");
        assert!(stopped_flag.load(Ordering::SeqCst));
        drop(runtime);
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn self_only_fatal_device_loss_drains_chunks_and_fails_instead_of_running_forever() {
        let (_directory, mut session) = self_session("self-device-loss");
        let (harness, runtimes) =
            TestHarness::new("self-device-loss-hw", &[(DEFAULT_ASR_MODEL, b"asr")]);
        {
            let mut state = lock(&harness.state);
            state.mic_poll_chunks = vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
            state.mic_failures = VecDeque::from([
                None,
                Some(
                    "microphone capture failed: the default microphone is no longer available"
                        .to_owned(),
                ),
            ]);
        }
        let mut adapters = harness.adapters(false, false, false);
        let paths = AppPaths::under_root(harness.directory.path().join("var"));
        let history = TranslationHistory::new();
        let worker_runtimes = Arc::clone(&runtimes);
        let (runtime, mut client) = CaptureRuntime::new(Box::new(move |config| {
            build_native_run_with(&paths, &worker_runtimes, &history, config, &mut adapters)
        }))
        .unwrap();

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Failed
        }));
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.transcripts.len(),
            1,
            "chunks drained before the failure were processed"
        );
        assert_eq!(snapshot.transcripts[0].source, AudioSource::SelfSource);
        assert_eq!(snapshot.transcripts[0].text, "en:1024");
        assert!(snapshot.errors.iter().any(|error| {
            error
                .message
                .contains("the default microphone is no longer available")
        }));
        assert_eq!(lock(&harness.state).mic_stops, 1);
        assert!(
            !snapshot
                .logs
                .iter()
                .any(|log| log.message.contains("could not pause microphone capture")),
            "no misleading pause warning after a fatal stream error"
        );
        drop(runtime);
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn requested_stop_settles_stopped_when_fatal_error_arrives_during_teardown() {
        for fail_in_stop in [false, true] {
            let label = if fail_in_stop {
                "stop-race-in-stop"
            } else {
                "stop-race-in-poll"
            };
            let (_directory, mut session) = self_session(label);
            let (harness, runtimes) = TestHarness::new(label, &[(DEFAULT_ASR_MODEL, b"asr")]);
            let reason =
                "microphone capture failed: the microphone stream configuration changed and capture cannot continue"
                    .to_owned();
            let gate = Arc::new(Gate {
                entered: AtomicBool::new(false),
                released: AtomicBool::new(false),
            });
            {
                let mut state = lock(&harness.state);
                state.mic_gate = Some(Arc::clone(&gate));
                state.mic_failures = VecDeque::from([None, Some(reason.clone())]);
                if fail_in_stop {
                    state.mic_stop_failure = Some(reason.clone());
                }
            }
            let mut adapters = harness.adapters(false, false, false);
            let paths = AppPaths::under_root(harness.directory.path().join("var"));
            let history = TranslationHistory::new();
            let worker_runtimes = Arc::clone(&runtimes);
            let (runtime, mut client) = CaptureRuntime::new(Box::new(move |config| {
                build_native_run_with(&paths, &worker_runtimes, &history, config, &mut adapters)
            }))
            .unwrap();

            session.apply(UiIntent::Start);
            pump(&mut session, &mut client); // sync sends Start.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !gate.entered.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "the first mic poll never started"
                );
                thread::sleep(Duration::from_millis(1));
            }
            // Queue Stop while the worker is blocked inside the first poll;
            // the teardown poll then observes the fatal error.
            session.apply(UiIntent::Stop);
            pump(&mut session, &mut client);
            gate.release();
            assert!(pump_until(&mut session, &mut client, |snapshot| {
                snapshot.pipeline == PipelineState::Stopped
            }));
            let snapshot = session.snapshot();
            assert_eq!(snapshot.pipeline, PipelineState::Stopped);
            assert!(snapshot.errors.iter().any(|error| error.message == reason));
            assert_eq!(lock(&harness.state).mic_stops, 1);
            drop(runtime);
            runtimes.shutdown(Duration::from_secs(1));
        }
    }

    // --- Manual self text + shared self output owner on one worker ---------

    #[derive(Debug)]
    struct RecordedSelfOutput {
        utterance_id: u64,
        text: String,
        chatbox_text: Option<String>,
    }

    #[derive(Default)]
    struct OutputProbe {
        published: Mutex<Vec<RecordedSelfOutput>>,
        overlay_toggles: Mutex<Vec<(bool, String)>>,
        polls: AtomicUsize,
        shutdowns: AtomicUsize,
    }

    struct RecordingOutput(Arc<OutputProbe>);

    impl SelfOutputHandler for RecordingOutput {
        fn configure(&mut self, overlay_enabled: bool, locale: &str) -> Vec<String> {
            lock(&self.0.overlay_toggles).push((overlay_enabled, locale.to_owned()));
            Vec::new()
        }

        fn publish(&mut self, output: &SelfOutput) -> Vec<String> {
            lock(&self.0.published).push(RecordedSelfOutput {
                utterance_id: output.utterance_id,
                text: output.text.clone(),
                chatbox_text: output.chatbox_text.clone(),
            });
            Vec::new()
        }

        fn poll(&mut self) -> Vec<String> {
            self.0.polls.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }

        fn shutdown(&mut self) -> Vec<String> {
            self.0.shutdowns.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
    }

    fn manual_request(session: &mut UiSession, text: &str) {
        let outcome = session.apply(UiIntent::SubmitManualText {
            text: text.to_owned(),
        });
        assert!(
            outcome.is_applied(),
            "manual submission must validate: {outcome:?}"
        );
    }

    #[test]
    fn manual_text_runs_while_stopped_with_self_disabled_and_no_asr_or_provider() {
        let (_directory, mut session) = self_session("manual-stopped");
        session.apply(UiIntent::SetSelfEnabled(false));
        let probe = Arc::new(OutputProbe::default());
        let factory = fake_factory(Arc::new(Probe::default()), vec![]);
        let manual = ManualTextProcessor::with_loader(
            Box::new(|| panic!("no provider may load when translation is disabled")),
            TranslationHistory::new(),
        );
        let (runtime, mut client) = CaptureRuntime::with_output(
            factory,
            manual,
            Box::new(RecordingOutput(Arc::clone(&probe))),
        )
        .unwrap();

        session.apply(UiIntent::SubmitManualText {
            text: "  typed while stopped\n".to_owned(),
        });
        client.submit_manual(ManualTextRequest {
            text: "typed while stopped".to_owned(),
            source_language: "en".to_owned(),
            translation_target: None,
        });
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            !snapshot.manual_text.is_pending() && snapshot.transcripts.len() == 1
        }));
        assert_eq!(session.snapshot().pipeline, PipelineState::Stopped);
        assert_eq!(
            session.snapshot().transcripts[0].text,
            "typed while stopped"
        );
        assert_eq!(session.snapshot().transcripts[0].error, None);
        let published = lock(&probe.published);
        assert_eq!(published.len(), 1);
        assert!(published[0].utterance_id >= crate::self_output::MANUAL_UTTERANCE_BASE);
        assert_eq!(
            published[0].chatbox_text.as_deref(),
            Some("typed while stopped")
        );
        drop(runtime);
        assert_eq!(probe.shutdowns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn active_capture_manual_and_recognized_self_share_output_and_history_and_peer_is_excluded() {
        let (harness, runtimes) =
            TestHarness::new("worker-shared-self-output", &[(DEFAULT_ASR_MODEL, b"asr")]);
        harness.copy_prompts();
        let ok = |text: &str| {
            format!(
                "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                serde_json::to_string(text).unwrap()
            )
        };
        // Request 0: manual text; Request 1: recognized self; Request 2: peer.
        // Delaying each response slightly lets the manual submission complete
        // before the second (non-empty) microphone poll reaches ASR.
        let provider = FakeProvider::start_with_delay(
            vec![
                ok("translated manual"),
                ok("translated recognized self"),
                ok("translated peer"),
            ],
            Duration::from_millis(30),
        );
        std::fs::create_dir_all(harness.paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &harness.paths.settings_file,
            serde_json::to_vec(&serde_json::json!({
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": provider.url,
                            "model": "test-translator",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &harness.paths.secrets_file,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "values": { "translation_primary": "test-secret" }
            }))
            .unwrap(),
        )
        .unwrap();

        lock(&harness.state).mic_poll_chunks =
            vec![Vec::new(), vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let mut adapters = harness.adapters(false, false, false);
        let paths = harness.paths.clone();
        let history = TranslationHistory::new();
        let worker_history = history.clone();
        let worker_runtimes = Arc::clone(&runtimes);
        let factory: CaptureRunFactory = Box::new(move |config| {
            build_native_run_with(
                &paths,
                &worker_runtimes,
                &worker_history,
                config,
                &mut adapters,
            )
        });
        let output_probe = Arc::new(OutputProbe::default());
        let manual = ManualTextProcessor::portable(harness.paths.clone(), history.clone());
        let (runtime, mut client) = CaptureRuntime::with_output(
            factory,
            manual,
            Box::new(RecordingOutput(Arc::clone(&output_probe))),
        )
        .unwrap();

        let (_directory, mut session) = self_session("worker-shared-self-output-session");
        session.apply(UiIntent::SetUiLanguage(crate::locale::UiLanguage::English));
        session.apply(UiIntent::SetPeerEnabled(true));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        session.apply(UiIntent::SetTargetLanguage {
            source: AudioSource::SelfSource,
            language: "en".to_owned(),
        });
        session.apply(UiIntent::SetTargetLanguage {
            source: AudioSource::Peer,
            language: "en".to_owned(),
        });
        session.apply(UiIntent::SetTranslationEnabled(true));
        session.apply(UiIntent::SetOverlayEnabled(true));

        session.apply(UiIntent::Start);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Running
        }));

        // Submit manual text while capture is active.
        manual_request(&mut session, "manual during capture");
        let snapshot = session.snapshot();
        client.submit_manual(ManualTextRequest {
            text: "manual during capture".to_owned(),
            source_language: snapshot.self_channel.source_language.unwrap(),
            translation_target: Some(snapshot.translation.self_target.clone()),
        });
        // Before Stop, peer stays open in its VAD session; self + manual
        // have completed (2 entries).
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            !snapshot.manual_text.is_pending() && snapshot.transcripts.len() == 2
        }));

        session.apply(UiIntent::Stop);
        assert!(pump_until(&mut session, &mut client, |snapshot| {
            snapshot.pipeline == PipelineState::Stopped && snapshot.transcripts.len() == 3
        }));
        drop(runtime);

        let published = lock(&output_probe.published);
        let texts: Vec<&str> = published.iter().map(|item| item.text.as_str()).collect();
        assert!(
            texts.contains(&"en:1024"),
            "recognized self used shared output"
        );
        assert!(
            texts.contains(&"manual during capture"),
            "manual text used the same output owner while running"
        );
        assert!(
            session
                .snapshot()
                .transcripts
                .iter()
                .any(|entry| entry.source == AudioSource::Peer && entry.text.starts_with("ko:")),
            "peer transcript was published to the UI history"
        );
        assert_eq!(
            published.len(),
            2,
            "peer output never reached the self output owner: {published:?}"
        );
        assert_eq!(
            lock(&output_probe.overlay_toggles).as_slice(),
            &[(true, "en".to_owned())]
        );
        assert!(output_probe.shutdowns.load(Ordering::SeqCst) == 1);

        let requests = provider.finish();
        assert_eq!(requests.len(), 3);
        // The recognized self request saw the manual submission in the shared
        // history (plus the earlier recognized self utterance), proving the
        // manual handler and capture factory share one TranslationHistory.
        let recognized_user = requests[1].body["messages"][1]["content"].as_str().unwrap();
        assert!(
            recognized_user.contains("- [self] \"manual during capture\""),
            "manual source was recorded in the shared history: {recognized_user}"
        );
        let final_snapshot = session.snapshot();
        let manual_entry = final_snapshot
            .transcripts
            .iter()
            .find(|entry| entry.text == "manual during capture")
            .unwrap();
        assert_eq!(
            manual_entry.translation.as_deref(),
            Some("translated manual")
        );
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn a_worker_panic_during_manual_translation_marks_the_client_gone() {
        let (_directory, mut session) = self_session("manual-panic");
        let factory = fake_factory(Arc::new(Probe::default()), vec![]);
        let manual = ManualTextProcessor::with_loader(
            Box::new(|| -> Result<LoadedTranslationProviders, String> {
                panic!("scripted manual provider panic")
            }),
            TranslationHistory::new(),
        );
        let (runtime, mut client) =
            CaptureRuntime::with_output(factory, manual, Box::new(NoopSelfOutput)).unwrap();
        session.apply(UiIntent::SubmitManualText {
            text: "boom".to_owned(),
        });
        client.submit_manual(ManualTextRequest {
            text: "boom".to_owned(),
            source_language: "en".to_owned(),
            translation_target: Some("en".to_owned()),
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !client.worker_gone() {
            assert!(
                Instant::now() < deadline,
                "the panicking worker never exited"
            );
            thread::sleep(Duration::from_millis(2));
        }
        drop(runtime);
    }

    #[test]
    fn a_locale_only_change_syncs_output_config() {
        let (_directory, mut session) = self_session("locale-only-sync");
        session.apply(UiIntent::SetUiLanguage(crate::locale::UiLanguage::English));
        let probe = Arc::new(OutputProbe::default());
        let (runtime, mut client) = CaptureRuntime::with_output(
            fake_factory(Arc::new(Probe::default()), vec![]),
            ManualTextProcessor::offline(),
            Box::new(RecordingOutput(Arc::clone(&probe))),
        )
        .unwrap();

        client.sync(&session.snapshot());
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&probe.overlay_toggles).is_empty() {
            assert!(
                Instant::now() < deadline,
                "initial OutputConfig never arrived"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            lock(&probe.overlay_toggles).as_slice(),
            &[(false, "en".to_owned())]
        );

        // Changing only the UI language (overlay stays disabled) still sends
        // an updated OutputConfig to the worker.
        session.apply(UiIntent::SetUiLanguage(crate::locale::UiLanguage::Russian));
        client.sync(&session.snapshot());
        while lock(&probe.overlay_toggles).len() < 2 {
            assert!(
                Instant::now() < deadline,
                "locale-only OutputConfig never arrived"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            lock(&probe.overlay_toggles).as_slice(),
            &[(false, "en".to_owned()), (false, "ru".to_owned())]
        );
        drop(runtime);
    }

    #[test]
    fn only_the_self_translation_stage_raises_typing_during_capture() {
        let (harness, runtimes) =
            TestHarness::new("self-only-typing", &[(DEFAULT_ASR_MODEL, b"asr")]);
        harness.copy_prompts();
        let ok = |text: &str| {
            format!(
                "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                serde_json::to_string(text).unwrap()
            )
        };
        let provider = FakeProvider::start(vec![ok("self translated"), ok("peer translated")]);
        std::fs::create_dir_all(harness.paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &harness.paths.settings_file,
            serde_json::to_vec(&serde_json::json!({
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": provider.url,
                            "model": "test-translator",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &harness.paths.secrets_file,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "values": { "translation_primary": "test-secret" }
            }))
            .unwrap(),
        )
        .unwrap();

        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let mut adapters = harness.adapters(false, false, false);
        let config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, Some("en"))),
            peer_channel: Some(channel_config("ko", None, Some("en"))),
        };
        let mut run = build_native_run_with(
            &harness.paths,
            &runtimes,
            &TranslationHistory::new(),
            &config,
            &mut adapters,
        )
        .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        run.set_self_typing_callback(Some({
            let events = Arc::clone(&events);
            Arc::new(move |active| lock(&events).push(active))
        }));

        let poll = run.poll();
        for chunk in poll.chunks {
            run.push_chunk(chunk).unwrap();
        }
        let _ = run.stop();
        let flushed = run.flush().unwrap();
        assert_eq!(flushed.len(), 1, "peer utterance sealed on flush");
        run.shutdown();

        assert_eq!(
            lock(&events).as_slice(),
            &[true, false],
            "only the self translation raised and cleared typing; peer never did"
        );
        assert_eq!(provider.finish().len(), 2);
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn run_config_maps_asr_and_vad_compute_choices_from_the_snapshot() {
        let (_directory, mut session) = self_session("run-config-mapping");
        session.apply(UiIntent::SetPeerEnabled(true));
        session.apply(UiIntent::SetSourceLanguage {
            source: AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        session.apply(UiIntent::SetAsrBackend {
            source: AudioSource::SelfSource,
            backend: ComputeBackend::Vulkan,
        });
        session.apply(UiIntent::SetAsrDevice {
            source: AudioSource::SelfSource,
            device_id: Some("0000:03:00.0".to_owned()),
        });
        session.apply(UiIntent::SetVadBackend {
            source: AudioSource::SelfSource,
            backend: ComputeBackend::Vulkan,
        });
        session.apply(UiIntent::SetVadDevice {
            source: AudioSource::SelfSource,
            device_id: Some("0000:09:00.0".to_owned()),
        });
        session.apply(UiIntent::SetVadModel {
            source: AudioSource::Peer,
            model: Some("silero-vad-v6.2".to_owned()),
        });
        session.apply(UiIntent::SetVadBackend {
            source: AudioSource::Peer,
            backend: ComputeBackend::Vulkan,
        });
        let config = CaptureRunConfig::from_snapshot(&session.snapshot());
        let self_channel = config.self_channel.unwrap();
        assert_eq!(
            self_channel.backend,
            BackendSelection::Vulkan {
                device_id: Some("0000:03:00.0".to_owned())
            }
        );
        assert_eq!(
            self_channel.vad_backend,
            BackendSelection::Vulkan {
                device_id: Some("0000:09:00.0".to_owned())
            }
        );
        assert_eq!(self_channel.vad_model, None);
        let peer_channel = config.peer_channel.unwrap();
        assert_eq!(peer_channel.backend, BackendSelection::Cpu);
        assert_eq!(peer_channel.vad_model.as_deref(), Some("silero-vad-v6.2"));
        assert_eq!(
            peer_channel.vad_backend,
            BackendSelection::Vulkan { device_id: None }
        );
    }

    #[test]
    fn asr_keys_share_equal_owners_and_admit_distinct_backends_and_devices() {
        let directory = TestDirectory::new("asr-compute-keys");
        let paths = AppPaths::under_root(directory.path().join("var"));
        let mut resolved = HashMap::new();
        for (id, bytes) in [
            ("whisper-large-v3-turbo", &b"shared-asr"[..]),
            ("second-asr", &b"other"[..]),
        ] {
            let file = directory.path().join(format!("{id}.gguf"));
            std::fs::write(&file, bytes).unwrap();
            resolved.insert(
                id.to_owned(),
                AsrArtifact {
                    path: file,
                    spec: ArtifactSpec {
                        bytes: bytes.len() as u64,
                        sha256: format!("{:x}", Sha256::digest(bytes)),
                    },
                },
            );
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = Arc::new(RecordingLoader {
            seen: Arc::clone(&seen),
        });
        let runtimes = Arc::new(
            AsrRuntimes::new(
                Arc::new(MapCatalog(resolved)),
                loader,
                AsrRuntimeConfig::default(),
            )
            .unwrap(),
        );
        let history = TranslationHistory::new();

        // 1. Same artifact, different backend: two owners, two loads.
        let vulkan = BackendSelection::Vulkan {
            device_id: Some("0000:03:00.0".to_owned()),
        };
        let mut adapters = minimal_adapters();
        let mut config = CaptureRunConfig {
            self_channel: Some(ChannelRunConfig {
                backend: vulkan.clone(),
                ..channel_config("en", None, None)
            }),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        build_native_run_with(&paths, &runtimes, &history, &config, &mut adapters).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(seen.lock().unwrap()[0].1, vulkan);
        assert_eq!(seen.lock().unwrap()[1].1, BackendSelection::Cpu);

        // 2. Same artifact, same Vulkan device on self + peer: one shared load.
        let seen2 = Arc::new(Mutex::new(Vec::new()));
        let runtimes2 = Arc::new(
            AsrRuntimes::new(
                Arc::new(MapCatalog(HashMap::from([(
                    "whisper-large-v3-turbo".to_owned(),
                    AsrArtifact {
                        path: directory.path().join("whisper-large-v3-turbo.gguf"),
                        spec: ArtifactSpec {
                            bytes: 10,
                            sha256: format!("{:x}", Sha256::digest(b"shared-asr")),
                        },
                    },
                )]))),
                Arc::new(RecordingLoader {
                    seen: Arc::clone(&seen2),
                }),
                AsrRuntimeConfig::default(),
            )
            .unwrap(),
        );
        config.peer_channel = Some(ChannelRunConfig {
            backend: vulkan.clone(),
            ..channel_config("ko", None, None)
        });
        build_native_run_with(
            &paths,
            &runtimes2,
            &history,
            &config,
            &mut minimal_adapters(),
        )
        .unwrap();
        assert_eq!(seen2.lock().unwrap().len(), 1);
    }

    struct RecordingLoader {
        seen: Arc<Mutex<Vec<(String, BackendSelection)>>>,
    }

    impl AsrEngineLoader for RecordingLoader {
        fn load(&self, path: &Path, backend: &BackendSelection) -> Result<Engine, String> {
            self.seen.lock().unwrap().push((
                path.file_stem().unwrap().to_string_lossy().into_owned(),
                backend.clone(),
            ));
            Ok(Box::new(EchoEngine))
        }
    }

    fn minimal_adapters() -> CaptureAdapters {
        CaptureAdapters {
            open_microphone: Box::new(|| {
                Ok(Box::new(FakeMic {
                    state: Arc::new(Mutex::new(FakeSourceState::default())),
                    polls: VecDeque::new(),
                    failures: VecDeque::new(),
                    gate: None,
                    stop_tail: Vec::new(),
                    stop_failure: None,
                }))
            }),
            start_peer: Box::new(|| {
                Ok(Box::new(FakePeer {
                    state: Arc::new(Mutex::new(FakeSourceState::default())),
                    polls: VecDeque::new(),
                    tail: Vec::new(),
                }))
            }),
            load_vad: Box::new(|_key| {
                Ok(Box::new(FakeVadOpener {
                    self_opened: Arc::new(AtomicUsize::new(0)),
                    peer_opened: Arc::new(AtomicUsize::new(0)),
                    self_scored: Arc::new(AtomicUsize::new(0)),
                    peer_scored: Arc::new(AtomicUsize::new(0)),
                    fail: false,
                }))
            }),
            start_scene: Box::new(|| None),
        }
    }

    /// One shared VAD model instance with independent self/peer stream state.
    struct SharedVadOpener {
        self_sessions: Arc<AtomicUsize>,
        peer_sessions: Arc<AtomicUsize>,
        fail_open: bool,
    }

    impl VadOpener for SharedVadOpener {
        fn open(
            &self,
            source: AudioSource,
        ) -> Result<VadGating<Box<dyn FrameEngine + Send>>, String> {
            if self.fail_open {
                return Err("scripted VAD session open failure".into());
            }
            let counter = match source {
                AudioSource::SelfSource => &self.self_sessions,
                AudioSource::Peer => &self.peer_sessions,
            };
            counter.fetch_add(1, Ordering::SeqCst);
            VadGating::new(
                Box::new(ScriptedVadEngine {
                    frame_samples: 512,
                    probabilities: VecDeque::new(),
                    scored: Arc::new(AtomicUsize::new(0)),
                }),
                match source {
                    AudioSource::SelfSource => VadGatingConfig::self_capture(1),
                    AudioSource::Peer => VadGatingConfig::peer_capture(),
                },
            )
        }
    }

    #[test]
    fn vad_same_key_loads_once_with_independent_sessions_and_different_keys_load_separately() {
        let (harness, runtimes) =
            TestHarness::new("vad-keys", &[(DEFAULT_ASR_MODEL, b"shared-asr")]);
        let history = TranslationHistory::new();

        // Same selection on self and peer: one VAD load, two independent sessions.
        let loaded = Arc::new(AtomicUsize::new(0));
        let self_sessions = Arc::new(AtomicUsize::new(0));
        let peer_sessions = Arc::new(AtomicUsize::new(0));
        let mut adapters = minimal_adapters();
        adapters.load_vad = Box::new({
            let loaded = Arc::clone(&loaded);
            let self_sessions = Arc::clone(&self_sessions);
            let peer_sessions = Arc::clone(&peer_sessions);
            move |_key| {
                loaded.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(SharedVadOpener {
                    self_sessions: Arc::clone(&self_sessions),
                    peer_sessions: Arc::clone(&peer_sessions),
                    fail_open: false,
                }))
            }
        });
        let mut config = CaptureRunConfig {
            self_channel: Some(channel_config("en", None, None)),
            peer_channel: Some(channel_config("ko", None, None)),
        };
        let mut run =
            build_native_run_with(&harness.paths, &runtimes, &history, &config, &mut adapters)
                .unwrap();
        assert_eq!(loaded.load(Ordering::SeqCst), 1, "equal VAD keys load once");
        assert_eq!(self_sessions.load(Ordering::SeqCst), 1);
        assert_eq!(peer_sessions.load(Ordering::SeqCst), 1);
        run.shutdown();

        // Different VAD keys (backend/device/model): two bounded loads.
        let loaded2 = Arc::new(AtomicUsize::new(0));
        let mut adapters2 = minimal_adapters();
        let keys = Arc::new(Mutex::new(Vec::new()));
        adapters2.load_vad = Box::new({
            let loaded2 = Arc::clone(&loaded2);
            let keys = Arc::clone(&keys);
            move |key: &ModelKey| {
                loaded2.fetch_add(1, Ordering::SeqCst);
                keys.lock().unwrap().push(key.clone());
                Ok(Box::new(SharedVadOpener {
                    self_sessions: Arc::new(AtomicUsize::new(0)),
                    peer_sessions: Arc::new(AtomicUsize::new(0)),
                    fail_open: false,
                }))
            }
        });
        config.self_channel.as_mut().unwrap().vad_backend = BackendSelection::Vulkan {
            device_id: Some("0000:03:00.0".to_owned()),
        };
        config.peer_channel.as_mut().unwrap().vad_model = Some("silero-vad-v6.2".to_owned());
        config.peer_channel.as_mut().unwrap().vad_backend = BackendSelection::Cpu;
        build_native_run_with(&harness.paths, &runtimes, &history, &config, &mut adapters2)
            .unwrap();
        assert_eq!(loaded2.load(Ordering::SeqCst), 2);
        let recorded_keys = keys.lock().unwrap();
        assert_eq!(recorded_keys.len(), 2);
        assert_ne!(recorded_keys[0], recorded_keys[1]);
        drop(recorded_keys);

        // VAD load failure still happens before either capture source opens.
        let mic_opens = Arc::new(AtomicUsize::new(0));
        let peer_opens = Arc::new(AtomicUsize::new(0));
        let mut failing = minimal_adapters();
        failing.load_vad = Box::new(|_key| Err("selected Vulkan device is unavailable".into()));
        failing.open_microphone = Box::new({
            let mic_opens = Arc::clone(&mic_opens);
            move || {
                mic_opens.fetch_add(1, Ordering::SeqCst);
                Err("mic must not open".into())
            }
        });
        failing.start_peer = Box::new({
            let peer_opens = Arc::clone(&peer_opens);
            move || {
                peer_opens.fetch_add(1, Ordering::SeqCst);
                Err("peer must not start".into())
            }
        });
        assert!(
            build_native_run_with(&harness.paths, &runtimes, &history, &config, &mut failing)
                .is_err()
        );
        assert_eq!(mic_opens.load(Ordering::SeqCst), 0);
        assert_eq!(peer_opens.load(Ordering::SeqCst), 0);

        // A VAD session-open failure after a successful load also aborts before capture.
        let mut open_failing = minimal_adapters();
        open_failing.load_vad = Box::new(|_key| {
            Ok(Box::new(SharedVadOpener {
                self_sessions: Arc::new(AtomicUsize::new(0)),
                peer_sessions: Arc::new(AtomicUsize::new(0)),
                fail_open: true,
            }))
        });
        open_failing.open_microphone = failing.open_microphone;
        let error = build_native_run_with(
            &harness.paths,
            &runtimes,
            &history,
            &config,
            &mut open_failing,
        )
        .err()
        .unwrap();
        assert!(error.contains("session open failure"), "{error}");
        assert_eq!(mic_opens.load(Ordering::SeqCst), 0);
        runtimes.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn native_vad_loader_resolves_imported_models_and_verifies_exact_hash() {
        struct Allow;
        impl crate::model_import::GgufRoleValidator for Allow {
            fn validate_role(
                &self,
                _: &Path,
                _: ModelRole,
                _: &AtomicBool,
            ) -> Result<crate::model_catalog::InferenceProvider, String> {
                Ok(crate::model_catalog::InferenceProvider::TranscribeCpp)
            }
        }
        let root =
            std::env::temp_dir().join(format!("hex-vrc-vad-import-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under_root(root.join("var"));
        let secret_source = root.join("canary-vad-dir").join("secret-vad.gguf");
        std::fs::create_dir_all(secret_source.parent().unwrap()).unwrap();
        let bytes = b"GGUF-imported-vad-weights";
        std::fs::write(&secret_source, bytes).unwrap();
        let catalog =
            crate::model_import::CatalogStore::load(&paths.catalog_file, &paths.models_dir);
        let outcome = catalog
            .import(
                &crate::model_import::ImportRequest {
                    source: &secret_source,
                    role: ModelRole::Vad,
                    name: "Imported VAD",
                    imported_at: "2026-12-11T00:00:00Z",
                },
                &Allow,
                &AtomicBool::new(false),
            )
            .unwrap();
        let record = outcome.record().unwrap().clone();
        let mut adapters = CaptureAdapters::native(&paths, Some(catalog.clone()));
        let key = ModelKey {
            artifact: record.id.clone(),
            backend: "cpu".into(),
            device: String::new(),
        };

        // Missing installed file fails clearly before any native load.
        let missing = (adapters.load_vad)(&key).err().unwrap();
        assert!(
            missing.contains("VAD model could not be loaded"),
            "{missing}"
        );

        // Restore the exact bytes: now size matches but a one-byte edit must
        // fail the SHA-256 gate before transcribe.cpp ever loads the file.
        let installed = record.installed_path(&paths.models_dir);
        std::fs::write(&installed, bytes).unwrap();
        let mut tampered = bytes.to_vec();
        tampered[4] ^= 0xFF;
        std::fs::write(&installed, &tampered).unwrap();
        let corrupt = (adapters.load_vad)(&key).err().unwrap();
        assert!(corrupt.contains("SHA-256 mismatch"), "{corrupt}");
        assert!(!corrupt.contains("canary-vad-dir"));

        // Wrong-role ids are rejected before touching the filesystem.
        let wrong = ModelKey {
            artifact: "whisper-large-v3-turbo".into(),
            backend: "cpu".into(),
            device: String::new(),
        };
        assert!((adapters.load_vad)(&wrong).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_vad_loader_resolves_vad_cpp_backends_and_defaults_silero_without_helper() {
        let root =
            std::env::temp_dir().join(format!("hex-vrc-vad-cpp-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under_root(root.join("var"));
        // No helper is installed under paths.native_dir in this fixture.
        let mut adapters = CaptureAdapters::native(&paths, None);

        // Vulkan is accepted by the vad.cpp provider and fails at exact
        // artifact verification before any helper process is spawned.
        let vulkan = ModelKey {
            artifact: "firered-stream-vad-q8_0".into(),
            backend: "vulkan".into(),
            device: String::new(),
        };
        let error = (adapters.load_vad)(&vulkan).err().unwrap();
        assert!(!error.contains("CPU only"), "{error}");

        let firered_cpu = ModelKey {
            artifact: "firered-stream-vad-q8_0".into(),
            backend: "cpu".into(),
            device: String::new(),
        };
        let missing = (adapters.load_vad)(&firered_cpu).err().unwrap();
        assert!(
            missing.contains("VAD model could not be loaded"),
            "{missing}"
        );

        let silero_cpu = ModelKey {
            artifact: "silero-vad-v6.2".into(),
            backend: "cpu".into(),
            device: String::new(),
        };
        let silero_missing = (adapters.load_vad)(&silero_cpu).err().unwrap();
        assert!(
            silero_missing.contains("VAD model could not be loaded"),
            "{silero_missing}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn multi_engine_catalog_resolves_whisper_asr_and_vad_cpp_vad_with_key_sharing() {
        use crate::asr_runtime::CatalogArtifacts;
        use crate::model_catalog::{InferenceProvider, resolve_model};
        use crate::model_import::{CatalogStore, GgufRoleValidator, ImportRequest};

        struct ProviderByRole;
        impl GgufRoleValidator for ProviderByRole {
            fn validate_role(
                &self,
                _: &Path,
                role: ModelRole,
                _: &AtomicBool,
            ) -> Result<InferenceProvider, String> {
                Ok(match role {
                    ModelRole::Asr => InferenceProvider::TranscribeCpp,
                    ModelRole::Vad => InferenceProvider::VadCpp,
                })
            }
        }

        let dir = TestDirectory::new("multi-engine-catalog");
        let paths = AppPaths::under_root(dir.path().join("var"));
        let catalog = CatalogStore::load(&paths.catalog_file, &paths.models_dir);
        let mut imported_asr = None;
        let mut imported_vad = Vec::new();
        for (role, name, bytes) in [
            (ModelRole::Asr, "Whisper Custom", b"GGUF-whisper".as_slice()),
            (ModelRole::Vad, "VAD One", b"GGUF-vad-one".as_slice()),
            (ModelRole::Vad, "VAD Two", b"GGUF-vad-two".as_slice()),
        ] {
            let source = dir.path().join(format!("{name}.gguf"));
            std::fs::write(&source, bytes).unwrap();
            let outcome = catalog
                .import(
                    &ImportRequest {
                        source: &source,
                        role,
                        name,
                        imported_at: "2026-12-12T00:00:00Z",
                    },
                    &ProviderByRole,
                    &AtomicBool::new(false),
                )
                .unwrap();
            let record = outcome.record().unwrap().clone();
            match role {
                ModelRole::Asr => imported_asr = Some(record.id),
                ModelRole::Vad => imported_vad.push(record.id),
            }
        }
        let asr_id = imported_asr.unwrap();

        // Real catalog artifact resolution + fake engine loader for ASR.
        let asr_calls = Arc::new(AtomicUsize::new(0));
        let runtimes = AsrRuntimes::new(
            Arc::new(CatalogArtifacts::with_catalog(
                paths.models_dir.clone(),
                catalog.clone(),
            )),
            Arc::new(EchoLoader {
                calls: Arc::clone(&asr_calls),
            }),
            AsrRuntimeConfig::default(),
        )
        .unwrap();

        let vad_calls = Arc::new(AtomicUsize::new(0));
        let fake_helper = {
            let exe = std::env::current_exe().unwrap();
            let name = format!("fake_vad_helper{}", std::env::consts::EXE_SUFFIX);
            exe.ancestors()
                .skip(1)
                .map(|a| a.join("examples").join(&name))
                .find(|p| p.is_file())
                .unwrap()
        };
        let (harness, _) = TestHarness::new("multi-engine-sources", &[]);
        let mut adapters = harness.adapters(false, false, false);
        let catalog_for_vad = catalog.clone();
        let models_dir = paths.models_dir.clone();
        let vad_counter = Arc::clone(&vad_calls);
        adapters.load_vad = Box::new(move |key: &ModelKey| {
            vad_counter.fetch_add(1, Ordering::SeqCst);
            let resolved = resolve_model(
                Some(catalog_for_vad.as_ref()),
                &models_dir,
                &key.artifact,
                ModelRole::Vad,
            )?;
            assert_eq!(resolved.provider, InferenceProvider::VadCpp);
            let model = crate::vad_cpp::VadCppModel::load_with_env(
                &resolved.path,
                &BackendSelection::Cpu,
                &fake_helper,
                &crate::vad_cpp::VadHelperConfig::default(),
                &AtomicBool::new(false),
                &[("HEX_VRC_FAKE_VAD_SCRIPT".to_owned(), "normal".to_owned())],
            )
            .map_err(|error| error.to_string())?;
            Ok(Box::new(ModelVadOpener(LoadedVadModel::VadCpp(model))) as Box<dyn VadOpener>)
        });

        lock(&harness.state).mic_poll_chunks =
            vec![vec![sixteen_khz(AudioSource::SelfSource, 1, 2)]].into();
        lock(&harness.state).peer_polls = vec![PeerPoll {
            chunks: vec![sixteen_khz(AudioSource::Peer, 1, 3)],
            run_end: None,
        }]
        .into();
        let shared_config = CaptureRunConfig {
            self_channel: Some(ChannelRunConfig {
                vad_model: Some(imported_vad[0].clone()),
                ..channel_config("en", Some(&asr_id), None)
            }),
            peer_channel: Some(ChannelRunConfig {
                vad_model: Some(imported_vad[0].clone()),
                ..channel_config("ko", Some(&asr_id), None)
            }),
        };
        let mut run = build_native_run_with(
            &paths,
            &runtimes,
            &TranslationHistory::new(),
            &shared_config,
            &mut adapters,
        )
        .unwrap();
        let poll = run.poll();
        for chunk in poll.chunks {
            run.push_chunk(chunk).unwrap();
        }
        let _ = run.stop();
        let completed = run.flush().unwrap();
        run.shutdown();
        assert_eq!(
            completed.len(),
            2,
            "both channels transcribed through Whisper"
        );
        assert_eq!(
            asr_calls.load(Ordering::SeqCst),
            1,
            "equal ASR keys share one owner"
        );
        assert_eq!(
            vad_calls.load(Ordering::SeqCst),
            1,
            "equal VAD keys share one helper"
        );

        // Different peer VAD assignment loads a second independent helper while
        // ASR continues sharing the existing Whisper owner.
        let split_config = CaptureRunConfig {
            self_channel: Some(ChannelRunConfig {
                vad_model: Some(imported_vad[0].clone()),
                ..channel_config("en", Some(&asr_id), None)
            }),
            peer_channel: Some(ChannelRunConfig {
                vad_model: Some(imported_vad[1].clone()),
                ..channel_config("ko", Some(&asr_id), None)
            }),
        };
        let mut run = build_native_run_with(
            &paths,
            &runtimes,
            &TranslationHistory::new(),
            &split_config,
            &mut adapters,
        )
        .unwrap();
        run.shutdown();
        assert_eq!(asr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            vad_calls.load(Ordering::SeqCst),
            3,
            "different VAD keys load separately"
        );
        runtimes.shutdown(Duration::from_secs(1));
    }
}
