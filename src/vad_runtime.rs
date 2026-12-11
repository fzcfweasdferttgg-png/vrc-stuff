//! Streaming VAD runtime on the shared transcribe.cpp CPU/Vulkan backends.
//!
//! One [`VadModel`] owns a verified VAD GGUF on a selected [`BackendSelection`];
//! each capture channel (self / peer) opens an independent [`VadSessionEngine`]
//! and a [`VadGating`] state machine ported from PuriPuly's
//! `core/vad/gating.py`. Frame size and rate come from the model's
//! `vad_info`; nothing here hardcodes 512 samples. Self and peer share one
//! loaded model when their `{artifact, backend, device}` keys match, and load
//! separate bounded models when they differ.

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use transcribe_cpp::{CancelToken, Error as TranscribeError, Model, VadSession};

use crate::artifact::verify_file;
use crate::resample::TARGET_SAMPLE_RATE;
use crate::transcribe::{BackendSelection, load_gguf_model};
use crate::vad::puripuly_artifact_spec;

// PuriPuly gating defaults: config/settings_vnext/schema.py,
// config/vad_defaults.py and core/vad/gating.py.
pub const SELF_VAD_ONSET_THRESHOLD: f32 = 0.30;
pub const SELF_VAD_CONTINUATION_THRESHOLD: f32 = 0.20;
pub const PEER_VAD_ONSET_THRESHOLD: f32 = 0.40;
pub const PEER_VAD_CONTINUATION_THRESHOLD: f32 = 0.30;
/// Self hangover with low-latency translation (PuriPuly default mode).
pub const VAD_LOW_LATENCY_HANGOVER_MS: u32 = 500;
/// Self hangover in stable (non-low-latency) mode.
pub const VAD_STABLE_HANGOVER_MS: u32 = 1000;
pub const PEER_VAD_HANGOVER_MS: u32 = 500;
pub const VAD_PRE_ROLL_MS: u32 = 500;
pub const SELF_VAD_START_COMMIT_FRAMES: usize = 1;
pub const PEER_VAD_START_COMMIT_FRAMES: usize = 3;

/// Gating thresholds and cadence for one capture channel.
#[derive(Clone, Debug, PartialEq)]
pub struct VadGatingConfig {
    /// A frame at or above this probability starts (or candidates) speech.
    pub onset_threshold: f32,
    /// Inside speech, a frame below this probability counts as silence.
    pub continuation_threshold: f32,
    /// Consecutive silence frames this long end the utterance.
    pub hangover_ms: u32,
    /// Audio kept before the onset frame and returned in `SpeechStart`.
    pub pre_roll_ms: u32,
    /// Consecutive onset frames required before an utterance commits.
    pub start_commit_frames: usize,
    /// When set (peer), hangover never ends speech; the owner seals
    /// segments explicitly through [`VadGating::seal_active`].
    pub external_delivery_boundaries: bool,
}

impl VadGatingConfig {
    /// Self microphone channel: 0.30/0.20, pre-roll 500 ms, single-frame
    /// start. `hangover_ms` is [`VAD_LOW_LATENCY_HANGOVER_MS`] or
    /// [`VAD_STABLE_HANGOVER_MS`] depending on the translation mode.
    pub fn self_capture(hangover_ms: u32) -> Self {
        Self {
            onset_threshold: SELF_VAD_ONSET_THRESHOLD,
            continuation_threshold: SELF_VAD_CONTINUATION_THRESHOLD,
            hangover_ms,
            pre_roll_ms: VAD_PRE_ROLL_MS,
            start_commit_frames: SELF_VAD_START_COMMIT_FRAMES,
            external_delivery_boundaries: false,
        }
    }

    /// Peer loopback channel: 0.40/0.30, hangover 500 ms, pre-roll 500 ms,
    /// three-frame start, externally sealed segment boundaries.
    pub fn peer_capture() -> Self {
        Self {
            onset_threshold: PEER_VAD_ONSET_THRESHOLD,
            continuation_threshold: PEER_VAD_CONTINUATION_THRESHOLD,
            hangover_ms: PEER_VAD_HANGOVER_MS,
            pre_roll_ms: VAD_PRE_ROLL_MS,
            start_commit_frames: PEER_VAD_START_COMMIT_FRAMES,
            external_delivery_boundaries: true,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if !(self.onset_threshold > 0.0 && self.onset_threshold <= 1.0) {
            return Err("VAD onset threshold must be in (0, 1]".into());
        }
        if !(self.continuation_threshold > 0.0
            && self.continuation_threshold <= self.onset_threshold)
        {
            return Err("VAD continuation threshold must be in (0, onset]".into());
        }
        if self.pre_roll_ms == 0 {
            return Err("VAD pre-roll must be at least 1 ms".into());
        }
        if self.start_commit_frames == 0 {
            return Err("VAD start commit must be at least one frame".into());
        }
        Ok(())
    }
}

/// Why an utterance ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpeechEndReason {
    /// Hangover silence completed the segment.
    Silence,
    /// End of the audio stream (EOF flush).
    SourceEof,
    /// Capture discontinuity or an engine abort/failure.
    SourceDiscontinuity,
    /// The owner sealed an externally bounded segment.
    DeliveryDeadline,
}

/// One gating output. Audio is 16 kHz mono f32, exactly as pushed.
#[derive(Clone, Debug, PartialEq)]
pub enum VadEvent {
    /// An utterance committed. `pre_roll` is up to `pre_roll_ms` of audio
    /// from before the onset frame; `chunk` is the onset frame itself.
    SpeechStart {
        utterance_id: u64,
        pre_roll: Vec<f32>,
        chunk: Vec<f32>,
    },
    /// One frame of an active utterance (including hangover silence).
    SpeechChunk { utterance_id: u64, chunk: Vec<f32> },
    /// The utterance ended; `trailing_silence_ms` counts the silence run.
    SpeechEnd {
        utterance_id: u64,
        trailing_silence_ms: u32,
        reason: SpeechEndReason,
    },
}

