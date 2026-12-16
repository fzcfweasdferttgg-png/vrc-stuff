use crate::domain::{EncoderFamily, TimeSpan, UtteranceId};
use crate::settings::{ComputeBackend, ModelArtifactSpec, VulkanPciDevice};

use super::{CancellationToken, PortError};

/// Upper bound on voice-embedding dimensions accepted from a native helper.
pub const MAX_EMBEDDING_DIMENSIONS: usize = 16_384;

#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddingRequest {
    pub utterance_id: UtteranceId,
    pub span: TimeSpan,
    pub pcm: Vec<f32>,
    pub model: ModelArtifactSpec,
    pub backend: ComputeBackend,
    pub vulkan_device: Option<VulkanPciDevice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceEmbedding {
    pub utterance_id: UtteranceId,
    pub encoder_family: EncoderFamily,
    pub vector: Vec<f32>,
}

impl VoiceEmbedding {
    pub fn validate(&self) -> Result<(), PortError> {
        if self.vector.is_empty() || self.vector.len() > MAX_EMBEDDING_DIMENSIONS {
            return Err(PortError::Backend(format!(
                "embedding dimensions must be within 1..={MAX_EMBEDDING_DIMENSIONS}"
            )));
        }
        if self.vector.iter().any(|value| !value.is_finite()) {
            return Err(PortError::Backend(
                "embedding contains non-finite values".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Bounded voice-detect.cpp embedding job. Independent of STT jobs.
pub trait EmbeddingPort: Send + Sync {
    fn embed(
        &self,
        request: EmbeddingRequest,
        cancellation: CancellationToken,
    ) -> Result<VoiceEmbedding, PortError>;
}
