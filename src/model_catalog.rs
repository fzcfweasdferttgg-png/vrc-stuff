//! Data-driven explicit model catalog and preparation composition.
//!
//! Every built-in definition carries its stable string id, display name,
//! assignable capability, shortlist tier, inference provider, and upstream
//! architecture. Runtime code resolves provider and capability from these
//! typed records rather than filename prefixes or per-model match arms.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::artifact::{ArtifactSpec, Verification, verify_file};
use crate::model_download::{
    DownloadError, DownloadProgress, ModelProvider, ModelSource, download_pinned_with_progress,
};
use crate::vad;

/// Upstream Hugging Face repository and immutable revision hosting all twelve
/// causal vad.cpp VAD GGUFs (three FireRed Stream-VAD + nine Silero
/// conversions). Non-streaming FireRed, smart-turn, and Nemotron diarization
/// GGUFs are deliberately excluded from the assignable catalog.
pub const VAD_CPP_REPOSITORY: &str = "fzcfweasdferttgg/speech-models";
pub const VAD_CPP_REVISION: &str = "73d9824a9db43bbd43504aa0f0b0977ef57b830e";
/// ModelScope mirror hosting byte-identical copies of all 14 built-ins.
pub const MODELSCOPE_SPEECH_MODELS_REPOSITORY: &str = "fzcfweasdferttggpng/speech-models";
pub const MODELSCOPE_SPEECH_MODELS_REVISION: &str = "1d64ce142a05e1a8046ef9e155cdad28cd4ccf99";

/// The inference runtime that executes one catalog artifact.
///
/// Provider identity is explicit catalog metadata, never inferred from a
/// filename prefix: the runtime resolves it from the built-in definition or
/// the persisted imported record before choosing an engine adapter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InferenceProvider {
    /// In-process transcribe.cpp runtime (CPU/Vulkan). The only ASR provider
    /// and the default VAD provider (Silero VAD 6.2).
    #[default]
    TranscribeCpp,
    /// Out-of-process `hex-vrc-vad-helper` around vad.cpp (CPU/Vulkan) for
    /// causal, single-output speech VAD GGUFs (Silero / FireRed Stream-VAD).
    VadCpp,
}

impl InferenceProvider {
    /// Short technical label for diagnostics and catalog snapshots.
    pub const fn label(self) -> &'static str {
        match self {
            Self::TranscribeCpp => "transcribe.cpp",
            Self::VadCpp => "vad.cpp",
        }
    }
}

/// The pipeline role of one assignable catalog model.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    /// Speech recognition (Whisper large-v3-turbo).
    Asr,
    /// Causal streaming voice activity detection.
    Vad,
}

impl ModelRole {
    /// The catalog id used when a channel has no explicit selection (`None`).
    pub const fn default_model(self) -> &'static str {
        match self {
            Self::Asr => "whisper-large-v3-turbo",
            Self::Vad => vad::PURIPULY_VAD_MODEL_ID,
        }
    }

    /// Technical acronym used in labels and diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Asr => "ASR",
            Self::Vad => "VAD",
        }
    }

    /// Portable directory name under `var/models` for this role.
    pub const fn role_directory(self) -> &'static str {
        match self {
            Self::Asr => "asr",
            Self::Vad => "vad",
        }
    }

    pub(crate) fn article_noun(self) -> &'static str {
        match self {
            Self::Asr => "an ASR",
            Self::Vad => "a VAD",
        }
    }
}

/// Typed catalog capability. Only capabilities with an `assignable_role()`
/// may be offered in Settings; future catalog-only capabilities (for example
/// turn-end or diarization) remain unassignable until a pipeline supports them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelCapability {
    /// Speech recognition.
    #[default]
    Asr,
    /// Causal, single-output streaming speech probability VAD.
    VadStream,
}

impl ModelCapability {
    /// The Settings-assignable role for this capability, or `None` when the
    /// capability is catalog-only.
    pub const fn assignable_role(self) -> Option<ModelRole> {
        match self {
            Self::Asr => Some(ModelRole::Asr),
            Self::VadStream => Some(ModelRole::Vad),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Asr => "ASR",
            Self::VadStream => "Streaming VAD",
        }
    }
}

