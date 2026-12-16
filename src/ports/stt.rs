use crate::domain::{TimeSpan, UtteranceId};
use crate::settings::{ComputeBackend, ModelArtifactSpec, VulkanPciDevice};

use super::{CancellationToken, PortError};

#[derive(Clone, Debug, PartialEq)]
pub struct SttRequest {
    pub utterance_id: UtteranceId,
    pub span: TimeSpan,
    /// Bounded mono 16 kHz PCM slice for this utterance span.
    pub pcm: Vec<f32>,
    pub model: ModelArtifactSpec,
    pub backend: ComputeBackend,
    pub vulkan_device: Option<VulkanPciDevice>,
    pub source_language: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SttResult {
    pub utterance_id: UtteranceId,
    pub text: String,
}

/// Bounded transcribe.cpp speech-to-text job. Independent of embedding jobs.
pub trait SpeechToTextPort: Send + Sync {
    fn transcribe(
        &self,
        request: SttRequest,
        cancellation: CancellationToken,
    ) -> Result<SttResult, PortError>;
}