/// Distinct failure semantics of the VAD stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VadError {
    /// Pushed audio held a NaN or infinite sample. No engine, gating, or
    /// buffered-audio state changed; the caller may drop the bad audio and
    /// continue, or treat it as a discontinuity and [`VadGating::reset`].
    NonFiniteInput,
    /// Inference was cancelled through the cancel token. The native stream
    /// reset to frame 0; the gating sealed any active utterance as
    /// [`SpeechEndReason::SourceDiscontinuity`] and reset itself.
    Aborted,
    /// Engine or protocol failure (including a `first_frame` gap). The
    /// native stream reset to frame 0; the gating sealed any active
    /// utterance as [`SpeechEndReason::SourceDiscontinuity`] and reset.
    Engine(String),
}

impl fmt::Display for VadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteInput => write!(formatter, "VAD input held a non-finite sample"),
            Self::Aborted => write!(formatter, "VAD inference was aborted"),
            Self::Engine(message) => write!(formatter, "VAD engine failure: {message}"),
        }
    }
}

impl std::error::Error for VadError {}

/// A failed push or flush. `events` carries everything emitted before the
/// failure, including the discontinuity `SpeechEnd` seal, so downstream
/// consumers never keep a dangling utterance.
#[derive(Clone, Debug, PartialEq)]
pub struct VadFailure {
    pub error: VadError,
    pub events: Vec<VadEvent>,
}

/// Per-frame speech probability source: the port between [`VadGating`] and
/// the inference engine. Frames are exactly `frame_samples` of 16 kHz mono
/// f32; implementations must be deterministic for identical frame streams.
pub trait FrameEngine {
    /// Samples per scored frame, from the model's `vad_info`.
    fn frame_samples(&self) -> usize;
    /// Score one exact frame and return its speech probability.
    fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError>;
    /// Drop all stream state; the next frame scores from frame 0.
    fn reset(&mut self);
}

impl<T: FrameEngine + ?Sized> FrameEngine for Box<T> {
    fn frame_samples(&self) -> usize {
        (**self).frame_samples()
    }

    fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
        (**self).score_frame(frame)
    }

    fn reset(&mut self) {
        (**self).reset();
    }
}

/// A verified VAD GGUF loaded on one strict CPU or Vulkan backend.
pub struct VadModel {
    model: Model,
    frame_samples: usize,
}

impl VadModel {
    /// Verify the pinned PuriPuly Silero artifact (size + SHA-256), then
    /// load it on CPU. Used by the CLI smoke paths.
    pub fn load_verified(path: &Path) -> Result<Self, String> {
        Self::load_verified_on(path, &puripuly_artifact_spec(), &BackendSelection::Cpu)
    }

    /// Verify an exact catalog artifact (size + SHA-256) before loading it on
    /// the selected backend. Verification always precedes activation.
    pub fn load_verified_on(
        path: &Path,
        spec: &crate::artifact::ArtifactSpec,
        selection: &BackendSelection,
    ) -> Result<Self, String> {
        verify_file(path, spec, &AtomicBool::new(false)).map_err(|error| error.to_string())?;
        Self::load_on(path, selection)
    }

    /// Load an unverified VAD GGUF on CPU (test fixtures only).
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::load_on(path, &BackendSelection::Cpu)
    }

    /// Load a VAD GGUF on the strict CPU/Vulkan backend contract shared with
    /// ASR. Explicit Vulkan device ids resolve through the persistent device
    /// API without silent fallback; a missing selected device is an error.
    pub fn load_on(path: &Path, selection: &BackendSelection) -> Result<Self, String> {
        let model = load_gguf_model(path, selection)?;
        let info = model
            .vad_info()
            .map_err(|error| format!("model does not serve the VAD role: {error}"))?;
        if info.sample_rate != TARGET_SAMPLE_RATE as i32 {
            return Err(format!(
                "VAD model requires {} Hz audio; hex-vrc normalizes to {TARGET_SAMPLE_RATE} Hz",
                info.sample_rate
            ));
        }
        let frame_samples = usize::try_from(info.frame_samples)
            .ok()
            .filter(|&samples| samples > 0)
            .ok_or_else(|| {
                format!(
                    "VAD model reported an invalid frame size {}",
                    info.frame_samples
                )
            })?;
        Ok(Self {
            model,
            frame_samples,
        })
    }

    /// Samples per scored frame, from the model's `vad_info`.
    pub fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    pub fn model_description(&self) -> String {
        self.model
            .device()
            .map(|device| device.description)
            .unwrap_or_else(|_| "unknown device".into())
    }

    /// Open an independent VAD stream. Self and peer each own one engine
    /// from the same model; the native per-model compute lock serializes
    /// individual calls, not stream state.
    pub fn open_engine(&self) -> Result<VadSessionEngine, String> {
        let session = self
            .model
            .vad_session()
            .map_err(|error| format!("could not create VAD session: {error}"))?;
        Ok(VadSessionEngine {
            session,
            tracker: FrameTracker::default(),
            frame_samples: self.frame_samples,
        })
    }

    /// Open an engine and its gating in one step.
    pub fn open_gating(
        &self,
        config: VadGatingConfig,
    ) -> Result<VadGating<VadSessionEngine>, String> {
        VadGating::new(self.open_engine()?, config)
    }
}

/// Tracks the native stream position so a `first_frame` gap (which the
/// library reports after aborts or processing errors) never passes as
/// contiguous audio.
#[derive(Default)]
struct FrameTracker {
    next_frame: i64,
}

