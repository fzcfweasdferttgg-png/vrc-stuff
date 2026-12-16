//! Exact ECAPA-TDNN artifact identity and explicit on-demand HF/ModelScope
//! preparation into `var/models`. Download streaming, staging, and SHA-256
//! verification are delegated to the shared `adapters::models` and
//! `adapters::verify` helpers. No model is bundled and no network access
//! happens outside an explicit `prepare` call.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::models::{ModelCatalog, ModelDownloader};
use crate::adapters::verify::{VerifyError, verify_file as verify_shared_file};
use crate::domain::EncoderFamily;
use crate::ports::{
    CancellationToken, ModelArtifactStatus, ModelCatalogPort, ModelInstallState, PortError,
};
use crate::settings::{ModelArtifactSpec, ModelRole, ModelSourceHost};

pub const ECAPA_ARTIFACT_ID: &str = "ecapa-tdnn-voxceleb";
pub const ECAPA_REPOSITORY: &str = "mudler/voice-detect-gguf";
pub const ECAPA_HF_REVISION: &str = "a45a8e5ef6b267eb903bc5b95efa1c5257fa005b";
pub const ECAPA_MODELSCOPE_REVISION: &str = "d13d04c074ce872e5945a0e818bd855923aa7e72";
pub const ECAPA_REMOTE_PATH: &str = "ecapa-tdnn-voxceleb.gguf";
pub const ECAPA_LOCAL_FILENAME: &str = "ecapa-tdnn-voxceleb.gguf";
pub const ECAPA_BYTE_SIZE: u64 = 64_369_440;
pub const ECAPA_SHA256: &str = "68046a1fdfb7843f460962db4739fbd381cc5c3ab93d1505e75e2f4c0dc19b8f";
pub const ECAPA_ENCODER_FAMILY: &str =
    "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192";

/// Verified ECAPA-TDNN GGUF mapping for the requested mirror. The artifact
/// bytes and SHA-256 are identical across both hosts; each host pins its own
/// immutable 40-character commit revision.
pub fn ecapa_tdnn_spec(host: ModelSourceHost) -> Result<ModelArtifactSpec, PortError> {
    let revision = match host {
        ModelSourceHost::HuggingFace => ECAPA_HF_REVISION,
        ModelSourceHost::ModelScope => ECAPA_MODELSCOPE_REVISION,
    };
    let family = EncoderFamily::new(ECAPA_ENCODER_FAMILY)
        .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
    let spec = ModelArtifactSpec {
        id: ECAPA_ARTIFACT_ID.to_owned(),
        role: ModelRole::Embeddings,
        repository: ECAPA_REPOSITORY.to_owned(),
        revision: revision.to_owned(),
        remote_path: ECAPA_REMOTE_PATH.to_owned(),
        local_filename: ECAPA_LOCAL_FILENAME.to_owned(),
        byte_size: ECAPA_BYTE_SIZE,
        sha256: ECAPA_SHA256.to_owned(),
        encoder_family: Some(family),
    };
    spec.validate()
        .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
    Ok(spec)
}

/// Builds the immutable HTTPS download URL for a validated artifact spec.
pub fn download_url(spec: &ModelArtifactSpec, host: ModelSourceHost) -> Result<String, PortError> {
    spec.validate()
        .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
    Ok(ModelCatalog::download_url(spec, host))
}

/// Exact size + SHA-256 check via the shared streaming verifier.
pub fn verify_file(path: &Path, spec: &ModelArtifactSpec) -> Result<ModelInstallState, PortError> {
    verify_file_cancellable(path, spec, &CancellationToken::new())
}

/// Cancellable variant used by explicit catalog verification.
pub fn verify_file_cancellable(
    path: &Path,
    spec: &ModelArtifactSpec,
    cancellation: &CancellationToken,
) -> Result<ModelInstallState, PortError> {
    spec.validate()
        .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
    if !path.is_file() {
        return Ok(ModelInstallState::Missing);
    }
    match verify_shared_file(path, spec, &|| cancellation.is_cancelled()) {
        Ok(_) => Ok(ModelInstallState::Ready),
        Err(VerifyError::Cancelled) => Err(PortError::Cancelled),
        Err(VerifyError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(ModelInstallState::Missing)
        }
        Err(error) => Ok(ModelInstallState::Corrupt {
            reason: error.to_string(),
        }),
    }
}

/// Explicit, hash-verified ECAPA catalog backed by the shared [`ModelCatalog`].
pub struct EcapaModelCatalog {
    inner: ModelCatalog,
}

impl EcapaModelCatalog {
    pub fn new(models_dir: PathBuf) -> Result<Self, PortError> {
        Ok(Self {
            inner: ModelCatalog::new(
                models_dir,
                vec![ecapa_tdnn_spec(ModelSourceHost::HuggingFace)?],
            ),
        })
    }

    /// Deterministic offline seam for tests and local model import.
    pub fn with_downloader(
        models_dir: PathBuf,
        downloader: Arc<dyn ModelDownloader>,
    ) -> Result<Self, PortError> {
        Ok(Self {
            inner: ModelCatalog::with_downloader(
                models_dir,
                vec![ecapa_tdnn_spec(ModelSourceHost::HuggingFace)?],
                downloader,
            ),
        })
    }

