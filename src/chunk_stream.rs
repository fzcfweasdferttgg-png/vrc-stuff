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
use crate::utterance::UtteranceAssembler;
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

    pub fn parts(&mut self) -> (&mut VadGating<E>, &mut UtteranceAssembler) {
        (&mut self.gating, &mut self.assembler)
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

    /// Seal and return the open utterance when it reaches the sample cap.
    /// `seal_active_continuing` preserves the unscored partial-frame carry so
    /// audio already pushed but not yet scored lands in the next utterance.
    pub fn rollover(&mut self) -> Option<(u64, VadEvent)> {
        if self.assembler.buffered_samples() < self.max_utterance_samples {
            return None;
        }
        self.gating
            .seal_active_continuing()
            .map(|event| (self.epoch.unwrap_or_default(), event))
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