impl FrameTracker {
    fn accept(&mut self, first_frame: i64, n_probs: usize) -> Result<(), VadError> {
        if n_probs != 1 {
            return Err(VadError::Engine(format!(
                "one exact-frame feed returned {n_probs} probabilities"
            )));
        }
        if first_frame != self.next_frame {
            let expected = self.next_frame;
            return Err(VadError::Engine(format!(
                "VAD frame gap: expected frame {expected}, stream is at {first_frame}"
            )));
        }
        self.next_frame += 1;
        Ok(())
    }

    fn reset(&mut self) {
        self.next_frame = 0;
    }
}

/// A live transcribe.cpp VAD stream scoring exact frames on CPU.
pub struct VadSessionEngine {
    session: VadSession,
    tracker: FrameTracker,
    frame_samples: usize,
}

impl VadSessionEngine {
    /// Install a token that aborts in-flight inference; the call then
    /// fails with [`VadError::Aborted`] and the stream resets.
    pub fn set_cancel_token(&mut self, token: &CancelToken) {
        self.session.set_cancel_token(token);
    }

    pub fn clear_cancel_token(&mut self) {
        self.session.clear_cancel_token();
    }

    fn resync(&mut self) {
        self.session.stream_reset();
        self.tracker.reset();
    }
}

impl FrameEngine for VadSessionEngine {
    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
        debug_assert_eq!(
            frame.len(),
            self.frame_samples,
            "engine feeds are exact frames"
        );
        let result = self
            .session
            .stream_feed(frame)
            .map_err(|error| match error {
                // Invalid input leaves the native stream intact; the gating
                // pre-validates finiteness, so this is a protocol surprise.
                TranscribeError::InvalidArgument(message) => {
                    VadError::Engine(format!("native stream rejected an exact frame: {message}"))
                }
                // Aborts and processing errors reset the native stream to frame 0.
                TranscribeError::Aborted { .. } => {
                    self.tracker.reset();
                    VadError::Aborted
                }
                other => {
                    self.tracker.reset();
                    VadError::Engine(format!("VAD inference failed: {other}"))
                }
            })?;
        if let Err(error) = self.tracker.accept(result.first_frame, result.probs.len()) {
            self.resync();
            return Err(error);
        }
        Ok(result.probs[0])
    }

    fn reset(&mut self) {
        self.resync();
    }
}

struct PendingStart {
    utterance_id: u64,
    pre_roll: Vec<f32>,
    frames: Vec<Vec<f32>>,
}

/// PuriPuly-compatible utterance gating over any [`FrameEngine`].
///
/// Ported behavior (`core/vad/gating.py`): onset/continuation thresholds,
/// hangover in whole frames rounded up, pre-roll ring, multi-frame start
/// commit, engine reset after a silence `SpeechEnd`, and explicit full
/// reset on discontinuity. PuriPuly's `start_debounce_chunks` is dead
/// state in the ported version (only `start_commit_chunks` gates events),
/// so it is not carried over; rollover/delivery windows and capture-span
/// tracking belong to later milestones.
pub struct VadGating<E: FrameEngine> {
    engine: E,
    config: VadGatingConfig,
    frame_samples: usize,
    hangover_frames: u64,
    pre_roll_capacity: usize,
    ring: VecDeque<f32>,
    carry: Vec<f32>,
    in_speech: bool,
    utterance_id: Option<u64>,
    next_utterance_id: u64,
    silence_run: u64,
    pending: Option<PendingStart>,
    last_probability: Option<f32>,
}

impl<E: FrameEngine> VadGating<E> {
    pub fn new(engine: E, config: VadGatingConfig) -> Result<Self, String> {
        config.validate()?;
        let frame_samples = engine.frame_samples();
        if frame_samples == 0 {
            return Err("VAD engine reported a zero frame size".into());
        }
        let rate = u64::from(TARGET_SAMPLE_RATE);
        let hangover_frames = if config.hangover_ms == 0 {
            0
        } else {
            u64::from(config.hangover_ms)
                .saturating_mul(rate)
                .div_ceil(1000 * frame_samples as u64)
        };
        let pre_roll_capacity = (rate * u64::from(config.pre_roll_ms) / 1000) as usize;
        Ok(Self {
            engine,
            config,
            frame_samples,
            hangover_frames,
            pre_roll_capacity,
            ring: VecDeque::new(),
            carry: Vec::new(),
            in_speech: false,
            utterance_id: None,
            next_utterance_id: 1,
            silence_run: 0,
            pending: None,
            last_probability: None,
        })
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    pub fn last_probability(&self) -> Option<f32> {
        self.last_probability
    }

    pub fn engine(&self) -> &E {
        &self.engine
    }

    pub fn engine_mut(&mut self) -> &mut E {
        &mut self.engine
    }

    /// Push arbitrary 16 kHz mono audio; exact frames are carved out of the
    /// internal carry and scored in order. Non-finite input is rejected
    /// before any state changes ([`VadError::NonFiniteInput`]); an engine
    /// abort or failure seals the active utterance, resets everything, and
    /// returns the seal in [`VadFailure::events`].
    pub fn push_samples(&mut self, samples: &[f32]) -> Result<Vec<VadEvent>, VadFailure> {
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(VadFailure {
                error: VadError::NonFiniteInput,
                events: Vec::new(),
            });
        }
        self.carry.extend_from_slice(samples);
        let mut events = Vec::new();
        let mut offset = 0;
        while self.carry.len().saturating_sub(offset) >= self.frame_samples {
            let frame = self.carry[offset..offset + self.frame_samples].to_vec();
            match self.process_frame(&frame) {
                Ok(mut produced) => events.append(&mut produced),
                Err(error) => {
                    self.carry.drain(..offset);
                    return Err(self.fail(error, events));
                }
            }
            offset += self.frame_samples;
        }
        self.carry.drain(..offset);
        Ok(events)
    }

