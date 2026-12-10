//! Minimal self-microphone capture on the default Windows input device (cpal).
//!
//! The device is opened in its default configuration. The real-time callback
//! converts each buffer to mono `f32` (integer full scale `2^(bits - 1)`,
//! matching `wav.rs`) and offers it to a bounded `sync_channel`. The callback
//! never blocks: a full queue drops the whole chunk, counts it, and flags the
//! next delivered chunk as a discontinuity. Every [`AudioChunk`] carries
//! `AudioSource::SelfSource`, the capture epoch, the per-source sample
//! counter, and the device sample rate; the microphone clock stays independent
//! from any future peer capture clock.
//!
//! [`FixtureInput`] produces deterministic chunks through the same assembly
//! path without opening a microphone, so tests and pipeline checks need no
//! audio hardware. There is deliberately no resampling, VAD, or recovery here:
//! the pipeline consumes chunks and reacts to `discontinuity` itself.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::domain::{AudioChunk, AudioSource};

/// Default queue bound in chunks. WASAPI shared mode delivers about 10 ms per
/// callback, so this holds roughly half a second of backlog and never grows.
pub const DEFAULT_QUEUE_CHUNKS: usize = 64;

/// Why the microphone could not be opened or started.
#[derive(Debug)]
pub enum MicError {
    /// The host reports no default input device.
    NoInputDevice,
    /// The device's default stream configuration could not be read.
    DefaultConfig(String),
    /// The default configuration uses a sample format without a conversion.
    UnsupportedSampleFormat(SampleFormat),
    /// The stream could not be built in the device's default configuration.
    BuildStream(String),
    /// The stream was built but would not start.
    Start(String),
}

impl fmt::Display for MicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MicError::NoInputDevice => write!(f, "no default input device"),
            MicError::DefaultConfig(reason) => {
                write!(
                    f,
                    "could not read the default input configuration: {reason}"
                )
            }
            MicError::UnsupportedSampleFormat(format) => {
                write!(f, "unsupported microphone sample format: {format:?}")
            }
            MicError::BuildStream(reason) => write!(f, "could not open the microphone: {reason}"),
            MicError::Start(reason) => write!(f, "could not start microphone capture: {reason}"),
        }
    }
}

impl std::error::Error for MicError {}

/// Per-source chunk assembly for one capture epoch: the sample counter and
/// the pending-discontinuity flag. Live capture and the fixture share this so
/// both produce identical metadata.
struct CaptureState {
    source: AudioSource,
    epoch: u64,
    sample_rate: u32,
    next_sample: u64,
    discontinuity_pending: bool,
}

impl CaptureState {
    fn new(source: AudioSource, epoch: u64, sample_rate: u32) -> Self {
        Self {
            source,
            epoch,
            sample_rate,
            next_sample: 0,
            discontinuity_pending: false,
        }
    }

    fn mark_discontinuity(&mut self) {
        self.discontinuity_pending = true;
    }

    /// Builds the chunk for `samples`. The counter advances by the captured
    /// sample count even when the chunk is dropped afterwards, so a jump in
    /// `first_sample` between delivered chunks reveals how much was lost.
    fn assemble(&mut self, samples: Vec<f32>) -> AudioChunk {
        let chunk = AudioChunk {
            source: self.source,
            capture_epoch: self.epoch,
            first_sample: self.next_sample,
            sample_rate: self.sample_rate,
            discontinuity: self.discontinuity_pending,
            samples,
        };
        self.next_sample = self.next_sample.saturating_add(chunk.samples.len() as u64);
        self.discontinuity_pending = false;
        chunk
    }

    /// Counts `frames` captured samples that were never delivered, flagging
    /// the next assembled chunk as a discontinuity. Used by the fixture to
    /// reproduce a dropped live chunk exactly.
    fn note_dropped(&mut self, frames: usize) {
        self.next_sample = self.next_sample.saturating_add(frames as u64);
        self.mark_discontinuity();
    }
}

