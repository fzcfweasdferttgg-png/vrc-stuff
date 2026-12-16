//! Exact verified identity of the NVIDIA Nemotron-3-Diarization (Streaming
//! Sortformer v3) `Q8_0` GGUF on the project's Hugging Face and `ModelScope`
//! mirrors. The model is never bundled; preparation into `var/models` is an
//! explicit user action through [`crate::ports::ModelCatalogPort`].

use crate::settings::{ModelArtifactSpec, ModelRole, ModelSourceHost};

pub const NEMOTRON_3_DIARIZATION_ID: &str = "nemotron-3-diarization-q8_0";
pub const NEMOTRON_3_DIARIZATION_Q8_0_FILE: &str = "Nemotron-3-Diarization.q8_0.gguf";
pub const NEMOTRON_3_DIARIZATION_Q8_0_BYTES: u64 = 107_012_128;
pub const NEMOTRON_3_DIARIZATION_Q8_0_SHA256: &str =
    "08456d9e22cd9a323c0364d98375f3746d6e68507ebb705cd46438c534c7a3a1";

const NEMOTRON_HF_REPOSITORY: &str = "fzcfweasdferttgg/speech-models";
const NEMOTRON_HF_REVISION: &str = "acee225e2109327015e4a418bb9ce371a0c9647c";
const NEMOTRON_MODELSCOPE_REPOSITORY: &str = "fzcfweasdferttggpng/speech-models";
const NEMOTRON_MODELSCOPE_REVISION: &str = "1d64ce142a05e1a8046ef9e155cdad28cd4ccf99";
const NEMOTRON_REMOTE_PATH: &str = "vad/sortformer/Nemotron-3-Diarization.q8_0.gguf";

/// Verified `Q8_0` diarization artifact pinned to the selected mirror host.
/// Both mirrors carry byte-identical weights with the exact same size and
/// SHA-256; OpenMDW-1.1 license terms apply to the upstream checkpoint.
pub fn nemotron_3_diarization_q8_0(host: ModelSourceHost) -> ModelArtifactSpec {
    let (repository, revision) = match host {
        ModelSourceHost::HuggingFace => (NEMOTRON_HF_REPOSITORY, NEMOTRON_HF_REVISION),
        ModelSourceHost::ModelScope => {
            (NEMOTRON_MODELSCOPE_REPOSITORY, NEMOTRON_MODELSCOPE_REVISION)
        }
    };
    ModelArtifactSpec {
        id: NEMOTRON_3_DIARIZATION_ID.to_owned(),
        role: ModelRole::Diarization,
        repository: repository.to_owned(),
        revision: revision.to_owned(),
        remote_path: NEMOTRON_REMOTE_PATH.to_owned(),
        local_filename: NEMOTRON_3_DIARIZATION_Q8_0_FILE.to_owned(),
        byte_size: NEMOTRON_3_DIARIZATION_Q8_0_BYTES,
        sha256: NEMOTRON_3_DIARIZATION_Q8_0_SHA256.to_owned(),
        encoder_family: None,
    }
}

/// Returns `true` when `spec` is the exact verified Nemotron `Q8_0` artifact
/// (matching id, role, byte count, and SHA-256 regardless of mirror host).
pub fn is_verified_nemotron_q8_0(spec: &ModelArtifactSpec) -> bool {
    spec.role == ModelRole::Diarization
        && spec.id == NEMOTRON_3_DIARIZATION_ID
        && spec.byte_size == NEMOTRON_3_DIARIZATION_Q8_0_BYTES
        && spec
            .sha256
            .eq_ignore_ascii_case(NEMOTRON_3_DIARIZATION_Q8_0_SHA256)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::adapters::models::ModelCatalog;

    #[test]
    fn nemotron_spec_is_valid_and_pinned_on_both_mirrors() {
        for host in [ModelSourceHost::HuggingFace, ModelSourceHost::ModelScope] {
            let spec = nemotron_3_diarization_q8_0(host);
            assert!(spec.validate().is_ok());
            assert!(is_verified_nemotron_q8_0(&spec));
            assert_eq!(spec.byte_size, 107_012_128);
            assert_eq!(
                spec.sha256,
                "08456d9e22cd9a323c0364d98375f3746d6e68507ebb705cd46438c534c7a3a1"
            );
        }
        let hf = ModelCatalog::download_url(
            &nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace),
            ModelSourceHost::HuggingFace,
        );
        assert_eq!(
            hf,
            "https://huggingface.co/fzcfweasdferttgg/speech-models/resolve/acee225e2109327015e4a418bb9ce371a0c9647c/vad/sortformer/Nemotron-3-Diarization.q8_0.gguf"
        );
        let ms = ModelCatalog::download_url(
            &nemotron_3_diarization_q8_0(ModelSourceHost::ModelScope),
            ModelSourceHost::ModelScope,
        );
        assert_eq!(
            ms,
            "https://modelscope.cn/models/fzcfweasdferttggpng/speech-models/resolve/1d64ce142a05e1a8046ef9e155cdad28cd4ccf99/vad/sortformer/Nemotron-3-Diarization.q8_0.gguf"
        );
    }

    #[test]
    fn altered_digest_or_role_is_not_accepted_as_verified() {
        let mut spec = nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace);
        spec.sha256 = "0".repeat(64);
        assert!(!is_verified_nemotron_q8_0(&spec));
        let mut wrong_role = nemotron_3_diarization_q8_0(ModelSourceHost::ModelScope);
        wrong_role.role = ModelRole::SpeechToText;
        assert!(!is_verified_nemotron_q8_0(&wrong_role));
    }
}
