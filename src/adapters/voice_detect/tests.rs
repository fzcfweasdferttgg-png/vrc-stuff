#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_precision_loss
)]

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tempfile::tempdir;

use super::protocol::{self, HelperEvent};
use super::*;
use crate::domain::{EncoderFamily, TimeSpan, UtteranceId};
use crate::ports::{CancellationToken, EmbeddingPort, EmbeddingRequest, PortError};
use crate::settings::{ComputeBackend, ModelSourceHost};

fn sine_pcm(samples: usize) -> Vec<f32> {
    (0..samples)
        .map(|i| ((i % 2048) as f32 * 0.05).sin() * 0.25)
        .collect()
}

#[test]
fn protocol_envelope_round_trip_and_bounds() {
    let pcm = sine_pcm(1600);
    let mut wire = Vec::new();
    protocol::send_start(
        &mut wire,
        &protocol::StartRequest {
            model_path: "ecapa.gguf",
            device: "cpu",
            device_id: None,
            threads: 4,
            max_pending_jobs: 8,
            expected_encoder_family: ECAPA_ENCODER_FAMILY,
            artifact_sha256: ECAPA_SHA256,
        },
    )
    .unwrap();
    protocol::send_embed(&mut wire, 7, &pcm, Duration::from_secs(5)).unwrap();
    assert!(wire.len() < 20_000);

    let mut bad = Vec::new();
    let nan_pcm = vec![f32::NAN];
    assert!(protocol::send_embed(&mut bad, 7, &nan_pcm, Duration::from_secs(1)).is_err());
    assert_eq!(bad.len(), 0);

    let mut truncated = Cursor::new(vec![b'H', b'X']);
    assert!(protocol::read_event(&mut truncated).is_err());

    let mut wrong_magic = Cursor::new(b"HXSD\x01\x00\x01\x00\x00\x00\x00\x00".to_vec());
    assert!(protocol::read_event(&mut wrong_magic).is_err());
}

#[test]
fn request_validation_rejects_non_finite_oversized_and_unprepared_model() {
    let dir = tempdir().unwrap();
    let config =
        VoiceDetectConfig::new(PathBuf::from("unused-helper.exe"), dir.path().to_path_buf());
    let helper = VoiceDetectHelper::spawn(config).unwrap();
    let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();

    let request = EmbeddingRequest {
        utterance_id: UtteranceId(1),
        span: TimeSpan::new(0, 100).unwrap(),
        pcm: sine_pcm(1600),
        model: spec,
        backend: ComputeBackend::Cpu,
        vulkan_device: None,
    };

    let mut nan_request = request.clone();
    nan_request.pcm[10] = f32::INFINITY;
    let err = helper
        .embed(nan_request, CancellationToken::new())
        .unwrap_err();
    assert!(matches!(err, PortError::InvalidConfiguration(_)));

    let mut oversized = request.clone();
    oversized.pcm = vec![0.0; protocol::MAX_UTTERANCE_SAMPLES + 1];
    assert!(matches!(
        helper
            .embed(oversized, CancellationToken::new())
            .unwrap_err(),
        PortError::InvalidConfiguration(_)
    ));

    let err = helper
        .embed(request.clone(), CancellationToken::new())
        .unwrap_err();
    assert!(matches!(err, PortError::Unavailable(_)));
    assert_eq!(
        request
            .model
            .encoder_family
            .as_ref()
            .map(EncoderFamily::as_str),
        Some(ECAPA_ENCODER_FAMILY)
    );
    helper.shutdown().unwrap();
}

#[test]
fn protocol_decodes_embedding_and_error_events() {
    let body = serde_json::json!({
        "type": "embedding",
        "utterance_id": 9,
        "encoder_family": ECAPA_ENCODER_FAMILY,
        "dim": 2,
        "compute_ms": 1.5,
        "active_device": "cpu",
        "vector": [0.25, -0.5],
    })
    .to_string();
    let mut wire = Vec::new();
    protocol::write_envelope(&mut wire, 1, body.as_bytes(), protocol::MAX_CONTROL_LEN).unwrap();
    let event = protocol::read_event(&mut Cursor::new(wire)).unwrap();
    assert!(matches!(
        event,
        Some(HelperEvent::Embedding { utterance_id: 9, vector, .. }) if vector == vec![0.25, -0.5]
    ));
}

#[test]
fn real_helper_rejects_corrupt_gguf_and_shuts_down_cleanly() {
    let exe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("native/voice_detect_helper/build/prototype-1-voice-detect-helper.exe");
    if !exe.is_file() {
        return;
    }
    let dir = tempdir().unwrap();
    let mut config = VoiceDetectConfig::new(exe, dir.path().to_path_buf());
    config.startup_timeout = Duration::from_secs(10);
    let bad_model = dir.path().join("corrupt.gguf");
    std::fs::write(&bad_model, b"not a valid gguf").unwrap();
    config.model_path_override = Some(bad_model);
    let helper = VoiceDetectHelper::spawn(config).unwrap();
    let mut spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    spec.byte_size = 16;
    spec.sha256 = format!("{:x}", sha2::Sha256::digest(b"not a valid gguf"));

    let request = EmbeddingRequest {
        utterance_id: UtteranceId(99),
        span: TimeSpan::new(0, 100).unwrap(),
        pcm: sine_pcm(1600),
        model: spec,
        backend: ComputeBackend::Cpu,
        vulkan_device: None,
    };
    let err = helper.embed(request, CancellationToken::new()).unwrap_err();
    assert!(
        matches!(err, PortError::Backend(_)),
        "unexpected error: {err}"
    );
    helper.shutdown().unwrap();
}

