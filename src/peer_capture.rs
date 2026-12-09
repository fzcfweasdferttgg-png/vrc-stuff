//! Peer capture adapter skeleton: resolved VRChat identity -> native helper
//! -> bounded peer [`AudioChunk`] assembly with epoch and restart handling.
//!
//! The adapter owns no native resources and never spawns processes. A
//! [`PeerCaptureHelperFactory`] (the native helper, integrated by the
//! composition root) starts capture for a [`ResolvedPeerIdentity`], verifies
//! the process still matches that identity, and streams events through
//! [`PeerCaptureHelper`]. The rules mirror PuriPuly's
//! `ProcessAudioCaptureSource` and its proctap integration:
//!
//! - the helper reports the format it actually negotiated: the preferred
//!   48 kHz stereo `f32` stream, or the PCM fallback when WASAPI refuses
//!   float initialization. Frame blocks are raw interleaved little-endian
//!   PCM; the adapter decodes and downmixes to mono and stamps each chunk
//!   with the run's real sample rate;
//! - the helper must prove process-specific capture. proctap silently falls
//!   back to whole-device capture when process activation fails, so a start
//!   that cannot prove `process_specific` is fatal, never a quiet degrade;
//! - the chunk queue is bounded and reports saturation instead of growing:
//!   a full queue drops the whole new chunk, counts it, keeps the sample
//!   counter advanced so the loss is visible in `first_sample`, and flags
//!   the next delivered chunk as a discontinuity;
//! - a helper frame that violates the format contract (empty, misaligned,
//!   oversized, or non-finite) is terminal for the run;
//! - stopping is lossless at this layer: the helper is stopped first, then
//!   its remaining events (the stop-time tail: final audio plus the terminal
//!   event) are drained into the chunk queue before the helper is dropped,
//!   so captured audio is never discarded silently and
//!   [`PeerCaptureAdapter::take`] after [`PeerCaptureAdapter::stop`] still
//!   yields it;
//! - the target exiting ends the run; a later restart is always a new
//!   capture epoch whose first chunk carries `discontinuity`, so resampler
//!   and VAD state reset unconditionally.
//!
//! Whole-device loopback is an explicit opt-in placeholder: it captures
//! speaker playback of the user's own microphone (self echo) and every
//! other application, so [`PeerCaptureAdapter::start`] rejects it until the
//! opt-in flow exists end to end. Process mode must never degrade to it
//! silently.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::domain::{AudioChunk, AudioSource};
use crate::peer_resolver::{
    PeerResolver, PeerUnavailable, ProcessSnapshotPort, ResolvedPeerIdentity,
};

/// Preferred process-capture rate. The helper tries 48 kHz stereo `f32`
/// first; see [`PeerStreamFormat::PCM_FALLBACK`] when WASAPI refuses it.
pub const PROCESS_CAPTURE_SAMPLE_RATE_HZ: u32 = 48_000;

/// Preferred channel count of the process-capture stream.
pub const PROCESS_CAPTURE_CHANNELS: u16 = 2;

/// Rate of the documented PCM fallback format.
pub const FALLBACK_CAPTURE_SAMPLE_RATE_HZ: u32 = 44_100;

/// Default chunk queue bound, matching PuriPuly's `max_queue_frames`.
pub const DEFAULT_QUEUE_CHUNKS: usize = 64;

/// Sanity bound for one helper frame block in decoded samples: five
/// seconds of stereo 48 kHz audio. A larger block indicates a broken
/// helper and is terminal for the run, never allocated into the queue.
pub const MAX_FRAME_BLOCK_SAMPLES: usize =
    PROCESS_CAPTURE_SAMPLE_RATE_HZ as usize * PROCESS_CAPTURE_CHANNELS as usize * 5;

/// Warning shown whenever whole-device loopback is presented as a peer
/// capture option.
pub const DEVICE_LOOPBACK_SELF_ECHO_WARNING: &str = "Whole-device loopback captures everything audible on the output device, including speaker playback of your own microphone (self echo) and sound from other applications. Prefer VRChat process capture; enable device loopback only when process capture is unavailable.";

/// Sample encoding of one helper frame block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerSampleEncoding {
    /// 32-bit IEEE float, normalized to [-1, 1].
    F32,
    /// Signed 16-bit PCM, scaled like `wav.rs` (`sample / 32768`).
    I16,
}

impl PeerSampleEncoding {
    const fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::I16 => 2,
        }
    }
}

/// The stream format the helper actually negotiated for one run. WASAPI
/// process loopback commonly answers `GetMixFormat` with `E_NOTIMPL`, so
/// the initialized format is authoritative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerStreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub encoding: PeerSampleEncoding,
}

impl PeerStreamFormat {
    /// The preferred process-loopback format: 48 kHz stereo float32.
    pub const PREFERRED: Self = Self {
        sample_rate: PROCESS_CAPTURE_SAMPLE_RATE_HZ,
        channels: PROCESS_CAPTURE_CHANNELS,
        encoding: PeerSampleEncoding::F32,
    };

    /// The documented PCM fallback: 44.1 kHz stereo signed 16-bit.
    pub const PCM_FALLBACK: Self = Self {
        sample_rate: FALLBACK_CAPTURE_SAMPLE_RATE_HZ,
        channels: PROCESS_CAPTURE_CHANNELS,
        encoding: PeerSampleEncoding::I16,
    };

    fn is_valid(&self) -> bool {
        self.channels > 0 && self.sample_rate > 0
    }
}

/// One raw frame block from the native helper: interleaved little-endian
/// PCM in the run's [`PeerStreamFormat`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerFrame {
    pub data: Vec<u8>,
}

/// Loss counters of one helper run. They are cumulative within a run and
/// reset when a new run starts (a restart is always a new helper), so a
/// nonzero value is real loss in the current run and a zero is the helper's
/// own report of no loss — never a placeholder that hides unmeasured loss.
/// The adapter keeps the last run's counters readable after the helper is
/// stopped and dropped.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerHelperMetrics {
    /// Whole frames the helper dropped before delivery (its own event queue
    /// was full). Each also flagged the next delivered frame as a
    /// discontinuity.
    pub dropped_frames: u64,
    /// Discontinuity events the helper delivered: wire discontinuity flags,
    /// sample-counter gaps, and its own saturation flags.
    pub discontinuities: u64,
}

/// Events the native helper streams to the adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum PeerHelperEvent {
    Frame(PeerFrame),
    /// Audio was lost inside the helper (for example a WASAPI glitch) and
    /// the amount is unknown: the next chunk is flagged as a discontinuity
    /// without advancing the sample counter.
    Discontinuity,
    /// The watched process exited or its identity stopped matching. The
    /// helper owns the exit watch (a `SYNCHRONIZE` handle on the target),
    /// so one owner reports the end of the stream.
    TargetExited,
    /// The helper failed; capture cannot continue on this run.
    SourceFailure(String),
}

