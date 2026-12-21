//! Opt-in real-model end-to-end proof over the composed pipeline on explicit CPU
//! or Vulkan: Sortformer (Nemotron `Q8_0`) + transcribe.cpp Whisper `Q8_0` +
//! voice-detect.cpp ECAPA-TDNN on the AMI `ES2004a` multi-speaker fixture.
//!
//! Run explicitly with:
//! ```bat
//! cargo test --locked --test pipeline_real_model -- --ignored --nocapture
//! ```
//!
//! Optional overrides:
//! - `PROTOTYPE_1_NEMOTRON_GGUF`
//! - `PROTOTYPE_1_WHISPER_GGUF`
//! - `PROTOTYPE_1_ECAPA_GGUF`
//! - `PROTOTYPE_1_PIPELINE_VULKAN_PCI`: exact PCI BDF; when set, all three
//!   engines must use that Vulkan device instead of explicit CPU.
//!
//! Default `cargo test` skips this check: no GPU, network, bundled model, or
//! user profile is touched.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::cast_precision_loss
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use prototype_1::adapters::models::whisper_large_v3_turbo_q8_0;
use prototype_1::adapters::sortformer::model::nemotron_3_diarization_q8_0;
use prototype_1::adapters::sortformer::process::SortformerHelperConfig;
use prototype_1::adapters::sortformer::{SortformerPort, SortformerStreamConfig};
use prototype_1::adapters::stt::{SttRuntimeConfig, TranscribeSttAdapter};
use prototype_1::adapters::voice_detect::{
    ECAPA_ENCODER_FAMILY, SpeakerRegistry, VoiceDetectConfig, ecapa_tdnn_spec,
    resolve_voice_detect_helper,
};
use prototype_1::app::{AppCore, AppIntent, PipelinePhase, SpeakerLabel};
use prototype_1::domain::UtteranceId;
use prototype_1::paths::AppPaths;
use prototype_1::pipeline::{
    AdmissionConfig, EmbeddingFactory, PipelineDependencies, SpeakerPipelineRuntime,
    VoiceDetectFactory,
};
use prototype_1::ports::{CancellationToken, EmbeddingRequest, ModelCatalogPort};
use prototype_1::settings::{
    AppSettings, AudioSourceConfig, ComputeBackend, ModelSourceHost, SecretsStore, SettingsStore,
    VulkanPciDevice,
};
use tempfile::tempdir_in;

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn workspace_parent() -> &'static Path {
    workspace().parent().unwrap_or_else(|| Path::new("."))
}

fn resolve_artifact(env_name: &str, packaged_name: &str, fallback: PathBuf) -> PathBuf {
    if let Ok(custom) = std::env::var(env_name) {
        return PathBuf::from(custom);
    }
    let packaged = workspace().join("var/models").join(packaged_name);
    if packaged.is_file() {
        packaged
    } else {
        fallback
    }
}

fn selected_backend() -> (ComputeBackend, Option<VulkanPciDevice>) {
    std::env::var("PROTOTYPE_1_PIPELINE_VULKAN_PCI").map_or((ComputeBackend::Cpu, None), |bdf| {
        let device = VulkanPciDevice::from_bdf(&bdf).expect("valid pipeline Vulkan PCI BDF");
        (ComputeBackend::Vulkan, Some(device))
    })
}

fn stage_model(source: &Path, destination: &Path) {
    assert!(source.is_file(), "model missing at {}", source.display());
    if std::fs::hard_link(source, destination).is_err() {
        std::fs::copy(source, destination).unwrap();
    }
}

fn read_fixture_pcm(path: &Path) -> Vec<f32> {
    let mut reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.sample_rate, 16_000);
    reader
        .samples::<i16>()
        .map(|sample| f32::from(sample.unwrap()) / 32_768.0)
        .collect()
}

fn assert_no_leftover_helpers() {
    for image in [
        "prototype-1-sortformer-helper.exe",
        "prototype-1-voice-detect-helper.exe",
    ] {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {image}"), "/NH"])
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            !listing.contains(image),
            "leftover native helper process: {listing}"
        );
    }
}

