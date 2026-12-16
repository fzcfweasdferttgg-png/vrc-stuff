//! Verified model artifact mappings. Models are never bundled; preparation
//! into `var/models` is an explicit user action performed by a later adapter.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::SettingsError;
use crate::domain::EncoderFamily;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    Diarization,
    SpeechToText,
    Embeddings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelSourceHost {
    HuggingFace,
    ModelScope,
}

impl ModelSourceHost {
    pub fn base_url(self) -> &'static str {
        match self {
            Self::HuggingFace => "https://huggingface.co",
            Self::ModelScope => "https://modelscope.cn",
        }
    }
}

/// Exact remote-to-local mapping with byte count and SHA-256 verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelArtifactSpec {
    pub id: String,
    pub role: ModelRole,
    pub repository: String,
    pub revision: String,
    pub remote_path: String,
    pub local_filename: String,
    pub byte_size: u64,
    pub sha256: String,
    /// Required for `Embeddings` so registry matching can enforce exact
    /// encoder-family equality.
    pub encoder_family: Option<EncoderFamily>,
}

impl ModelArtifactSpec {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.id.trim().is_empty() || self.id.chars().any(char::is_control) {
            return Err(SettingsError::Validation(
                "model artifact id must not be empty".to_owned(),
            ));
        }
        let Some((owner, repo)) = self.repository.split_once('/') else {
            return Err(SettingsError::Validation(
                "model repository must be in owner/name form".to_owned(),
            ));
        };
        if owner.is_empty() || repo.is_empty() || repo.contains('/') {
            return Err(SettingsError::Validation(
                "model repository must be in owner/name form".to_owned(),
            ));
        }
        if self.revision.len() != 40 || !self.revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(SettingsError::Validation(
                "model revision must be a 40-character commit hash".to_owned(),
            ));
        }
        if self.remote_path.is_empty()
            || self.remote_path.starts_with('/')
            || self.remote_path.contains('\\')
            || self
                .remote_path
                .split('/')
                .any(|part| part.is_empty() || part == "..")
        {
            return Err(SettingsError::Validation(
                "model remote_path must be a safe repository-relative path".to_owned(),
            ));
        }
        let local = Path::new(&self.local_filename);
        if local.components().count() != 1
            || local.file_name().is_none()
            || local
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("gguf"))
        {
            return Err(SettingsError::Validation(
                "model local_filename must be a plain .gguf file name".to_owned(),
            ));
        }
        if self.byte_size == 0 {
            return Err(SettingsError::Validation(
                "model byte_size must be positive".to_owned(),
            ));
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(SettingsError::Validation(
                "model sha256 must be 64 lowercase hex characters".to_owned(),
            ));
        }
        if self.role == ModelRole::Embeddings && self.encoder_family.is_none() {
            return Err(SettingsError::Validation(
                "embedding models must declare an exact encoder_family".to_owned(),
            ));
        }
        Ok(())
    }

    /// Pure SHA-256 check used by catalog verification adapters.
    pub fn matches_bytes(&self, bytes: &[u8]) -> bool {
        let actual = format!("{:x}", Sha256::digest(bytes));
        actual == self.sha256
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn valid_spec() -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: "test-embedding".to_owned(),
            role: ModelRole::Embeddings,
            repository: "owner/models".to_owned(),
            revision: "a".repeat(40),
            remote_path: "embed/model-q8_0.gguf".to_owned(),
            local_filename: "model-q8_0.gguf".to_owned(),
            byte_size: 3,
            sha256: format!("{:x}", Sha256::digest(b"abc")),
            encoder_family: Some(EncoderFamily::new("campplus-test").unwrap()),
        }
    }

    #[test]
    fn artifact_spec_checks_digest_and_embedding_family() {
        let mut spec = valid_spec();
        assert!(spec.validate().is_ok());
        assert!(spec.matches_bytes(b"abc"));
        assert!(!spec.matches_bytes(b"abd"));
        spec.encoder_family = None;
        assert!(spec.validate().is_err());
        spec.role = ModelRole::SpeechToText;
        assert!(spec.validate().is_ok());
    }
}