    pub fn local_path(&self, spec: &ModelArtifactSpec) -> Result<PathBuf, PortError> {
        self.inner.local_path(spec)
    }
}

impl ModelCatalogPort for EcapaModelCatalog {
    fn list(&self) -> Result<Vec<ModelArtifactStatus>, PortError> {
        self.inner.list()
    }

    fn verify(&self, spec: &ModelArtifactSpec) -> Result<ModelArtifactStatus, PortError> {
        self.inner.verify(spec)
    }

    fn prepare(
        &self,
        spec: &ModelArtifactSpec,
        host: ModelSourceHost,
        cancellation: CancellationToken,
    ) -> Result<ModelArtifactStatus, PortError> {
        // Resolve the verified per-host mirror revision even when the caller
        // configured the Hugging Face spec and selected ModelScope (or vice
        // versa), while keeping the shared ModelCatalog mirror table generic.
        let effective = if spec.id == ECAPA_ARTIFACT_ID && spec.sha256 == ECAPA_SHA256 {
            let mut mirror = ecapa_tdnn_spec(host)?;
            mirror.local_filename.clone_from(&spec.local_filename);
            mirror
        } else {
            spec.clone()
        };
        self.inner.prepare(&effective, host, cancellation)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn ecapa_specs_pin_exact_artifact_on_both_hosts() {
        let hf = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
        let ms = ecapa_tdnn_spec(ModelSourceHost::ModelScope).unwrap();
        assert_eq!(hf.byte_size, 64_369_440);
        assert_eq!(hf.sha256, ECAPA_SHA256);
        assert_eq!(hf.sha256, ms.sha256);
        assert_ne!(hf.revision, ms.revision);
        assert!(hf.revision.len() == 40 && ms.revision.len() == 40);
        let url = download_url(&hf, ModelSourceHost::HuggingFace).unwrap();
        assert_eq!(
            url,
            format!(
                "https://huggingface.co/mudler/voice-detect-gguf/resolve/{ECAPA_HF_REVISION}/ecapa-tdnn-voxceleb.gguf"
            )
        );
        let ms_url = download_url(&ms, ModelSourceHost::ModelScope).unwrap();
        assert_eq!(
            ms_url,
            format!(
                "https://modelscope.cn/models/mudler/voice-detect-gguf/resolve/{ECAPA_MODELSCOPE_REVISION}/ecapa-tdnn-voxceleb.gguf"
            )
        );
    }

    #[test]
    fn verify_file_checks_size_and_digest() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sample.gguf");
        assert_eq!(
            verify_file(
                &path,
                &ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap()
            )
            .unwrap(),
            ModelInstallState::Missing
        );
        fs::write(&path, b"tiny").unwrap();
        let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
        assert!(matches!(
            verify_file(&path, &spec).unwrap(),
            ModelInstallState::Corrupt { .. }
        ));
    }

    struct VerifiedFakeDownloader;

    impl ModelDownloader for VerifiedFakeDownloader {
        fn download(
            &self,
            url: &str,
            spec: &ModelArtifactSpec,
            destination: &Path,
            cancelled: &dyn Fn() -> bool,
        ) -> Result<(), PortError> {
            assert!(url.contains(spec.revision.as_str()));
            if cancelled() {
                return Err(PortError::Cancelled);
            }
            let mut bytes = vec![0_u8; 1024];
            bytes[0] = 0x47;
            fs::write(destination, &bytes)?;
            Ok(())
        }
    }

    #[test]
    fn catalog_delegates_prepare_and_selects_modelscope_mirror() {
        use sha2::{Digest, Sha256};

        let dir = tempdir().unwrap();
        let catalog = EcapaModelCatalog::with_downloader(
            dir.path().to_path_buf(),
            Arc::new(VerifiedFakeDownloader),
        )
        .unwrap();

        let mut bytes = vec![0_u8; 1024];
        bytes[0] = 0x47;
        let small = ModelArtifactSpec {
            id: "small-embedding".to_owned(),
            role: ModelRole::Embeddings,
            repository: "owner/models".to_owned(),
            revision: "b".repeat(40),
            remote_path: "small.gguf".to_owned(),
            local_filename: "small.gguf".to_owned(),
            byte_size: 1024,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            encoder_family: Some(EncoderFamily::new(ECAPA_ENCODER_FAMILY).unwrap()),
        };
        assert_eq!(
            catalog.verify(&small).unwrap().state,
            ModelInstallState::Missing
        );
        let ready = catalog
            .prepare(
                &small,
                ModelSourceHost::HuggingFace,
                CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(ready.state, ModelInstallState::Ready);
        assert_eq!(
            catalog.verify(&small).unwrap().state,
            ModelInstallState::Ready
        );

        let hf = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
        assert_eq!(
            catalog.verify(&hf).unwrap().state,
            ModelInstallState::Missing
        );
        assert!(
            catalog
                .prepare(&hf, ModelSourceHost::ModelScope, CancellationToken::new())
                .is_err()
        );
        // The fake writes directly without staging, so the rejected bytes
        // remain visible as Corrupt (UreqModelDownloader stages + verifies).
        assert!(matches!(
            catalog.verify(&hf).unwrap().state,
            ModelInstallState::Corrupt { .. }
        ));
    }
}
