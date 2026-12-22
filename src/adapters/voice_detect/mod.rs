//! Out-of-process voice-detect.cpp embedding adapter and exact-family speaker
//! registry. The native library is never linked into the Rust process.

mod download;
mod helper;
pub mod protocol;
mod registry;
#[cfg(test)]
mod tests;

use thiserror::Error;

pub use download::{
    ECAPA_ARTIFACT_ID, ECAPA_BYTE_SIZE, ECAPA_ENCODER_FAMILY, ECAPA_HF_REVISION,
    ECAPA_LOCAL_FILENAME, ECAPA_MODELSCOPE_REVISION, ECAPA_REMOTE_PATH, ECAPA_REPOSITORY,
    ECAPA_SHA256, EcapaModelCatalog, download_url, ecapa_tdnn_spec, verify_file,
};
pub use helper::{
    VOICE_DETECT_HELPER_EXECUTABLE, VoiceDetectConfig, VoiceDetectHelper,
    resolve_voice_detect_helper,
};
pub use registry::{
    ArtifactIdentity, EnrollmentSource, MAX_DISPLAY_NAME_LEN, MAX_REGISTERED_SPEAKERS,
    MAX_SAMPLES_PER_SPEAKER, REGISTRY_SCHEMA_VERSION, RegistryError, RegistryMatch,
    SpeakerEnrollment, SpeakerRegistry,
};

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum VoiceDetectError {
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("model is not prepared: {0}")]
    ModelMissing(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("helper queue is full")]
    QueueFull,
    #[error("helper unavailable: {0}")]
    Unavailable(String),
    #[error("helper protocol error: {0}")]
    Protocol(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("I/O error: {0}")]
    Io(String),
}

impl From<std::io::Error> for VoiceDetectError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<serde_json::Error> for VoiceDetectError {
    fn from(error: serde_json::Error) -> Self {
        Self::Protocol(error.to_string())
    }
}

impl From<crate::ports::PortError> for VoiceDetectError {
    fn from(error: crate::ports::PortError) -> Self {
        match error {
            crate::ports::PortError::Cancelled => Self::Cancelled,
            crate::ports::PortError::Timeout(message) => Self::Timeout(message),
            crate::ports::PortError::InvalidConfiguration(message) => Self::InvalidConfig(message),
            crate::ports::PortError::Unavailable(message) => Self::Unavailable(message),
            crate::ports::PortError::Io(message) => Self::Io(message),
            crate::ports::PortError::Backend(message) => Self::Backend(message),
        }
    }
}
