//! Pull-based [`AudioStream`] joining live capture producers to the 16 kHz
//! mono normalizer.
//!
//! On `cancel()` or external cancellation, the producer worker is terminated
//! and joined *before* the final bounded queue drain, so the stop-time tail
//! PCM already queued by the audio callback is never lost. Once the bounded
//! tail has been emitted and the resampler flushed, `read_frame` returns
//! `Err(PortError::Cancelled)` for an explicit cancellation or `Ok(None)` on
//! clean producer EOF.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::domain::StreamId;
use crate::ports::{AudioStream, CancellationToken, PcmFrame, PortError};

use super::chunk::{AudioChunk, CaptureFatalKind, CaptureSourceKind, SharedCaptureMetrics};
use super::resample::{MAX_FRAME_SAMPLES, PcmNormalizer};

/// Default normalized frame size pushed downstream (100 ms at 16 kHz).
pub const DEFAULT_FRAME_SAMPLES: usize = 1_600;
const POLL_SLICE: Duration = Duration::from_millis(10);

/// Synchronous producer shutdown boundary shared by CPAL and WASAPI capture.
pub trait CaptureStopper: Send {
    /// Signal stop, terminate the audio worker, and wait for it to exit
    /// within a bounded deadline before the final receiver drain.
    fn terminate_and_join(&mut self);
}

/// Bounded normalized audio stream over a live capture or synthetic chunk
/// queue. All live producers use this type so epochs, sample counters,
/// discontinuities, stop-tail PCM, and bounded shutdown share one code path.
pub struct NormalizedAudioStream {
    stream_id: StreamId,
    source: CaptureSourceKind,
    capture_epoch: u64,
    observed_epoch: Option<u64>,
    receiver: Receiver<AudioChunk>,
    metrics: SharedCaptureMetrics,
    normalizer: PcmNormalizer,
    cancellation: CancellationToken,
    stopper: Option<Box<dyn CaptureStopper>>,
    frame_samples: usize,
    finished: bool,
}

impl NormalizedAudioStream {
    pub fn new(
        stream_id: StreamId,
        source: CaptureSourceKind,
        capture_epoch: u64,
        receiver: Receiver<AudioChunk>,
        metrics: SharedCaptureMetrics,
        cancellation: CancellationToken,
        stopper: Option<Box<dyn CaptureStopper>>,
    ) -> Self {
        Self {
            stream_id,
            source,
            capture_epoch,
            observed_epoch: None,
            receiver,
            metrics,
            normalizer: PcmNormalizer::new(),
            cancellation,
            stopper,
            frame_samples: DEFAULT_FRAME_SAMPLES,
            finished: false,
        }
    }

    /// Override the normalized frame size (`1..=MAX_FRAME_SAMPLES`).
    #[must_use]
    pub fn with_frame_samples(mut self, frame_samples: usize) -> Self {
        self.frame_samples = frame_samples.clamp(1, MAX_FRAME_SAMPLES);
        self
    }

    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    pub fn source(&self) -> CaptureSourceKind {
        self.source
    }

    pub fn capture_epoch(&self) -> u64 {
        self.capture_epoch
    }

    pub fn stats(&self) -> super::chunk::CaptureStats {
        self.metrics.snapshot()
    }

    fn terminate_producer(&mut self) {
        if let Some(mut stopper) = self.stopper.take() {
            stopper.terminate_and_join();
        }
    }

    fn check_fatal(&self) -> Result<(), PortError> {
        if let Some(fatal) = self.metrics.fatal_error() {
            return Err(PortError::Backend(fatal.message(self.source).to_owned()));
        }
        Ok(())
    }

    fn ingest(&mut self, chunk: &AudioChunk) -> Result<bool, PortError> {
        if chunk.stream_id != self.stream_id || chunk.capture_epoch != self.capture_epoch {
            // Stale chunks from an earlier or different capture generation
            // are discarded rather than spliced into this run.
            self.metrics.note_discontinuity();
            return Ok(false);
        }
        let first = self.observed_epoch.replace(chunk.capture_epoch).is_none();
        if chunk.discontinuity && !first {
            self.metrics.note_discontinuity();
        }
        self.normalizer.push_chunk(chunk)?;
        Ok(true)
    }

    fn pop_frame(&mut self) -> Option<PcmFrame> {
        let frame = self
            .normalizer
            .pop_frame(self.stream_id, self.frame_samples);
        if let Some(frame) = &frame {
            self.metrics.note_emitted_frame(frame.samples.len());
        }
        frame
    }

    fn finish_tail(&mut self) -> Result<Option<PcmFrame>, PortError> {
        self.terminate_producer();
        while let Ok(chunk) = self.receiver.try_recv() {
            self.ingest(&chunk)?;
        }
        if !self.finished {
            self.normalizer.finish()?;
            self.finished = true;
        }
        Ok(self.pop_frame())
    }
}