/// The capture side of the native helper. Pull-based and non-blocking so
/// the adapter skeleton stays deterministic; the native implementation may
/// buffer internally from a real-time callback.
///
/// Contract for the future native implementation:
///
/// - a wire header flagged `discontinuity` must emit
///   [`PeerHelperEvent::Discontinuity`] BEFORE the affected frame, so the
///   flag lands on that frame's chunk;
/// - the wire `first_sample` counter must be checked for gaps between
///   frames; lost audio injects [`PeerHelperEvent::Discontinuity`] before
///   the next delivered frame;
/// - silent frames stay ordinary zero PCM frames — never dropped or
///   special-cased, so the gap check stays meaningful.
pub trait PeerCaptureHelper: Send {
    /// The next buffered event, or `None` when no event is available right
    /// now. Events already queued when [`Self::stop`] was called stay
    /// pollable afterwards: the adapter drains this stop-time tail, so an
    /// implementation that can deliver it must not discard it.
    fn poll_event(&mut self) -> Option<PeerHelperEvent>;
    /// Stop capture and release native resources. Idempotent.
    fn stop(&mut self);
    /// Loss counters of the current run; see [`PeerHelperMetrics`] for the
    /// per-run/restart semantics. The default reports no counters, which
    /// keeps existing fake helpers working without a metrics implementation;
    /// real helpers override it so loss is never hidden behind zeroes.
    fn metrics(&self) -> PeerHelperMetrics {
        PeerHelperMetrics::default()
    }
}

/// A successfully started helper capture.
pub struct StartedPeerCapture {
    pub helper: Box<dyn PeerCaptureHelper>,
    /// The negotiated stream format; frames decode with this, and chunks
    /// carry its sample rate.
    pub format: PeerStreamFormat,
    /// The helper verified that capture is process-specific (proctap's
    /// `is_process_specific`). The adapter refuses a start that cannot
    /// prove this: silent whole-device fallback is fatal in process mode.
    pub process_specific: bool,
}

/// Why the helper could not start capturing a resolved identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerCaptureStartError {
    /// Process loopback is not available on this machine.
    Unavailable,
    /// The live process no longer matches the resolved identity (PID reuse
    /// or a fast exit) before capture started.
    IdentityMismatch,
    /// The helper could not prove process-specific capture; continuing
    /// would capture the whole output device instead of VRChat alone.
    NotProcessSpecific,
    /// The helper could not be set up.
    SetupFailed(String),
}

impl fmt::Display for PeerCaptureStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => {
                formatter.write_str("process loopback capture is not available on this system")
            }
            Self::IdentityMismatch => {
                formatter.write_str("the resolved VRChat process identity could not be verified")
            }
            Self::NotProcessSpecific => {
                formatter.write_str("the capture helper could not prove process-specific capture")
            }
            Self::SetupFailed(reason) => {
                write!(formatter, "process capture setup failed: {reason}")
            }
        }
    }
}

impl std::error::Error for PeerCaptureStartError {}

/// Starts helper capture for a resolved process identity.
pub trait PeerCaptureHelperFactory: Send {
    /// Start capturing `identity`. Implementations must verify the process
    /// still matches the identity before streaming and report
    /// [`PeerCaptureStartError::IdentityMismatch`] otherwise.
    fn start(
        &mut self,
        identity: &ResolvedPeerIdentity,
    ) -> Result<StartedPeerCapture, PeerCaptureStartError>;
}

/// Proof that the user explicitly accepted the self-echo risk of
/// whole-device loopback. There is no default and no silent construction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceLoopbackOptIn {
    device_name: Option<String>,
}

impl DeviceLoopbackOptIn {
    /// Opt in to the default render endpoint. The constructor name keeps
    /// the acknowledged risk explicit at every call site.
    pub fn acknowledge_self_echo_default() -> Self {
        Self { device_name: None }
    }

    /// Opt in to a named render endpoint.
    pub fn acknowledge_self_echo_named(device_name: impl Into<String>) -> Self {
        Self {
            device_name: Some(device_name.into()),
        }
    }

    /// The chosen endpoint name; `None` means the default render endpoint.
    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    pub fn warning(&self) -> &'static str {
        DEVICE_LOOPBACK_SELF_ECHO_WARNING
    }
}

/// What peer capture should listen to.
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub enum PeerCaptureTarget {
    /// Process-specific loopback on the resolved VRChat process.
    #[default]
    VrchatProcess,
    /// Whole-device render loopback. Explicit opt-in only; capture is not
    /// implemented yet, and process mode never degrades to it silently.
    DeviceLoopback(DeviceLoopbackOptIn),
}

/// A started capture run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerCaptureStarted {
    pub identity: ResolvedPeerIdentity,
    pub epoch: u64,
    /// The negotiated stream format of this run.
    pub format: PeerStreamFormat,
}

/// Why a capture run ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerRunEnd {
    /// The target process exited or its identity stopped matching.
    TargetExited { instance_id: String },
    /// The helper failed or delivered a frame outside the format contract.
    SourceFailure { instance_id: String, reason: String },
}

/// Adapter lifecycle, for status reporting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerCapturePhase {
    Idle,
    Capturing { instance_id: String, epoch: u64 },
    Ended(PeerRunEnd),
}

/// Why [`PeerCaptureAdapter::start`] failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerStartError {
    Unavailable(PeerUnavailable),
    Helper(PeerCaptureStartError),
    /// Whole-device loopback is an acknowledged placeholder; there is no
    /// capture path for it yet. The opt-in's [`DeviceLoopbackOptIn::warning`]
    /// explains the risk to present when it is implemented.
    DeviceLoopbackNotImplemented,
}

impl fmt::Display for PeerStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "{reason}"),
            Self::Helper(error) => write!(formatter, "{error}"),
            Self::DeviceLoopbackNotImplemented => formatter.write_str(
                "device loopback capture is not implemented yet; use VRChat process capture",
            ),
        }
    }
}

impl std::error::Error for PeerStartError {}

/// Outcome of [`PeerCaptureAdapter::refresh`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerRefresh {
    /// The active run already captures the resolved identity.
    Unchanged,
    /// A new run started: first start, restart after an ended run, or the
    /// resolved identity changed while capturing.
    Started {
        previous_instance_id: Option<String>,
        started: PeerCaptureStarted,
    },
    /// Resolution failed; any active run keeps capturing until its helper
    /// reports the target exit itself.
    ResolutionUnavailable(PeerUnavailable),
}

/// Result of one [`PeerCaptureAdapter::poll`].
#[derive(Clone, Debug, PartialEq)]
pub struct PeerPoll {
    pub chunks: Vec<AudioChunk>,
    pub run_end: Option<PeerRunEnd>,
}

