//! Explicit speaker enrollment and measured identity evaluation.
//!
//! This service is shared by CLI and MCP. It uses the real out-of-process ECAPA
//! helper, exact artifact verification, bounded WAV input, and atomic registry
//! persistence. Benchmark manifests reject audio overlap between enrollment and
//! evaluation, so self-enrollment cannot be presented as independent accuracy.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::audio::wav::{WavFixtureStream, inspect_wav_fixture};
use crate::adapters::models::ModelCatalog;
use crate::adapters::voice_detect::{
    ECAPA_ENCODER_FAMILY, EnrollmentSource, MAX_DISPLAY_NAME_LEN, SpeakerRegistry,
    VoiceDetectConfig, VoiceDetectError, VoiceDetectHelper, resolve_voice_detect_helper,
};
use crate::domain::{
    EncoderFamily, IdentityId, SpeakerAttribution, SpeakerSlot, TimeSpan, UtteranceId,
};
use crate::paths::AppPaths;
use crate::pipeline::{
    DEFAULT_MIN_CONFIDENT_MS, DEFAULT_MIN_SIMILARITY, IdentityResolution, IdentityResolver,
};
use crate::ports::{
    AudioStream, CancellationToken, EmbeddingPort, EmbeddingRequest, ModelCatalogPort,
    VoiceEmbedding,
};
use crate::settings::{ComputeBackend, ModelArtifactSpec, ModelSourceHost, VulkanPciDevice};

pub const IDENTITY_REPORT_SCHEMA_VERSION: u32 = 1;
const MAX_CLIPS: usize = 1_024;
const MAX_ENROLLMENT_CLIPS: usize = 512;
const MAX_CLIP_SAMPLES: usize = 960_000;
const MAX_WAV_SAMPLES: usize = 64 * 1024 * 1024;
const MAX_THRESHOLDS: usize = 16;

