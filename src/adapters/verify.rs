//! Exact model artifact verification, adapted from `hex-vrc/src/artifact.rs`.
//!
//! Verification streams the file in bounded chunks, enforces the pinned byte
//! count before reading past it, checks for cooperative cancellation between
//! chunks, and compares the lowercase SHA-256 digest against the catalog spec.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::settings::ModelArtifactSpec;

const VERIFY_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Verification {
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug)]
pub enum VerifyError {
    Io(io::Error),
    Cancelled,
    Size { expected: u64, actual: u64 },
    Hash { expected: String, actual: String },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "could not read model artifact: {error}"),
            Self::Cancelled => write!(formatter, "model verification was cancelled"),
            Self::Size { expected, actual } => {
                write!(
                    formatter,
                    "model size mismatch: expected {expected}, got {actual}"
                )
            }
            Self::Hash { expected, actual } => write!(
                formatter,
                "model SHA-256 mismatch: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<io::Error> for VerifyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn verify_file(
    path: &Path,
    spec: &ModelArtifactSpec,
    cancelled: &dyn Fn() -> bool,
) -> Result<Verification, VerifyError> {
    verify_file_with_progress(path, spec, cancelled, &mut |_| {})
}

/// Verify exact size and SHA-256 while reporting cumulative hashed bytes.
pub fn verify_file_with_progress(
    path: &Path,
    spec: &ModelArtifactSpec,
    cancelled: &dyn Fn() -> bool,
    on_progress: &mut dyn FnMut(u64),
) -> Result<Verification, VerifyError> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = vec![0_u8; VERIFY_BUFFER_BYTES];
    loop {
        if cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = u64::try_from(read).map_err(|_| VerifyError::Size {
            expected: spec.byte_size,
            actual: u64::MAX,
        })?;
        bytes = bytes.checked_add(chunk).ok_or(VerifyError::Size {
            expected: spec.byte_size,
            actual: u64::MAX,
        })?;
        if bytes > spec.byte_size {
            return Err(VerifyError::Size {
                expected: spec.byte_size,
                actual: bytes,
            });
        }
        hash.update(&buffer[..read]);
        on_progress(bytes);
    }
    if bytes != spec.byte_size {
        return Err(VerifyError::Size {
            expected: spec.byte_size,
            actual: bytes,
        });
    }
    let actual = format!("{:x}", hash.finalize());
    if actual != spec.sha256 {
        return Err(VerifyError::Hash {
            expected: spec.sha256.clone(),
            actual,
        });
    }
    Ok(Verification {
        bytes,
        sha256: actual,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::ports::CancellationToken;
    use crate::settings::ModelRole;
    use tempfile::tempdir;

    fn spec_for(contents: &[u8]) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: "test-stt".to_owned(),
            role: ModelRole::SpeechToText,
            repository: "owner/models".to_owned(),
            revision: "a".repeat(40),
            remote_path: "model-q8_0.gguf".to_owned(),
            local_filename: "model-q8_0.gguf".to_owned(),
            byte_size: contents.len() as u64,
            sha256: format!("{:x}", Sha256::digest(contents)),
            encoder_family: None,
        }
    }

    #[test]
    fn valid_artifact_passes_and_same_size_edit_fails() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        std::fs::write(&path, b"weights").unwrap();
        let spec = spec_for(b"weights");
        let token = CancellationToken::new();
        let cancelled = || token.is_cancelled();
        verify_file(&path, &spec, &cancelled).unwrap();
        std::fs::write(&path, b"weightz").unwrap();
        assert!(matches!(
            verify_file(&path, &spec, &cancelled),
            Err(VerifyError::Hash { .. })
        ));
    }

    #[test]
    fn oversized_and_truncated_artifacts_report_size_mismatch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        std::fs::write(&path, b"weights-extra").unwrap();
        let spec = spec_for(b"weights");
        let never = || false;
        assert!(matches!(
            verify_file(&path, &spec, &never),
            Err(VerifyError::Size { .. })
        ));
        std::fs::write(&path, b"wei").unwrap();
        assert!(matches!(
            verify_file(&path, &spec, &never),
            Err(VerifyError::Size { .. })
        ));
    }

    #[test]
    fn cancellation_stops_verification_on_a_small_stack() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        std::fs::write(&path, b"weights").unwrap();
        let spec = spec_for(b"weights");
        let always = || true;
        assert!(matches!(
            verify_file(&path, &spec, &always),
            Err(VerifyError::Cancelled)
        ));
        let never = || false;
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                verify_file(&path, &spec, &never).unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