/// The nonblocking producer side of the bounded chunk queue.
struct ChunkSender {
    sender: SyncSender<AudioChunk>,
    dropped: Arc<AtomicU64>,
}

impl ChunkSender {
    /// Offers one callback buffer. A full queue drops the whole chunk — never
    /// a partial write, never a wait — counts it, and marks the loss as a
    /// discontinuity on the next delivered chunk.
    fn offer(&mut self, state: &mut CaptureState, samples: Vec<f32>) {
        let chunk = state.assemble(samples);
        match self.sender.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                state.mark_discontinuity();
            }
            // The consumer is gone; capture is being torn down, so the loss
            // needs no marker.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// Downmixes interleaved samples to mono by averaging each frame, like Hex's
/// `audio::stream::mono`. A truncated trailing frame averages what it has.
fn to_mono_f32<T: Copy>(data: &[T], channels: usize, convert: impl Fn(T) -> f32) -> Vec<f32> {
    if channels == 0 {
        return Vec::new();
    }
    data.chunks(channels)
        .map(|frame| frame.iter().map(|sample| convert(*sample)).sum::<f32>() / frame.len() as f32)
        .collect()
}

fn i16_to_f32(sample: i16) -> f32 {
    sample as f32 / 32768.0
}

fn u16_to_f32(sample: u16) -> f32 {
    (sample as f32 - 32768.0) / 32768.0
}

fn i32_to_f32(sample: i32) -> f32 {
    sample as f32 / 2_147_483_648.0
}

/// Whether a stream error means samples went missing (as opposed to
/// `RealtimeDenied`, which costs latency but no audio). Anything else may
/// have dropped or rerouted samples, so the next chunk says so.
fn is_sample_loss(kind: cpal::ErrorKind) -> bool {
    kind != cpal::ErrorKind::RealtimeDenied
}

/// Only transient scheduling/reroute notifications are nonfatal. On WASAPI a
/// default-device replacement or disconnect invalidates the stream
/// (`StreamInvalidated` / `DeviceNotAvailable`), so those are fatal; unknown
/// future variants fail closed as fatal.
pub fn is_fatal_error(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::DeviceBusy
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::RealtimeDenied
            | cpal::ErrorKind::Xrun
    )
}

/// The first fatal stream error kind recorded by the real-time callback.
/// Stored lock-free as an `AtomicU8` code; messages are static sanitized
/// strings with no device names, paths, or host payloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MicFatalKind {
    DeviceNotAvailable = 1,
    StreamInvalidated = 2,
    PermissionDenied = 3,
    HostUnavailable = 4,
    ResourceExhausted = 5,
    InvalidInput = 6,
    UnsupportedConfig = 7,
    UnsupportedOperation = 8,
    BackendError = 9,
    Other = 10,
}

impl MicFatalKind {
    fn from_kind(kind: cpal::ErrorKind) -> Self {
        match kind {
            cpal::ErrorKind::DeviceNotAvailable => Self::DeviceNotAvailable,
            cpal::ErrorKind::StreamInvalidated => Self::StreamInvalidated,
            cpal::ErrorKind::PermissionDenied => Self::PermissionDenied,
            cpal::ErrorKind::HostUnavailable => Self::HostUnavailable,
            cpal::ErrorKind::ResourceExhausted => Self::ResourceExhausted,
            cpal::ErrorKind::InvalidInput => Self::InvalidInput,
            cpal::ErrorKind::UnsupportedConfig => Self::UnsupportedConfig,
            cpal::ErrorKind::UnsupportedOperation => Self::UnsupportedOperation,
            cpal::ErrorKind::BackendError => Self::BackendError,
            // Includes nonfatal kinds (never recorded as fatal) and any
            // future unclassified variant.
            _ => Self::Other,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => None,
            1 => Some(Self::DeviceNotAvailable),
            2 => Some(Self::StreamInvalidated),
            3 => Some(Self::PermissionDenied),
            4 => Some(Self::HostUnavailable),
            5 => Some(Self::ResourceExhausted),
            6 => Some(Self::InvalidInput),
            7 => Some(Self::UnsupportedConfig),
            8 => Some(Self::UnsupportedOperation),
            9 => Some(Self::BackendError),
            _ => Some(Self::Other),
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::DeviceNotAvailable => "the default microphone is no longer available",
            Self::StreamInvalidated => {
                "the microphone stream configuration changed and capture cannot continue"
            }
            Self::PermissionDenied => "microphone access was denied by the system",
            Self::HostUnavailable => "the system audio host is unavailable",
            Self::ResourceExhausted => "the system ran out of audio resources",
            Self::InvalidInput
            | Self::UnsupportedConfig
            | Self::UnsupportedOperation
            | Self::BackendError
            | Self::Other => "the audio host reported an unrecoverable stream error",
        }
    }
}

