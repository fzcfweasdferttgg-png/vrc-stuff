//! Shared live-chunk stream state for the self and peer pipelines.
//!
//! Both channels follow the exact same normalization and discontinuity rules
//! (`docs/architecture.md`, `docs/preflight.md`): a stateful
//! [`StreamingResampler`] to 16 kHz mono, reset on capture-epoch changes,
//! producer discontinuity flags, or sample-rate changes; pre-gap speech is
//! sealed as [`SpeechEndReason::SourceDiscontinuity`] before the new stream
//! state is adopted; and bounded utterance rollover seals as
//! [`SpeechEndReason::DeliveryDeadline`] while preserving the VAD's unscored
//! partial-frame carry. Only the VAD gating policy (self hangover vs peer
//! external boundaries) and the transcript metadata differ between channels.

use crate::domain::AudioChunk;
use crate::resample::StreamingResampler;
use crate::utterance::{UtteranceAssembler, finish_batch_failures, record_batch_failure};
use crate::vad_runtime::{FrameEngine, SpeechEndReason, VadEvent, VadGating};

pub(crate) struct ChunkStream<E: FrameEngine> {
    gating: VadGating<E>,
    assembler: UtteranceAssembler,
    resampler: Option<StreamingResampler>,
    epoch: Option<u64>,
    sample_rate: Option<u32>,
    max_utterance_samples: usize,
    label: &'static str,
}

impl<E: FrameEngine> ChunkStream<E> {
    pub fn new(gating: VadGating<E>, max_utterance_samples: usize, label: &'static str) -> Self {
        Self {
            gating,
            assembler: UtteranceAssembler::default(),
            resampler: None,
            epoch: None,
            sample_rate: None,
            max_utterance_samples,
            label,
        }
    }

    pub fn set_max_utterance_samples(&mut self, max_utterance_samples: usize) {
        self.max_utterance_samples = max_utterance_samples.max(1);
    }

    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }

    pub fn gating(&self) -> &VadGating<E> {
        &self.gating
    }

    pub fn gating_mut(&mut self) -> &mut VadGating<E> {
        &mut self.gating
    }

    pub fn assembler_mut(&mut self) -> &mut UtteranceAssembler {
        &mut self.assembler
    }

    /// If `chunk` starts a new epoch, carries a discontinuity flag, or
    /// changes the sample rate, seal the active utterance (pre-gap audio) and
    /// reset the resampler before adopting the new epoch and rate. The
    /// returned event is consumed by the caller (followed by
    /// [`Self::clear_assembler`]) before the triggering chunk is resampled,
    /// so a failed seal never drops the triggering chunk.
    pub fn check_discontinuity(&mut self, chunk: &AudioChunk) -> Option<(u64, VadEvent)> {
        if self.epoch == Some(chunk.capture_epoch)
            && !chunk.discontinuity
            && self.sample_rate == Some(chunk.sample_rate)
        {
            return None;
        }
        // The sealed audio belongs to the epoch that is ending; with no
        // previous epoch no utterance can be active, so the stamp is unused.
        let audio_epoch = self.epoch.unwrap_or_default();
        let event = self
            .gating
            .seal_active(SpeechEndReason::SourceDiscontinuity);
        self.resampler = None;
        self.epoch = Some(chunk.capture_epoch);
        self.sample_rate = Some(chunk.sample_rate);
        event.map(|event| (audio_epoch, event))
    }

    /// Drop any assembler leftover after the discontinuity seal event was
    /// consumed (or failed to transcribe), so no audio crosses the gap.
    pub fn clear_assembler(&mut self) {
        self.assembler.reset();
    }

    /// Resample one chunk to 16 kHz mono, creating the stateful resampler on
    /// first use for the current stream state. Non-finite input is rejected
    /// without advancing the resampler.
    pub fn resample(&mut self, samples: &[f32], sample_rate: u32) -> Result<Vec<f32>, String> {
        if self.resampler.is_none() {
            self.resampler = Some(StreamingResampler::new(sample_rate).map_err(|error| {
                format!("could not create the {} resampler: {error}", self.label)
            })?);
        }
        let Some(resampler) = self.resampler.as_mut() else {
            return Err(format!("the {} resampler is unavailable", self.label));
        };
        resampler
            .push(samples)
            .map_err(|error| format!("{} audio resampling failed: {error}", self.label))
    }

    /// Feed already-normalized 16 kHz mono audio in bounded pieces of the
    /// engine's actual `frame_samples`, checking utterance rollover after
    /// every piece. Non-finite input is rejected up front so no piece of a
    /// rejected buffer is admitted. The rollover threshold is
    /// `max_utterance_samples.saturating_sub(frame_samples)`, so once the
    /// synthetic cap is at least the pre-roll plus start-commit frames, no
    /// emitted utterance (including a final zero-padded EOF frame) exceeds
    /// `max_utterance_samples`.
    ///
    /// ASR/translation errors inside `consume` are aggregated in stable order
    /// and feeding continues; a VAD failure salvages the failed batch's
    /// events and stops feeding further pieces. Continuing rollover seals
    /// preserve the VAD's unscored partial-frame carry.
    pub fn push_pieces(
        &mut self,
        normalized: &[f32],
        mut consume: impl FnMut(&mut UtteranceAssembler, Vec<VadEvent>) -> Result<(), String>,
    ) -> Result<(), String> {
        if normalized.iter().any(|sample| !sample.is_finite()) {
            return Err(format!("{} audio contains a non-finite sample", self.label));
        }
        let frame_samples = self.gating.engine().frame_samples().max(1);
        let rollover_threshold = self.max_utterance_samples.saturating_sub(frame_samples);
        let mut failures: Vec<String> = Vec::new();
        let mut suppressed = 0_usize;
        for piece in normalized.chunks(frame_samples) {
            match self.gating.push_samples(piece) {
                Ok(events) => {
                    if let Err(error) = consume(&mut self.assembler, events) {
                        record_batch_failure(&mut failures, &mut suppressed, error);
                    }
                }
                Err(failure) => {
                    let vad_error = failure.error.to_string();
                    let combined = match consume(&mut self.assembler, failure.events) {
                        Ok(()) => format!("VAD failed: {vad_error}"),
                        Err(error) => format!("VAD failed: {vad_error}; {error}"),
                    };
                    record_batch_failure(&mut failures, &mut suppressed, combined);
                    finish_batch_failures(&mut failures, suppressed);
                    return Err(failures.join("; "));
                }
            }
            if self.assembler.buffered_samples() >= rollover_threshold
                && let Some(event) = self.gating.seal_active_continuing()
                && let Err(error) = consume(&mut self.assembler, vec![event])
            {
                record_batch_failure(&mut failures, &mut suppressed, error);
            }
        }
        finish_batch_failures(&mut failures, suppressed);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// Drain the resampler's tail at end of stream. The resampler is dropped
    /// while the epoch/rate bookkeeping stays, so a subsequent chunk of the
    /// same stream starts a fresh resampler without a discontinuity seal.
    pub fn finish_resampler(&mut self) -> Result<Option<Vec<f32>>, String> {
        self.resampler
            .take()
            .map(StreamingResampler::finish)
            .transpose()
            .map_err(|error| format!("{} audio resampling failed: {error}", self.label))
    }

    /// Full reset without sealing: drops the open utterance, resampler, and
    /// epoch tracking.
    pub fn reset(&mut self) {
        self.gating.reset();
        self.assembler.reset();
        self.resampler = None;
        self.epoch = None;
        self.sample_rate = None;
    }
}
