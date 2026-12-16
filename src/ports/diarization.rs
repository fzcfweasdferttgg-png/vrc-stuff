use crate::domain::{DomainError, SpeakerAttribution, SpeakerSlot, StreamId, TimeSpan};
use crate::settings::{ComputeBackend, ModelArtifactSpec, VulkanPciDevice};

use super::{CancellationToken, PcmFrame, PortError};

#[derive(Clone, Debug, PartialEq)]
pub struct DiarizationConfig {
    pub stream_id: StreamId,
    pub model: ModelArtifactSpec,
    pub backend: ComputeBackend,
    pub vulkan_device: Option<VulkanPciDevice>,
}

/// One Sortformer speaker-slot activity span with its probability.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerActivity {
    pub slot: SpeakerSlot,
    pub span: TimeSpan,
    pub probability: f32,
}

/// Diarization output: timestamps and overlap metadata only, never split audio.
#[derive(Clone, Debug, PartialEq)]
pub struct DiarizationEvent {
    pub stream_id: StreamId,
    pub span: TimeSpan,
    pub active: Vec<SpeakerActivity>,
    pub overlap_probability: f32,
    /// `false` while the trailing segment is still growing mid-stream; flips
    /// to `true` once a silence boundary closes it or `flush`/`finish` runs.
    pub is_final: bool,
}

impl DiarizationEvent {
    /// Project Sortformer activity into honest speaker attribution. Multiple
    /// simultaneous slots always produce `Overlapping`, never an identity guess.
    pub fn attribution(&self) -> Result<SpeakerAttribution, DomainError> {
        if self.active.len() >= 2 {
            let slots = self.active.iter().map(|activity| activity.slot).collect();
            return SpeakerAttribution::overlapping(slots, self.overlap_probability);
        }
        match self.active.first() {
            Some(activity) => Ok(SpeakerAttribution::SlotOnly {
                slot: activity.slot,
            }),
            None => Ok(SpeakerAttribution::Unknown),
        }
    }
}

/// Independent Sortformer stream session for one audio input stream.
pub trait DiarizationSession: Send {
    /// Push mono 16 kHz PCM and return newly finalized events plus any
    /// still-growing trailing events (`is_final == false`).
    fn push_audio(&mut self, frame: PcmFrame) -> Result<Vec<DiarizationEvent>, PortError>;

    /// Return the retained segment/overlap timeline, including trailing
    /// `is_final == false` segments without clearing history.
    fn get_segments(&mut self) -> Result<Vec<DiarizationEvent>, PortError>;

    /// Flush the zero-lookahead tail, marking trailing segments final.
    fn flush(&mut self) -> Result<Vec<DiarizationEvent>, PortError>;

    /// Reset frame numbering, retained history, and flushed state to zero.
    fn reset(&mut self) -> Result<(), PortError>;

    fn finish(&mut self) -> Result<Vec<DiarizationEvent>, PortError>;
}

pub trait DiarizationPort: Send + Sync {
    fn create_session(
        &self,
        config: DiarizationConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn DiarizationSession>, PortError>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn multi_slot_activity_projects_to_overlap_without_guessing() {
        let span = TimeSpan::new(0, 800).unwrap();
        let event = DiarizationEvent {
            stream_id: StreamId(1),
            span,
            active: vec![
                SpeakerActivity {
                    slot: SpeakerSlot::new(0).unwrap(),
                    span,
                    probability: 0.9,
                },
                SpeakerActivity {
                    slot: SpeakerSlot::new(1).unwrap(),
                    span,
                    probability: 0.8,
                },
            ],
            overlap_probability: 0.85,
            is_final: true,
        };
        let attribution = event.attribution().unwrap();
        assert!(attribution.is_overlapping());
        assert!(attribution.display_label().contains("overlap"));
    }
}
