//! Exact-encoder-family identity resolution over [`SpeakerRegistry`].
//!
//! Cross-family vectors are never compared, overlapping speech never guesses a
//! single identity, and short or low-confidence utterances remain uncertain.

use std::sync::Arc;

use crate::adapters::voice_detect::{RegistryError, SpeakerRegistry};
use crate::domain::{EncoderFamily, RegisteredSpeaker, SpeakerAttribution, SpeakerSlot};
use crate::ports::{PortError, VoiceEmbedding};

/// Default cosine-similarity threshold for ECAPA-TDNN registry matches.
pub const DEFAULT_MIN_SIMILARITY: f32 = 0.85;
/// Default minimum utterance duration for a confident identity decision.
pub const DEFAULT_MIN_CONFIDENT_MS: u64 = 500;

#[derive(Clone, Debug, PartialEq)]
pub enum IdentityResolution {
    Matched(RegisteredSpeaker),
    Unresolved {
        slot: SpeakerSlot,
        best_confidence: Option<f32>,
    },
    /// Embedding encoder family differs from the configured artifact: the
    /// utterance resolves as uncertain without ever scoring the registry.
    FamilyRejected {
        slot: SpeakerSlot,
    },
    /// Mixed-audio overlap: STT continues while identity stays overlapping.
    OverlapPreserved,
}

#[derive(Debug)]
pub struct IdentityResolver {
    registry: Arc<SpeakerRegistry>,
    expected_family: EncoderFamily,
    min_similarity: f32,
    min_confident_ms: u64,
}

impl IdentityResolver {
    pub fn new(
        registry: Arc<SpeakerRegistry>,
        expected_family: EncoderFamily,
        min_similarity: f32,
        min_confident_ms: u64,
    ) -> Result<Self, PortError> {
        if !min_similarity.is_finite() || !(-1.0..=1.0).contains(&min_similarity) {
            return Err(PortError::InvalidConfiguration(
                "identity min_similarity must be finite within -1..=1".to_owned(),
            ));
        }
        Ok(Self {
            registry,
            expected_family,
            min_similarity,
            min_confident_ms,
        })
    }

    pub fn expected_family(&self) -> &EncoderFamily {
        &self.expected_family
    }

    pub fn resolve(
        &self,
        embedding: &VoiceEmbedding,
        attribution: &SpeakerAttribution,
        duration_ms: u64,
    ) -> Result<IdentityResolution, PortError> {
        if attribution.is_overlapping() {
            return Ok(IdentityResolution::OverlapPreserved);
        }
        let slot = attribution.slot().ok_or_else(|| {
            PortError::Backend("diarization produced no speaker slot for embedding".to_owned())
        })?;
        embedding.validate()?;
        if embedding.encoder_family != self.expected_family {
            return Ok(IdentityResolution::FamilyRejected { slot });
        }
        if duration_ms < self.min_confident_ms {
            return Ok(IdentityResolution::Unresolved {
                slot,
                best_confidence: None,
            });
        }
        let best = self
            .registry
            .match_embedding(embedding, 0.0)
            .map_err(map_registry_error)?;
        if let Some(matched) = best.filter(|m| m.cosine_similarity >= self.min_similarity) {
            let enrollment = self.registry.get(matched.identity_id).ok_or_else(|| {
                PortError::Backend("registry match referenced a missing identity".to_owned())
            })?;
            let speaker = RegisteredSpeaker::new(
                slot,
                matched.identity_id,
                &enrollment.display_name,
                embedding.encoder_family.clone(),
                matched.confidence,
            )
            .map_err(|error| PortError::Backend(error.to_string()))?;
            return Ok(IdentityResolution::Matched(speaker));
        }
        Ok(IdentityResolution::Unresolved {
            slot,
            best_confidence: best.map(|matched| matched.confidence),
        })
    }
}

fn map_registry_error(error: RegistryError) -> PortError {
    match error {
        RegistryError::Io(error) => PortError::Io(error.to_string()),
        other => PortError::Backend(other.to_string()),
    }
}