/// Per-run chunk assembly: the negotiated format, the sample counter, and
/// the pending-discontinuity flag, mirroring `cpal_input`'s capture state.
/// The first chunk of every run carries `discontinuity`, so a restart
/// always resets consumers even when they missed the epoch change.
struct ChunkAssembly {
    epoch: u64,
    format: PeerStreamFormat,
    next_sample: u64,
    discontinuity_pending: bool,
}

impl ChunkAssembly {
    fn new(epoch: u64, format: PeerStreamFormat) -> Self {
        Self {
            epoch,
            format,
            next_sample: 0,
            discontinuity_pending: true,
        }
    }

    fn mark_discontinuity(&mut self) {
        self.discontinuity_pending = true;
    }

    fn assemble(&mut self, samples: Vec<f32>) -> AudioChunk {
        let chunk = AudioChunk {
            source: AudioSource::Peer,
            capture_epoch: self.epoch,
            first_sample: self.next_sample,
            sample_rate: self.format.sample_rate,
            discontinuity: self.discontinuity_pending,
            samples,
        };
        self.next_sample = self.next_sample.saturating_add(chunk.samples.len() as u64);
        self.discontinuity_pending = false;
        chunk
    }
}

struct CaptureRun {
    identity: ResolvedPeerIdentity,
    helper: Box<dyn PeerCaptureHelper>,
    assembly: ChunkAssembly,
}

enum RunState {
    Idle,
    Active(CaptureRun),
    Ended(PeerRunEnd),
}

/// Validates one helper frame block against the run format, decodes it,
/// and downmixes to mono by averaging each frame, like `wav.rs`. Any
/// contract violation rejects the block.
fn decode_frame(format: &PeerStreamFormat, frame: &PeerFrame) -> Result<Vec<f32>, &'static str> {
    let channels = usize::from(format.channels);
    let bytes_per_sample = format.encoding.bytes_per_sample();
    let block_align = channels * bytes_per_sample;
    let data = &frame.data;
    if data.is_empty() {
        return Err("empty frame block");
    }
    if !data.len().is_multiple_of(block_align) {
        return Err("frame block is not aligned to whole frames");
    }
    if data.len() / bytes_per_sample > MAX_FRAME_BLOCK_SAMPLES {
        return Err("frame block exceeds the sanity bound");
    }
    let mut mono = Vec::with_capacity(data.len() / block_align);
    for block in data.chunks_exact(block_align) {
        let mut sum = 0.0_f32;
        match format.encoding {
            PeerSampleEncoding::F32 => {
                for bytes in block.as_chunks::<4>().0 {
                    let value = f32::from_le_bytes(*bytes);
                    if !value.is_finite() {
                        return Err("frame block contains non-finite samples");
                    }
                    sum += value;
                }
            }
            PeerSampleEncoding::I16 => {
                for bytes in block.as_chunks::<2>().0 {
                    sum += i16::from_le_bytes(*bytes) as f32 / 32768.0;
                }
            }
        }
        // Individually finite channels can still overflow in the sum; the
        // downmix must never emit a non-finite sample.
        if !sum.is_finite() {
            return Err("frame block channel sum is not finite");
        }
        mono.push(sum / channels as f32);
    }
    Ok(mono)
}

/// Peer capture orchestration over a resolver and a helper factory. The
/// adapter allocates a fresh epoch for every run, owns the bounded chunk
/// queue, and converts helper events into peer [`AudioChunk`]s. It never
/// touches native APIs itself.
pub struct PeerCaptureAdapter<P, F> {
    resolver: PeerResolver<P>,
    factory: F,
    queue_chunks: usize,
    chunks: VecDeque<AudioChunk>,
    run: RunState,
    next_epoch: u64,
    dropped_chunks: u64,
    /// Loss counters of the most recent run, snapshotted when its helper is
    /// stopped so they stay readable after the helper is dropped.
    helper_metrics: PeerHelperMetrics,
}

impl<P: ProcessSnapshotPort, F: PeerCaptureHelperFactory> PeerCaptureAdapter<P, F> {
    pub fn new(resolver: PeerResolver<P>, factory: F) -> Self {
        Self::with_queue_chunks(resolver, factory, DEFAULT_QUEUE_CHUNKS)
    }

    pub fn with_queue_chunks(resolver: PeerResolver<P>, factory: F, queue_chunks: usize) -> Self {
        Self {
            resolver,
            factory,
            queue_chunks: queue_chunks.max(1),
            chunks: VecDeque::new(),
            run: RunState::Idle,
            next_epoch: 1,
            dropped_chunks: 0,
            helper_metrics: PeerHelperMetrics::default(),
        }
    }

    pub fn resolver(&self) -> &PeerResolver<P> {
        &self.resolver
    }

    pub fn factory(&self) -> &F {
        &self.factory
    }

    /// Explicit fresh start. Resolves first (a failed resolution leaves any
    /// active run untouched), then replaces the active run: every start is
    /// a new capture epoch. Use [`Self::refresh`] for convergence after an
    /// exit or a settings change.
    pub fn start(
        &mut self,
        target: PeerCaptureTarget,
    ) -> Result<PeerCaptureStarted, PeerStartError> {
        if let PeerCaptureTarget::DeviceLoopback(_) = target {
            return Err(PeerStartError::DeviceLoopbackNotImplemented);
        }
        let identity = self
            .resolver
            .resolve_for_start()
            .into_result()
            .map_err(PeerStartError::Unavailable)?;
        // Replacing a run drains its stop-time tail into the chunk queue
        // (old-epoch audio is never discarded); its run end is moot because
        // the caller explicitly moved on.
        let _ = self.stop_run();
        let started = self
            .factory
            .start(&identity)
            .map_err(PeerStartError::Helper)?;
        let started = Self::verify_start(started).map_err(PeerStartError::Helper)?;
        Ok(self.begin_run(identity, started))
    }

    /// Converge capture with the current process table: keep a matching
    /// run, start or restart on a new identity, and report resolution
    /// failures without killing a live run.
    pub fn refresh(&mut self) -> Result<PeerRefresh, PeerCaptureStartError> {
        let identity = match self.resolver.resolve_for_retry().into_result() {
            Ok(identity) => identity,
            Err(reason) => return Ok(PeerRefresh::ResolutionUnavailable(reason)),
        };
        if let RunState::Active(run) = &self.run
            && run.identity.instance_id == identity.instance_id
        {
            return Ok(PeerRefresh::Unchanged);
        }
        let (previous_instance_id, _) = self.stop_run();
        let started = Self::verify_start(self.factory.start(&identity)?)?;
        Ok(PeerRefresh::Started {
            previous_instance_id,
            started: self.begin_run(identity, started),
        })
    }

