//! Bounded speaker identity registry with exact encoder-family matching and
//! atomic persistence. Registry contents are never written to diagnostic logs.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::{DomainError, EncoderFamily, IdentityId};
use crate::ports::VoiceEmbedding;
use crate::settings::{ModelArtifactSpec, ModelRole};

pub const REGISTRY_SCHEMA_VERSION: u32 = 2;
pub const MAX_REGISTERED_SPEAKERS: usize = 128;
pub const MAX_SAMPLES_PER_SPEAKER: usize = 4;
pub const MAX_DISPLAY_NAME_LEN: usize = 128;

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("invalid registry data: {0}")]
    InvalidData(String),
    #[error("registry capacity limit reached ({MAX_REGISTERED_SPEAKERS} speakers)")]
    CapacityExceeded,
    #[error("speaker {0:?} is already enrolled")]
    DuplicateIdentity(IdentityId),
    #[error("unknown speaker identity {0:?}")]
    UnknownIdentity(IdentityId),
    #[error("encoder family mismatch: registry expects '{expected}', got '{actual}'")]
    FamilyMismatch { expected: String, actual: String },
    #[error("speaker enrollment supports at most {MAX_SAMPLES_PER_SPEAKER} embeddings")]
    TooManySamples,
    #[error("registry I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("registry serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Exact immutable identity of the GGUF artifact that produced an embedding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactIdentity {
    pub id: String,
    pub repository: String,
    pub revision: String,
    pub sha256: String,
}

impl ArtifactIdentity {
    pub fn validate(&self) -> Result<(), RegistryError> {
        if self.id.trim().is_empty()
            || self.id.len() > 128
            || self.id.chars().any(char::is_control)
            || self.repository.trim().is_empty()
            || self.revision.len() != 40
            || !self.revision.bytes().all(|b| b.is_ascii_hexdigit())
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(RegistryError::InvalidData(
                "invalid artifact identity".to_owned(),
            ));
        }
        Ok(())
    }
}

impl From<&ModelArtifactSpec> for ArtifactIdentity {
    fn from(spec: &ModelArtifactSpec) -> Self {
        Self {
            id: spec.id.clone(),
            repository: spec.repository.clone(),
            revision: spec.revision.clone(),
            sha256: spec.sha256.clone(),
        }
    }
}

/// Content-and-span provenance for one persisted enrollment sample. The audio
/// path is deliberately not retained; the full WAV SHA-256 also matches hardlinks
/// to the same content without exposing a local path in the registry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnrollmentSource {
    pub audio_sha256: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

impl EnrollmentSource {
    pub fn new(audio_sha256: String, span: crate::domain::TimeSpan) -> Result<Self, RegistryError> {
        let source = Self {
            audio_sha256,
            start_ms: span.start_ms,
            end_ms: span.end_ms,
        };
        source.validate()?;
        Ok(source)
    }

