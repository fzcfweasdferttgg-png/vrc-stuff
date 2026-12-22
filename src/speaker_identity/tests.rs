#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use super::*;
use crate::adapters::voice_detect::ecapa_tdnn_spec;
use crate::ports::VoiceEmbedding;
use crate::settings::ModelSourceHost;

fn embedding(vector: Vec<f32>) -> VoiceEmbedding {
    VoiceEmbedding {
        utterance_id: UtteranceId(1),
        encoder_family: EncoderFamily::new(ECAPA_ENCODER_FAMILY).unwrap(),
        vector,
    }
}

fn manifest() -> EvaluationManifest {
    EvaluationManifest {
        schema_version: IDENTITY_REPORT_SCHEMA_VERSION,
        enrollment: Vec::new(),
        evaluation: vec![EvaluationManifestEntry {
            id: "eval-1".to_owned(),
            audio_path: PathBuf::from("eval.wav"),
            expected_speaker: Some("Alice".to_owned()),
            start_ms: None,
            end_ms: None,
            overlap: false,
        }],
        thresholds: vec![0.90, 0.75, 0.90],
        primary_threshold: 0.85,
        min_confident_ms: 500,
    }
}

#[test]
fn manifest_validation_and_threshold_order_are_bounded() {
    let mut value = manifest();
    value.validate().unwrap();
    assert_eq!(value.threshold_list(), vec![0.75, 0.85, 0.90]);
    value.evaluation[0].id = "same".to_owned();
    value.enrollment.push(EnrollmentManifestEntry {
        id: "same".to_owned(),
        speaker: "Alice".to_owned(),
        audio_path: PathBuf::from("enroll.wav"),
        start_ms: None,
        end_ms: None,
    });
    assert!(value.validate().is_err());
    value.enrollment[0].id = "other".to_owned();
    value.thresholds = vec![0.5; MAX_THRESHOLDS];
    assert!(value.validate().is_err());
}

fn write_wav_with_rate(path: &Path, sample_rate: u32, seconds: u64) {
    let mut writer = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for _ in 0..(u64::from(sample_rate) * seconds) {
        writer.write_sample(100_i16).unwrap();
    }
    writer.finalize().unwrap();
}

fn write_test_wav(path: &Path) {
    write_wav_with_rate(path, 16_000, 1);
}

#[test]
fn enrollment_and_evaluation_audio_cannot_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audio.wav");
    write_test_wav(&path);

    let enrollment = AudioClip::new(path.clone(), Some(0), Some(500));
    let disjoint = AudioClip::new(path.clone(), Some(500), Some(1_000));
    ensure_no_enrollment_evaluation_overlap(
        std::slice::from_ref(&enrollment),
        &[disjoint],
        &CancellationToken::new(),
    )
    .unwrap();
    let overlapping = AudioClip::new(path, Some(250), Some(750));
    assert!(
        ensure_no_enrollment_evaluation_overlap(
            &[enrollment],
            &[overlapping],
            &CancellationToken::new()
        )
        .is_err()
    );
}

#[test]
fn saved_registry_rejects_enrollment_overlap_even_through_hardlinks() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source.wav");
    write_test_wav(&source_path);
    let hardlink = dir.path().join("hardlink.wav");
    std::fs::hard_link(&source_path, &hardlink).unwrap();
    let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    let enrollment_clip = AudioClip::new(source_path, Some(0), Some(500));
    let source = enrollment_clip
        .provenance(&CancellationToken::new())
        .unwrap();
    let mut registry = SpeakerRegistry::new();
    registry
        .enroll_persisted(
            &dir.path().join("speakers.json"),
            "Alice",
            &spec,
            &embedding(vec![1.0, 0.0]),
            source,
        )
        .unwrap();
    let eval = AudioClip::new(hardlink, Some(0), Some(500));
    assert!(ensure_saved_registry_disjoint(&registry, &[eval], &CancellationToken::new()).is_err());

    let mut incomplete = SpeakerRegistry::new();
    incomplete
        .enroll("Alice", &spec, &embedding(vec![1.0, 0.0]))
        .unwrap();
    assert!(ensure_saved_registry_disjoint(&incomplete, &[], &CancellationToken::new()).is_err());
}