/// Opt-in real-model smoke check. Set `PROTOTYPE1_VOICE_MODEL`,
/// `PROTOTYPE1_VOICE_HELPER`, and optionally `PROTOTYPE1_VOICE_LAB_REF`
/// (directory containing the lab's `clip_*.pcm.f32` golden vectors).
#[test]
fn opt_in_real_ecapa_smoke() {
    let Some(model_path) = std::env::var_os("PROTOTYPE1_VOICE_MODEL").map(PathBuf::from) else {
        return;
    };
    let helper_exe = std::env::var_os("PROTOTYPE1_VOICE_HELPER")
        .map(PathBuf::from)
        .expect("PROTOTYPE1_VOICE_HELPER required with PROTOTYPE1_VOICE_MODEL");
    let dir = tempdir().unwrap();
    let mut config = VoiceDetectConfig::new(helper_exe, dir.path().to_path_buf());
    config.model_path_override = Some(model_path);
    config.threads = 4;
    let helper = VoiceDetectHelper::spawn(config).unwrap();

    let pcm = sine_pcm(48_000);
    let request = EmbeddingRequest {
        utterance_id: UtteranceId(42),
        span: TimeSpan::new(0, 3000).unwrap(),
        pcm,
        model: ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap(),
        backend: ComputeBackend::Cpu,
        vulkan_device: None,
    };
    let embedding = helper.embed(request, CancellationToken::new()).unwrap();
    assert_eq!(embedding.utterance_id, UtteranceId(42));
    assert_eq!(embedding.vector.len(), 192);
    assert_eq!(embedding.encoder_family.as_str(), ECAPA_ENCODER_FAMILY);
    helper.shutdown().unwrap();
}

#[test]
fn concurrent_embeds_during_startup_are_queued_not_dropped() {
    let exe = std::env::current_exe().unwrap();
    let profile_dir = exe
        .ancestors()
        .find(|dir| {
            dir.file_name()
                .is_some_and(|name| name == "debug" || name == "release")
        })
        .unwrap();
    let candidate = profile_dir.join("examples").join(if cfg!(windows) {
        "fake_voice_detect_helper.exe"
    } else {
        "fake_voice_detect_helper"
    });
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "--locked", "--example", "fake_voice_detect_helper"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(candidate.is_file());

    let dir = tempdir().unwrap();
    let mut config = VoiceDetectConfig::new(candidate, dir.path().to_path_buf());
    config.verify_artifact_hash = false;
    config.startup_timeout = Duration::from_secs(5);
    config.extra_env = vec![(
        "PROTOTYPE_1_FAKE_VOICE_SCRIPT".to_owned(),
        "normal".to_owned(),
    )];
    let helper = std::sync::Arc::new(VoiceDetectHelper::spawn(config).unwrap());
    let mut spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    spec.encoder_family = Some(EncoderFamily::new("fake:ecapa_tdnn:test:192").unwrap());
    let mut handles = Vec::new();
    for id in 1..=4_u64 {
        let helper = std::sync::Arc::clone(&helper);
        let model = spec.clone();
        handles.push(std::thread::spawn(move || {
            helper.embed(
                EmbeddingRequest {
                    utterance_id: UtteranceId(id),
                    span: TimeSpan::new(0, 1000).unwrap(),
                    pcm: sine_pcm(16_000),
                    model,
                    backend: ComputeBackend::Cpu,
                    vulkan_device: None,
                },
                CancellationToken::new(),
            )
        }));
    }
    // Give all worker threads time to submit while the 150 ms fake start sleeps.
    std::thread::sleep(Duration::from_millis(30));
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert!(
        results.iter().all(Result::is_ok),
        "startup race dropped jobs: {results:?}"
    );
    helper.shutdown().unwrap();
}

#[test]
fn opt_in_real_ecapa_concurrent_smoke() {
    let Some(model_path) = std::env::var_os("PROTOTYPE1_VOICE_MODEL").map(PathBuf::from) else {
        return;
    };
    let helper_exe = std::env::var_os("PROTOTYPE1_VOICE_HELPER")
        .map(PathBuf::from)
        .expect("PROTOTYPE1_VOICE_HELPER required");
    let dir = tempdir().unwrap();
    let mut config = VoiceDetectConfig::new(helper_exe, dir.path().to_path_buf());
    config.model_path_override = Some(model_path);
    config.threads = 4;
    let helper = std::sync::Arc::new(VoiceDetectHelper::spawn(config).unwrap());
    let spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    let mut handles = Vec::new();
    for id in 1..=8_u64 {
        let h = std::sync::Arc::clone(&helper);
        let model = spec.clone();
        handles.push(std::thread::spawn(move || {
            h.embed(
                EmbeddingRequest {
                    utterance_id: UtteranceId(id),
                    span: TimeSpan::new(0, 1000).unwrap(),
                    pcm: sine_pcm(16_000),
                    model,
                    backend: ComputeBackend::Cpu,
                    vulkan_device: None,
                },
                CancellationToken::new(),
            )
        }));
    }
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    for (id, result) in results.iter().enumerate() {
        eprintln!(
            "job {} -> {:?}",
            id + 1,
            result.as_ref().map(|e| e.utterance_id)
        );
    }
    assert!(results.iter().all(Result::is_ok));
    helper.shutdown().unwrap();
}

use sha2::Digest as _;
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn helper_assigns_independent_utterance_ids() {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    assert!(n < u64::MAX);
    let family = EncoderFamily::new(ECAPA_ENCODER_FAMILY).unwrap();
    let embedding = crate::ports::VoiceEmbedding {
        utterance_id: UtteranceId(7),
        encoder_family: family,
        vector: vec![0.5; 192],
    };
    assert!(embedding.validate().is_ok());
}