#[test]
#[ignore = "requires the native Sortformer and voice-detect helpers plus verified Nemotron, Whisper, and ECAPA GGUFs"]
fn ami_es2004a_full_stt_diarization_embedding_pipeline_with_explicit_backend() {
    let (backend, vulkan_device) = selected_backend();
    let nemotron = resolve_artifact(
        "PROTOTYPE_1_NEMOTRON_GGUF",
        "Nemotron-3-Diarization.q8_0.gguf",
        workspace_parent().join(
            "hex-vrc/var/lab/vad-artifact-research/gen2/models/Nemotron-3-Diarization.q8_0.gguf",
        ),
    );
    let whisper = resolve_artifact(
        "PROTOTYPE_1_WHISPER_GGUF",
        "whisper-large-v3-turbo-Q8_0.gguf",
        workspace_parent().join("hex-vrc/var/models/asr/whisper-large-v3-turbo-Q8_0.gguf"),
    );
    let ecapa = resolve_artifact(
        "PROTOTYPE_1_ECAPA_GGUF",
        "ecapa-tdnn-voxceleb.gguf",
        workspace_parent()
            .join("prototype-1-vendors/voice-detect-lab/models/ecapa-tdnn-voxceleb.gguf"),
    );
    let fixture = workspace().join("var/fixtures/es2004a-10_5-33_6.wav");
    let native_dir = workspace().join("native");

    let diarization_spec = nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace);
    let stt_spec = whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace);
    let embedding_spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();

    eprintln!("step: staging verified models");
    let target_dir = workspace().join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let dir = tempdir_in(&target_dir).unwrap();
    let paths = AppPaths::for_executable(&dir.path().join("prototype-1.exe")).unwrap();
    paths.ensure_directories().unwrap();
    stage_model(
        &nemotron,
        &paths.models_dir.join(&diarization_spec.local_filename),
    );
    stage_model(&whisper, &paths.models_dir.join(&stt_spec.local_filename));
    stage_model(
        &ecapa,
        &paths.models_dir.join(&embedding_spec.local_filename),
    );
    std::fs::copy(
        &fixture,
        paths.fixture_path("es2004a-10_5-33_6.wav").unwrap(),
    )
    .unwrap();

    // Verify all three exact byte counts and SHA-256 digests through the catalog.
    eprintln!("step: verifying SHA-256 of all three models");
    for spec in [&diarization_spec, &stt_spec, &embedding_spec] {
        let status =
            prototype_1::adapters::models::ModelCatalog::new(&paths.models_dir, vec![spec.clone()])
                .verify(spec)
                .unwrap();
        assert_eq!(status.state, prototype_1::ports::ModelInstallState::Ready);
    }

    // Pre-enroll speaker B's clean RTTM turn (11.852..13.372 s) into the exact
    // ECAPA encoder family, plus a cross-family decoy with the same vector.
    let pcm = read_fixture_pcm(&fixture);
    let b_start = (11_852 * 16) as usize;
    let b_end = (13_372 * 16) as usize;
    let helper = VoiceDetectFactory {
        config: VoiceDetectConfig {
            threads: 4,
            ..VoiceDetectConfig::new(
                resolve_voice_detect_helper(&native_dir),
                paths.models_dir.clone(),
            )
        },
    };
    eprintln!("step: computing speaker B pre-enrollment embedding");
    let embedder = helper.create().unwrap();
    let b_embedding = embedder
        .embed(
            EmbeddingRequest {
                utterance_id: UtteranceId(900),
                span: prototype_1::domain::TimeSpan::new(11_852, 13_372).unwrap(),
                pcm: pcm[b_start..b_end].to_vec(),
                model: embedding_spec.clone(),
                backend,
                vulkan_device,
            },
            CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(b_embedding.vector.len(), 192);
    assert_eq!(b_embedding.encoder_family.as_str(), ECAPA_ENCODER_FAMILY);
    eprintln!("step: pre-enrollment embedding ready; starting full pipeline");
    drop(embedder);
    assert_no_leftover_helpers();

    let mut registry = SpeakerRegistry::new();
    let b_id = registry
        .enroll("SpeakerB", &embedding_spec, &b_embedding)
        .unwrap();
    registry
        .save(&paths.registry_dir.join("speakers.json"))
        .unwrap();

    let sortformer = SortformerPort::new(
        prototype_1::adapters::sortformer::resolve_sortformer_helper(&native_dir),
        &paths.models_dir,
        SortformerHelperConfig {
            threads: 14,
            ..Default::default()
        },
        SortformerStreamConfig::default(),
    )
    .unwrap();
    let stt = TranscribeSttAdapter::new(
        &paths.models_dir,
        SttRuntimeConfig {
            queue_capacity: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let voice_config = VoiceDetectConfig {
        threads: 4,
        ..VoiceDetectConfig::new(
            resolve_voice_detect_helper(&native_dir),
            paths.models_dir.clone(),
        )
    };
    let deps = PipelineDependencies {
        diarization: Arc::new(sortformer),
        stt: Arc::new(stt),
        embeddings: Arc::new(VoiceDetectFactory {
            config: voice_config,
        }),
        audio_input: None,
        registry: Arc::new(
            SpeakerRegistry::load(&paths.registry_dir.join("speakers.json")).unwrap(),
        ),
        admission: AdmissionConfig::default(),
        identity_threshold: 0.80,
        min_confident_ms: 500,
    };
    let runtime = SpeakerPipelineRuntime::new(&paths, deps);

    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            let mut next = AppSettings::default();
            next.native.backend = backend;
            next.native.vulkan_device = vulkan_device;
            next.native.worker_timeout_ms = 300_000;
            next.native.shutdown_timeout_ms = 5_000;
            next.audio.source = AudioSourceConfig::WavFixture {
                fixture_name: "es2004a-10_5-33_6.wav".to_owned(),
            };
            next.translation.source_language = "en".to_owned();
            next.models.diarization = Some(diarization_spec);
            next.models.stt = Some(stt_spec);
            next.models.embeddings = Some(embedding_spec);
            *saved = next;
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(paths, settings, secrets, Box::new(runtime));

    let started = Instant::now();
    eprintln!("step: dispatching StartPipeline");
    core.dispatch(AppIntent::StartPipeline).unwrap();
    eprintln!("step: pipeline started; polling events");
    let deadline = Instant::now() + Duration::from_mins(15);
    let mut last_heartbeat = Instant::now();
    while !matches!(
        core.snapshot().pipeline.phase,
        PipelinePhase::Idle | PipelinePhase::Failed
    ) && Instant::now() < deadline
    {
        core.poll();
        if last_heartbeat.elapsed() >= Duration::from_secs(20) {
            let snap = core.snapshot();
            let joined = snap.utterances.iter().filter(|row| row.joined).count();
            eprintln!(
                "[{:.0?}] phase={:?} rows={} joined={}",
                started.elapsed(),
                snap.pipeline.phase,
                snap.utterances.len(),
                joined
            );
            last_heartbeat = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        core.snapshot().pipeline.phase,
        PipelinePhase::Idle,
        "pipeline failed: {:?}",
        core.snapshot().pipeline.error
    );
    assert!(
        core.snapshot().pipeline.error.is_none(),
        "pipeline failed: {:?}",
        core.snapshot().pipeline.error
    );
    assert_no_leftover_helpers();

    let snapshot = core.snapshot();
    let joined: Vec<_> = snapshot
        .utterances
        .iter()
        .filter(|row| row.joined)
        .collect();
    println!(
        "AMI ES2004a full {backend:?} pipeline (device {vulkan_device:?}): {} rows, {} joined in {:.1?}",
        snapshot.utterances.len(),
        joined.len(),
        started.elapsed()
    );
    for row in &snapshot.utterances {
        println!(
            "  utt-{} {:.3}..{:.3}s | {} | conf={:?} | overlap={} | {:?}",
            row.id.0,
            row.span.start_ms as f64 / 1000.0,
            row.span.end_ms as f64 / 1000.0,
            prototype_1::gui::i18n::speaker_label(
                prototype_1::locale::UiLanguage::English,
                &row.speaker_label
            ),
            row.confidence,
            row.overlapping,
            row.source_text
        );
    }

    assert!(
        joined.len() >= 6,
        "expected multiple joined utterances, got {}",
        joined.len()
    );
    let transcript = joined
        .iter()
        .map(|row| row.source_text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let words = transcript.split_whitespace().count();
    assert!(
        words >= 30,
        "unexpectedly short AMI transcript: {transcript}"
    );

    let mut spans: Vec<(u64, u64, bool)> = snapshot
        .utterances
        .iter()
        .map(|row| (row.span.start_ms, row.span.end_ms, row.overlapping))
        .collect();
    spans.sort_unstable();
    spans.dedup();
    assert_eq!(
        spans.len(),
        snapshot.utterances.len(),
        "late final confirmation duplicated an already-dispatched partition"
    );

    let mut slots: Vec<u8> = snapshot
        .speakers
        .iter()
        .map(|summary| summary.slot.index())
        .collect();
    slots.sort_unstable();
    slots.dedup();
    assert!(slots.len() >= 2, "expected at least two Sortformer slots");

    let overlaps: Vec<_> = snapshot
        .utterances
        .iter()
        .filter(|row| row.overlapping)
        .collect();
    assert!(!overlaps.is_empty(), "expected preserved overlap segments");
    for row in overlaps {
        assert!(matches!(row.speaker_label, SpeakerLabel::Overlapping(_)));
    }

    let uncertain: Vec<_> = snapshot
        .utterances
        .iter()
        .filter(|row| row.uncertain && !row.overlapping)
        .collect();
    assert!(
        !uncertain.is_empty(),
        "expected honest uncertain/unknown speakers"
    );

    let matched: Vec<_> = snapshot
        .utterances
        .iter()
        .filter(|row| matches!(row.speaker_label, SpeakerLabel::Registered(_)))
        .collect();
    println!(
        "cross-family decoy rejected; {} utterance(s) matched enrolled SpeakerB (identity {})",
        matched.len(),
        b_id.0
    );
    for row in matched {
        assert_eq!(
            row.speaker_label,
            SpeakerLabel::Registered("SpeakerB".to_owned())
        );
    }
}