#[test]
fn concurrent_registry_writers_do_not_lose_enrollments() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    let registry_path = paths.registry_dir.join("speakers.json");
    let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    let mut workers = Vec::new();
    for index in 0..8_u8 {
        let service = SpeakerIdentityService::new(paths.clone());
        let registry_path = registry_path.clone();
        let spec = spec.clone();
        workers.push(std::thread::spawn(move || {
            service
                .with_registry_lock(&CancellationToken::new(), || {
                    let mut registry = SpeakerRegistry::load(&registry_path).unwrap();
                    let source = EnrollmentSource::new(
                        format!("{:x}", sha2::Sha256::digest([index])),
                        TimeSpan::new(0, 1_000).unwrap(),
                    )
                    .unwrap();
                    registry
                        .enroll_persisted(
                            &registry_path,
                            &format!("Speaker{index}"),
                            &spec,
                            &embedding(vec![1.0, 0.0]),
                            source,
                        )
                        .map_err(|error| VoiceDetectError::Backend(error.to_string()))
                })
                .unwrap();
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    let saved = SpeakerRegistry::load(&registry_path).unwrap();
    assert_eq!(saved.len(), 8);
    let mut ids: Vec<u64> = (0..8)
        .filter_map(|index| {
            (0..8).find(|id| {
                saved
                    .get(IdentityId(*id))
                    .is_some_and(|speaker| speaker.display_name == format!("Speaker{index}"))
            })
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn invalid_enrollment_is_rejected_before_model_loading() {
    let dir = tempfile::tempdir().unwrap();
    let service = SpeakerIdentityService::new(AppPaths::under_var_root(dir.path().join("var")));
    let error = service
        .enroll(&EnrollmentRequest {
            display_name: "   ".to_owned(),
            audio_path: PathBuf::from("missing.wav"),
            start_ms: None,
            end_ms: None,
            identity_id: None,
            backend: BackendRequest {
                backend: Some("cpu".to_owned()),
                vulkan_pci: None,
            },
        })
        .unwrap_err();
    assert!(error.to_string().contains("display name"), "{error}");
}

#[test]
fn invalid_evaluation_registry_choices_fail_before_model_loading() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("clip.wav");
    write_test_wav(&wav);
    let service = SpeakerIdentityService::new(AppPaths::under_var_root(dir.path().join("var")));

    let mut manifest = manifest();
    manifest.evaluation[0].audio_path = PathBuf::from("clip.wav");
    manifest.evaluation[0].start_ms = Some(500);
    manifest.evaluation[0].end_ms = Some(1_000);
    manifest.enrollment.push(EnrollmentManifestEntry {
        id: "enroll".to_owned(),
        speaker: "Alice".to_owned(),
        audio_path: PathBuf::from("clip.wav"),
        start_ms: Some(0),
        end_ms: Some(500),
    });
    let manifest_path = dir.path().join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = service
        .evaluate(&EvaluationRequest {
            manifest_path: manifest_path.clone(),
            use_saved_registry: true,
            backend: BackendRequest {
                backend: Some("cpu".to_owned()),
                vulkan_pci: None,
            },
        })
        .unwrap_err();
    assert!(error.to_string().contains("mutually exclusive"), "{error}");

    manifest.enrollment.clear();
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = service
        .evaluate(&EvaluationRequest {
            manifest_path,
            use_saved_registry: false,
            backend: BackendRequest {
                backend: Some("cpu".to_owned()),
                vulkan_pci: None,
            },
        })
        .unwrap_err();
    assert!(
        error.to_string().contains("requires saved identities"),
        "{error}"
    );
}

#[test]
fn wav_clip_boundaries_and_resampling_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    for rate in [16_000, 48_000] {
        let path = dir.path().join(format!("input-{rate}.wav"));
        write_wav_with_rate(&path, rate, 2);
        let duration = inspect_wav_fixture(&path).unwrap().duration_ms;
        let clip = AudioClip::new(path, Some(250), Some(750));
        let pcm = clip.read(&CancellationToken::new()).unwrap();
        assert_eq!(pcm.len(), 8_000);
        assert!(
            pcm.iter()
                .all(|sample| (*sample - 100.0 / 32_768.0).abs() < 0.0001)
        );
        let exact_end = AudioClip::new(
            dir.path().join(format!("input-{rate}.wav")),
            None,
            Some(duration),
        );
        assert_eq!(exact_end.effective_span().unwrap().end_ms, duration);
    }

    let long_path = dir.path().join("sixty-seconds.wav");
    write_wav_with_rate(&long_path, 16_000, 60);
    assert!(
        AudioClip::new(long_path.clone(), None, Some(60_000))
            .effective_span()
            .is_ok()
    );
    assert!(
        AudioClip::new(long_path.clone(), None, Some(60_001))
            .effective_span()
            .is_err()
    );
    assert!(
        AudioClip::new(long_path, Some(1_000), Some(1_000))
            .effective_span()
            .is_err()
    );
}

#[test]
fn classification_distinguishes_wrong_unknown_and_overlap() {
    let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    let mut registry = SpeakerRegistry::new();
    registry
        .enroll("Alice", &spec, &embedding(vec![1.0, 0.0]))
        .unwrap();
    registry
        .enroll("Bob", &spec, &embedding(vec![0.0, 1.0]))
        .unwrap();
    let registry = Arc::new(registry);
    let resolver = resolver(&registry, 0.85, 500).unwrap();

    let entry = EvaluationManifestEntry {
        id: "eval".to_owned(),
        audio_path: PathBuf::from("unused.wav"),
        expected_speaker: Some("Alice".to_owned()),
        start_ms: None,
        end_ms: None,
        overlap: false,
    };
    let correct = classify(
        &EvaluatedSample {
            entry: &entry,
            embedding: embedding(vec![1.0, 0.0]),
            duration_ms: 1_000,
        },
        &resolver,
    )
    .unwrap();
    assert_eq!(correct.outcome, EvaluationOutcome::CorrectMatch);
    assert_eq!(correct.matched_speaker.as_deref(), Some("Alice"));

    let mut wrong_entry = entry.clone();
    wrong_entry.expected_speaker = Some("Bob".to_owned());
    let wrong = classify(
        &EvaluatedSample {
            entry: &wrong_entry,
            embedding: embedding(vec![1.0, 0.0]),
            duration_ms: 1_000,
        },
        &resolver,
    )
    .unwrap();
    assert_eq!(wrong.outcome, EvaluationOutcome::WrongIdentity);

    let mut unknown_entry = entry.clone();
    unknown_entry.expected_speaker = None;
    let unknown = classify(
        &EvaluatedSample {
            entry: &unknown_entry,
            embedding: embedding(vec![1.0, 0.0]),
            duration_ms: 1_000,
        },
        &resolver,
    )
    .unwrap();
    assert_eq!(unknown.outcome, EvaluationOutcome::FalseAcceptance);

    let mut overlap_entry = entry.clone();
    overlap_entry.overlap = true;
    let overlap = classify(
        &EvaluatedSample {
            entry: &overlap_entry,
            embedding: embedding(vec![1.0, 0.0]),
            duration_ms: 1_000,
        },
        &resolver,
    )
    .unwrap();
    assert_eq!(overlap.outcome, EvaluationOutcome::OverlapPreserved);
}