impl From<ModelRole> for ModelCapability {
    fn from(role: ModelRole) -> Self {
        match role {
            ModelRole::Asr => Self::Asr,
            ModelRole::Vad => Self::VadStream,
        }
    }
}

/// Whether a built-in belongs to the default shortlist or the extended list
/// of additional quantization/version choices.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelTier {
    /// Default shortlist: Whisper large-v3-turbo, transcribe.cpp Silero VAD
    /// 6.2, and vad.cpp FireRed Stream-VAD Q8_0.
    #[default]
    Default,
    /// Additional verified causal VAD quantizations and older Silero versions.
    Extended,
}

impl ModelTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Extended => "Extended",
        }
    }
}

/// One provider's pinned mapping for a built-in model. Each host pins its own
/// repository, full commit revision, and optional repository-relative path
/// (defaulting to the installed basename).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelSourceMapping {
    pub repository: &'static str,
    pub revision: &'static str,
    pub remote_path: Option<&'static str>,
}

impl ModelSourceMapping {
    pub fn source(&self, provider: ModelProvider, filename: &str) -> Result<ModelSource, String> {
        let source = match self.remote_path {
            Some(remote_path) => ModelSource::new_repository_path(
                provider,
                self.repository,
                self.revision,
                remote_path,
            ),
            None => ModelSource::new(provider, self.repository, self.revision, filename),
        };
        source.map_err(|error| error.to_string())
    }
}

/// One data-driven built-in model definition. `id` and `filename` are stable
/// catalog/install identities; each download host carries its own pinned
/// mapping while guaranteeing identical bytes and SHA-256.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelDefinition {
    pub id: &'static str,
    pub display_name: &'static str,
    pub role: ModelRole,
    pub capability: ModelCapability,
    pub tier: ModelTier,
    pub provider: InferenceProvider,
    pub architecture: &'static str,
    pub huggingface: ModelSourceMapping,
    pub modelscope: ModelSourceMapping,
    /// Local basename installed directly under `var/models/<role>/`.
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

pub const WHISPER_LARGE_V3_TURBO: ModelDefinition = ModelDefinition {
    id: "whisper-large-v3-turbo",
    display_name: "Whisper large-v3-turbo",
    role: ModelRole::Asr,
    capability: ModelCapability::Asr,
    tier: ModelTier::Default,
    provider: InferenceProvider::TranscribeCpp,
    architecture: "whisper",
    huggingface: ModelSourceMapping {
        repository: "handy-computer/whisper-large-v3-turbo-gguf",
        revision: "d222c9f621c1128299248f2ded4d8a1820519780",
        remote_path: None,
    },
    modelscope: ModelSourceMapping {
        repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
        revision: MODELSCOPE_SPEECH_MODELS_REVISION,
        remote_path: Some(
            "whisper/whisper-large-v3-turbo/gguf/Q8_0/whisper-large-v3-turbo-Q8_0.gguf",
        ),
    },
    filename: "whisper-large-v3-turbo-Q8_0.gguf",
    bytes: 886_381_824,
    sha256: "d5e65f2b0828802ae2c231673d31982cebe3a778c95d9494a9f3efee6bd17448",
};

pub const SILERO_VAD_62: ModelDefinition = ModelDefinition {
    id: vad::PURIPULY_VAD_MODEL_ID,
    display_name: "Silero VAD 6.2",
    role: ModelRole::Vad,
    capability: ModelCapability::VadStream,
    tier: ModelTier::Default,
    provider: InferenceProvider::TranscribeCpp,
    architecture: "silero",
    huggingface: ModelSourceMapping {
        repository: vad::PURIPULY_VAD_REPOSITORY,
        revision: vad::PURIPULY_VAD_REVISION,
        remote_path: None,
    },
    modelscope: ModelSourceMapping {
        repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
        revision: MODELSCOPE_SPEECH_MODELS_REVISION,
        remote_path: Some("silero_vad/silero-vad-v6.2/gguf/F32/silero-vad-v6.2-F32.gguf"),
    },
    filename: vad::PURIPULY_VAD_FILE,
    bytes: vad::PURIPULY_VAD_BYTES,
    sha256: vad::PURIPULY_VAD_SHA256,
};