    /// Stop capture. The helper is stopped first, then its remaining events
    /// (the stop-time tail) are drained into the chunk queue before the
    /// helper is dropped, so chunks already queued — including the tail —
    /// stay available through [`Self::take`]; captured audio is never
    /// discarded silently. Returns the run end when the drained tail carried
    /// one (for example the target exited just as the stop was requested);
    /// the phase still becomes `Idle` because the stop was explicit. A
    /// parent-requested stop normally carries no run end: the helper's stop
    /// acknowledgement is a clean end of the stream, never a target exit.
    pub fn stop(&mut self) -> Option<PeerRunEnd> {
        self.stop_run().1
    }

    /// Producer side: drains every event the helper currently has into the
    /// bounded chunk queue. Returns the transition when the run ended.
    pub fn pump(&mut self) -> Option<PeerRunEnd> {
        let mut run = match std::mem::replace(&mut self.run, RunState::Idle) {
            RunState::Active(run) => run,
            // An ended or absent run keeps its recorded state.
            other => {
                self.run = other;
                return None;
            }
        };
        match self.drain_run(&mut run) {
            Some(end) => {
                run.helper.stop();
                self.helper_metrics = run.helper.metrics();
                self.run = RunState::Ended(end.clone());
                Some(end)
            }
            None => {
                self.run = RunState::Active(run);
                None
            }
        }
    }

    /// Drain every event the helper currently has into the bounded chunk
    /// queue, returning the run end when a terminal event or an invalid
    /// frame arrives. Events after a terminal one are never delivered.
    fn drain_run(&mut self, run: &mut CaptureRun) -> Option<PeerRunEnd> {
        while let Some(event) = run.helper.poll_event() {
            match event {
                PeerHelperEvent::Frame(frame) => match decode_frame(&run.assembly.format, &frame) {
                    Ok(mono) => {
                        let chunk = run.assembly.assemble(mono);
                        if self.chunks.len() >= self.queue_chunks {
                            self.dropped_chunks = self.dropped_chunks.saturating_add(1);
                            run.assembly.mark_discontinuity();
                        } else {
                            self.chunks.push_back(chunk);
                        }
                    }
                    Err(reason) => {
                        return Some(PeerRunEnd::SourceFailure {
                            instance_id: run.identity.instance_id.clone(),
                            reason: reason.to_owned(),
                        });
                    }
                },
                PeerHelperEvent::Discontinuity => run.assembly.mark_discontinuity(),
                PeerHelperEvent::TargetExited => {
                    return Some(PeerRunEnd::TargetExited {
                        instance_id: run.identity.instance_id.clone(),
                    });
                }
                PeerHelperEvent::SourceFailure(reason) => {
                    return Some(PeerRunEnd::SourceFailure {
                        instance_id: run.identity.instance_id.clone(),
                        reason,
                    });
                }
            }
        }
        None
    }

    /// Consumer side: drains the queued chunks.
    pub fn take(&mut self) -> Vec<AudioChunk> {
        self.chunks.drain(..).collect()
    }

    /// One pump-and-drain step for integrations that do not separate the
    /// producer and consumer sides.
    pub fn poll(&mut self) -> PeerPoll {
        let run_end = self.pump();
        PeerPoll {
            chunks: self.take(),
            run_end,
        }
    }

    pub fn phase(&self) -> PeerCapturePhase {
        match &self.run {
            RunState::Idle => PeerCapturePhase::Idle,
            RunState::Active(run) => PeerCapturePhase::Capturing {
                instance_id: run.identity.instance_id.clone(),
                epoch: run.assembly.epoch,
            },
            RunState::Ended(end) => PeerCapturePhase::Ended(end.clone()),
        }
    }

    /// Chunks dropped because the queue was full. Each also flagged the
    /// next delivered chunk as a discontinuity.
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks
    }

    /// Loss counters reported by the helper itself: live for the active
    /// run, otherwise the snapshot taken when the last run's helper was
    /// stopped. Cumulative within one run and reset when a new run starts,
    /// so a run's loss stays attributable to that run and is never hidden
    /// behind zero counters. Fake helpers that do not override
    /// [`PeerCaptureHelper::metrics`] report zeroes.
    pub fn helper_metrics(&self) -> PeerHelperMetrics {
        match &self.run {
            RunState::Active(run) => run.helper.metrics(),
            _ => self.helper_metrics,
        }
    }

    pub fn queued_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Hard gates on a started helper: process-specific capture must be
    /// proven (proctap falls back to whole-device capture silently), and
    /// the negotiated format must be decodable. A rejected helper is
    /// stopped immediately.
    fn verify_start(
        started: StartedPeerCapture,
    ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
        if !started.process_specific {
            let StartedPeerCapture { mut helper, .. } = started;
            helper.stop();
            return Err(PeerCaptureStartError::NotProcessSpecific);
        }
        if !started.format.is_valid() {
            let StartedPeerCapture { mut helper, .. } = started;
            helper.stop();
            return Err(PeerCaptureStartError::SetupFailed(
                "the helper reported an invalid stream format".to_owned(),
            ));
        }
        Ok(started)
    }

    fn begin_run(
        &mut self,
        identity: ResolvedPeerIdentity,
        started: StartedPeerCapture,
    ) -> PeerCaptureStarted {
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        let format = started.format;
        self.run = RunState::Active(CaptureRun {
            identity: identity.clone(),
            helper: started.helper,
            assembly: ChunkAssembly::new(epoch, format),
        });
        PeerCaptureStarted {
            identity,
            epoch,
            format,
        }
    }

    /// Stops the active run, returning its instance identity and the run end
    /// carried by the drained stop-time tail, if any. The helper is stopped
    /// first and its remaining events are then drained into the chunk queue,
    /// so the tail audio survives the stop; the helper's loss counters are
    /// snapshotted before it is dropped. An already ended or absent run
    /// keeps its recorded end state.
    fn stop_run(&mut self) -> (Option<String>, Option<PeerRunEnd>) {
        match std::mem::replace(&mut self.run, RunState::Idle) {
            RunState::Active(mut run) => {
                run.helper.stop();
                let tail_end = self.drain_run(&mut run);
                self.helper_metrics = run.helper.metrics();
                (Some(run.identity.instance_id), tail_end)
            }
            ended @ RunState::Ended(_) => {
                self.run = ended;
                (None, None)
            }
            RunState::Idle => (None, None),
        }
    }
}

/// Read-only view into a [`ScriptedHelper`] after the adapter consumed it.
#[derive(Clone, Default)]
pub struct ScriptedProbe {
    stopped: Arc<AtomicBool>,
    polled_events: Arc<AtomicUsize>,
}

impl ScriptedProbe {
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    pub fn polled_events(&self) -> usize {
        self.polled_events.load(Ordering::Relaxed)
    }
}

/// Helper fixture: replays a scripted event sequence, then reports no
/// events. Needs no VRChat or Win32.
pub struct ScriptedHelper {
    events: VecDeque<PeerHelperEvent>,
    probe: ScriptedProbe,
}