fn load_fatal(code: &AtomicU8) -> Option<MicFatalKind> {
    MicFatalKind::from_code(code.load(Ordering::Relaxed))
}

/// A running default-microphone capture. Dropping it stops the stream.
pub struct MicCapture {
    stream: Option<Stream>,
    receiver: Receiver<AudioChunk>,
    sample_rate: u32,
    device_name: String,
    dropped_chunks: Arc<AtomicU64>,
    stream_errors: Arc<AtomicU64>,
    fatal: Arc<AtomicU8>,
}

impl MicCapture {
    /// Opens the default input device in its default configuration and starts
    /// capture epoch `epoch`, queueing at most `queue_chunks` chunks
    /// (`DEFAULT_QUEUE_CHUNKS` when in doubt). The caller owns epoch
    /// assignment; a capture restart must use a fresh epoch.
    pub fn start_default(epoch: u64, queue_chunks: usize) -> Result<Self, MicError> {
        let host = cpal::default_host();
        let device = host.default_input_device().ok_or(MicError::NoInputDevice)?;
        let device_name = device
            .description()
            .map(|description| description.name().to_owned())
            .unwrap_or_else(|_| "unknown microphone".into());
        let supported = device
            .default_input_config()
            .map_err(|error| MicError::DefaultConfig(error.to_string()))?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let sample_rate = config.sample_rate;
        let (sender, receiver) = std::sync::mpsc::sync_channel(queue_chunks.max(1));
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let stream_errors = Arc::new(AtomicU64::new(0));
        let fatal = Arc::new(AtomicU8::new(0));
        let telemetry = StreamTelemetry {
            glitched: Arc::new(AtomicBool::new(false)),
            errors: Arc::clone(&stream_errors),
            fatal: Arc::clone(&fatal),
        };
        let chunk_sender = ChunkSender {
            sender,
            dropped: Arc::clone(&dropped_chunks),
        };
        let make_state = || CaptureState::new(AudioSource::SelfSource, epoch, sample_rate);
        let stream = match sample_format {
            SampleFormat::F32 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &telemetry,
                |sample: f32| sample,
            ),
            SampleFormat::I16 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &telemetry,
                i16_to_f32,
            ),
            SampleFormat::U16 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &telemetry,
                u16_to_f32,
            ),
            SampleFormat::I32 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &telemetry,
                i32_to_f32,
            ),
            format => return Err(MicError::UnsupportedSampleFormat(format)),
        }?;
        stream
            .play()
            .map_err(|error| MicError::Start(error.to_string()))?;
        Ok(Self {
            stream: Some(stream),
            receiver,
            sample_rate,
            device_name,
            dropped_chunks,
            stream_errors,
            fatal,
        })
    }

    /// The receiving side of the bounded chunk queue.
    pub fn receiver(&self) -> &Receiver<AudioChunk> {
        &self.receiver
    }

    /// Device sample rate; every emitted chunk reports this rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Human-readable name of the opened device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Chunks dropped because the queue was full. Each also flagged the next
    /// delivered chunk as a discontinuity.
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }

    /// Stream errors reported by the audio host (glitches, device loss).
    /// Errors that lost samples additionally flagged a discontinuity.
    pub fn stream_errors(&self) -> u64 {
        self.stream_errors.load(Ordering::Relaxed)
    }

    /// The first fatal stream error reported by the host, if any.
    pub fn fatal_error(&self) -> Option<MicFatalKind> {
        load_fatal(&self.fatal)
    }

    /// Nonblocking drain of every chunk currently queued by the audio
    /// callback, up to the bounded queue capacity.
    pub fn drain(&self) -> Vec<AudioChunk> {
        drain_receiver(&self.receiver)
    }

    /// Stop microphone capture losslessly. `Stream::pause` is asynchronous
    /// on WASAPI, so it is only submitted as a best-effort immediate
    /// diagnostic (skipped when a fatal stream error already killed the
    /// worker). The synchronous stop is dropping the `Stream`, which
    /// terminates and joins cpal's worker BEFORE the receiver is drained, so
    /// no callback can push after the stop-time tail was read.
    pub fn stop(mut self) -> MicStopOutcome {
        let initial_fatal = self.fatal_error();
        let pause_result = if initial_fatal.is_some() {
            None
        } else {
            Some(
                self.stream
                    .as_ref()
                    .map_or(Ok(()), cpal::traits::StreamTrait::pause),
            )
        };
        let pause_warning = pause_diagnostic(initial_fatal, pause_result);
        // Terminate and join cpal's worker BEFORE the final drain.
        let chunks = terminate_then_drain(
            || drop(self.stream.take()),
            || drain_receiver(&self.receiver),
        );
        MicStopOutcome {
            chunks,
            dropped_chunks: self.dropped_chunks(),
            stream_errors: self.stream_errors(),
            // The error callback may have fired during pause/termination;
            // preserve that post-join signal as well as the initial state.
            fatal_error: self.fatal_error().or(initial_fatal),
            pause_warning,
        }
    }
}