    /// End of stream: score the leftover partial frame zero-padded (one
    /// probability, like the native flush), seal any active utterance as
    /// [`SpeechEndReason::SourceEof`], and reset for a fresh stream.
    pub fn flush(&mut self) -> Result<Vec<VadEvent>, VadFailure> {
        let mut events = Vec::new();
        if !self.carry.is_empty() {
            let mut tail = std::mem::take(&mut self.carry);
            tail.resize(self.frame_samples, 0.0);
            match self.process_frame(&tail) {
                Ok(mut produced) => events.append(&mut produced),
                Err(error) => return Err(self.fail(error, events)),
            }
        }
        if let Some(end) = self.seal_active(SpeechEndReason::SourceEof) {
            events.push(end);
        }
        Ok(events)
    }

    /// Full reset: engine stream, pre-roll ring, carry, and all gating
    /// state. Call on capture discontinuity; no `SpeechEnd` is emitted.
    pub fn reset(&mut self) {
        self.reset_continuing();
        self.carry.clear();
    }

    /// Reset the engine and gating state but keep the unscored partial-frame
    /// carry, for a seal after which the same audio stream continues (peer
    /// rollover). The engine reset also returns its frame tracker to frame
    /// 0, which stays consistent: the preserved carry is unscored, so it is
    /// scored as frame 0 of the fresh stream.
    fn reset_continuing(&mut self) {
        self.engine.reset();
        self.ring.clear();
        self.in_speech = false;
        self.utterance_id = None;
        self.silence_run = 0;
        self.pending = None;
        self.last_probability = None;
    }

    /// Seal the active utterance with an explicit reason and reset. Peer
    /// segments (external delivery boundaries) end this way; returns `None`
    /// when no utterance is active.
    pub fn seal_active(&mut self, reason: SpeechEndReason) -> Option<VadEvent> {
        let event = self.utterance_id.map(|utterance_id| VadEvent::SpeechEnd {
            utterance_id,
            trailing_silence_ms: self.trailing_silence_ms(),
            reason,
        });
        self.reset();
        event
    }

    /// Seal the active utterance as [`SpeechEndReason::DeliveryDeadline`]
    /// for a continuing stream (peer rollover): the engine and gating state
    /// reset like [`Self::seal_active`], but the unscored partial-frame
    /// carry is preserved so audio already pushed is scored into the next
    /// utterance instead of being dropped. Returns `None` when no utterance
    /// is active; the reset happens either way.
    pub fn seal_active_continuing(&mut self) -> Option<VadEvent> {
        let event = self.utterance_id.map(|utterance_id| VadEvent::SpeechEnd {
            utterance_id,
            trailing_silence_ms: self.trailing_silence_ms(),
            reason: SpeechEndReason::DeliveryDeadline,
        });
        self.reset_continuing();
        event
    }

    fn process_frame(&mut self, frame: &[f32]) -> Result<Vec<VadEvent>, VadError> {
        let probability = self.engine.score_frame(frame)?;
        let threshold = if self.in_speech {
            self.config.continuation_threshold
        } else {
            self.config.onset_threshold
        };
        let observed_speech = probability >= threshold;
        self.last_probability = Some(probability);

        let mut events = Vec::new();
        if !self.in_speech {
            if observed_speech {
                events = self.handle_pending_start(frame);
            } else {
                self.pending = None;
            }
            self.append_ring(frame);
            return Ok(events);
        }

        let Some(utterance_id) = self.utterance_id else {
            return Err(VadError::Engine(
                "gating lost the active utterance id".into(),
            ));
        };
        events.push(VadEvent::SpeechChunk {
            utterance_id,
            chunk: frame.to_vec(),
        });
        if observed_speech {
            self.silence_run = 0;
        } else {
            self.silence_run += 1;
            if !self.config.external_delivery_boundaries && self.silence_run >= self.hangover_frames
            {
                events.push(VadEvent::SpeechEnd {
                    utterance_id,
                    trailing_silence_ms: self.trailing_silence_ms(),
                    reason: SpeechEndReason::Silence,
                });
                self.reset_active_segment();
                // Explicit engine reset on SpeechEnd, as in PuriPuly, so the
                // next utterance starts from a clean recurrent state.
                self.engine.reset();
            }
        }
        self.append_ring(frame);
        Ok(events)
    }

    fn handle_pending_start(&mut self, frame: &[f32]) -> Vec<VadEvent> {
        match &mut self.pending {
            Some(pending) => pending.frames.push(frame.to_vec()),
            None => {
                let utterance_id = self.next_utterance_id;
                self.next_utterance_id += 1;
                self.pending = Some(PendingStart {
                    utterance_id,
                    pre_roll: self.ring.iter().copied().collect(),
                    frames: vec![frame.to_vec()],
                });
            }
        }
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        if pending.frames.len() < self.config.start_commit_frames {
            self.pending = Some(pending);
            return Vec::new();
        }
        let utterance_id = pending.utterance_id;
        self.in_speech = true;
        self.utterance_id = Some(utterance_id);
        self.silence_run = 0;
        let mut frames = pending.frames.into_iter();
        let Some(first) = frames.next() else {
            return Vec::new();
        };
        let mut events = vec![VadEvent::SpeechStart {
            utterance_id,
            pre_roll: pending.pre_roll,
            chunk: first,
        }];
        events.extend(frames.map(|chunk| VadEvent::SpeechChunk {
            utterance_id,
            chunk,
        }));
        events
    }

    fn reset_active_segment(&mut self) {
        self.in_speech = false;
        self.utterance_id = None;
        self.silence_run = 0;
    }

    fn append_ring(&mut self, frame: &[f32]) {
        self.ring.extend(frame.iter().copied());
        while self.ring.len() > self.pre_roll_capacity {
            self.ring.pop_front();
        }
    }

    fn trailing_silence_ms(&self) -> u32 {
        let rate = u64::from(TARGET_SAMPLE_RATE);
        let scaled = self
            .silence_run
            .saturating_mul(self.frame_samples as u64)
            .saturating_mul(1000);
        ((scaled + rate / 2) / rate) as u32
    }