/// All twelve verified causal vad.cpp VAD definitions (3 FireRed Stream-VAD +
/// 9 Silero conversions), generated and checked against the generation-2
/// publication manifest. Every entry runs on CPU or Vulkan through the
/// optional `hex-vrc-vad-helper`.
pub const VAD_CPP_DEFINITIONS: [ModelDefinition; 12] = [
    ModelDefinition {
        id: "firered-stream-vad-q8_0",
        display_name: "FireRed Stream-VAD Q8_0 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Default,
        provider: InferenceProvider::VadCpp,
        architecture: "firered",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-q8_0.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-q8_0.gguf"),
        },
        filename: "firered-stream-vad-q8_0.gguf",
        bytes: 733_408,
        sha256: "b0ae799741bd778e0e99e3487d2ac92722eafb86478902f09c4ff1f50aa98e96",
    },
    ModelDefinition {
        id: "silero-v6.2-q8_0",
        display_name: "Silero VAD 6.2 Q8_0 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-q8_0.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-q8_0.gguf"),
        },
        filename: "silero-v6.2-q8_0.gguf",
        bytes: 477_792,
        sha256: "4e8cf88b59e7ad18080537485d69ae37f8ab924417ba75039fbf6372c4163700",
    },
    ModelDefinition {
        id: "silero-v6.2-f16",
        display_name: "Silero VAD 6.2 F16 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-f16.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-f16.gguf"),
        },
        filename: "silero-v6.2-f16.gguf",
        bytes: 621_184,
        sha256: "9eb4e5af58826490b6f1f6c43f3ef27ca7cb1fb5300712a354a6f874f6053a4c",
    },
    ModelDefinition {
        id: "silero-v6.2-f32",
        display_name: "Silero VAD 6.2 F32 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-f32.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.2-f32.gguf"),
        },
        filename: "silero-v6.2-f32.gguf",
        bytes: 1_237_632,
        sha256: "27174279edffae3d2e2c0e60913513adec415f2a22e057aa47fc4e64d1c890c5",
    },
    ModelDefinition {
        id: "silero-v6.0-q8_0",
        display_name: "Silero VAD 6.0 Q8_0 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-q8_0.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-q8_0.gguf"),
        },
        filename: "silero-v6.0-q8_0.gguf",
        bytes: 477_792,
        sha256: "382fbbd77a345bca6005ace494e03b6f8d28f279090208e2c96815150b6bbc4d",
    },
    ModelDefinition {
        id: "silero-v6.0-f16",
        display_name: "Silero VAD 6.0 F16 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-f16.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-f16.gguf"),
        },
        filename: "silero-v6.0-f16.gguf",
        bytes: 621_184,
        sha256: "113d8f52d53b9e29e6d579331baa86d57c9d8d22eae4e1437064f411d42055d0",
    },
    ModelDefinition {
        id: "silero-v6.0-f32",
        display_name: "Silero VAD 6.0 F32 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-f32.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v6.0-f32.gguf"),
        },
        filename: "silero-v6.0-f32.gguf",
        bytes: 1_237_632,
        sha256: "6ed76dcfaa726b9c29181aa1a1894973d2518366c88fc55835131540dda67f34",
    },
    ModelDefinition {
        id: "silero-v5.1.2-q8_0",
        display_name: "Silero VAD 5.1.2 Q8_0 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-q8_0.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-q8_0.gguf"),
        },
        filename: "silero-v5.1.2-q8_0.gguf",
        bytes: 477_792,
        sha256: "6dfb52bab4596be49b80eb4bc27db01d079f5e77bea97c248debc227ed9cb5d4",
    },
    ModelDefinition {
        id: "silero-v5.1.2-f16",
        display_name: "Silero VAD 5.1.2 F16 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-f16.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-f16.gguf"),
        },
        filename: "silero-v5.1.2-f16.gguf",
        bytes: 621_184,
        sha256: "06b77db93527a07a12e584054f2815ace50d75ed3ee6c38721c7aca69a5cefed",
    },
    ModelDefinition {
        id: "silero-v5.1.2-f32",
        display_name: "Silero VAD 5.1.2 F32 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "silero",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-f32.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/silero/silero-v5.1.2-f32.gguf"),
        },
        filename: "silero-v5.1.2-f32.gguf",
        bytes: 1_237_632,
        sha256: "67c45755f2856f049f2a848da871bd55c8afd786796f2292acc81ef979e3fe91",
    },
    ModelDefinition {
        id: "firered-stream-vad-f16",
        display_name: "FireRed Stream-VAD F16 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "firered",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-f16.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-f16.gguf"),
        },
        filename: "firered-stream-vad-f16.gguf",
        bytes: 1_143_168,
        sha256: "bc3f6c5f45ba76c034af3ed62f30cf025ae730bf3fdf97548c756f902fb6f30e",
    },
    ModelDefinition {
        id: "firered-stream-vad-f32",
        display_name: "FireRed Stream-VAD F32 (vad.cpp)",
        role: ModelRole::Vad,
        capability: ModelCapability::VadStream,
        tier: ModelTier::Extended,
        provider: InferenceProvider::VadCpp,
        architecture: "firered",
        huggingface: ModelSourceMapping {
            repository: VAD_CPP_REPOSITORY,
            revision: VAD_CPP_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-f32.gguf"),
        },
        modelscope: ModelSourceMapping {
            repository: MODELSCOPE_SPEECH_MODELS_REPOSITORY,
            revision: MODELSCOPE_SPEECH_MODELS_REVISION,
            remote_path: Some("vad/firered/firered-stream-vad-f32.gguf"),
        },
        filename: "firered-stream-vad-f32.gguf",
        bytes: 2_274_176,
        sha256: "cd24c39dd974e0bc003e025d7dbbab1462287c482cf70a764fe40de1315c0937",
    },
];

