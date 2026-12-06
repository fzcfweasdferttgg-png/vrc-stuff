//! VAD download identity. Models are installed on demand, never bundled in the package.

use std::path::{Path, PathBuf};

use crate::artifact::ArtifactSpec;

pub const PURIPULY_VAD_MODEL_ID: &str = "silero-vad-v6.2";
pub const PURIPULY_VAD_VERSION: &str = "6.2";
pub const PURIPULY_VAD_REPOSITORY: &str = "handy-computer/silero-vad-v6.2-gguf";
pub const PURIPULY_VAD_REVISION: &str = "a9b2d61c20ae4ddf3644edb34969e8185a485448";
pub const PURIPULY_VAD_FILE: &str = "silero-vad-v6.2-F32.gguf";
pub const PURIPULY_VAD_BYTES: u64 = 1_241_056;
pub const PURIPULY_VAD_SHA256: &str =
    "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6";

pub fn installed_puripuly_path(models_dir: &Path) -> PathBuf {
    models_dir.join("vad").join(PURIPULY_VAD_FILE)
}

pub fn puripuly_download_url() -> String {
    format!(
        "https://huggingface.co/{PURIPULY_VAD_REPOSITORY}/resolve/{PURIPULY_VAD_REVISION}/{PURIPULY_VAD_FILE}"
    )
}

pub fn puripuly_artifact_spec() -> ArtifactSpec {
    ArtifactSpec {
        bytes: PURIPULY_VAD_BYTES,
        sha256: PURIPULY_VAD_SHA256.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_download_identity_matches_the_puripuly_catalog_and_hex_pin() {
        assert_eq!(puripuly_artifact_spec().bytes, 1_241_056);
        assert_eq!(
            puripuly_download_url(),
            "https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/resolve/a9b2d61c20ae4ddf3644edb34969e8185a485448/silero-vad-v6.2-F32.gguf"
        );
        assert_eq!(
            installed_puripuly_path(Path::new("var/models")),
            Path::new("var/models/vad/silero-vad-v6.2-F32.gguf")
        );
    }
}