    /// Seal any active utterance as a discontinuity, reset, and package the
    /// failure with everything emitted so far.
    fn fail(&mut self, error: VadError, mut events: Vec<VadEvent>) -> VadFailure {
        if let Some(utterance_id) = self.utterance_id {
            events.push(VadEvent::SpeechEnd {
                utterance_id,
                trailing_silence_ms: self.trailing_silence_ms(),
                reason: SpeechEndReason::SourceDiscontinuity,
            });
        }
        self.reset();
        VadFailure { error, events }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const FRAME: usize = 512;

    #[derive(Clone, Debug, PartialEq)]
    enum Step {
        Prob(f32),
        Fail(VadError),
    }

    struct FakeEngine {
        frame_samples: usize,
        steps: VecDeque<Step>,
        scored: usize,
        resets: usize,
    }

    impl FakeEngine {
        fn scripted(probabilities: &[f32]) -> Self {
            Self {
                frame_samples: FRAME,
                steps: probabilities.iter().map(|&p| Step::Prob(p)).collect(),
                scored: 0,
                resets: 0,
            }
        }

        fn failing(probabilities: &[f32], error: VadError) -> Self {
            let mut steps: VecDeque<Step> = probabilities.iter().map(|&p| Step::Prob(p)).collect();
            steps.push_back(Step::Fail(error));
            Self {
                frame_samples: FRAME,
                steps,
                scored: 0,
                resets: 0,
            }
        }
    }

    impl FrameEngine for FakeEngine {
        fn frame_samples(&self) -> usize {
            self.frame_samples
        }

        fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
            assert_eq!(frame.len(), self.frame_samples, "engines see exact frames");
            self.scored += 1;
            match self.steps.pop_front() {
                Some(Step::Prob(probability)) => Ok(probability),
                Some(Step::Fail(error)) => Err(error),
                None => Err(VadError::Engine("test script exhausted".into())),
            }
        }

        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    fn frame(value: f32) -> Vec<f32> {
        vec![value; FRAME]
    }

    fn push_frame<E: FrameEngine>(
        gating: &mut VadGating<E>,
        value: f32,
    ) -> Result<Vec<VadEvent>, VadFailure> {
        gating.push_samples(&frame(value))
    }

    #[test]
    fn presets_match_puripuly_defaults() {
        let low_latency = VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS);
        assert_eq!(low_latency.onset_threshold, 0.30);
        assert_eq!(low_latency.continuation_threshold, 0.20);
        assert_eq!(low_latency.hangover_ms, 500);
        assert_eq!(low_latency.pre_roll_ms, 500);
        assert_eq!(low_latency.start_commit_frames, 1);
        assert!(!low_latency.external_delivery_boundaries);

        let stable = VadGatingConfig::self_capture(VAD_STABLE_HANGOVER_MS);
        assert_eq!(stable.hangover_ms, 1000);

        let peer = VadGatingConfig::peer_capture();
        assert_eq!(peer.onset_threshold, 0.40);
        assert_eq!(peer.continuation_threshold, 0.30);
        assert_eq!(peer.hangover_ms, 500);
        assert_eq!(peer.pre_roll_ms, 500);
        assert_eq!(peer.start_commit_frames, 3);
        assert!(peer.external_delivery_boundaries);
    }