impl ScriptedHelper {
    pub fn new(events: Vec<PeerHelperEvent>) -> Self {
        Self {
            events: events.into(),
            probe: ScriptedProbe::default(),
        }
    }

    /// Probe taken before handing the helper to a factory.
    pub fn probe(&self) -> ScriptedProbe {
        self.probe.clone()
    }
}

impl PeerCaptureHelper for ScriptedHelper {
    fn poll_event(&mut self) -> Option<PeerHelperEvent> {
        let event = self.events.pop_front();
        if event.is_some() {
            self.probe.polled_events.fetch_add(1, Ordering::Relaxed);
        }
        event
    }

    fn stop(&mut self) {
        self.probe.stopped.store(true, Ordering::Relaxed);
        self.events.clear();
    }
}

/// One scripted helper start: the helper plus the handshake facts the
/// native side must report. Defaults to the preferred format and proven
/// process-specific capture.
pub struct ScriptedStart {
    pub helper: ScriptedHelper,
    pub format: PeerStreamFormat,
    pub process_specific: bool,
}

impl ScriptedStart {
    pub fn new(helper: ScriptedHelper) -> Self {
        Self {
            helper,
            format: PeerStreamFormat::PREFERRED,
            process_specific: true,
        }
    }

    pub fn with_format(mut self, format: PeerStreamFormat) -> Self {
        self.format = format;
        self
    }

    /// Simulates proctap's silent whole-device fallback: the helper works
    /// but cannot prove process-specific capture.
    pub fn system_wide(mut self) -> Self {
        self.process_specific = false;
        self
    }
}

/// Factory fixture: records every requested identity and replays one
/// scripted start result per call.
pub struct ScriptedHelperFactory {
    results: VecDeque<Result<ScriptedStart, PeerCaptureStartError>>,
    started_identities: Vec<ResolvedPeerIdentity>,
}

impl ScriptedHelperFactory {
    pub fn new(results: Vec<Result<ScriptedStart, PeerCaptureStartError>>) -> Self {
        Self {
            results: results.into(),
            started_identities: Vec::new(),
        }
    }

    /// Identities the factory was asked to capture, in order.
    pub fn started_identities(&self) -> &[ResolvedPeerIdentity] {
        &self.started_identities
    }
}

