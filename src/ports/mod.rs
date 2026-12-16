//! Narrow hexagonal ports for external engines and adapters.
//!
//! Each native engine and provider integration lives behind one of these
//! traits. No port performs hidden network access or spawns unbounded work.

mod audio;
mod catalog;
mod diarization;
mod embeddings;
mod runtime;
mod stt;
mod translation;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thiserror::Error;

pub use audio::{
    AudioDeviceInfo, AudioInputPort, AudioStream, AudioStreamConfig, PCM_SAMPLE_RATE_HZ, PcmFrame,
};
pub use catalog::{ModelArtifactStatus, ModelCatalogPort, ModelInstallState};
pub use diarization::{
    DiarizationConfig, DiarizationEvent, DiarizationPort, DiarizationSession, SpeakerActivity,
};
pub use embeddings::{EmbeddingPort, EmbeddingRequest, MAX_EMBEDDING_DIMENSIONS, VoiceEmbedding};
pub use runtime::{
    PipelineEvent, PipelineLaunchConfig, PipelineRuntime, UnavailablePipelineRuntime,
};
pub use stt::{SpeechToTextPort, SttRequest, SttResult};
pub use translation::{TranslationPort, TranslationRequest, TranslationResult};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PortError {
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("invalid configuration: {0}")]
    InvalidConfiguration(String),
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("I/O error: {0}")]
    Io(String),
}

impl From<std::io::Error> for PortError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl PortError {
    pub fn notice_code(&self) -> crate::app::NoticeCode {
        use crate::app::NoticeCode;
        match self {
            Self::Unavailable(_) => NoticeCode::PipelineUnavailable,
            Self::InvalidConfiguration(_) => NoticeCode::SettingsInvalid,
            Self::Timeout(_) => NoticeCode::ShutdownTimeout,
            Self::Cancelled => NoticeCode::OperationFailed,
            Self::Backend(_) | Self::Io(_) => NoticeCode::RuntimeFailed,
        }
    }
}

/// Cooperative cancellation shared by a session and its bounded workers.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<(), PortError> {
        if self.is_cancelled() {
            Err(PortError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn cancellation_token_propagates_to_clones() {
        let token = CancellationToken::new();
        let worker = token.clone();
        assert!(worker.check().is_ok());
        token.cancel();
        assert_eq!(worker.check(), Err(PortError::Cancelled));
    }
}