    #[test]
    fn hangover_rounds_up_to_whole_frames() {
        let gating = VadGating::new(
            FakeEngine::scripted(&[]),
            VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS),
        )
        .unwrap();
        assert_eq!(gating.hangover_frames, 16); // ceil(500 / 32)
        let gating = VadGating::new(
            FakeEngine::scripted(&[]),
            VadGatingConfig::self_capture(VAD_STABLE_HANGOVER_MS),
        )
        .unwrap();
        assert_eq!(gating.hangover_frames, 32); // ceil(1000 / 32)
        let gating = VadGating::new(
            FakeEngine::scripted(&[]),
            VadGatingConfig {
                hangover_ms: 0,
                ..VadGatingConfig::self_capture(0)
            },
        )
        .unwrap();
        assert_eq!(gating.hangover_frames, 0);
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let engine = || FakeEngine::scripted(&[]);
        let base = VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS);
        assert!(
            VadGating::new(
                engine(),
                VadGatingConfig {
                    onset_threshold: 0.0,
                    ..base.clone()
                }
            )
            .is_err()
        );
        assert!(
            VadGating::new(
                engine(),
                VadGatingConfig {
                    continuation_threshold: 0.5,
                    ..base.clone()
                }
            )
            .is_err()
        );
        assert!(
            VadGating::new(
                engine(),
                VadGatingConfig {
                    pre_roll_ms: 0,
                    ..base.clone()
                }
            )
            .is_err()
        );
        assert!(
            VadGating::new(
                engine(),
                VadGatingConfig {
                    start_commit_frames: 0,
                    ..base.clone()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn self_onset_carries_pre_roll_and_the_onset_frame() {
        let mut script = vec![0.0_f32; 16];
        script.push(0.9); // the 17th frame crosses the 0.30 onset
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();

        for _ in 0..15 {
            assert!(push_frame(&mut gating, 0.1).unwrap().is_empty());
        }
        assert!(!gating.in_speech());

        // Frame 16 (0.1-filled) is still below onset; frame 17 starts speech.
        assert!(push_frame(&mut gating, 0.1).unwrap().is_empty());
        let events = push_frame(&mut gating, 0.7).unwrap();
        assert_eq!(events.len(), 1);
        let VadEvent::SpeechStart {
            utterance_id,
            pre_roll,
            chunk,
        } = &events[0]
        else {
            panic!("expected SpeechStart, got {:?}", events[0]);
        };
        assert_eq!(*utterance_id, 1);
        assert_eq!(chunk, &frame(0.7));
        // Pre-roll is the 500 ms ring before the onset frame: 8000 samples,
        // the tail of the sixteen 0.1-filled frames.
        assert_eq!(pre_roll.len(), 8000);
        assert!(pre_roll.iter().all(|&sample| sample == 0.1));
        assert!(gating.in_speech());
        assert_eq!(gating.last_probability(), Some(0.9));
    }

    #[test]
    fn hangover_end_emits_speech_end_and_resets_the_engine() {
        let mut script = vec![0.9];
        script.extend(std::iter::repeat_n(0.0, 16));
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();

        let start = push_frame(&mut gating, 0.5).unwrap();
        assert!(matches!(&start[0], VadEvent::SpeechStart { .. }));

        for index in 0..15 {
            let events = push_frame(&mut gating, 0.0).unwrap();
            assert_eq!(
                events,
                vec![VadEvent::SpeechChunk {
                    utterance_id: 1,
                    chunk: frame(0.0),
                }],
                "silence frame {index} must not end the utterance early"
            );
        }
        assert_eq!(gating.engine().resets, 0);

        let events = push_frame(&mut gating, 0.0).unwrap();
        assert_eq!(
            events,
            vec![
                VadEvent::SpeechChunk {
                    utterance_id: 1,
                    chunk: frame(0.0),
                },
                VadEvent::SpeechEnd {
                    utterance_id: 1,
                    trailing_silence_ms: 512, // 16 frames x 32 ms
                    reason: SpeechEndReason::Silence,
                },
            ]
        );
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().resets, 1, "engine resets on SpeechEnd");
    }

    #[test]
    fn continuation_threshold_keeps_speech_alive() {
        // 0.25 sits between continuation (0.20) and onset (0.30): silence
        // before speech, continuation during it.
        let mut script = vec![0.9];
        script.extend(std::iter::repeat_n(0.25, 20));
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();
        push_frame(&mut gating, 0.5).unwrap();
        for _ in 0..20 {
            let events = push_frame(&mut gating, 0.5).unwrap();
            assert!(matches!(&events[0], VadEvent::SpeechChunk { .. }));
            assert!(gating.in_speech());
        }
    }

    #[test]
    fn peer_start_requires_three_consecutive_frames() {
        let script = vec![0.9, 0.9, 0.0, 0.9, 0.9, 0.9];
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();

        // Two onset frames then silence: the candidate is dropped, no events.
        assert!(push_frame(&mut gating, 0.5).unwrap().is_empty());
        assert!(push_frame(&mut gating, 0.5).unwrap().is_empty());
        assert!(push_frame(&mut gating, 0.5).unwrap().is_empty());
        assert!(!gating.in_speech());

        // Three consecutive onset frames commit: start plus two chunks, with
        // the pre-roll snapshot taken at the first candidate frame.
        let events = push_frame(&mut gating, 0.6).unwrap();
        assert!(events.is_empty());
        let events = push_frame(&mut gating, 0.6).unwrap();
        assert!(events.is_empty());
        let events = push_frame(&mut gating, 0.6).unwrap();
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[0], VadEvent::SpeechStart { utterance_id: 2, chunk, .. } if chunk == &frame(0.6)),
            "dropped candidates consume utterance ids: {:?}",
            events[0]
        );
        assert!(matches!(
            &events[1],
            VadEvent::SpeechChunk {
                utterance_id: 2,
                ..
            }
        ));
        assert!(matches!(
            &events[2],
            VadEvent::SpeechChunk {
                utterance_id: 2,
                ..
            }
        ));
        assert!(gating.in_speech());
    }

    #[test]
    fn peer_hangover_never_ends_speech_and_seal_closes_it() {
        let mut script = vec![0.9, 0.9, 0.9];
        script.extend(std::iter::repeat_n(0.0, 20));
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        for _ in 0..3 {
            push_frame(&mut gating, 0.5).unwrap();
        }
        for _ in 0..20 {
            let events = push_frame(&mut gating, 0.0).unwrap();
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, VadEvent::SpeechChunk { .. })),
                "external boundaries suppress hangover SpeechEnd"
            );
        }
        assert!(gating.in_speech());
        let end = gating.seal_active(SpeechEndReason::DeliveryDeadline);
        assert_eq!(
            end,
            Some(VadEvent::SpeechEnd {
                utterance_id: 1,
                trailing_silence_ms: 640, // 20 frames x 32 ms
                reason: SpeechEndReason::DeliveryDeadline,
            })
        );
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().resets, 1);
        assert_eq!(gating.seal_active(SpeechEndReason::DeliveryDeadline), None);
    }

    #[test]
    fn a_continuing_seal_keeps_the_carry_while_a_full_seal_drops_it() {
        let script = [0.9, 0.9, 0.9, 0.9, 0.9, 0.9];
        let mut audio = frame(0.5);
        audio.extend(frame(0.5));
        audio.extend(frame(0.5));
        audio.extend([0.7; 200]); // an unscored partial frame in the carry

        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let events = gating.push_samples(&audio).unwrap();
        assert!(matches!(&events[0], VadEvent::SpeechStart { .. }));
        assert!(gating.in_speech());

        let end = gating.seal_active_continuing();
        assert_eq!(
            end,
            Some(VadEvent::SpeechEnd {
                utterance_id: 1,
                trailing_silence_ms: 0,
                reason: SpeechEndReason::DeliveryDeadline,
            })
        );
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().resets, 1);

        // The carried 200 samples are still pending: 312 more complete the
        // frame, which is scored as frame 0 of the fresh engine stream.
        gating.push_samples(&[0.8; 312]).unwrap();
        assert_eq!(gating.engine().scored, 4);

        // A full seal drops the carry: the same audio leaves nothing
        // pending, so 312 samples score no frame.
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        gating.push_samples(&audio).unwrap();
        assert!(
            gating
                .seal_active(SpeechEndReason::DeliveryDeadline)
                .is_some()
        );
        gating.push_samples(&[0.8; 312]).unwrap();
        assert_eq!(gating.engine().scored, 3);
    }

    #[test]
    fn arbitrary_push_sizes_score_exact_frames() {
        let script = [0.0, 0.0, 0.9];
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();
        let audio: Vec<f32> = std::iter::repeat_n(0.2, FRAME * 3).collect();
        let mut events = Vec::new();
        let mut offset = 0;
        for size in [100, 924, 512, 768, 220] {
            let end = (offset + size).min(audio.len());
            events.extend(gating.push_samples(&audio[offset..end]).unwrap());
            offset = end;
        }
        events.extend(gating.push_samples(&audio[offset..]).unwrap());
        assert_eq!(gating.engine().scored, 3);
        assert!(matches!(&events[0], VadEvent::SpeechStart { .. }));
        assert!(gating.in_speech());
    }

    #[test]
    fn non_finite_input_is_rejected_without_state_change() {
        let script = [0.0, 0.9];
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();
        push_frame(&mut gating, 0.1).unwrap(); // below onset, no speech yet

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let failure = gating.push_samples(&[0.1, bad, 0.1]).unwrap_err();
            assert_eq!(failure.error, VadError::NonFiniteInput);
            assert!(failure.events.is_empty());
        }
        assert_eq!(
            gating.engine().scored,
            1,
            "rejected audio never reaches the engine"
        );

        // The stream is intact: the scripted onset still lands normally.
        let events = push_frame(&mut gating, 0.5).unwrap();
        assert!(matches!(&events[0], VadEvent::SpeechStart { .. }));
    }

    #[test]
    fn engine_failure_seals_the_utterance_and_resets() {
        let engine = FakeEngine::failing(&[0.9, 0.9], VadError::Engine("synthetic failure".into()));
        let mut gating = VadGating::new(engine, VadGatingConfig::self_capture(500)).unwrap();
        push_frame(&mut gating, 0.5).unwrap();
        push_frame(&mut gating, 0.5).unwrap();

        let failure = push_frame(&mut gating, 0.5).unwrap_err();
        assert_eq!(failure.error, VadError::Engine("synthetic failure".into()));
        assert_eq!(
            failure.events,
            vec![VadEvent::SpeechEnd {
                utterance_id: 1,
                trailing_silence_ms: 0,
                reason: SpeechEndReason::SourceDiscontinuity,
            }]
        );
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().resets, 1);
    }

    #[test]
    fn abort_is_distinct_from_engine_error() {
        let engine = FakeEngine::failing(&[0.9], VadError::Aborted);
        let mut gating = VadGating::new(engine, VadGatingConfig::self_capture(500)).unwrap();
        push_frame(&mut gating, 0.5).unwrap();
        let failure = push_frame(&mut gating, 0.5).unwrap_err();
        assert_eq!(failure.error, VadError::Aborted);
        assert!(matches!(
            &failure.events[0],
            VadEvent::SpeechEnd {
                reason: SpeechEndReason::SourceDiscontinuity,
                ..
            }
        ));
    }

    #[test]
    fn flush_scores_the_zero_padded_tail_and_seals() {
        // One full speech frame plus a partial tail whose padded score is
        // silence: start, chunk (tail), then EOF seal.
        let script = [0.9, 0.0];
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();
        push_frame(&mut gating, 0.5).unwrap();
        gating.push_samples(&[0.5; 100]).unwrap(); // partial frame

        let events = gating.flush().unwrap();
        assert_eq!(
            events,
            vec![
                VadEvent::SpeechChunk {
                    utterance_id: 1,
                    chunk: {
                        let mut tail = frame(0.0);
                        tail[..100].copy_from_slice(&[0.5; 100]);
                        tail
                    },
                },
                VadEvent::SpeechEnd {
                    utterance_id: 1,
                    trailing_silence_ms: 32,
                    reason: SpeechEndReason::SourceEof,
                },
            ]
        );
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().scored, 2);
    }

    #[test]
    fn flush_without_audio_or_speech_is_quiet() {
        let mut gating = VadGating::new(
            FakeEngine::scripted(&[0.0, 0.0]),
            VadGatingConfig::self_capture(500),
        )
        .unwrap();
        assert!(gating.flush().unwrap().is_empty());
        push_frame(&mut gating, 0.1).unwrap();
        assert!(gating.flush().unwrap().is_empty());
        assert!(!gating.in_speech());
    }

    #[test]
    fn reset_drops_pending_start_and_carry() {
        let script = [0.9, 0.9, 0.9];
        let mut gating = VadGating::new(
            FakeEngine::scripted(&script),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        push_frame(&mut gating, 0.5).unwrap(); // one pending candidate
        gating.push_samples(&[0.5; 100]).unwrap(); // partial frame in carry
        gating.reset();
        assert!(!gating.in_speech());
        assert_eq!(gating.engine().resets, 1);

        // After reset the pending candidate is gone: the two remaining onset
        // frames cannot complete a three-frame commit.
        assert!(push_frame(&mut gating, 0.5).unwrap().is_empty());
        assert!(push_frame(&mut gating, 0.5).unwrap().is_empty());
        assert!(!gating.in_speech());
    }

    const PUSH_SIZES: [usize; 4] = [100, 1500, 512, 4096];

    fn feed_all<E: FrameEngine>(gating: &mut VadGating<E>, audio: &[f32]) -> Vec<VadEvent> {
        let mut events = Vec::new();
        let mut offset = 0;
        for size in PUSH_SIZES.into_iter().cycle() {
            if offset >= audio.len() {
                break;
            }
            let end = (offset + size).min(audio.len());
            events.extend(gating.push_samples(&audio[offset..end]).unwrap());
            offset = end;
        }
        events.extend(gating.flush().unwrap());
        events
    }

    #[test]
    fn interleaved_channels_match_isolated_runs() {
        let script: Vec<f32> = [0.0, 0.9, 0.9, 0.0, 0.0, 0.9, 0.0, 0.0, 0.0, 0.0]
            .into_iter()
            .cycle()
            .take(40)
            .collect();
        let audio: Vec<f32> = (0..40 * FRAME)
            .map(|index| (index % 97) as f32 / 97.0)
            .collect();

        let new_self = || {
            VadGating::new(
                FakeEngine::scripted(&script),
                VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS),
            )
            .unwrap()
        };
        let new_peer = || {
            VadGating::new(
                FakeEngine::scripted(&script),
                VadGatingConfig::peer_capture(),
            )
            .unwrap()
        };

        let isolated_self = feed_all(&mut new_self(), &audio);
        let isolated_peer = feed_all(&mut new_peer(), &audio);

        let (interleaved_self, interleaved_peer) = {
            let mut self_gating = new_self();
            let mut peer_gating = new_peer();
            let mut self_events = Vec::new();
            let mut peer_events = Vec::new();
            let mut offset = 0;
            for size in PUSH_SIZES.into_iter().cycle() {
                if offset >= audio.len() {
                    break;
                }
                let end = (offset + size).min(audio.len());
                // Alternate channels push-by-push through the same audio.
                self_events.extend(self_gating.push_samples(&audio[offset..end]).unwrap());
                peer_events.extend(peer_gating.push_samples(&audio[offset..end]).unwrap());
                offset = end;
            }
            self_events.extend(self_gating.flush().unwrap());
            peer_events.extend(peer_gating.flush().unwrap());
            (self_events, peer_events)
        };

        assert!(!isolated_self.is_empty());
        assert_eq!(interleaved_self, isolated_self);
        assert_eq!(interleaved_peer, isolated_peer);
    }

    #[test]
    fn frame_tracker_accepts_contiguous_frames_only() {
        let mut tracker = FrameTracker::default();
        assert!(tracker.accept(0, 1).is_ok());
        assert!(tracker.accept(1, 1).is_ok());
        let gap = tracker.accept(5, 1).unwrap_err();
        assert!(
            matches!(&gap, VadError::Engine(message) if message.contains("frame gap")),
            "{gap:?}"
        );
        let wrong_count = tracker.accept(2, 2).unwrap_err();
        assert!(
            matches!(&wrong_count, VadError::Engine(message) if message.contains("probabilities")),
            "{wrong_count:?}"
        );
        tracker.reset();
        assert!(tracker.accept(0, 1).is_ok());
    }

    /// Real-model smoke test, enabled by pointing HEX_VRC_VAD_GGUF at the
    /// pinned Silero GGUF and HEX_VRC_VAD_WAV at a 16 kHz mono PCM16 WAV
    /// with speech (for example var/test-fixtures/jfk.wav).
    #[test]
    fn real_model_smoke() {
        let (Some(model_path), Some(wav_path)) = (
            std::env::var_os("HEX_VRC_VAD_GGUF"),
            std::env::var_os("HEX_VRC_VAD_WAV"),
        ) else {
            return;
        };

        // The pinned production artifact must pass identity verification;
        // any other file (a foreign fixture) loads unverified.
        let model_path = Path::new(&model_path);
        let pinned = crate::vad::puripuly_artifact_spec();
        let model = if std::fs::metadata(model_path).is_ok_and(|meta| meta.len() == pinned.bytes) {
            VadModel::load_verified(model_path).unwrap()
        } else {
            VadModel::load(model_path).unwrap()
        };
        assert!(model.frame_samples() > 0);
        assert!(!model.model_description().is_empty());

        let mut reader = hound::WavReader::open(Path::new(&wav_path)).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1, "fixture must be mono");
        assert_eq!(
            spec.sample_rate, TARGET_SAMPLE_RATE,
            "fixture must be 16 kHz"
        );
        assert_eq!(spec.bits_per_sample, 16, "fixture must be PCM16");
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32768.0)
            .collect();

        let isolated_self = feed_all(
            &mut model
                .open_gating(VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS))
                .unwrap(),
            &audio,
        );
        let isolated_peer = feed_all(
            &mut model.open_gating(VadGatingConfig::peer_capture()).unwrap(),
            &audio,
        );
        assert!(
            isolated_self
                .iter()
                .any(|event| matches!(event, VadEvent::SpeechStart { .. })),
            "speech fixture must trigger self VAD"
        );
        assert!(
            isolated_self
                .iter()
                .any(|event| matches!(event, VadEvent::SpeechEnd { .. })),
            "EOF flush must close the utterance"
        );

        // Two sessions from the same model, fed in alternating pushes, must
        // match the isolated runs exactly.
        let (interleaved_self, interleaved_peer) = {
            let mut self_gating = model
                .open_gating(VadGatingConfig::self_capture(VAD_LOW_LATENCY_HANGOVER_MS))
                .unwrap();
            let mut peer_gating = model.open_gating(VadGatingConfig::peer_capture()).unwrap();
            let mut self_events = Vec::new();
            let mut peer_events = Vec::new();
            let mut offset = 0;
            for size in PUSH_SIZES.into_iter().cycle() {
                if offset >= audio.len() {
                    break;
                }
                let end = (offset + size).min(audio.len());
                self_events.extend(self_gating.push_samples(&audio[offset..end]).unwrap());
                peer_events.extend(peer_gating.push_samples(&audio[offset..end]).unwrap());
                offset = end;
            }
            self_events.extend(self_gating.flush().unwrap());
            peer_events.extend(peer_gating.flush().unwrap());
            (self_events, peer_events)
        };
        assert_eq!(interleaved_self, isolated_self);
        assert_eq!(interleaved_peer, isolated_peer);
    }
}