/// Default shortlist entry: causal FireRed Stream-VAD Q8_0 for vad.cpp.
pub const FIRERED_STREAM_VAD_Q8_0: ModelDefinition = VAD_CPP_DEFINITIONS[0];
/// Extended shortlist entry: compact causal Silero VAD 6.2 Q8_0 for vad.cpp.
pub const SILERO_VAD_V6_2_Q8_0: ModelDefinition = VAD_CPP_DEFINITIONS[1];

/// Every built-in catalog definition, in catalog-window display order: the
/// three default-shortlist entries first, then the eleven extended entries.
pub const DEFINITIONS: &[ModelDefinition] = &[
    WHISPER_LARGE_V3_TURBO,
    SILERO_VAD_62,
    VAD_CPP_DEFINITIONS[0],
    VAD_CPP_DEFINITIONS[1],
    VAD_CPP_DEFINITIONS[2],
    VAD_CPP_DEFINITIONS[3],
    VAD_CPP_DEFINITIONS[4],
    VAD_CPP_DEFINITIONS[5],
    VAD_CPP_DEFINITIONS[6],
    VAD_CPP_DEFINITIONS[7],
    VAD_CPP_DEFINITIONS[8],
    VAD_CPP_DEFINITIONS[9],
    VAD_CPP_DEFINITIONS[10],
    VAD_CPP_DEFINITIONS[11],
];

impl ModelDefinition {
    pub fn by_id(id: &str) -> Option<&'static Self> {
        DEFINITIONS.iter().find(|definition| definition.id == id)
    }

    /// Display name for a built-in id, falling back to the raw id for unknown
    /// or imported entries.
    pub fn display_name_for(id: &str) -> &str {
        Self::by_id(id).map_or(id, |definition| definition.display_name)
    }

    /// The pinned default definition for `role`.
    pub const fn default_for(role: ModelRole) -> &'static Self {
        match role {
            ModelRole::Asr => &WHISPER_LARGE_V3_TURBO,
            ModelRole::Vad => &SILERO_VAD_62,
        }
    }

    /// Resolve a catalog id for `role`, rejecting unknown or wrong-role ids.
    pub fn for_role(id: &str, role: ModelRole) -> Result<&'static Self, String> {
        let definition = Self::by_id(id).ok_or_else(|| format!("unknown model: {id}"))?;
        if definition.capability.assignable_role() != Some(role) {
            return Err(format!("{id} is not {} model", role.article_noun()));
        }
        Ok(definition)
    }

    pub fn role_directory(&self) -> &'static str {
        self.role.role_directory()
    }

    pub fn installed_path(&self, models_dir: &Path) -> PathBuf {
        models_dir.join(self.role_directory()).join(self.filename)
    }

    pub fn spec(&self) -> ArtifactSpec {
        ArtifactSpec {
            bytes: self.bytes,
            sha256: self.sha256.into(),
        }
    }

    pub fn source(&self, provider: ModelProvider) -> Result<ModelSource, String> {
        let mapping = match provider {
            ModelProvider::HuggingFace => &self.huggingface,
            ModelProvider::ModelScope => &self.modelscope,
        };
        mapping.source(provider, self.filename)
    }
}