    pub fn validate(&self) -> Result<(), RegistryError> {
        if self.audio_sha256.len() != 64
            || !self
                .audio_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || self.end_ms <= self.start_ms
        {
            return Err(RegistryError::InvalidData(
                "invalid enrollment audio provenance".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeakerEnrollment {
    pub identity_id: IdentityId,
    pub display_name: String,
    pub encoder_family: EncoderFamily,
    pub artifact: ArtifactIdentity,
    pub embeddings: Vec<Vec<f32>>,
    pub sources: Vec<EnrollmentSource>,
}

// Never expose enrolled display names or raw biometric vectors to Debug logs.
impl fmt::Debug for SpeakerEnrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeakerEnrollment")
            .field("identity_id", &self.identity_id)
            .field("encoder_family", &self.encoder_family)
            .field("artifact_id", &self.artifact.id)
            .field("sample_count", &self.embeddings.len())
            .field("dim", &self.embeddings.first().map_or(0, Vec::len))
            .finish_non_exhaustive()
    }
}

impl SpeakerEnrollment {
    pub fn validate(&self) -> Result<(), RegistryError> {
        validate_display_name(&self.display_name)?;
        self.artifact.validate()?;
        if self.embeddings.is_empty() || self.embeddings.len() > MAX_SAMPLES_PER_SPEAKER {
            return Err(RegistryError::InvalidData(
                "each speaker must have 1..=4 embeddings".to_owned(),
            ));
        }
        let expected_dim = self.embeddings[0].len();
        for vector in &self.embeddings {
            let emb = VoiceEmbedding {
                utterance_id: crate::domain::UtteranceId(0),
                encoder_family: self.encoder_family.clone(),
                vector: vector.clone(),
            };
            emb.validate()
                .map_err(|error| RegistryError::InvalidData(error.to_string()))?;
            if vector.len() != expected_dim {
                return Err(RegistryError::InvalidData(
                    "all embeddings for one speaker must share a dimension".to_owned(),
                ));
            }
        }
        if self.sources.len() > MAX_SAMPLES_PER_SPEAKER
            || (!self.sources.is_empty() && self.sources.len() != self.embeddings.len())
        {
            return Err(RegistryError::InvalidData(
                "persisted enrollment sources must match their embeddings".to_owned(),
            ));
        }
        for source in &self.sources {
            source.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegistryMatch {
    pub identity_id: IdentityId,
    pub cosine_similarity: f32,
    /// Cosine similarity clamped to `[0, 1]` for `RegisteredSpeaker`.
    pub confidence: f32,
}

#[derive(Serialize, Deserialize)]
struct RegistryFile {
    schema_version: u32,
    speakers: Vec<SpeakerEnrollment>,
}

#[derive(Default)]
pub struct SpeakerRegistry {
    speakers: BTreeMap<u64, SpeakerEnrollment>,
    next_identity_id: u64,
}

impl fmt::Debug for SpeakerRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeakerRegistry")
            .field("speaker_count", &self.speakers.len())
            .finish_non_exhaustive()
    }
}

fn validate_display_name(name: &str) -> Result<(), RegistryError> {
    if name.trim().is_empty()
        || name.chars().count() > MAX_DISPLAY_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err(RegistryError::InvalidData(
            "display name must be 1..=128 non-control characters".to_owned(),
        ));
    }
    Ok(())
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let (dx, dy) = (f64::from(x), f64::from(y));
        dot += dx * dy;
        norm_a += dx * dx;
        norm_b += dy * dy;
    }
    if norm_a <= 0.0 || norm_b <= 0.0 {
        return None;
    }
    Some((dot / (norm_a.sqrt() * norm_b.sqrt())).clamp(-1.0, 1.0))
}

impl SpeakerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(path: &Path) -> Result<Self, RegistryError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => return Err(RegistryError::Io(error)),
        };
        let file: RegistryFile = serde_json::from_slice(&bytes)?;
        if file.schema_version != REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::InvalidData(format!(
                "unsupported registry schema version {}",
                file.schema_version
            )));
        }
        if file.speakers.len() > MAX_REGISTERED_SPEAKERS {
            return Err(RegistryError::CapacityExceeded);
        }
        let mut speakers = BTreeMap::new();
        let mut next_identity_id = 1_u64;
        for speaker in file.speakers {
            speaker.validate()?;
            let key = speaker.identity_id.0;
            if speakers.insert(key, speaker).is_some() {
                return Err(RegistryError::InvalidData(
                    "duplicate identity_id in registry file".to_owned(),
                ));
            }
            next_identity_id = next_identity_id.max(key.saturating_add(1));
        }
        Ok(Self {
            speakers,
            next_identity_id,
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), RegistryError> {
        let file = RegistryFile {
            schema_version: REGISTRY_SCHEMA_VERSION,
            speakers: self.speakers.values().cloned().collect(),
        };
        let json = serde_json::to_vec_pretty(&file)?;
        crate::durable::atomic_write(path, &json)?;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.speakers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.speakers.is_empty()
    }

    pub fn get(&self, identity_id: IdentityId) -> Option<&SpeakerEnrollment> {
        self.speakers.get(&identity_id.0)
    }

    pub fn enroll(
        &mut self,
        display_name: &str,
        artifact: &ModelArtifactSpec,
        embedding: &VoiceEmbedding,
    ) -> Result<IdentityId, RegistryError> {
        self.enroll_with_id(
            IdentityId(self.next_identity_id),
            display_name,
            artifact,
            embedding,
        )
    }

    pub fn enroll_with_id(
        &mut self,
        identity_id: IdentityId,
        display_name: &str,
        artifact: &ModelArtifactSpec,
        embedding: &VoiceEmbedding,
    ) -> Result<IdentityId, RegistryError> {
        if self.speakers.contains_key(&identity_id.0) {
            return Err(RegistryError::DuplicateIdentity(identity_id));
        }
        if self.speakers.len() >= MAX_REGISTERED_SPEAKERS {
            return Err(RegistryError::CapacityExceeded);
        }
        let enrollment = make_enrollment(identity_id, display_name, artifact, embedding)?;
        let next = self.next_identity_id.max(identity_id.0.saturating_add(1));
        self.speakers.insert(identity_id.0, enrollment);
        self.next_identity_id = next;
        Ok(identity_id)
    }

    pub fn add_sample(
        &mut self,
        identity_id: IdentityId,
        embedding: &VoiceEmbedding,
    ) -> Result<(), RegistryError> {
        let existing = self
            .speakers
            .get_mut(&identity_id.0)
            .ok_or(RegistryError::UnknownIdentity(identity_id))?;
        if existing.embeddings.len() >= MAX_SAMPLES_PER_SPEAKER {
            return Err(RegistryError::TooManySamples);
        }
        if existing.encoder_family != embedding.encoder_family {
            return Err(RegistryError::FamilyMismatch {
                expected: existing.encoder_family.to_string(),
                actual: embedding.encoder_family.to_string(),
            });
        }
        embedding
            .validate()
            .map_err(|error| RegistryError::InvalidData(error.to_string()))?;
        if existing.embeddings[0].len() != embedding.vector.len() {
            return Err(RegistryError::InvalidData(
                "embedding dimension does not match enrolled speaker".to_owned(),
            ));
        }
        existing.embeddings.push(embedding.vector.clone());
        Ok(())
    }

    fn add_provenance(
        &mut self,
        identity_id: IdentityId,
        source: EnrollmentSource,
    ) -> Result<(), RegistryError> {
        source.validate()?;
        let existing = self
            .speakers
            .get_mut(&identity_id.0)
            .ok_or(RegistryError::UnknownIdentity(identity_id))?;
        if existing.sources.len() >= MAX_SAMPLES_PER_SPEAKER {
            return Err(RegistryError::TooManySamples);
        }
        existing.sources.push(source);
        Ok(())
    }

    /// Persist-first enrollment: on write failure the in-memory registry is
    /// left unchanged (rollback).
    pub fn enroll_persisted(
        &mut self,
        path: &Path,
        display_name: &str,
        artifact: &ModelArtifactSpec,
        embedding: &VoiceEmbedding,
        source: EnrollmentSource,
    ) -> Result<IdentityId, RegistryError> {
        let mut candidate = self.clone_for_update();
        let id = candidate.enroll(display_name, artifact, embedding)?;
        candidate.add_provenance(id, source)?;
        candidate.save(path)?;
        *self = candidate;
        Ok(id)
    }

    /// Persist-first sample addition: on write failure the in-memory registry is
    /// left unchanged (rollback), exactly as for a new enrollment.
    pub fn add_sample_persisted(
        &mut self,
        path: &Path,
        identity_id: IdentityId,
        embedding: &VoiceEmbedding,
        source: EnrollmentSource,
    ) -> Result<usize, RegistryError> {
        let mut candidate = self.clone_for_update();
        candidate.add_sample(identity_id, embedding)?;
        candidate.add_provenance(identity_id, source)?;
        let sample_count = candidate
            .get(identity_id)
            .ok_or(RegistryError::UnknownIdentity(identity_id))?
            .embeddings
            .len();
        candidate.save(path)?;
        *self = candidate;
        Ok(sample_count)
    }

    pub fn remove_persisted(
        &mut self,
        path: &Path,
        identity_id: IdentityId,
    ) -> Result<(), RegistryError> {
        let mut candidate = self.clone_for_update();
        if candidate.speakers.remove(&identity_id.0).is_none() {
            return Err(RegistryError::UnknownIdentity(identity_id));
        }
        candidate.save(path)?;
        *self = candidate;
        Ok(())
    }

    fn clone_for_update(&self) -> Self {
        Self {
            speakers: self.speakers.clone(),
            next_identity_id: self.next_identity_id,
        }
    }

    /// Match an utterance embedding only against enrolled speakers in the exact
    /// same encoder family. Cross-family entries are never compared or scored.
    pub fn match_embedding(
        &self,
        embedding: &VoiceEmbedding,
        min_similarity: f32,
    ) -> Result<Option<RegistryMatch>, RegistryError> {
        if !min_similarity.is_finite() || !(-1.0..=1.0).contains(&min_similarity) {
            return Err(RegistryError::InvalidData(
                "min_similarity must be finite within -1..=1".to_owned(),
            ));
        }
        embedding
            .validate()
            .map_err(|error| RegistryError::InvalidData(error.to_string()))?;
        let mut best: Option<(RegistryMatch, f64)> = None;
        for speaker in self.speakers.values() {
            if speaker.encoder_family != embedding.encoder_family {
                continue;
            }
            for enrolled in &speaker.embeddings {
                let Some(sim) = cosine_similarity(enrolled, &embedding.vector) else {
                    continue;
                };
                if sim >= f64::from(min_similarity)
                    && best.as_ref().is_none_or(|(_, current)| sim > *current)
                {
                    best = Some((
                        RegistryMatch {
                            identity_id: speaker.identity_id,
                            cosine_similarity: cosine_to_f32(sim),
                            confidence: cosine_to_f32(sim).clamp(0.0, 1.0),
                        },
                        sim,
                    ));
                }
            }
        }
        Ok(best.map(|(matched, _)| matched))
    }

    pub fn has_complete_provenance(&self) -> bool {
        self.speakers
            .values()
            .all(|speaker| speaker.sources.len() == speaker.embeddings.len())
    }

    /// Whether a content-identical source span overlaps any persisted enrollment.
    pub fn overlaps_enrollment(&self, source: &EnrollmentSource) -> Result<bool, RegistryError> {
        source.validate()?;
        for speaker in self.speakers.values() {
            for enrolled in &speaker.sources {
                if enrolled.audio_sha256 == source.audio_sha256
                    && enrolled.start_ms < source.end_ms
                    && source.start_ms < enrolled.end_ms
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

// Cosine similarity is bounded in [-1, 1]; narrowing to the f32 embedding
// domain is intentional for registry thresholds.
#[allow(clippy::cast_possible_truncation)]
fn cosine_to_f32(similarity: f64) -> f32 {
    similarity as f32
}

fn make_enrollment(
    identity_id: IdentityId,
    display_name: &str,
    artifact: &ModelArtifactSpec,
    embedding: &VoiceEmbedding,
) -> Result<SpeakerEnrollment, RegistryError> {
    validate_display_name(display_name)?;
    if artifact.role != ModelRole::Embeddings {
        return Err(RegistryError::InvalidData(
            "artifact role must be embeddings".to_owned(),
        ));
    }
    artifact
        .validate()
        .map_err(|error| RegistryError::InvalidData(error.to_string()))?;
    let expected_family = artifact.encoder_family.as_ref().ok_or_else(|| {
        RegistryError::InvalidData("embedding artifact lacks an encoder_family".to_owned())
    })?;
    if expected_family != &embedding.encoder_family {
        return Err(RegistryError::FamilyMismatch {
            expected: expected_family.to_string(),
            actual: embedding.encoder_family.to_string(),
        });
    }
    embedding
        .validate()
        .map_err(|error| RegistryError::InvalidData(error.to_string()))?;
    Ok(SpeakerEnrollment {
        identity_id,
        display_name: display_name.trim().to_owned(),
        encoder_family: embedding.encoder_family.clone(),
        artifact: ArtifactIdentity::from(artifact),
        embeddings: vec![embedding.vector.clone()],
        sources: Vec::new(),
    })
}

impl From<DomainError> for RegistryError {
    fn from(error: DomainError) -> Self {
        Self::InvalidData(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicU64, Ordering};

    use tempfile::tempdir;

    use super::*;
    use crate::domain::UtteranceId;
    use crate::settings::ModelSourceHost;

    fn embedding(family: &str, vector: Vec<f32>) -> VoiceEmbedding {
        VoiceEmbedding {
            utterance_id: UtteranceId(1),
            encoder_family: EncoderFamily::new(family).unwrap(),
            vector,
        }
    }

    fn spec(family: &str) -> ModelArtifactSpec {
        let mut spec =
            crate::adapters::voice_detect::ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
        spec.encoder_family = Some(EncoderFamily::new(family).unwrap());
        spec
    }

    fn provenance() -> EnrollmentSource {
        EnrollmentSource::new(
            "a".repeat(64),
            crate::domain::TimeSpan::new(0, 1_000).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn enrollment_rejects_cross_family_and_invalid_names() {
        let dir = tempdir().unwrap();
        let mut registry = SpeakerRegistry::new();
        let artifact = spec("voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192");
        let emb = embedding(
            "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
            vec![1.0, 0.0],
        );
        registry
            .enroll_persisted(
                &dir.path().join("registry.json"),
                "Alice",
                &artifact,
                &emb,
                provenance(),
            )
            .unwrap();
        let mut loaded = SpeakerRegistry::load(&dir.path().join("registry.json")).unwrap();
        assert_eq!(loaded.len(), 1);

        let other_spec = spec("voicedetect:campplus:other:192");
        let wrong_family = embedding(
            "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
            vec![1.0, 0.0],
        );
        assert!(matches!(
            loaded.enroll_with_id(IdentityId(2), "Bob", &other_spec, &wrong_family),
            Err(RegistryError::FamilyMismatch { .. })
        ));
        assert!(
            loaded
                .enroll_with_id(IdentityId(2), "   ", &artifact, &emb)
                .is_err()
        );
    }

    #[test]
    fn matching_never_scores_cross_family_embeddings() {
        let mut registry = SpeakerRegistry::new();
        let artifact = spec("voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192");
        registry
            .enroll(
                "Alice",
                &artifact,
                &embedding(
                    artifact.encoder_family.as_ref().unwrap().as_str(),
                    vec![1.0, 0.0],
                ),
            )
            .unwrap();
        let same = registry
            .match_embedding(
                &embedding(
                    "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
                    vec![1.0, 0.0],
                ),
                0.9,
            )
            .unwrap();
        assert_eq!(same.unwrap().confidence, 1.0);

        // Even an identical vector from a different encoder family is rejected.
        let cross = registry
            .match_embedding(
                &embedding("voicedetect:campplus:other:192", vec![1.0, 0.0]),
                0.5,
            )
            .unwrap();
        assert!(cross.is_none());
        let below = registry
            .match_embedding(
                &embedding(
                    "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
                    vec![0.0, 1.0],
                ),
                0.5,
            )
            .unwrap();
        assert!(below.is_none());
    }

    #[test]
    fn failed_atomic_write_rolls_back_enrollment() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = tempdir().unwrap();
        let blocked = dir
            .path()
            .join(format!("blocked-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("child"), b"x").unwrap();
        let mut registry = SpeakerRegistry::new();
        let artifact = spec("voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192");
        let emb = embedding(
            "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
            vec![1.0, 0.0],
        );
        assert!(
            registry
                .enroll_persisted(&blocked, "Alice", &artifact, &emb, provenance())
                .is_err()
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn add_sample_persisted_commits_or_rolls_back_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("speakers.json");
        let artifact = spec("voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192");
        let first = embedding(
            "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
            vec![1.0, 0.0],
        );
        let mut registry = SpeakerRegistry::new();
        let id = registry
            .enroll_persisted(&path, "Alice", &artifact, &first, provenance())
            .unwrap();
        let second = embedding(
            "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
            vec![0.0, 1.0],
        );
        assert_eq!(
            registry
                .add_sample_persisted(&path, id, &second, provenance())
                .unwrap(),
            2
        );
        assert_eq!(
            SpeakerRegistry::load(&path)
                .unwrap()
                .get(id)
                .unwrap()
                .embeddings
                .len(),
            2
        );

        let blocked = dir.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("child"), b"x").unwrap();
        assert!(
            registry
                .add_sample_persisted(&blocked, id, &second, provenance())
                .is_err()
        );
        assert_eq!(registry.get(id).unwrap().embeddings.len(), 2);
    }
}
