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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// A running default-microphone capture. Dropping it stops the stream.
pub struct MicCapture {
    _stream: Stream,
    receiver: Receiver<AudioChunk>,
    sample_rate: u32,
    device_name: String,
    dropped_chunks: Arc<AtomicU64>,
    stream_errors: Arc<AtomicU64>,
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
        let glitched = Arc::new(AtomicBool::new(false));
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
                &glitched,
                &stream_errors,
                |sample: f32| sample,
            ),
            SampleFormat::I16 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &glitched,
                &stream_errors,
                i16_to_f32,
            ),
            SampleFormat::U16 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &glitched,
                &stream_errors,
                u16_to_f32,
            ),
            SampleFormat::I32 => build_stream(
                &device,
                config,
                make_state(),
                chunk_sender,
                &glitched,
                &stream_errors,
                i32_to_f32,
            ),
            format => return Err(MicError::UnsupportedSampleFormat(format)),
        }?;
        stream
            .play()
            .map_err(|error| MicError::Start(error.to_string()))?;
        Ok(Self {
            _stream: stream,
            receiver,
            sample_rate,
            device_name,
            dropped_chunks,
            stream_errors,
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

    /// Nonblocking drain of every chunk currently queued by the audio
    /// callback, up to the bounded queue capacity.
    pub fn drain(&self) -> Vec<AudioChunk> {
        let mut chunks = Vec::new();
        while let Ok(chunk) = self.receiver.try_recv() {
            chunks.push(chunk);
        }
        chunks
    }

    /// Stop microphone capture losslessly: pause the stream first so the
    /// real-time callback stops offering chunks, then drain everything that
    /// was queued (including the stop-time tail), and finally release the
    /// stream when `self` drops. A pause error (for example a device already
    /// disconnected by the host) is reported beside the drained chunks rather
    /// than discarding them.
    pub fn stop(self) -> MicStopOutcome {
        let pause_error = pause_then(|| self._stream.pause(), || self.drain());
        MicStopOutcome {
            chunks: pause_error.1,
            dropped_chunks: self.dropped_chunks(),
            stream_errors: self.stream_errors(),
            pause_error: pause_error.0,
        }
    }
}

/// Outcome of [`MicCapture::stop`]: the stop-time tail plus the run's final
/// loss counters and any sanitized pause failure.
#[derive(Debug)]
pub struct MicStopOutcome {
    pub chunks: Vec<AudioChunk>,
    pub dropped_chunks: u64,
    pub stream_errors: u64,
    pub pause_error: Option<String>,
}

/// Pause callbacks before draining so the producer cannot push after the
/// tail was read. A pause failure never discards the queued tail, and the
/// reported reason carries only cpal's error category, never device strings.
fn pause_then(
    pause: impl FnOnce() -> Result<(), cpal::Error>,
    drain: impl FnOnce() -> Vec<AudioChunk>,
) -> (Option<String>, Vec<AudioChunk>) {
    let pause_error = pause()
        .err()
        .map(|error| format!("could not stop microphone capture: {}", error.kind()));
    (pause_error, drain())
}

fn build_stream<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    mut state: CaptureState,
    mut sender: ChunkSender,
    glitched: &Arc<AtomicBool>,
    errors: &Arc<AtomicU64>,
    convert: impl Fn(T) -> f32 + Send + 'static,
) -> Result<Stream, MicError> {
    let channels = usize::from(config.channels);
    let data_glitched = Arc::clone(glitched);
    let error_glitched = Arc::clone(glitched);
    let error_count = Arc::clone(errors);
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
                // Runs on the audio thread: count and flag only, never log or
                // lock. The consumer reads the counters from `MicCapture`.
                error_count.fetch_add(1, Ordering::Relaxed);
                if is_sample_loss(error.kind()) {
                    error_glitched.store(true, Ordering::Release);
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
    fn stop_pauses_callbacks_before_draining_the_tail_even_on_pause_error() {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<AudioChunk>(4);
        let mut state = CaptureState::new(AudioSource::SelfSource, 0, 48_000);
        let paused = std::cell::Cell::new(false);
        let drain = || {
            assert!(
                paused.get(),
                "callbacks must be paused before the tail is drained"
            );
            let mut chunks = Vec::new();
            while let Ok(chunk) = receiver.try_recv() {
                chunks.push(chunk);
            }
            chunks
        };
        sender.send(state.assemble(vec![0.5; 480])).unwrap();
        let (pause_error, chunks) = pause_then(
            || {
                paused.set(true);
                Err(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable))
            },
            drain,
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].samples, vec![0.5; 480]);
        let Some(reason) = pause_error else {
            panic!("pause error is reported");
        };
        assert!(reason.starts_with("could not stop microphone capture: "));
        assert!(reason.len() > "could not stop microphone capture: ".len());
        assert!(!reason.contains("microphone name"));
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