/// One catalog artifact resolved for loading: on-disk path, expected byte/hash
/// identity, and the explicit inference provider that must execute it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedModel {
    pub path: PathBuf,
    pub spec: ArtifactSpec,
    pub provider: InferenceProvider,
}

/// Resolve a built-in or imported catalog id to its installed path, exact
/// expected identity, and validated inference provider for `role`.
pub fn resolve_model(
    catalog: Option<&crate::model_import::CatalogStore>,
    models_dir: &Path,
    id: &str,
    role: ModelRole,
) -> Result<ResolvedModel, String> {
    if let Some(definition) = ModelDefinition::by_id(id) {
        return Ok(ResolvedModel {
            path: ModelDefinition::for_role(id, role)?.installed_path(models_dir),
            spec: definition.spec(),
            provider: definition.provider,
        });
    }
    if let Some(catalog) = catalog {
        let record = catalog.for_role(id, role)?;
        return Ok(ResolvedModel {
            path: record.installed_path(models_dir),
            spec: record.spec(),
            provider: record.provider,
        });
    }
    Err(format!("unknown model: {id}"))
}

/// Resolve a built-in or imported catalog id to its installed path and exact
/// expected identity for `role`. Built-ins keep their static definitions;
/// imported ids resolve through the injected shared catalog only.
pub fn resolve_artifact(
    catalog: Option<&crate::model_import::CatalogStore>,
    models_dir: &Path,
    id: &str,
    role: ModelRole,
) -> Result<(PathBuf, ArtifactSpec), String> {
    resolve_model(catalog, models_dir, id, role).map(|resolved| (resolved.path, resolved.spec))
}

/// Exact byte progress for one active model preparation. While `verifying`
/// is false, `completed_bytes` counts downloaded stream bytes; while true, it
/// counts hashed bytes of the staged download.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelProgress {
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub verifying: bool,
}