impl PeerCaptureHelperFactory for ScriptedHelperFactory {
    fn start(
        &mut self,
        identity: &ResolvedPeerIdentity,
    ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
        self.started_identities.push(identity.clone());
        match self.results.pop_front() {
            Some(Ok(scripted)) => Ok(StartedPeerCapture {
                helper: Box::new(scripted.helper),
                format: scripted.format,
                process_specific: scripted.process_specific,
            }),
            Some(Err(error)) => Err(error),
            None => Err(PeerCaptureStartError::SetupFailed(
                "scripted helper factory exhausted".to_owned(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::peer_resolver::{
        PlatformSupport, ProcessSnapshot, ScriptedSnapshots, SnapshotError,
    };

    fn vrchat(pid: u32, ticks: u64) -> ProcessSnapshot {
        ProcessSnapshot::current_user(pid, None, r"C:\Games\VRChat\VRChat.exe", ticks)
    }

    fn ok_start(events: Vec<PeerHelperEvent>) -> Result<ScriptedStart, PeerCaptureStartError> {
        Ok(ScriptedStart::new(ScriptedHelper::new(events)))
    }

    fn scripted_adapter(
        tables: Vec<Vec<ProcessSnapshot>>,
        helpers: Vec<Result<ScriptedStart, PeerCaptureStartError>>,
        queue_chunks: usize,
    ) -> PeerCaptureAdapter<ScriptedSnapshots, ScriptedHelperFactory> {
        let resolver =
            PeerResolver::new(ScriptedSnapshots::new(tables), PlatformSupport::Supported);
        PeerCaptureAdapter::with_queue_chunks(
            resolver,
            ScriptedHelperFactory::new(helpers),
            queue_chunks,
        )
    }

    /// Encodes little-endian f32 stereo, the preferred wire format.
    fn frame(samples: &[f32]) -> PeerHelperEvent {
        PeerHelperEvent::Frame(PeerFrame {
            data: samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect(),
        })
    }

    /// Encodes little-endian s16, the PCM fallback wire format.
    fn pcm_frame(samples: &[i16]) -> PeerHelperEvent {
        PeerHelperEvent::Frame(PeerFrame {
            data: samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect(),
        })
    }

    fn raw_frame(data: Vec<u8>) -> PeerHelperEvent {
        PeerHelperEvent::Frame(PeerFrame { data })
    }

    /// Helper that delivers one page of events per availability window: the
    /// pull model signals "no events right now" between pages, so a test can
    /// drain the queue between bursts.
    struct PagedHelper {
        pages: VecDeque<VecDeque<PeerHelperEvent>>,
        current: VecDeque<PeerHelperEvent>,
        page_open: bool,
        stopped: bool,
    }

    impl PagedHelper {
        fn new(pages: Vec<Vec<PeerHelperEvent>>) -> Self {
            Self {
                pages: pages.into_iter().map(VecDeque::from).collect(),
                current: VecDeque::new(),
                page_open: false,
                stopped: false,
            }
        }
    }

    impl PeerCaptureHelper for PagedHelper {
        fn poll_event(&mut self) -> Option<PeerHelperEvent> {
            if self.stopped {
                return None;
            }
            if self.current.is_empty() {
                if self.page_open {
                    // The open page is exhausted: report idle for this
                    // window, then open the next page on the next call.
                    self.page_open = false;
                    return None;
                }
                self.current = self.pages.pop_front()?;
                self.page_open = true;
            }
            self.current.pop_front()
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    struct PagedFactory {
        helper: Option<PagedHelper>,
    }

    impl PeerCaptureHelperFactory for PagedFactory {
        fn start(
            &mut self,
            _identity: &ResolvedPeerIdentity,
        ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
            self.helper
                .take()
                .map(|helper| StartedPeerCapture {
                    helper: Box::new(helper),
                    format: PeerStreamFormat::PREFERRED,
                    process_specific: true,
                })
                .ok_or(PeerCaptureStartError::Unavailable)
        }
    }

    /// Helper that stays silent until stopped, then delivers its buffered
    /// tail: the native helper's stop-drain contract. Reports scripted loss
    /// counters through [`PeerCaptureHelper::metrics`].
    struct TailHelper {
        tail: VecDeque<PeerHelperEvent>,
        stopped: bool,
        metrics: PeerHelperMetrics,
    }

    impl TailHelper {
        fn new(tail: Vec<PeerHelperEvent>, metrics: PeerHelperMetrics) -> Self {
            Self {
                tail: tail.into(),
                stopped: false,
                metrics,
            }
        }
    }

    impl PeerCaptureHelper for TailHelper {
        fn poll_event(&mut self) -> Option<PeerHelperEvent> {
            if self.stopped {
                self.tail.pop_front()
            } else {
                None
            }
        }

        fn stop(&mut self) {
            self.stopped = true;
        }

        fn metrics(&self) -> PeerHelperMetrics {
            self.metrics
        }
    }

    struct TailFactory {
        helpers: VecDeque<TailHelper>,
    }

    impl PeerCaptureHelperFactory for TailFactory {
        fn start(
            &mut self,
            _identity: &ResolvedPeerIdentity,
        ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
            self.helpers
                .pop_front()
                .map(|helper| StartedPeerCapture {
                    helper: Box::new(helper),
                    format: PeerStreamFormat::PREFERRED,
                    process_specific: true,
                })
                .ok_or(PeerCaptureStartError::Unavailable)
        }
    }

    fn tail_adapter(
        tables: Vec<Vec<ProcessSnapshot>>,
        helpers: Vec<TailHelper>,
        queue_chunks: usize,
    ) -> PeerCaptureAdapter<ScriptedSnapshots, TailFactory> {
        let resolver =
            PeerResolver::new(ScriptedSnapshots::new(tables), PlatformSupport::Supported);
        PeerCaptureAdapter::with_queue_chunks(
            resolver,
            TailFactory {
                helpers: helpers.into(),
            },
            queue_chunks,
        )
    }

    #[test]
    fn start_captures_chunks_with_epoch_counters_and_discontinuity() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![ok_start(vec![
                frame(&[1.0, -1.0, 0.5, 0.25]),
                frame(&[0.5, 0.5]),
            ])],
            8,
        );
        let started = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(started.epoch, 1);
        assert_eq!(started.identity.instance_id, "100:5");
        assert_eq!(started.format, PeerStreamFormat::PREFERRED);
        assert_eq!(
            adapter.phase(),
            PeerCapturePhase::Capturing {
                instance_id: "100:5".into(),
                epoch: 1,
            }
        );

        let poll = adapter.poll();
        assert_eq!(poll.run_end, None);
        assert_eq!(poll.chunks.len(), 2);
        let first = &poll.chunks[0];
        assert_eq!(first.source, AudioSource::Peer);
        assert_eq!(first.capture_epoch, 1);
        assert_eq!(first.first_sample, 0);
        assert_eq!(first.sample_rate, PROCESS_CAPTURE_SAMPLE_RATE_HZ);
        // The first chunk of every run resets consumers.
        assert!(first.discontinuity);
        // Stereo frames downmix by averaging.
        assert_eq!(first.samples, vec![0.0, 0.375]);
        let second = &poll.chunks[1];
        assert_eq!(second.first_sample, 2);
        assert!(!second.discontinuity);
        assert_eq!(second.samples, vec![0.5]);
        assert_eq!(adapter.dropped_chunks(), 0);
    }

    #[test]
    fn the_pcm_fallback_format_is_decoded_and_stamped_with_its_rate() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(ScriptedHelper::new(vec![
                pcm_frame(&[i16::MIN, i16::MAX, 16384, 0]),
            ]))
            .with_format(PeerStreamFormat::PCM_FALLBACK))],
            8,
        );
        let started = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(started.format, PeerStreamFormat::PCM_FALLBACK);
        let poll = adapter.poll();
        assert_eq!(poll.chunks.len(), 1);
        let chunk = &poll.chunks[0];
        assert_eq!(chunk.sample_rate, FALLBACK_CAPTURE_SAMPLE_RATE_HZ);
        let expected = [
            (i16::MIN as f32 / 32768.0 + i16::MAX as f32 / 32768.0) / 2.0,
            (16384.0_f32 / 32768.0 + 0.0) / 2.0,
        ];
        assert_eq!(chunk.samples, expected);
    }

    #[test]
    fn a_mono_stream_passes_through_unchanged() {
        let mono = PeerStreamFormat {
            sample_rate: 48_000,
            channels: 1,
            encoding: PeerSampleEncoding::F32,
        };
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(ScriptedHelper::new(vec![frame(&[
                0.25, -0.75,
            ])]))
            .with_format(mono))],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let poll = adapter.poll();
        assert_eq!(poll.chunks.len(), 1);
        assert_eq!(poll.chunks[0].samples, vec![0.25, -0.75]);
        assert_eq!(poll.chunks[0].first_sample, 0);
    }

    #[test]
    fn a_start_that_cannot_prove_process_specific_capture_is_fatal() {
        let helper = ScriptedHelper::new(vec![]);
        let probe = helper.probe();
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).system_wide())],
            8,
        );
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Helper(
                PeerCaptureStartError::NotProcessSpecific
            ))
        );
        // The silently-whole-device helper was stopped, never streamed.
        assert!(probe.stopped());
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
    }

    #[test]
    fn an_invalid_negotiated_format_fails_the_start() {
        let helper = ScriptedHelper::new(vec![]);
        let probe = helper.probe();
        let invalid = PeerStreamFormat {
            sample_rate: 48_000,
            channels: 0,
            encoding: PeerSampleEncoding::F32,
        };
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).with_format(invalid))],
            8,
        );
        assert!(matches!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Helper(PeerCaptureStartError::SetupFailed(
                _
            )))
        ));
        assert!(probe.stopped());
    }

    #[test]
    fn saturation_drops_whole_chunks_and_marks_the_next_delivered_one() {
        let resolver = PeerResolver::new(
            ScriptedSnapshots::new(vec![vec![vrchat(100, 5)]]),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::with_queue_chunks(
            resolver,
            PagedFactory {
                helper: Some(PagedHelper::new(vec![
                    vec![frame(&[0.1, 0.1]), frame(&[0.2, 0.2]), frame(&[0.3, 0.3])],
                    vec![frame(&[0.4, 0.4])],
                ])),
            },
            2,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();

        // First burst: two chunks fit, the third is dropped whole.
        assert_eq!(adapter.pump(), None);
        let delivered = adapter.take();
        assert_eq!(delivered.len(), 2);
        assert_eq!(adapter.dropped_chunks(), 1);
        assert_eq!(delivered[1].first_sample, 1);
        assert!(!delivered[1].discontinuity);

        // Second burst: the delivered chunk jumped over the dropped one.
        assert_eq!(adapter.pump(), None);
        let delivered = adapter.take();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].first_sample, 3);
        assert!(delivered[0].discontinuity);
    }

    #[test]
    fn helper_discontinuity_flags_the_next_chunk_without_losing_position() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![ok_start(vec![
                frame(&[0.1, 0.1]),
                PeerHelperEvent::Discontinuity,
                frame(&[0.2, 0.2]),
            ])],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let poll = adapter.poll();
        assert_eq!(poll.chunks.len(), 2);
        // The counter did not advance: the loss amount is unknown.
        assert_eq!(poll.chunks[1].first_sample, 1);
        assert!(poll.chunks[1].discontinuity);
    }

    #[test]
    fn target_exit_ends_the_run_and_stops_the_helper() {
        let helper = ScriptedHelper::new(vec![
            frame(&[0.1, 0.1]),
            PeerHelperEvent::TargetExited,
            frame(&[0.9, 0.9]),
        ]);
        let probe = helper.probe();
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(helper))],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();

        let poll = adapter.poll();
        assert_eq!(poll.chunks.len(), 1);
        assert_eq!(
            poll.run_end,
            Some(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
        assert_eq!(
            adapter.phase(),
            PeerCapturePhase::Ended(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
        // The helper was stopped and its remaining events never delivered.
        assert!(probe.stopped());
        assert_eq!(probe.polled_events(), 2);
        assert!(adapter.poll().chunks.is_empty());
        // Pumping an ended run keeps its recorded end state.
        assert_eq!(
            adapter.phase(),
            PeerCapturePhase::Ended(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
    }

    #[test]
    fn helper_failure_and_invalid_frames_end_the_run_as_source_failure() {
        let bad_frames = vec![
            raw_frame(vec![]),
            raw_frame(vec![0, 1, 2]),
            frame(&[f32::NAN, 0.0]),
            raw_frame(vec![0; (MAX_FRAME_BLOCK_SAMPLES + 2) * 4]),
        ];
        for bad in bad_frames {
            let mut adapter = scripted_adapter(
                vec![vec![vrchat(100, 5)]],
                vec![ok_start(vec![frame(&[0.1, 0.1]), bad])],
                8,
            );
            adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
            let poll = adapter.poll();
            assert_eq!(
                poll.chunks.len(),
                1,
                "valid audio before the failure survives"
            );
            match poll.run_end {
                Some(PeerRunEnd::SourceFailure {
                    instance_id,
                    reason,
                }) => {
                    assert_eq!(instance_id, "100:5");
                    assert!(!reason.is_empty());
                }
                other => panic!("expected a source failure, got {other:?}"),
            }
        }

        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![ok_start(vec![PeerHelperEvent::SourceFailure(
                "wasapi error".to_owned(),
            )])],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let poll = adapter.poll();
        assert_eq!(
            poll.run_end,
            Some(PeerRunEnd::SourceFailure {
                instance_id: "100:5".into(),
                reason: "wasapi error".into(),
            })
        );
    }

    #[test]
    fn a_finite_channel_sum_that_overflows_is_a_source_failure() {
        // Each channel is finite (3.0e38 < f32::MAX), but their sum
        // overflows f32: the downmix must reject the frame instead of
        // emitting an infinite sample into the chunk queue.
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![ok_start(vec![frame(&[0.1, 0.1]), frame(&[3.0e38, 3.0e38])])],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let poll = adapter.poll();
        assert_eq!(
            poll.chunks.len(),
            1,
            "valid audio before the failure survives"
        );
        match poll.run_end {
            Some(PeerRunEnd::SourceFailure {
                instance_id,
                reason,
            }) => {
                assert_eq!(instance_id, "100:5");
                assert!(reason.contains("sum"), "unexpected reason: {reason}");
            }
            other => panic!("expected a source failure, got {other:?}"),
        }
    }

    #[test]
    fn restart_after_exit_allocates_a_new_epoch_with_a_fresh_counter() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)], vec![vrchat(200, 9)]],
            vec![
                ok_start(vec![PeerHelperEvent::TargetExited]),
                ok_start(vec![frame(&[0.5, 0.5])]),
            ],
            8,
        );
        let started = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(started.epoch, 1);
        let poll = adapter.poll();
        assert!(matches!(
            poll.run_end,
            Some(PeerRunEnd::TargetExited { .. })
        ));

        let refresh = adapter.refresh().unwrap();
        let PeerRefresh::Started {
            previous_instance_id,
            started,
        } = refresh
        else {
            panic!("expected a restart, got {refresh:?}");
        };
        assert_eq!(previous_instance_id, None);
        assert_eq!(started.epoch, 2);
        assert_eq!(started.identity.instance_id, "200:9");

        let poll = adapter.poll();
        assert_eq!(poll.chunks.len(), 1);
        let chunk = &poll.chunks[0];
        assert_eq!(chunk.capture_epoch, 2);
        assert_eq!(chunk.first_sample, 0);
        assert!(chunk.discontinuity);
        assert_eq!(
            adapter
                .factory()
                .started_identities()
                .iter()
                .map(|identity| identity.instance_id.as_str())
                .collect::<Vec<_>>(),
            vec!["100:5", "200:9"]
        );
    }

    #[test]
    fn refresh_keeps_a_matching_run_and_restarts_on_identity_change() {
        let first = ScriptedHelper::new(vec![frame(&[0.1, 0.1])]);
        let first_probe = first.probe();
        let mut adapter = scripted_adapter(
            vec![
                vec![vrchat(100, 5)],
                vec![vrchat(100, 5)],
                vec![vrchat(200, 9)],
            ],
            vec![
                Ok(ScriptedStart::new(first)),
                Ok(ScriptedStart::new(ScriptedHelper::new(vec![]))),
            ],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();

        // Same instance identity: no restart, no new helper.
        assert_eq!(adapter.refresh().unwrap(), PeerRefresh::Unchanged);
        assert_eq!(adapter.factory().started_identities().len(), 1);
        assert!(!first_probe.stopped());

        // The process table now shows a different instance (a restart the
        // exit watch has not reported yet): the run is replaced.
        let refresh = adapter.refresh().unwrap();
        let PeerRefresh::Started {
            previous_instance_id,
            started,
        } = refresh
        else {
            panic!("expected a restart, got {refresh:?}");
        };
        assert_eq!(previous_instance_id, Some("100:5".to_owned()));
        assert_eq!(started.epoch, 2);
        assert!(first_probe.stopped());
    }

    #[test]
    fn refresh_reports_unavailable_resolution_but_keeps_the_live_run() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)], vec![]],
            vec![ok_start(vec![frame(&[0.1, 0.1])])],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let refresh = adapter.refresh().unwrap();
        assert_eq!(
            refresh,
            PeerRefresh::ResolutionUnavailable(PeerUnavailable::NoProcess)
        );
        assert!(matches!(
            adapter.phase(),
            PeerCapturePhase::Capturing { .. }
        ));
        assert_eq!(adapter.factory().started_identities().len(), 1);
    }

    #[test]
    fn start_surfaces_resolution_and_helper_failures() {
        // No VRChat process.
        let mut adapter = scripted_adapter(vec![vec![]], vec![], 8);
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Unavailable(PeerUnavailable::NoProcess))
        );
        // Helper cannot verify the resolved identity (PID reused).
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Err(PeerCaptureStartError::IdentityMismatch)],
            8,
        );
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Helper(
                PeerCaptureStartError::IdentityMismatch
            ))
        );
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
        // Ambiguous table.
        let mut adapter = scripted_adapter(vec![vec![vrchat(100, 5), vrchat(200, 9)]], vec![], 8);
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Unavailable(PeerUnavailable::Ambiguous))
        );
    }

    #[test]
    fn a_snapshot_failure_never_masquerades_as_no_process() {
        let resolver = PeerResolver::new(
            ScriptedSnapshots::fallible(vec![Err(SnapshotError::new("helper timed out"))]),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(resolver, ScriptedHelperFactory::new(vec![]));
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Unavailable(PeerUnavailable::SnapshotFailed))
        );
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
        // Refresh reports the same failure without disturbing state.
        assert_eq!(
            adapter.refresh().unwrap(),
            PeerRefresh::ResolutionUnavailable(PeerUnavailable::SnapshotFailed)
        );
    }

    #[test]
    fn device_loopback_requires_opt_in_and_is_not_implemented() {
        let named = DeviceLoopbackOptIn::acknowledge_self_echo_named("Speakers (Realtek)");
        assert_eq!(named.device_name(), Some("Speakers (Realtek)"));
        let default = DeviceLoopbackOptIn::acknowledge_self_echo_default();
        assert_eq!(default.device_name(), None);
        assert!(default.warning().contains("self echo"));
        assert_eq!(default.warning(), DEVICE_LOOPBACK_SELF_ECHO_WARNING);

        let mut adapter = scripted_adapter(vec![vec![vrchat(100, 5)]], vec![], 8);
        assert_eq!(
            adapter.start(PeerCaptureTarget::DeviceLoopback(named)),
            Err(PeerStartError::DeviceLoopbackNotImplemented)
        );
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
        assert_eq!(
            PeerCaptureTarget::default(),
            PeerCaptureTarget::VrchatProcess
        );
    }

    #[test]
    fn an_explicit_restart_replaces_the_run_and_stops_the_old_helper() {
        let first = ScriptedHelper::new(vec![]);
        let first_probe = first.probe();
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![
                Ok(ScriptedStart::new(first)),
                Ok(ScriptedStart::new(ScriptedHelper::new(vec![]))),
            ],
            8,
        );
        let started = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(started.epoch, 1);
        let restarted = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(restarted.epoch, 2);
        assert!(first_probe.stopped());
    }

    #[test]
    fn stop_keeps_queued_audio_and_idles_the_adapter() {
        let helper = ScriptedHelper::new(vec![frame(&[0.1, 0.1])]);
        let probe = helper.probe();
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![Ok(ScriptedStart::new(helper))],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(adapter.pump(), None);
        // A helper with no stop-time tail reports no run end from stop().
        assert_eq!(adapter.stop(), None);
        assert!(probe.stopped());
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
        // Captured audio is never discarded silently.
        assert_eq!(adapter.take().len(), 1);
        assert!(adapter.poll().chunks.is_empty());
    }

    #[test]
    fn stop_drains_the_helper_tail_into_the_chunk_queue_before_idling() {
        let mut adapter = tail_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![TailHelper::new(
                vec![
                    frame(&[0.5, 0.5]),
                    frame(&[0.25, 0.25]),
                    PeerHelperEvent::TargetExited,
                ],
                PeerHelperMetrics {
                    dropped_frames: 7,
                    discontinuities: 2,
                },
            )],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        // The tail is buffered inside the helper: nothing arrives before
        // the stop.
        assert!(adapter.poll().chunks.is_empty());
        let end = adapter.stop();
        // The terminal metadata of the tail survives the stop.
        assert_eq!(
            end,
            Some(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
        // ...and so does its audio, assembled with the run's epoch and
        // counters.
        let chunks = adapter.take();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].capture_epoch, 1);
        assert!(chunks[0].discontinuity);
        assert_eq!(chunks[0].first_sample, 0);
        assert_eq!(chunks[0].samples, vec![0.5]);
        assert!(!chunks[1].discontinuity);
        assert_eq!(chunks[1].first_sample, 1);
        // An explicit stop still idles the adapter.
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
        // The run's loss counters stay readable after the helper is gone;
        // loss is never hidden behind zero counters.
        assert_eq!(
            adapter.helper_metrics(),
            PeerHelperMetrics {
                dropped_frames: 7,
                discontinuities: 2,
            }
        );
    }

    #[test]
    fn a_source_failure_in_the_stop_tail_is_reported_and_audio_survives() {
        let mut adapter = tail_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![TailHelper::new(
                vec![
                    frame(&[0.5, 0.5]),
                    PeerHelperEvent::SourceFailure("wasapi glitch".into()),
                ],
                PeerHelperMetrics::default(),
            )],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let end = adapter.stop();
        assert_eq!(
            end,
            Some(PeerRunEnd::SourceFailure {
                instance_id: "100:5".into(),
                reason: "wasapi glitch".into(),
            })
        );
        assert_eq!(adapter.take().len(), 1);
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
    }

    #[test]
    fn a_restart_drains_the_old_runs_tail_before_the_new_epoch() {
        let mut adapter = tail_adapter(
            vec![vec![vrchat(100, 5)], vec![vrchat(200, 9)]],
            vec![
                TailHelper::new(
                    vec![frame(&[0.5, 0.5]), PeerHelperEvent::TargetExited],
                    PeerHelperMetrics {
                        dropped_frames: 3,
                        discontinuities: 1,
                    },
                ),
                TailHelper::new(vec![], PeerHelperMetrics::default()),
            ],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let refresh = adapter.refresh().unwrap();
        assert!(matches!(refresh, PeerRefresh::Started { .. }));
        // The old run's tail audio survived the replacement, stamped with
        // its own epoch.
        let chunks = adapter.take();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].capture_epoch, 1);
        assert_eq!(chunks[0].samples, vec![0.5]);
        // The new run reports its own counters, not the old run's.
        assert_eq!(adapter.helper_metrics(), PeerHelperMetrics::default());
    }

    #[test]
    fn fake_helpers_without_a_metrics_override_report_zeroes() {
        let mut adapter = scripted_adapter(
            vec![vec![vrchat(100, 5)]],
            vec![ok_start(vec![frame(&[0.1, 0.1])])],
            8,
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(adapter.helper_metrics(), PeerHelperMetrics::default());
        adapter.stop();
        assert_eq!(adapter.helper_metrics(), PeerHelperMetrics::default());
    }

    #[test]
    fn an_idle_helper_yields_no_chunks_and_no_transition() {
        let mut adapter = scripted_adapter(vec![vec![vrchat(100, 5)]], vec![ok_start(vec![])], 8);
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        let poll = adapter.poll();
        assert!(poll.chunks.is_empty());
        assert_eq!(poll.run_end, None);
        assert!(matches!(
            adapter.phase(),
            PeerCapturePhase::Capturing { .. }
        ));
    }
}
