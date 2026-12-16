//! Native-rate chunk assembly and lock-free capture telemetry.
//!
//! Adapted from `hex-vrc/src/cpal_input.rs`: the real-time producer callback
//! never blocks. It converts one callback buffer to mono `f32` at the native
//! device sample rate and offers it to a bounded `sync_channel`. A full queue
//! drops the whole chunk, increments the drop counter, and flags the next
//! delivered chunk as a discontinuity. The per-source sample counter advances
//! by the captured sample count even when a chunk is dropped, so a jump in
//! `first_sample` reveals the exact amount of lost audio.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

use crate::domain::StreamId;

/// Origin of one mixed input capture stream. Never per-participant audio.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureSourceKind {
    Microphone,
    /// Whole-device WASAPI render-endpoint loopback (all system playback).
    SystemLoopback,
    WavFixture,
}

/// One native-rate mono `f32` chunk with exact capture clock metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChunk {
    pub source: CaptureSourceKind,
    pub stream_id: StreamId,
    /// Monotonic capture generation. A capture restart always uses a new epoch.
    pub capture_epoch: u64,
    /// Index of the first sample in the source-rate stream. Advances across
    /// dropped chunks so gaps are observable downstream.
    pub first_sample: u64,
    pub sample_rate: u32,
    pub discontinuity: bool,
    pub samples: Vec<f32>,
}

/// Immutable snapshot of capture counters for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureStats {
    /// Whole chunks dropped because the bounded consumer queue was full.
    pub dropped_chunks: u64,
    /// Errors reported by the audio host or packet discontinuity flags.
    pub stream_errors: u64,
    /// Chunks flagged as discontinuous when handed to the normalizer.
    pub discontinuities: u64,
    pub delivered_chunks: u64,
    pub captured_samples: u64,
    pub emitted_frames: u64,
    pub emitted_samples: u64,
}

/// Shared lock-free counters between the real-time callback and consumer.
#[derive(Clone, Debug, Default)]
pub struct SharedCaptureMetrics {
    dropped_chunks: Arc<AtomicU64>,
    stream_errors: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
    delivered_chunks: Arc<AtomicU64>,
    captured_samples: Arc<AtomicU64>,
    emitted_frames: Arc<AtomicU64>,
    emitted_samples: Arc<AtomicU64>,
    fatal: Arc<AtomicU8>,
}

impl SharedCaptureMetrics {
    pub fn snapshot(&self) -> CaptureStats {
        CaptureStats {
            dropped_chunks: self.dropped_chunks.load(Ordering::Relaxed),
            stream_errors: self.stream_errors.load(Ordering::Relaxed),
            discontinuities: self.discontinuities.load(Ordering::Relaxed),
            delivered_chunks: self.delivered_chunks.load(Ordering::Relaxed),
            captured_samples: self.captured_samples.load(Ordering::Relaxed),
            emitted_frames: self.emitted_frames.load(Ordering::Relaxed),
            emitted_samples: self.emitted_samples.load(Ordering::Relaxed),
        }
    }

    pub fn fatal_error(&self) -> Option<CaptureFatalKind> {
        CaptureFatalKind::from_code(self.fatal.load(Ordering::Acquire))
    }

    /// Record the first fatal stream error; later errors never overwrite it.
    pub fn record_fatal(&self, kind: CaptureFatalKind) {
        let _ = self
            .fatal
            .compare_exchange(0, kind as u8, Ordering::AcqRel, Ordering::Relaxed);
    }