impl ModelProgress {
    pub fn percent(&self) -> u8 {
        if self.total_bytes == 0 {
            return 0;
        }
        let scaled = u128::from(self.completed_bytes.min(self.total_bytes)) * 100
            / u128::from(self.total_bytes);
        u8::try_from(scaled).unwrap_or(100)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreparationAction {
    AlreadyVerified,
    Downloaded,
}

#[derive(Debug)]
pub struct Preparation {
    pub path: PathBuf,
    pub verification: Verification,
    pub action: PreparationAction,
}

pub fn prepare(
    definition: &ModelDefinition,
    provider: ModelProvider,
    models_dir: &Path,
    cancelled: &AtomicBool,
) -> Result<Preparation, String> {
    prepare_with_progress(definition, provider, models_dir, cancelled, &mut |_| {})
        .map_err(|error| error.to_string())
}

/// Minimum interval between non-forced progress publications per model job,
/// so even fast multi-chunk streams or hashes never flood the UI pump.
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(150);

struct ProgressThrottle {
    last_emit: Option<Instant>,
    last_percent: Option<u8>,
    verifying: bool,
}

impl ProgressThrottle {
    fn new() -> Self {
        Self {
            last_emit: None,
            last_percent: None,
            verifying: false,
        }
    }

    fn report(
        &mut self,
        completed_bytes: u64,
        total_bytes: u64,
        verifying: bool,
        force: bool,
        emit: &mut dyn FnMut(ModelProgress),
    ) {
        let progress = ModelProgress {
            completed_bytes,
            total_bytes,
            verifying,
        };
        let percent = progress.percent();
        let phase_changed = self.last_emit.is_some() && self.verifying != verifying;
        let due = force
            || phase_changed
            || (self.last_percent != Some(percent)
                && self
                    .last_emit
                    .is_none_or(|at| at.elapsed() >= PROGRESS_MIN_INTERVAL));
        if due {
            self.last_emit = Some(Instant::now());
            self.last_percent = Some(percent);
            self.verifying = verifying;
            emit(progress);
        }
    }
}

/// Prepare one built-in model with coalesced download/hash progress.
pub fn prepare_with_progress(
    definition: &ModelDefinition,
    provider: ModelProvider,
    models_dir: &Path,
    cancelled: &AtomicBool,
    on_progress: &mut dyn FnMut(ModelProgress),
) -> Result<Preparation, DownloadError> {
    let path = definition.installed_path(models_dir);
    if path.is_file() {
        on_progress(ModelProgress {
            completed_bytes: 0,
            total_bytes: definition.bytes,
            verifying: true,
        });
        match verify_file(&path, &definition.spec(), cancelled) {
            Ok(verification) => {
                return Ok(Preparation {
                    path,
                    verification,
                    action: PreparationAction::AlreadyVerified,
                });
            }
            Err(error) if cancelled.load(std::sync::atomic::Ordering::Acquire) => {
                return Err(DownloadError::from(error));
            }
            Err(_) => {}
        }
    }
    let source = definition
        .source(provider)
        .map_err(DownloadError::InvalidSource)?;
    let mut throttle = ProgressThrottle::new();
    throttle.report(0, definition.bytes, false, true, on_progress);
    let verification = download_pinned_with_progress(
        &source,
        &definition.spec(),
        &path,
        cancelled,
        &mut |progress| match progress {
            DownloadProgress::Streaming(bytes) => {
                throttle.report(bytes, definition.bytes, false, false, on_progress);
            }
            DownloadProgress::Verifying(bytes) => {
                throttle.report(bytes, definition.bytes, true, false, on_progress);
            }
        },
    )?;
    Ok(Preparation {
        path,
        verification,
        action: PreparationAction::Downloaded,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn catalog_ids_have_stable_paths_and_verified_mappings_for_both_hosts() {
        assert_eq!(DEFINITIONS.len(), 14);
        assert_eq!(
            WHISPER_LARGE_V3_TURBO.installed_path(Path::new("var/models")),
            Path::new("var/models/asr/whisper-large-v3-turbo-Q8_0.gguf")
        );
        assert_eq!(
            FIRERED_STREAM_VAD_Q8_0.installed_path(Path::new("var/models")),
            Path::new("var/models/vad/firered-stream-vad-q8_0.gguf")
        );
        assert_eq!(FIRERED_STREAM_VAD_Q8_0.provider, InferenceProvider::VadCpp);
        assert_eq!(FIRERED_STREAM_VAD_Q8_0.tier, ModelTier::Default);
        assert_eq!(SILERO_VAD_62.provider, InferenceProvider::TranscribeCpp);
        assert_eq!(SILERO_VAD_62.tier, ModelTier::Default);
        assert_eq!(WHISPER_LARGE_V3_TURBO.tier, ModelTier::Default);
        assert_eq!(SILERO_VAD_V6_2_Q8_0.tier, ModelTier::Extended);

        let firered_hf = FIRERED_STREAM_VAD_Q8_0
            .source(ModelProvider::HuggingFace)
            .unwrap();
        assert_eq!(
            firered_hf.url(),
            "https://huggingface.co/fzcfweasdferttgg/speech-models/resolve/73d9824a9db43bbd43504aa0f0b0977ef57b830e/vad/firered/firered-stream-vad-q8_0.gguf"
        );
        let firered_ms = FIRERED_STREAM_VAD_Q8_0
            .source(ModelProvider::ModelScope)
            .unwrap();
        assert_eq!(
            firered_ms.url(),
            "https://modelscope.cn/models/fzcfweasdferttggpng/speech-models/resolve/1d64ce142a05e1a8046ef9e155cdad28cd4ccf99/vad/firered/firered-stream-vad-q8_0.gguf"
        );
        assert_eq!(
            WHISPER_LARGE_V3_TURBO
                .source(ModelProvider::ModelScope)
                .unwrap()
                .url(),
            "https://modelscope.cn/models/fzcfweasdferttggpng/speech-models/resolve/1d64ce142a05e1a8046ef9e155cdad28cd4ccf99/whisper/whisper-large-v3-turbo/gguf/Q8_0/whisper-large-v3-turbo-Q8_0.gguf"
        );
        assert_eq!(
            SILERO_VAD_62
                .source(ModelProvider::ModelScope)
                .unwrap()
                .url(),
            "https://modelscope.cn/models/fzcfweasdferttggpng/speech-models/resolve/1d64ce142a05e1a8046ef9e155cdad28cd4ccf99/silero_vad/silero-vad-v6.2/gguf/F32/silero-vad-v6.2-F32.gguf"
        );
        for definition in DEFINITIONS {
            let hf = definition.source(ModelProvider::HuggingFace).unwrap();
            let ms = definition.source(ModelProvider::ModelScope).unwrap();
            assert_eq!(ms.repository(), MODELSCOPE_SPEECH_MODELS_REPOSITORY);
            assert_eq!(ms.revision(), MODELSCOPE_SPEECH_MODELS_REVISION);
            assert_eq!(
                ms.filename().rsplit('/').next(),
                Some(definition.filename),
                "ModelScope path preserves the installed basename"
            );
            if definition.provider == InferenceProvider::VadCpp {
                assert_eq!(
                    ms.filename(),
                    hf.filename(),
                    "vad.cpp paths match on both hosts"
                );
            }
        }
        assert!(ModelDefinition::by_id("unknown").is_none());
    }

    /// Cross-check the built-in Whisper Q8_0 pin against the local
    /// publication manifests when present (skipped in clean checkouts without
    /// `var/research`, required when `HEX_VRC_TEST_MODELSCOPE=1`). This guards
    /// against a manifest and mirror agreeing on bytes that differ from the
    /// catalog's pinned identity.
    fn check_whisper_manifest_consistency() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let gen1_path = root.join("var/research/publication-generation-1.json");
        let ms_path = root.join("var/research/publication-remote-verification-ms.json");
        let ms_required = std::env::var_os("HEX_VRC_TEST_MODELSCOPE").is_some();
        if !gen1_path.is_file() || !ms_path.is_file() {
            assert!(
                !ms_required,
                "publication manifests are required when HEX_VRC_TEST_MODELSCOPE is set"
            );
            return;
        }
        let gen1: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&gen1_path).unwrap()).unwrap();
        let whisper = gen1["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == WHISPER_LARGE_V3_TURBO.id)
            .unwrap_or_else(|| panic!("publication-generation-1 lists whisper-large-v3-turbo"));
        let q8 = whisper["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|artifact| artifact["quant"] == "Q8_0")
            .unwrap_or_else(|| panic!("Whisper manifest lists the Q8_0 artifact"));
        assert_eq!(q8["bytes"].as_u64().unwrap(), WHISPER_LARGE_V3_TURBO.bytes);
        assert_eq!(
            q8["sha256"].as_str().unwrap(),
            WHISPER_LARGE_V3_TURBO.sha256
        );
        assert_eq!(
            q8["url"].as_str().unwrap(),
            WHISPER_LARGE_V3_TURBO
                .source(ModelProvider::HuggingFace)
                .unwrap()
                .url()
        );

        let ms: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&ms_path).unwrap()).unwrap();
        let expected_ms_path = WHISPER_LARGE_V3_TURBO.modelscope.remote_path.unwrap();
        let ms_artifact = ms["providers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|provider| provider["artifacts"].as_array().unwrap().iter())
            .find(|artifact| artifact["path"] == expected_ms_path)
            .unwrap_or_else(|| {
                panic!("ModelScope verification manifest lists the catalog Whisper path")
            });
        assert_eq!(
            ms_artifact["bytes"].as_u64().unwrap(),
            WHISPER_LARGE_V3_TURBO.bytes
        );
        assert_eq!(
            ms_artifact["sha256"].as_str().unwrap(),
            WHISPER_LARGE_V3_TURBO.sha256
        );
    }

    #[test]
    fn whisper_catalog_pin_matches_publication_manifests_when_present() {
        check_whisper_manifest_consistency();
    }

    /// Opt-in real ModelScope download of the catalog-pinned Whisper Q8_0
    /// (886,381,824 bytes, `d5e65f2b…`) through `prepare`/`download_pinned`.
    #[test]
    fn real_modelscope_download_whisper_verifies_catalog_pinned_bytes_and_hash() {
        if std::env::var_os("HEX_VRC_TEST_MODELSCOPE").as_deref() != Some(std::ffi::OsStr::new("1"))
        {
            return;
        }
        check_whisper_manifest_consistency();
        let dir =
            std::env::temp_dir().join(format!("hex-vrc-modelscope-whisper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let preparation = prepare(
            &WHISPER_LARGE_V3_TURBO,
            ModelProvider::ModelScope,
            &dir,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preparation.action, PreparationAction::Downloaded);
        assert_eq!(preparation.verification.bytes, 886_381_824);
        assert_eq!(
            preparation.verification.sha256,
            "d5e65f2b0828802ae2c231673d31982cebe3a778c95d9494a9f3efee6bd17448"
        );
        assert_eq!(
            std::fs::metadata(&preparation.path).unwrap().len(),
            886_381_824
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opt-in real ModelScope download of FireRed Stream-VAD Q8_0 through
    /// `prepare`/`download_pinned`, gated on `HEX_VRC_TEST_MODELSCOPE=1` so
    /// core tests never require network access.
    #[test]
    fn real_modelscope_download_firered_q8_0_verifies_exact_bytes_and_hash() {
        if std::env::var_os("HEX_VRC_TEST_MODELSCOPE").as_deref() != Some(std::ffi::OsStr::new("1"))
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "hex-vrc-modelscope-download-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let preparation = prepare(
            &FIRERED_STREAM_VAD_Q8_0,
            ModelProvider::ModelScope,
            &dir,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preparation.action, PreparationAction::Downloaded);
        assert_eq!(preparation.verification.bytes, 733_408);
        assert_eq!(
            preparation.verification.sha256,
            FIRERED_STREAM_VAD_Q8_0.sha256
        );
        assert_eq!(std::fs::metadata(&preparation.path).unwrap().len(), 733_408);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn built_ins_have_unique_ids_basenames_and_causal_streaming_vad_only() {
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for definition in DEFINITIONS {
            assert!(ids.insert(definition.id), "duplicate id {}", definition.id);
            let path = definition.installed_path(Path::new("var/models"));
            assert!(
                paths.insert(path.clone()),
                "duplicate install path {path:?}"
            );
            assert_eq!(
                definition.role_directory(),
                definition.role.role_directory()
            );
            assert_eq!(
                definition.capability.assignable_role(),
                Some(definition.role)
            );
            assert!(!definition.display_name.is_empty());
            assert_eq!(definition.huggingface.revision.len(), 40);
            assert_eq!(
                definition.modelscope.revision,
                MODELSCOPE_SPEECH_MODELS_REVISION
            );
            if definition.role == ModelRole::Vad && definition.provider == InferenceProvider::VadCpp
            {
                assert_eq!(definition.capability, ModelCapability::VadStream);
                assert!(matches!(definition.architecture, "silero" | "firered"));
                assert!(
                    !definition.id.starts_with("firered-vad-")
                        && !definition.id.starts_with("smart-turn-")
                        && !definition.id.starts_with("nemotron-")
                );
            }
        }
        let default_ids: Vec<_> = DEFINITIONS
            .iter()
            .filter(|definition| definition.tier == ModelTier::Default)
            .map(|definition| definition.id)
            .collect();
        assert_eq!(
            default_ids,
            vec![
                "whisper-large-v3-turbo",
                "silero-vad-v6.2",
                "firered-stream-vad-q8_0"
            ]
        );
        let causal_vad_count = DEFINITIONS
            .iter()
            .filter(|definition| {
                definition.provider == InferenceProvider::VadCpp
                    && definition.capability == ModelCapability::VadStream
            })
            .count();
        assert_eq!(causal_vad_count, 12);
    }

    #[test]
    fn every_definition_resolves_by_its_own_stable_id() {
        for definition in DEFINITIONS {
            let resolved = ModelDefinition::by_id(definition.id).unwrap();
            assert_eq!(resolved, definition);
        }
    }
}