#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BackendRequest {
    /// `cpu`, `vulkan`, or omitted to use the saved native backend.
    pub backend: Option<String>,
    /// Exact `DDDD:BB:DD.F` Vulkan PCI BDF. Implies `vulkan` when backend is omitted.
    pub vulkan_pci: Option<String>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRequest {
    pub display_name: String,
    pub audio_path: PathBuf,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    /// Existing identity for an additional sample; omitted creates a new speaker.
    pub identity_id: Option<u64>,
    #[serde(default)]
    pub backend: BackendRequest,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EnrollmentResult {
    pub schema_version: u32,
    pub synthetic: bool,
    pub identity_id: u64,
    pub display_name: String,
    pub sample_count: usize,
    pub duration_ms: u64,
    pub backend: String,
    pub vulkan_device: Option<String>,
    pub artifact_sha256: String,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluationRequest {
    pub manifest_path: PathBuf,
    /// Use the executable-adjacent saved registry instead of manifest enrollment.
    #[serde(default)]
    pub use_saved_registry: bool,
    #[serde(default)]
    pub backend: BackendRequest,
}

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentManifestEntry {
    pub id: String,
    pub speaker: String,
    pub audio_path: PathBuf,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluationManifestEntry {
    pub id: String,
    pub audio_path: PathBuf,
    /// Registered name expected for this clip; null means an unknown speaker.
    pub expected_speaker: Option<String>,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    /// Expected mixed speech. Identity must remain overlap, never a single person.
    #[serde(default)]
    pub overlap: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluationManifest {
    pub schema_version: u32,
    pub enrollment: Vec<EnrollmentManifestEntry>,
    pub evaluation: Vec<EvaluationManifestEntry>,
    /// Exploratory thresholds. The primary threshold is always included.
    #[serde(default)]
    pub thresholds: Vec<f32>,
    #[serde(default = "default_similarity")]
    pub primary_threshold: f32,
    #[serde(default = "default_confident_ms")]
    pub min_confident_ms: u64,
}

fn default_similarity() -> f32 {
    DEFAULT_MIN_SIMILARITY
}

fn default_confident_ms() -> u64 {
    DEFAULT_MIN_CONFIDENT_MS
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EvaluationOutcome {
    CorrectMatch,
    WrongIdentity,
    FalseRejection,
    FalseAcceptance,
    CorrectRejection,
    OverlapPreserved,
    OverlapMisassigned,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EvaluationRow {
    pub id: String,
    pub expected_speaker: Option<String>,
    pub duration_ms: u64,
    pub overlap: bool,
    pub outcome: EvaluationOutcome,
    /// Cosine similarity, not a calibrated probability of correctness.
    pub best_similarity: Option<f32>,
    pub matched_speaker: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, schemars::JsonSchema)]
pub struct EvaluationMetrics {
    pub total: usize,
    pub correct_matches: usize,
    pub wrong_identities: usize,
    pub false_rejections: usize,
    pub known_total: usize,
    pub known_match_rate: Option<f64>,
    pub known_accuracy: Option<f64>,
    pub false_rejection_rate: Option<f64>,
    pub unknown_total: usize,
    pub false_acceptances: usize,
    pub correct_rejections: usize,
    pub false_acceptance_rate: Option<f64>,
    pub unknown_rejection_rate: Option<f64>,
    pub overlap_total: usize,
    pub overlap_preserved: usize,
    pub overlap_misassigned: usize,
    pub overlap_preservation_rate: Option<f64>,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct ThresholdEvaluation {
    pub threshold: f32,
    pub metrics: EvaluationMetrics,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EvaluationReport {
    pub schema_version: u32,
    pub synthetic: bool,
    pub encoder_family: String,
    pub artifact_sha256: String,
    pub speaker_count: usize,
    pub primary_threshold: f32,
    pub min_confident_ms: u64,
    pub thresholds: Vec<ThresholdEvaluation>,
    pub rows: Vec<EvaluationRow>,
}

#[derive(Clone)]
pub struct SpeakerIdentityService {
    paths: AppPaths,
}

struct ActiveEmbedder {
    helper: VoiceDetectHelper,
    backend: ComputeBackend,
    vulkan_device: Option<VulkanPciDevice>,
    spec: ModelArtifactSpec,
}

struct EmbeddingSample {
    embedding: VoiceEmbedding,
    duration_ms: u64,
}

#[derive(Clone)]
struct AudioClip {
    path: PathBuf,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
}

impl SpeakerIdentityService {
    pub fn new(paths: AppPaths) -> Self {
        Self { paths }
    }

    pub fn enroll(
        &self,
        request: &EnrollmentRequest,
    ) -> Result<EnrollmentResult, VoiceDetectError> {
        self.enroll_with_cancellation(request, &CancellationToken::new())
    }

    pub fn enroll_with_cancellation(
        &self,
        request: &EnrollmentRequest,
        cancellation: &CancellationToken,
    ) -> Result<EnrollmentResult, VoiceDetectError> {
        cancellation.check()?;
        self.paths.ensure_directories()?;
        let registry_path = self.paths.registry_dir.join("speakers.json");
        let initial_registry = SpeakerRegistry::load(&registry_path)
            .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
        validate_enrollment_request(&initial_registry, request)?;
        let clip = AudioClip::new(request.audio_path.clone(), request.start_ms, request.end_ms);
        clip.effective_span()?;
        let source = clip.provenance(cancellation)?;

        let mut active = self.active_embedder(&request.backend)?;
        let sample = active.embed(UtteranceId(1), &clip, cancellation)?;
        active.helper.shutdown()?;

        let (identity_id, sample_count) = self.with_registry_lock(cancellation, || {
            // Another process may have enrolled while the native model ran.
            // Reload under the writer lock before allocating an ID or adding a sample.
            let mut registry = SpeakerRegistry::load(&registry_path)
                .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
            validate_enrollment_request(&registry, request)?;
            if let Some(raw_id) = request.identity_id {
                let id = IdentityId(raw_id);
                let count = registry
                    .add_sample_persisted(&registry_path, id, &sample.embedding, source.clone())
                    .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
                Ok((id, count))
            } else {
                let id = registry
                    .enroll_persisted(
                        &registry_path,
                        request.display_name.trim(),
                        &active.spec,
                        &sample.embedding,
                        source.clone(),
                    )
                    .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
                Ok((id, 1))
            }
        })?;
        Ok(EnrollmentResult {
            schema_version: IDENTITY_REPORT_SCHEMA_VERSION,
            synthetic: false,
            identity_id: identity_id.0,
            display_name: request.display_name.trim().to_owned(),
            sample_count,
            duration_ms: sample.duration_ms,
            backend: active.backend_name(),
            vulkan_device: active.vulkan_device.map(|device| device.to_string()),
            artifact_sha256: active.spec.sha256,
        })
    }

    pub fn evaluate(
        &self,
        request: &EvaluationRequest,
    ) -> Result<EvaluationReport, VoiceDetectError> {
        self.evaluate_with_cancellation(request, &CancellationToken::new())
    }

    #[allow(clippy::too_many_lines)]
    pub fn evaluate_with_cancellation(
        &self,
        request: &EvaluationRequest,
        cancellation: &CancellationToken,
    ) -> Result<EvaluationReport, VoiceDetectError> {
        cancellation.check()?;
        let manifest: EvaluationManifest =
            serde_json::from_slice(&std::fs::read(&request.manifest_path)?)?;
        manifest.validate()?;
        let base = request
            .manifest_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let enrollment_clips = manifest
            .enrollment
            .iter()
            .map(|entry| entry.clip(base))
            .collect::<Result<Vec<_>, _>>()?;
        let evaluation_clips = manifest
            .evaluation
            .iter()
            .map(|entry| entry.clip(base))
            .collect::<Result<Vec<_>, _>>()?;
        ensure_no_enrollment_evaluation_overlap(
            &enrollment_clips,
            &evaluation_clips,
            cancellation,
        )?;

        if request.use_saved_registry && !manifest.enrollment.is_empty() {
            return Err(VoiceDetectError::InvalidInput(
                "saved registry and manifest enrollment are mutually exclusive".to_owned(),
            ));
        }
        let saved_registry = if request.use_saved_registry {
            let registry = SpeakerRegistry::load(&self.paths.registry_dir.join("speakers.json"))
                .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
            if registry.is_empty() {
                return Err(VoiceDetectError::InvalidInput(
                    "evaluation requires saved identities or manifest enrollment".to_owned(),
                ));
            }
            ensure_saved_registry_disjoint(&registry, &evaluation_clips, cancellation)?;
            Some(registry)
        } else {
            if manifest.enrollment.is_empty() {
                return Err(VoiceDetectError::InvalidInput(
                    "evaluation requires saved identities or manifest enrollment".to_owned(),
                ));
            }
            None
        };

        let mut active = self.active_embedder(&request.backend)?;
        let mut registry = saved_registry.unwrap_or_default();

        let mut identities = BTreeMap::new();
        for (index, clip) in enrollment_clips.into_iter().enumerate() {
            let speaker = manifest.enrollment[index].speaker.clone();
            let sample = active.embed(UtteranceId((index + 1) as u64), &clip, cancellation)?;
            if let Some(id) = identities.get(&speaker).copied() {
                registry
                    .add_sample(id, &sample.embedding)
                    .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
            } else {
                let id = registry
                    .enroll(&speaker, &active.spec, &sample.embedding)
                    .map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
                identities.insert(speaker, id);
            }
        }
        let speaker_count = registry.len();
        let registry = Arc::new(registry);
        let mut evaluated = Vec::with_capacity(evaluation_clips.len());
        for (index, clip) in evaluation_clips.into_iter().enumerate() {
            let sample = active.embed(UtteranceId((index + 1) as u64), &clip, cancellation)?;
            evaluated.push(EvaluatedSample {
                entry: &manifest.evaluation[index],
                embedding: sample.embedding,
                duration_ms: sample.duration_ms,
            });
        }
        active.helper.shutdown()?;

        let thresholds = manifest.threshold_list();
        let rows = evaluation_rows(
            &evaluated,
            &registry,
            manifest.primary_threshold,
            manifest.min_confident_ms,
        )?;
        let mut threshold_reports = Vec::with_capacity(thresholds.len());
        for threshold in thresholds {
            threshold_reports.push(ThresholdEvaluation {
                threshold,
                metrics: evaluation_metrics(
                    &evaluated,
                    &registry,
                    threshold,
                    manifest.min_confident_ms,
                )?,
            });
        }
        Ok(EvaluationReport {
            schema_version: IDENTITY_REPORT_SCHEMA_VERSION,
            synthetic: false,
            encoder_family: ECAPA_ENCODER_FAMILY.to_owned(),
            artifact_sha256: active.spec.sha256,
            speaker_count,
            primary_threshold: manifest.primary_threshold,
            min_confident_ms: manifest.min_confident_ms,
            thresholds: threshold_reports,
            rows,
        })
    }

    fn active_embedder(
        &self,
        request: &BackendRequest,
    ) -> Result<ActiveEmbedder, VoiceDetectError> {
        let saved = crate::settings::SettingsStore::load(&self.paths.settings_file)
            .settings()
            .native
            .clone();
        let (backend, vulkan_device) = match (request.backend.as_deref(), &request.vulkan_pci) {
            (None, None) => (saved.backend, saved.vulkan_device),
            (Some("cpu"), None) => (ComputeBackend::Cpu, None),
            (Some("vulkan") | None, Some(bdf)) => (
                ComputeBackend::Vulkan,
                Some(
                    VulkanPciDevice::from_bdf(bdf)
                        .map_err(|error| VoiceDetectError::InvalidConfig(error.to_string()))?,
                ),
            ),
            (Some("vulkan"), None) => {
                return Err(VoiceDetectError::InvalidConfig(
                    "Vulkan identity operations require an exact PCI BDF".to_owned(),
                ));
            }
            (Some("cpu"), Some(_)) => {
                return Err(VoiceDetectError::InvalidConfig(
                    "CPU selection cannot carry a Vulkan PCI BDF".to_owned(),
                ));
            }
            _ => {
                return Err(VoiceDetectError::InvalidConfig(
                    "backend must be 'cpu' or 'vulkan'".to_owned(),
                ));
            }
        };
        let spec = crate::adapters::voice_detect::ecapa_tdnn_spec(ModelSourceHost::HuggingFace)?;
        let status = ModelCatalog::new(&self.paths.models_dir, vec![spec.clone()]).verify(&spec)?;
        if status.state != crate::ports::ModelInstallState::Ready {
            return Err(VoiceDetectError::ModelMissing(
                "prepare the verified ECAPA model before identity operations".to_owned(),
            ));
        }
        let helper = VoiceDetectHelper::spawn(VoiceDetectConfig::new(
            resolve_voice_detect_helper(&self.paths.installation_root.join("native")),
            self.paths.models_dir.clone(),
        ))?;
        Ok(ActiveEmbedder {
            helper,
            backend,
            vulkan_device,
            spec,
        })
    }

    fn with_registry_lock<T>(
        &self,
        cancellation: &CancellationToken,
        operation: impl FnOnce() -> Result<T, VoiceDetectError>,
    ) -> Result<T, VoiceDetectError> {
        self.paths.ensure_directories()?;
        let lock_path = self.paths.registry_dir.join("speakers.lock");
        let mut lock = fslock::LockFile::open(&lock_path)
            .map_err(|error| VoiceDetectError::Io(error.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cancellation.check()?;
            match lock.try_lock() {
                Ok(true) => break,
                Ok(false) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(false) => {
                    return Err(VoiceDetectError::Timeout(
                        "timed out waiting for the registry writer lock".to_owned(),
                    ));
                }
                Err(error) => return Err(VoiceDetectError::Io(error.to_string())),
            }
        }
        operation()
    }
}

impl ActiveEmbedder {
    fn backend_name(&self) -> String {
        match self.backend {
            ComputeBackend::Cpu => "cpu".to_owned(),
            ComputeBackend::Vulkan => "vulkan".to_owned(),
        }
    }

    fn embed(
        &mut self,
        id: UtteranceId,
        clip: &AudioClip,
        cancellation: &CancellationToken,
    ) -> Result<EmbeddingSample, VoiceDetectError> {
        cancellation.check()?;
        let span = clip.effective_span()?;
        let pcm = clip.read(cancellation)?;
        let embedding = self.helper.embed(
            EmbeddingRequest {
                utterance_id: id,
                span,
                pcm,
                model: self.spec.clone(),
                backend: self.backend,
                vulkan_device: self.vulkan_device,
            },
            cancellation.clone(),
        )?;
        Ok(EmbeddingSample {
            embedding,
            duration_ms: span.duration_ms(),
        })
    }
}

fn validate_enrollment_request(
    registry: &SpeakerRegistry,
    request: &EnrollmentRequest,
) -> Result<(), VoiceDetectError> {
    let display_name = request.display_name.trim();
    if display_name.is_empty()
        || display_name.chars().count() > MAX_DISPLAY_NAME_LEN
        || display_name.chars().any(char::is_control)
    {
        return Err(VoiceDetectError::InvalidInput(
            "display name must be 1..=128 non-control characters".to_owned(),
        ));
    }
    if let Some(raw_id) = request.identity_id {
        let existing = registry.get(IdentityId(raw_id)).ok_or_else(|| {
            VoiceDetectError::InvalidInput("unknown identity for additional sample".to_owned())
        })?;
        if existing.display_name != display_name {
            return Err(VoiceDetectError::InvalidInput(
                "display name does not match the existing identity".to_owned(),
            ));
        }
    }
    Ok(())
}

impl AudioClip {
    fn new(path: PathBuf, start_ms: Option<u64>, end_ms: Option<u64>) -> Self {
        Self {
            path,
            start_ms,
            end_ms,
        }
    }

    fn effective_span(&self) -> Result<TimeSpan, VoiceDetectError> {
        if self.path.as_os_str().is_empty()
            || self.path.to_string_lossy().chars().any(char::is_control)
        {
            return Err(VoiceDetectError::InvalidInput(
                "audio path must be non-empty and contain no controls".to_owned(),
            ));
        }
        let metadata = inspect_wav_fixture(&self.path)?;
        let start = self.start_ms.unwrap_or(0);
        let end = self.end_ms.unwrap_or(metadata.duration_ms);
        let span = TimeSpan::new(start, end)
            .map_err(|error| VoiceDetectError::InvalidInput(error.to_string()))?;
        if span.duration_ms() == 0 || end > metadata.duration_ms {
            return Err(VoiceDetectError::InvalidInput(
                "audio clip must be non-empty and inside the WAV".to_owned(),
            ));
        }
        if span.duration_ms().saturating_mul(16) > MAX_CLIP_SAMPLES as u64 {
            return Err(VoiceDetectError::InvalidInput(
                "identity clips cannot exceed 60 seconds".to_owned(),
            ));
        }
        Ok(span)
    }

    fn audio_sha256(&self, cancellation: &CancellationToken) -> Result<String, VoiceDetectError> {
        let mut file = std::fs::File::open(&self.path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 65_536];
        loop {
            cancellation.check()?;
            let read = std::io::Read::read(&mut file, &mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    fn provenance(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<EnrollmentSource, VoiceDetectError> {
        let span = self.effective_span()?;
        let audio_sha256 = self.audio_sha256(cancellation)?;
        EnrollmentSource::new(audio_sha256, span)
            .map_err(|error| VoiceDetectError::InvalidInput(error.to_string()))
    }

    fn read(&self, cancellation: &CancellationToken) -> Result<Vec<f32>, VoiceDetectError> {
        let span = self.effective_span()?;
        let pcm = read_wav_pcm(&self.path, cancellation.clone())?;
        let start = usize::try_from(span.start_ms.saturating_mul(16)).unwrap_or(usize::MAX);
        let end = usize::try_from(span.end_ms.saturating_mul(16)).unwrap_or(usize::MAX);
        if start >= end || end > pcm.len() {
            return Err(VoiceDetectError::InvalidInput(
                "audio clip does not match the decoded WAV samples".to_owned(),
            ));
        }
        Ok(pcm[start..end].to_vec())
    }
}

fn read_wav_pcm(
    path: &Path,
    cancellation: CancellationToken,
) -> Result<Vec<f32>, VoiceDetectError> {
    let mut stream = WavFixtureStream::open(path, crate::domain::StreamId(1), cancellation)?;
    let mut pcm = Vec::new();
    while let Some(frame) = stream.read_frame()? {
        if pcm.len().saturating_add(frame.samples.len()) > MAX_WAV_SAMPLES {
            return Err(VoiceDetectError::InvalidInput(
                "WAV exceeds the bounded identity audio input".to_owned(),
            ));
        }
        pcm.extend_from_slice(&frame.samples);
    }
    Ok(pcm)
}

impl EnrollmentManifestEntry {
    fn clip(&self, base: &Path) -> Result<AudioClip, VoiceDetectError> {
        let clip = AudioClip::new(base.join(&self.audio_path), self.start_ms, self.end_ms);
        clip.effective_span()?;
        Ok(clip)
    }
}

impl EvaluationManifestEntry {
    fn clip(&self, base: &Path) -> Result<AudioClip, VoiceDetectError> {
        let clip = AudioClip::new(base.join(&self.audio_path), self.start_ms, self.end_ms);
        clip.effective_span()?;
        Ok(clip)
    }
}

impl EvaluationManifest {
    fn validate(&self) -> Result<(), VoiceDetectError> {
        if self.schema_version != IDENTITY_REPORT_SCHEMA_VERSION
            || self.enrollment.len() > MAX_ENROLLMENT_CLIPS
            || self.evaluation.is_empty()
            || self.evaluation.len() > MAX_CLIPS
        {
            return Err(VoiceDetectError::InvalidInput(
                "identity manifest schema or clip bounds are invalid".to_owned(),
            ));
        }
        if !self.primary_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.primary_threshold)
            || self.min_confident_ms == 0
        {
            return Err(VoiceDetectError::InvalidInput(
                "invalid primary threshold or minimum confident duration".to_owned(),
            ));
        }
        if self.thresholds.len() >= MAX_THRESHOLDS
            || self
                .thresholds
                .iter()
                .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return Err(VoiceDetectError::InvalidInput(
                "threshold sweep exceeds its bound or contains an invalid value".to_owned(),
            ));
        }
        let mut ids = BTreeSet::new();
        for id in self
            .enrollment
            .iter()
            .map(|entry| &entry.id)
            .chain(self.evaluation.iter().map(|entry| &entry.id))
        {
            if id.trim().is_empty() || !ids.insert(id) {
                return Err(VoiceDetectError::InvalidInput(
                    "manifest clip IDs must be non-empty and unique".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn threshold_list(&self) -> Vec<f32> {
        let mut thresholds = self.thresholds.clone();
        thresholds.push(self.primary_threshold);
        thresholds.sort_by(f32::total_cmp);
        thresholds.dedup();
        thresholds
    }
}

fn cached_provenance(
    clip: &AudioClip,
    cache: &mut BTreeMap<PathBuf, String>,
    cancellation: &CancellationToken,
) -> Result<EnrollmentSource, VoiceDetectError> {
    let key = std::fs::canonicalize(&clip.path)?;
    let audio_sha256 = if let Some(hash) = cache.get(&key) {
        hash.clone()
    } else {
        // Compute the full-file hash once per canonical path, but never reuse
        // another clip's span when the same WAV is used for multiple entries.
        let hash = clip.audio_sha256(cancellation)?;
        cache.insert(key, hash.clone());
        hash
    };
    EnrollmentSource::new(audio_sha256, clip.effective_span()?)
        .map_err(|error| VoiceDetectError::InvalidInput(error.to_string()))
}

fn ensure_no_enrollment_evaluation_overlap(
    enrollment: &[AudioClip],
    evaluation: &[AudioClip],
    cancellation: &CancellationToken,
) -> Result<(), VoiceDetectError> {
    let mut cache = BTreeMap::new();
    for left in enrollment {
        cancellation.check()?;
        let left_source = cached_provenance(left, &mut cache, cancellation)?;
        for right in evaluation {
            let right_source = cached_provenance(right, &mut cache, cancellation)?;
            if left_source.audio_sha256 == right_source.audio_sha256
                && left_source.start_ms < right_source.end_ms
                && right_source.start_ms < left_source.end_ms
            {
                return Err(VoiceDetectError::InvalidInput(
                    "enrollment and evaluation audio must not overlap".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn ensure_saved_registry_disjoint(
    registry: &SpeakerRegistry,
    evaluation: &[AudioClip],
    cancellation: &CancellationToken,
) -> Result<(), VoiceDetectError> {
    if !registry.has_complete_provenance() {
        return Err(VoiceDetectError::InvalidInput(
            "saved registry lacks complete enrollment audio provenance".to_owned(),
        ));
    }
    let mut cache = BTreeMap::new();
    for clip in evaluation {
        cancellation.check()?;
        let source = cached_provenance(clip, &mut cache, cancellation)?;
        if registry
            .overlaps_enrollment(&source)
            .map_err(|error| VoiceDetectError::Backend(error.to_string()))?
        {
            return Err(VoiceDetectError::InvalidInput(
                "saved-registry evaluation overlaps enrollment audio".to_owned(),
            ));
        }
    }
    Ok(())
}

struct EvaluatedSample<'a> {
    entry: &'a EvaluationManifestEntry,
    embedding: VoiceEmbedding,
    duration_ms: u64,
}

fn resolver(
    registry: &Arc<SpeakerRegistry>,
    threshold: f32,
    min_confident_ms: u64,
) -> Result<IdentityResolver, VoiceDetectError> {
    Ok(IdentityResolver::new(
        Arc::clone(registry),
        EncoderFamily::new(ECAPA_ENCODER_FAMILY)
            .map_err(|error| VoiceDetectError::InvalidConfig(error.to_string()))?,
        threshold,
        min_confident_ms,
    )?)
}

fn classify(
    item: &EvaluatedSample<'_>,
    resolver: &IdentityResolver,
) -> Result<EvaluationRow, VoiceDetectError> {
    let first_slot =
        SpeakerSlot::new(0).map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
    let second_slot =
        SpeakerSlot::new(1).map_err(|error| VoiceDetectError::Backend(error.to_string()))?;
    let attribution = if item.entry.overlap {
        SpeakerAttribution::Overlapping {
            active_slots: vec![first_slot, second_slot],
            overlap_probability: 1.0,
        }
    } else {
        SpeakerAttribution::SlotOnly { slot: first_slot }
    };
    let resolution = resolver.resolve(&item.embedding, &attribution, item.duration_ms)?;
    let (outcome, matched, similarity) = match resolution {
        IdentityResolution::Matched(speaker) => {
            let outcome = if item.entry.overlap {
                EvaluationOutcome::OverlapMisassigned
            } else if let Some(expected) = &item.entry.expected_speaker {
                if expected == &speaker.display_name {
                    EvaluationOutcome::CorrectMatch
                } else {
                    EvaluationOutcome::WrongIdentity
                }
            } else {
                EvaluationOutcome::FalseAcceptance
            };
            (
                outcome,
                Some(speaker.display_name),
                Some(speaker.confidence),
            )
        }
        IdentityResolution::Unresolved {
            best_confidence, ..
        } => {
            let outcome = if item.entry.overlap {
                EvaluationOutcome::OverlapMisassigned
            } else if item.entry.expected_speaker.is_some() {
                EvaluationOutcome::FalseRejection
            } else {
                EvaluationOutcome::CorrectRejection
            };
            (outcome, None, best_confidence)
        }
        IdentityResolution::OverlapPreserved => (EvaluationOutcome::OverlapPreserved, None, None),
        IdentityResolution::FamilyRejected { .. } => {
            let outcome = if item.entry.overlap {
                EvaluationOutcome::OverlapMisassigned
            } else if item.entry.expected_speaker.is_some() {
                EvaluationOutcome::FalseRejection
            } else {
                EvaluationOutcome::CorrectRejection
            };
            (outcome, None, None)
        }
    };
    Ok(EvaluationRow {
        id: item.entry.id.clone(),
        expected_speaker: item.entry.expected_speaker.clone(),
        duration_ms: item.duration_ms,
        overlap: item.entry.overlap,
        outcome,
        best_similarity: similarity,
        matched_speaker: matched,
    })
}

fn evaluation_rows(
    evaluation: &[EvaluatedSample<'_>],
    registry: &Arc<SpeakerRegistry>,
    threshold: f32,
    min_confident_ms: u64,
) -> Result<Vec<EvaluationRow>, VoiceDetectError> {
    let resolver = resolver(registry, threshold, min_confident_ms)?;
    evaluation
        .iter()
        .map(|item| classify(item, &resolver))
        .collect()
}

fn evaluation_metrics(
    evaluation: &[EvaluatedSample<'_>],
    registry: &Arc<SpeakerRegistry>,
    threshold: f32,
    min_confident_ms: u64,
) -> Result<EvaluationMetrics, VoiceDetectError> {
    let rows = evaluation_rows(evaluation, registry, threshold, min_confident_ms)?;
    let mut metrics = EvaluationMetrics {
        total: rows.len(),
        ..Default::default()
    };
    for row in rows {
        match row.outcome {
            EvaluationOutcome::CorrectMatch => metrics.correct_matches += 1,
            EvaluationOutcome::WrongIdentity => metrics.wrong_identities += 1,
            EvaluationOutcome::FalseRejection => metrics.false_rejections += 1,
            EvaluationOutcome::FalseAcceptance => metrics.false_acceptances += 1,
            EvaluationOutcome::CorrectRejection => metrics.correct_rejections += 1,
            EvaluationOutcome::OverlapPreserved => metrics.overlap_preserved += 1,
            EvaluationOutcome::OverlapMisassigned => metrics.overlap_misassigned += 1,
        }
        if row.overlap {
            metrics.overlap_total += 1;
        } else if row.expected_speaker.is_some() {
            metrics.known_total += 1;
        } else {
            metrics.unknown_total += 1;
        }
    }
    metrics.known_match_rate = ratio(
        metrics.correct_matches + metrics.wrong_identities,
        metrics.known_total,
    );
    metrics.known_accuracy = ratio(metrics.correct_matches, metrics.known_total);
    metrics.false_rejection_rate = ratio(metrics.false_rejections, metrics.known_total);
    metrics.false_acceptance_rate = ratio(metrics.false_acceptances, metrics.unknown_total);
    metrics.unknown_rejection_rate = ratio(metrics.correct_rejections, metrics.unknown_total);
    metrics.overlap_preservation_rate = ratio(metrics.overlap_preserved, metrics.overlap_total);
    Ok(metrics)
}

// Clip counts are bounded far below the f64 exact-integer range, so this cast
// does not lose information in any accepted manifest.
#[allow(clippy::cast_precision_loss)]
fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

#[cfg(test)]
mod tests;
