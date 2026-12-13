//! Exact model artifact verification, following Hex's size + SHA-256 contract.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactSpec {
    pub bytes: u64,
    pub sha256: String,
}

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
            Self::Hash { expected, actual } => {
                write!(
                    formatter,
                    "model SHA-256 mismatch: expected {expected}, got {actual}"
                )
            }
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
    expected: &ArtifactSpec,
    cancelled: &AtomicBool,
) -> Result<Verification, VerifyError> {
    verify_file_with_progress(path, expected, cancelled, &mut |_| {})
}

/// Verify exact size and SHA-256 while reporting cumulative hashed bytes so
/// callers can surface (and coalesce) verification progress.
pub fn verify_file_with_progress(
    path: &Path,
    expected: &ArtifactSpec,
    cancelled: &AtomicBool,
    on_progress: &mut dyn FnMut(u64),
) -> Result<Verification, VerifyError> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(VerifyError::Cancelled);
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes = bytes.checked_add(read as u64).ok_or(VerifyError::Size {
            expected: expected.bytes,
            actual: u64::MAX,
        })?;
        if bytes > expected.bytes {
            return Err(VerifyError::Size {
                expected: expected.bytes,
                actual: bytes,
            });
        }
        hash.update(&buffer[..read]);
        on_progress(bytes);
    }
    if bytes != expected.bytes {
        return Err(VerifyError::Size {
            expected: expected.bytes,
            actual: bytes,
        });
    }
    let actual = format!("{:x}", hash.finalize());
    if !actual.eq_ignore_ascii_case(&expected.sha256) {
        return Err(VerifyError::Hash {
            expected: expected.sha256.clone(),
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
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::path::PathBuf;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-artifact-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn valid_artifact_passes_and_same_size_edit_fails() {
        let directory = TestDirectory::new("valid");
        let path = directory.path().join("model.gguf");
        std::fs::write(&path, b"weights").unwrap();
        let expected = ArtifactSpec {
            bytes: 7,
            sha256: format!("{:x}", Sha256::digest(b"weights")),
        };
        verify_file(&path, &expected, &AtomicBool::new(false)).unwrap();
        std::fs::write(&path, b"weightz").unwrap();
        assert!(matches!(
            verify_file(&path, &expected, &AtomicBool::new(false)),
            Err(VerifyError::Hash { .. })
        ));
    }

    #[test]
    fn cancellation_stops_verification() {
        let directory = TestDirectory::new("cancelled");
        let path = directory.path().join("model.gguf");
        std::fs::write(&path, b"weights").unwrap();
        let expected = ArtifactSpec {
            bytes: 7,
            sha256: String::new(),
        };
        assert!(matches!(
            verify_file(&path, &expected, &AtomicBool::new(true)),
            Err(VerifyError::Cancelled)
        ));
    }

    #[test]
    fn verification_does_not_consume_the_callers_stack() {
        let directory = TestDirectory::new("small-stack");
        let path = directory.path().join("model.gguf");
        std::fs::write(&path, b"weights").unwrap();
        let expected = ArtifactSpec {
            bytes: 7,
            sha256: format!("{:x}", Sha256::digest(b"weights")),
        };
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                verify_file(&path, &expected, &AtomicBool::new(false)).unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