/// Outcome of [`MicCapture::stop`]: the stop-time tail plus the run's final
/// loss counters, any first fatal stream error, and any immediate pause
/// diagnostic (never an asynchronous `IAudioClient::Stop` result).
#[derive(Debug)]
pub struct MicStopOutcome {
    pub chunks: Vec<AudioChunk>,
    pub dropped_chunks: u64,
    pub stream_errors: u64,
    pub fatal_error: Option<MicFatalKind>,
    pub pause_warning: Option<String>,
}

fn drain_receiver(receiver: &Receiver<AudioChunk>) -> Vec<AudioChunk> {
    let mut chunks = Vec::new();
    while let Ok(chunk) = receiver.try_recv() {
        chunks.push(chunk);
    }
    chunks
}

fn pause_diagnostic(
    fatal: Option<MicFatalKind>,
    pause_result: Option<Result<(), cpal::Error>>,
) -> Option<String> {
    if fatal.is_some() {
        return None;
    }
    pause_result?
        .err()
        .map(|error| format!("could not pause microphone capture: {}", error.kind()))
}

/// Terminate and join the stream worker before draining the receiver, so no
/// callback can push after the stop-time tail was read. Shared with tests so
/// the ordering is hardware-free.
fn terminate_then_drain(
    terminate: impl FnOnce(),
    drain: impl FnOnce() -> Vec<AudioChunk>,
) -> Vec<AudioChunk> {
    terminate();
    drain()
}

#[derive(Clone)]
struct StreamTelemetry {
    glitched: Arc<AtomicBool>,
    errors: Arc<AtomicU64>,
    fatal: Arc<AtomicU8>,
}