    pub(crate) fn note_stream_error(&self) {
        self.stream_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_discontinuity(&self) {
        self.discontinuities.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_emitted_frame(&self, samples: usize) {
        self.emitted_frames.fetch_add(1, Ordering::Relaxed);
        self.emitted_samples
            .fetch_add(samples as u64, Ordering::Relaxed);
    }
}

/// Per-stream sample counter and pending-discontinuity flag.
#[derive(Clone, Debug)]
pub struct ChunkAssembler {
    source: CaptureSourceKind,
    stream_id: StreamId,
    epoch: u64,
    sample_rate: u32,
    next_sample: u64,
    discontinuity_pending: bool,
}

impl ChunkAssembler {
    pub fn new(
        source: CaptureSourceKind,
        stream_id: StreamId,
        epoch: u64,
        sample_rate: u32,
    ) -> Self {
        Self {
            source,
            stream_id,
            epoch,
            sample_rate,
            next_sample: 0,
            discontinuity_pending: false,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn next_sample(&self) -> u64 {
        self.next_sample
    }

    pub fn mark_discontinuity(&mut self) {
        self.discontinuity_pending = true;
    }

    /// Assemble a chunk for `samples`, advancing the monotonic sample counter
    /// by the captured sample count even if the chunk is dropped afterwards.
    pub fn assemble(&mut self, samples: Vec<f32>) -> AudioChunk {
        let chunk = AudioChunk {
            source: self.source,
            stream_id: self.stream_id,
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

    /// Advance the sample counter across `frames` lost samples and flag the
    /// next assembled chunk as a discontinuity.
    pub fn note_dropped(&mut self, frames: usize) {
        self.next_sample = self.next_sample.saturating_add(frames as u64);
        self.mark_discontinuity();
    }
}

/// Non-blocking bounded producer side of the raw chunk queue.
pub struct ChunkSender {
    sender: SyncSender<AudioChunk>,
    metrics: SharedCaptureMetrics,
}

impl ChunkSender {
    pub fn channel(capacity: usize) -> (Self, Receiver<AudioChunk>, SharedCaptureMetrics) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(capacity.max(1));
        let metrics = SharedCaptureMetrics::default();
        (
            Self {
                sender,
                metrics: metrics.clone(),
            },
            receiver,
            metrics,
        )
    }

    /// Offer one callback buffer. Never blocks: a full queue drops the whole
    /// chunk, counts it, and marks a discontinuity on the next delivery.
    pub fn offer(&mut self, state: &mut ChunkAssembler, samples: Vec<f32>) {
        if samples.is_empty() {
            return;
        }
        let sample_count = samples.len() as u64;
        let chunk = state.assemble(samples);
        if chunk.discontinuity {
            self.metrics.note_discontinuity();
        }
        match self.sender.try_send(chunk) {
            Ok(()) => {
                self.metrics
                    .delivered_chunks
                    .fetch_add(1, Ordering::Relaxed);
                self.metrics
                    .captured_samples
                    .fetch_add(sample_count, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.metrics.dropped_chunks.fetch_add(1, Ordering::Relaxed);
                state.mark_discontinuity();
            }
            // The consumer is tearing down; shutdown is not queue saturation.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// Whether a CPAL error kind means samples may have gone missing.
pub fn is_sample_loss(kind: cpal::ErrorKind) -> bool {
    kind != cpal::ErrorKind::RealtimeDenied
}

/// Only transient scheduling/reroute notifications are nonfatal. A default
/// device replacement or disconnect invalidates the stream; unknown future
/// variants fail closed as fatal.
pub fn is_fatal_error(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::DeviceBusy
            | cpal::ErrorKind::DeviceChanged
            | cpal::ErrorKind::RealtimeDenied
            | cpal::ErrorKind::Xrun
    )
}

/// Sanitized fatal stream error kind. Never carries device names, paths, or
/// raw host error payloads from the real-time callback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CaptureFatalKind {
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

impl CaptureFatalKind {
    pub fn from_cpal_kind(kind: cpal::ErrorKind) -> Self {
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

    pub fn message(self, source: CaptureSourceKind) -> &'static str {
        let target = match source {
            CaptureSourceKind::Microphone => "microphone",
            CaptureSourceKind::SystemLoopback => "system loopback",
            CaptureSourceKind::WavFixture => "WAV fixture",
        };
        match self {
            Self::DeviceNotAvailable => match source {
                CaptureSourceKind::Microphone => "the selected microphone is no longer available",
                CaptureSourceKind::SystemLoopback => {
                    "the default system output device is no longer available for loopback"
                }
                CaptureSourceKind::WavFixture => "the WAV fixture device is no longer available",
            },
            Self::StreamInvalidated => match target {
                "microphone" => {
                    "the microphone stream configuration changed and capture cannot continue"
                }
                _ => "the audio stream configuration changed and capture cannot continue",
            },
            Self::PermissionDenied => match source {
                CaptureSourceKind::Microphone => "microphone access was denied by the system",
                _ => "audio capture access was denied by the system",
            },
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn assembler_counts_dropped_samples_and_flags_next_delivery_once() {
        let (mut sender, receiver, metrics) = ChunkSender::channel(1);
        let mut state = ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(7), 3, 48_000);

        sender.offer(&mut state, vec![0.1; 100]);
        sender.offer(&mut state, vec![0.2; 50]);
        assert_eq!(metrics.snapshot().dropped_chunks, 1);

        let first = receiver.try_recv().unwrap();
        assert_eq!(first.first_sample, 0);
        assert_eq!(first.capture_epoch, 3);
        assert_eq!(first.stream_id, StreamId(7));
        assert!(!first.discontinuity);

        sender.offer(&mut state, vec![0.3; 25]);
        let third = receiver.try_recv().unwrap();
        assert!(third.discontinuity);
        assert_eq!(third.first_sample, 150);
        assert_eq!(metrics.snapshot().discontinuities, 1);

        sender.offer(&mut state, vec![0.4; 10]);
        let fourth = receiver.try_recv().unwrap();
        assert!(!fourth.discontinuity);
        assert_eq!(fourth.first_sample, 175);
    }

    #[test]
    fn disconnected_consumer_is_not_counted_as_saturation() {
        let (mut sender, receiver, metrics) = ChunkSender::channel(1);
        drop(receiver);
        let mut state =
            ChunkAssembler::new(CaptureSourceKind::SystemLoopback, StreamId(1), 1, 48_000);
        sender.offer(&mut state, vec![0.5; 16]);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.dropped_chunks, 0);
        assert_eq!(snapshot.delivered_chunks, 0);
    }

    #[test]
    fn first_fatal_error_wins_and_only_sample_loss_raises_discontinuity() {
        let metrics = SharedCaptureMetrics::default();
        assert_eq!(metrics.fatal_error(), None);
        assert!(!is_sample_loss(cpal::ErrorKind::RealtimeDenied));
        assert!(!is_fatal_error(cpal::ErrorKind::Xrun));
        assert!(is_fatal_error(cpal::ErrorKind::StreamInvalidated));
        metrics.record_fatal(CaptureFatalKind::StreamInvalidated);
        metrics.record_fatal(CaptureFatalKind::DeviceNotAvailable);
        assert_eq!(
            metrics.fatal_error(),
            Some(CaptureFatalKind::StreamInvalidated)
        );
    }
}
