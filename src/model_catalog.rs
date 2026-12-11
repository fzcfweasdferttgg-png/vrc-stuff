//! Small explicit model catalog and preparation composition.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::artifact::{ArtifactSpec, Verification, verify_file};
use crate::model_download::{ModelProvider, ModelSource, download_pinned};
use crate::vad;

/// The pipeline role of one catalog model.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    /// Speech recognition (Whisper large-v3-turbo).
    Asr,
    /// Voice activity detection (Silero VAD 6.2).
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelId {
    WhisperLargeV3Turbo,
    SileroVad62,
}

impl ModelId {
    /// The stable catalog id used by settings, intents, and the snapshot.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WhisperLargeV3Turbo => "whisper-large-v3-turbo",
            Self::SileroVad62 => "silero-vad-v6.2",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelDefinition {
    pub id: ModelId,
    pub role: ModelRole,
    pub repository: &'static str,
    pub revision: &'static str,
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub role_directory: &'static str,
}

pub const WHISPER_LARGE_V3_TURBO: ModelDefinition = ModelDefinition {
    id: ModelId::WhisperLargeV3Turbo,
    role: ModelRole::Asr,
    repository: "handy-computer/whisper-large-v3-turbo-gguf",
    revision: "d222c9f621c1128299248f2ded4d8a1820519780",
    filename: "whisper-large-v3-turbo-Q8_0.gguf",
    bytes: 886_381_824,
    sha256: "d5e65f2b0828802ae2c231673d31982cebe3a778c95d9494a9f3efee6bd17448",
    role_directory: "asr",
};

pub const SILERO_VAD_62: ModelDefinition = ModelDefinition {
    id: ModelId::SileroVad62,
    role: ModelRole::Vad,
    repository: vad::PURIPULY_VAD_REPOSITORY,
    revision: vad::PURIPULY_VAD_REVISION,
    filename: vad::PURIPULY_VAD_FILE,
    bytes: vad::PURIPULY_VAD_BYTES,
    sha256: vad::PURIPULY_VAD_SHA256,
    role_directory: "vad",
};

/// Every catalog definition, in catalog-window display order.
pub const DEFINITIONS: &[ModelDefinition] = &[WHISPER_LARGE_V3_TURBO, SILERO_VAD_62];

impl ModelDefinition {
    pub fn by_id(id: &str) -> Option<&'static Self> {
        DEFINITIONS
            .iter()
            .find(|definition| definition.id.as_str() == id)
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
        if definition.role != role {
            return Err(format!("{id} is not {} model", role.article_noun()));
        }
        Ok(definition)
    }

    pub fn installed_path(&self, models_dir: &Path) -> PathBuf {
        models_dir.join(self.role_directory).join(self.filename)
    }

    pub fn spec(&self) -> ArtifactSpec {
        ArtifactSpec {
            bytes: self.bytes,
            sha256: self.sha256.into(),
        }
    }

    pub fn source(&self, provider: ModelProvider) -> Result<ModelSource, String> {
        match provider {
            ModelProvider::HuggingFace => {
                ModelSource::new(provider, self.repository, self.revision, self.filename)
                    .map_err(|error| error.to_string())
            }
            ModelProvider::ModelScope => Err(format!(
                "model {} has no verified ModelScope mapping yet",
                self.filename
            )),
        }
    }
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
    if let Some(definition) = ModelDefinition::by_id(id) {
        if definition.role != role {
            return Err(format!("{id} is not {} model", role.article_noun()));
        }
        return Ok((definition.installed_path(models_dir), definition.spec()));
    }
    if let Some(catalog) = catalog {
        let record = catalog.for_role(id, role)?;
        return Ok((record.installed_path(models_dir), record.spec()));
    }
    Err(format!("unknown model: {id}"))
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
    let path = definition.installed_path(models_dir);
    if path.is_file()
        && let Ok(verification) = verify_file(&path, &definition.spec(), cancelled)
    {
        return Ok(Preparation {
            path,
            verification,
            action: PreparationAction::AlreadyVerified,
        });
    }
    let source = definition.source(provider)?;
    let verification = download_pinned(&source, &definition.spec(), &path, cancelled)
        .map_err(|error| error.to_string())?;
    Ok(Preparation {
        path,
        verification,
        action: PreparationAction::Downloaded,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn catalog_ids_have_stable_paths_and_no_unverified_modelscope_mapping() {
        assert_eq!(
            WHISPER_LARGE_V3_TURBO.installed_path(Path::new("var/models")),
            Path::new("var/models/asr/whisper-large-v3-turbo-Q8_0.gguf")
        );
        assert!(SILERO_VAD_62.source(ModelProvider::HuggingFace).is_ok());
        assert!(SILERO_VAD_62.source(ModelProvider::ModelScope).is_err());
        assert!(ModelDefinition::by_id("unknown").is_none());
    }

    #[test]
    fn every_definition_resolves_by_its_own_stable_id() {
        assert_eq!(DEFINITIONS.len(), 2);
        for definition in DEFINITIONS {
            let resolved = ModelDefinition::by_id(definition.id.as_str()).unwrap();
            assert_eq!(resolved, definition);
        }
    }
}