fn build_stream<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    mut state: CaptureState,
    mut sender: ChunkSender,
    telemetry: &StreamTelemetry,
    convert: impl Fn(T) -> f32 + Send + 'static,
) -> Result<Stream, MicError> {
    let channels = usize::from(config.channels);
    let data_glitched = Arc::clone(&telemetry.glitched);
    let error_glitched = Arc::clone(&telemetry.glitched);
    let error_count = Arc::clone(&telemetry.errors);
    let fatal_code = Arc::clone(&telemetry.fatal);
    device
        .build_input_stream(
            config,
            move |data: &[T], _info| {
                if data_glitched.swap(false, Ordering::AcqRel) {
                    state.mark_discontinuity();
                }
                let mono = to_mono_f32(data, channels, &convert);
                sender.offer(&mut state, mono);
            },
            move |error| {
                // Runs on the audio thread: count and flag only, never log,
                // allocate, or lock. First fatal kind wins via CAS.
                error_count.fetch_add(1, Ordering::Relaxed);
                let kind = error.kind();
                if is_sample_loss(kind) {
                    error_glitched.store(true, Ordering::Release);
                }
                if is_fatal_error(kind) {
                    let _ = fatal_code.compare_exchange(
                        0,
                        MicFatalKind::from_kind(kind) as u8,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
            },
            None,
        )
        .map_err(|error| MicError::BuildStream(error.to_string()))
}

/// Deterministic capture fixture: emits chunks through the same assembly path
/// as live capture without opening a device, so pipeline tests are exact and
/// hardware-free.
pub struct FixtureInput {
    state: CaptureState,
    emitted: u64,
}

impl FixtureInput {
    /// A fixture for capture epoch `epoch` at `sample_rate`.
    pub fn new(epoch: u64, sample_rate: u32) -> Self {
        Self {
            state: CaptureState::new(AudioSource::SelfSource, epoch, sample_rate),
            emitted: 0,
        }
    }

    /// The next chunk: `frames` samples of a deterministic 440 Hz tone at
    /// amplitude 0.5, phase-continuous across calls.
    pub fn next_chunk(&mut self, frames: usize) -> AudioChunk {
        let rate = f64::from(self.state.sample_rate);
        let start = self.emitted;
        let samples = (0..frames)
            .map(|index| {
                ((start + index as u64) as f64 * 440.0 * std::f64::consts::TAU / rate).sin() as f32
                    * 0.5
            })
            .collect();
        self.emitted = self.emitted.saturating_add(frames as u64);
        self.state.assemble(samples)
    }

    /// Records `frames` lost samples: the per-source counter advances and the
    /// next chunk is flagged as a discontinuity, exactly like a live chunk
    /// dropped on a full queue.
    pub fn skip(&mut self, frames: usize) {
        self.state.note_dropped(frames);
        self.emitted = self.emitted.saturating_add(frames as u64);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn mono_downmix_averages_frames_and_tolerates_a_trailing_partial_frame() {
        let stereo = [1_i16, -1, 3, -3, 5];
        assert_eq!(
            to_mono_f32(&stereo, 2, i16_to_f32),
            vec![0.0, 0.0, 5.0 / 32768.0]
        );
        assert_eq!(to_mono_f32(&stereo, 1, i16_to_f32).len(), 5);
        assert!(to_mono_f32(&stereo, 0, i16_to_f32).is_empty());
    }

    #[test]
    fn integer_scaling_uses_full_scale_two_pow_bits_minus_one() {
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert_eq!(i16_to_f32(i16::MAX), 32767.0 / 32768.0);
        assert_eq!(i16_to_f32(0), 0.0);
        assert_eq!(u16_to_f32(0), -1.0);
        assert_eq!(u16_to_f32(32768), 0.0);
        assert_eq!(u16_to_f32(u16::MAX), 32767.0 / 32768.0);
        assert_eq!(i32_to_f32(i32::MIN), -1.0);
        assert_eq!(i32_to_f32(i32::MAX), 2_147_483_647.0 / 2_147_483_648.0);
    }

    #[test]
    fn assembly_counts_captured_samples_and_flags_a_pending_discontinuity_once() {
        let mut state = CaptureState::new(AudioSource::SelfSource, 3, 48_000);
        let first = state.assemble(vec![0.0; 100]);
        assert_eq!(first.first_sample, 0);
        assert!(!first.discontinuity);
        assert_eq!(first.source, AudioSource::SelfSource);
        assert_eq!(first.capture_epoch, 3);
        assert_eq!(first.sample_rate, 48_000);

        state.mark_discontinuity();
        let second = state.assemble(vec![0.0; 50]);
        assert_eq!(second.first_sample, 100);
        assert!(second.discontinuity);

        let third = state.assemble(vec![0.0; 10]);
        assert_eq!(third.first_sample, 150);
        assert!(!third.discontinuity);
    }

    #[test]
    fn a_full_queue_drops_the_whole_chunk_and_marks_the_next_delivery() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let mut chunk_sender = ChunkSender {
            sender,
            dropped: Arc::clone(&dropped),
        };
        let mut state = CaptureState::new(AudioSource::SelfSource, 0, 16_000);

        chunk_sender.offer(&mut state, vec![0.1; 10]);
        chunk_sender.offer(&mut state, vec![0.2; 20]);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);

        let first = receiver.try_recv().unwrap();
        assert_eq!(first.first_sample, 0);
        assert!(!first.discontinuity);

        chunk_sender.offer(&mut state, vec![0.3; 5]);
        let third = receiver.try_recv().unwrap();
        assert!(third.discontinuity);
        // The dropped chunk's 20 samples still advanced the counter.
        assert_eq!(third.first_sample, 30);
        assert_eq!(third.samples, vec![0.3; 5]);
    }

    #[test]
    fn a_disconnected_consumer_drops_quietly_without_a_discontinuity_marker() {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<AudioChunk>(1);
        drop(receiver);
        let dropped = Arc::new(AtomicU64::new(0));
        let mut chunk_sender = ChunkSender {
            sender,
            dropped: Arc::clone(&dropped),
        };
        let mut state = CaptureState::new(AudioSource::SelfSource, 0, 16_000);
        chunk_sender.offer(&mut state, vec![0.1; 4]);
        // Not counted as a queue drop: shutdown is not saturation.
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let chunk = state.assemble(vec![0.0; 1]);
        assert!(!chunk.discontinuity);
    }

    #[test]
    fn stop_outcome_reloads_a_fatal_error_recorded_during_termination() {
        let fatal = AtomicU8::new(0);
        let initial_fatal = load_fatal(&fatal);
        assert_eq!(initial_fatal, None);
        // No fatal error before termination: the immediate pause diagnostic
        // is computed from the initial state.
        let pause_warning = pause_diagnostic(
            initial_fatal,
            Some(Err(cpal::Error::new(cpal::ErrorKind::DeviceBusy))),
        );
        assert!(pause_warning.is_some());
        // The error callback fires while the stream worker is terminating.
        let chunks = terminate_then_drain(
            || {
                let _ = fatal.compare_exchange(
                    0,
                    MicFatalKind::DeviceNotAvailable as u8,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            },
            Vec::new,
        );
        let final_fatal = load_fatal(&fatal).or(initial_fatal);
        assert_eq!(final_fatal, Some(MicFatalKind::DeviceNotAvailable));
        assert!(chunks.is_empty());
    }

    #[test]
    fn only_sample_loss_errors_raise_a_discontinuity() {
        assert!(!is_sample_loss(cpal::ErrorKind::RealtimeDenied));
        for kind in [
            cpal::ErrorKind::Xrun,
            cpal::ErrorKind::StreamInvalidated,
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::BackendError,
        ] {
            assert!(is_sample_loss(kind));
        }
    }

    #[test]
    fn the_fixture_is_deterministic_and_carries_self_metadata() {
        let mut one = FixtureInput::new(9, 16_000);
        let mut two = FixtureInput::new(9, 16_000);
        for _ in 0..3 {
            let a = one.next_chunk(160);
            let b = two.next_chunk(160);
            assert_eq!(a, b);
            assert_eq!(a.source, AudioSource::SelfSource);
            assert_eq!(a.capture_epoch, 9);
            assert_eq!(a.sample_rate, 16_000);
            assert!(!a.discontinuity);
        }
        assert_eq!(one.next_chunk(80).first_sample, 480);
    }

    #[test]
    fn stop_terminates_and_joins_the_stream_before_the_final_drain() {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<AudioChunk>(4);
        let mut state = CaptureState::new(AudioSource::SelfSource, 0, 48_000);
        let terminated = std::cell::Cell::new(false);
        sender.send(state.assemble(vec![0.5; 480])).unwrap();
        let chunks = terminate_then_drain(
            || terminated.set(true),
            || {
                assert!(
                    terminated.get(),
                    "the stream worker must be terminated and joined before draining"
                );
                drain_receiver(&receiver)
            },
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].samples, vec![0.5; 480]);
        let warning = pause_diagnostic(
            None,
            Some(Err(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable))),
        )
        .unwrap();
        assert!(warning.starts_with("could not pause microphone capture: "));
        assert!(!warning.contains("microphone name"));
    }

    #[test]
    fn a_recorded_fatal_error_skips_the_spurious_pause_warning() {
        let warning = pause_diagnostic(
            Some(MicFatalKind::StreamInvalidated),
            Some(Err(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable))),
        );
        assert!(warning.is_none());
    }

    #[test]
    fn only_transient_error_kinds_are_nonfatal_and_first_fatal_wins() {
        for kind in [
            cpal::ErrorKind::DeviceBusy,
            cpal::ErrorKind::DeviceChanged,
            cpal::ErrorKind::RealtimeDenied,
            cpal::ErrorKind::Xrun,
        ] {
            assert!(!is_fatal_error(kind), "{kind:?} must be nonfatal");
        }
        for kind in [
            cpal::ErrorKind::StreamInvalidated,
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::PermissionDenied,
            cpal::ErrorKind::HostUnavailable,
            cpal::ErrorKind::BackendError,
            cpal::ErrorKind::Other,
        ] {
            assert!(is_fatal_error(kind), "{kind:?} must be fatal");
        }
        let fatal = AtomicU8::new(0);
        let record = |kind: cpal::ErrorKind| {
            if is_fatal_error(kind) {
                let _ = fatal.compare_exchange(
                    0,
                    MicFatalKind::from_kind(kind) as u8,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
        };
        record(cpal::ErrorKind::RealtimeDenied);
        assert_eq!(load_fatal(&fatal), None);
        record(cpal::ErrorKind::DeviceChanged);
        assert_eq!(load_fatal(&fatal), None);
        record(cpal::ErrorKind::StreamInvalidated);
        record(cpal::ErrorKind::DeviceNotAvailable);
        assert_eq!(load_fatal(&fatal), Some(MicFatalKind::StreamInvalidated));
        assert!(load_fatal(&fatal).unwrap().message().contains("microphone"));
        assert_ne!(
            MicFatalKind::Other.message(),
            "microphone capture failed",
            "the generic detail must not duplicate the outer failure prefix"
        );
    }

    #[test]
    fn the_fixture_reproduces_a_dropped_chunk_gap() {
        let mut fixture = FixtureInput::new(0, 48_000);
        let before = fixture.next_chunk(96);
        assert_eq!(before.first_sample, 0);
        fixture.skip(48);
        let after = fixture.next_chunk(96);
        assert!(after.discontinuity);
        assert_eq!(after.first_sample, 144);
        // The tone stays phase-continuous across the gap.
        let continuous = FixtureInput::new(0, 48_000).next_chunk(240);
        assert_eq!(before.samples, &continuous.samples[..96]);
        assert_eq!(after.samples, &continuous.samples[144..]);
    }
}