impl AudioStream for NormalizedAudioStream {
    fn read_frame(&mut self) -> Result<Option<PcmFrame>, PortError> {
        if let Some(frame) = self.pop_frame() {
            return Ok(Some(frame));
        }
        if self.cancellation.is_cancelled() {
            let frame = self.finish_tail()?;
            return match frame {
                Some(frame) => Ok(Some(frame)),
                None => Err(PortError::Cancelled),
            };
        }
        loop {
            match self.receiver.recv_timeout(POLL_SLICE) {
                Ok(chunk) => {
                    if !self.ingest(&chunk)? {
                        continue;
                    }
                    if let Some(frame) = self.pop_frame() {
                        return Ok(Some(frame));
                    }
                    self.check_fatal()?;
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.check_fatal()?;
                    if self.cancellation.is_cancelled() {
                        let frame = self.finish_tail()?;
                        return match frame {
                            Some(frame) => Ok(Some(frame)),
                            None => Err(PortError::Cancelled),
                        };
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.terminate_producer();
                    if !self.finished {
                        self.normalizer.finish()?;
                        self.finished = true;
                    }
                    return Ok(self.pop_frame());
                }
            }
        }
    }

    fn cancel(&mut self) {
        self.cancellation.cancel();
    }
}

impl Drop for NormalizedAudioStream {
    fn drop(&mut self) {
        self.terminate_producer();
    }
}

/// Static metadata describing a live capture session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureSessionInfo {
    pub stream_id: StreamId,
    pub source: CaptureSourceKind,
    pub capture_epoch: u64,
    pub native_sample_rate: u32,
    pub channels: u16,
}

/// Format a fatal error message for diagnostics.
pub fn fatal_message(kind: CaptureFatalKind, source: CaptureSourceKind) -> &'static str {
    kind.message(source)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::adapters::audio::chunk::{ChunkAssembler, ChunkSender};

    struct FakeStopper {
        terminated: Arc<Mutex<bool>>,
        tail_sender: Option<ChunkSender>,
        tail_assembler: Option<ChunkAssembler>,
    }

    impl CaptureStopper for FakeStopper {
        fn terminate_and_join(&mut self) {
            *self.terminated.lock().unwrap() = true;
            // Simulate the final audio callback landing during termination.
            if let (Some(sender), Some(assembler)) =
                (self.tail_sender.as_mut(), self.tail_assembler.as_mut())
            {
                sender.offer(assembler, vec![0.75; 1_600]);
            }
        }
    }

    #[test]
    fn cancel_terminates_producer_before_draining_stop_tail_pcm() {
        let (sender, receiver, metrics) = ChunkSender::channel(8);
        let terminated = Arc::new(Mutex::new(false));
        let assembler = ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(12), 5, 16_000);
        let stopper = FakeStopper {
            terminated: Arc::clone(&terminated),
            tail_sender: Some(sender),
            tail_assembler: Some(assembler),
        };
        let cancelled = CancellationToken::new();
        let mut stream = NormalizedAudioStream::new(
            StreamId(12),
            CaptureSourceKind::Microphone,
            5,
            receiver,
            metrics,
            cancelled.clone(),
            Some(Box::new(stopper)),
        );
        cancelled.cancel();
        let tail = stream.read_frame().unwrap().unwrap();
        assert!(*terminated.lock().unwrap());
        assert_eq!(tail.stream_id, StreamId(12));
        assert_eq!(tail.samples, vec![0.75; 1_600]);
        assert_eq!(tail.start_ms, 0);
        assert_eq!(stream.read_frame(), Err(PortError::Cancelled));
    }

    #[test]
    fn clean_producer_eof_flushes_resampler_tail_before_returning_none() {
        let (mut sender, receiver, metrics) = ChunkSender::channel(4);
        let mut assembler =
            ChunkAssembler::new(CaptureSourceKind::WavFixture, StreamId(3), 1, 48_000);
        sender.offer(&mut assembler, vec![0.0; 1_200]);
        drop(sender);
        let mut stream = NormalizedAudioStream::new(
            StreamId(3),
            CaptureSourceKind::WavFixture,
            1,
            receiver,
            metrics,
            CancellationToken::new(),
            None,
        );
        let frame = stream.read_frame().unwrap().unwrap();
        assert_eq!(frame.samples.len(), 400);
        assert!(stream.read_frame().unwrap().is_none());
    }

    #[test]
    fn idle_stream_blocked_in_read_frame_wakes_promptly_on_cancellation() {
        let (_sender, receiver, metrics) = ChunkSender::channel(4);
        let cancelled = CancellationToken::new();
        let mut stream = NormalizedAudioStream::new(
            StreamId(4),
            CaptureSourceKind::SystemLoopback,
            1,
            receiver,
            metrics,
            cancelled.clone(),
            None,
        );
        let worker = std::thread::spawn(move || stream.read_frame());
        std::thread::sleep(Duration::from_millis(50));
        let stop_start = std::time::Instant::now();
        cancelled.cancel();
        let result = worker.join().unwrap();
        assert_eq!(result, Err(PortError::Cancelled));
        assert!(stop_start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn stale_epoch_chunks_are_discarded() {
        let (mut sender, receiver, metrics) = ChunkSender::channel(4);
        let mut current =
            ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(2), 2, 16_000);
        let mut stale = ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(1), 1, 16_000);
        sender.offer(&mut stale, vec![0.1; 1_600]);
        sender.offer(&mut current, vec![0.2; 1_600]);
        drop(sender);
        let mut stream = NormalizedAudioStream::new(
            StreamId(2),
            CaptureSourceKind::Microphone,
            2,
            receiver,
            metrics,
            CancellationToken::new(),
            None,
        );
        let frame = stream.read_frame().unwrap().unwrap();
        assert_eq!(frame.stream_id, StreamId(2));
        assert_eq!(frame.samples, vec![0.2; 1_600]);
        assert_eq!(stream.stats().discontinuities, 1);
    }
}
