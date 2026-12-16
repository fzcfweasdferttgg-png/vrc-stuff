//! Opt-in real-model end-to-end verification of the Rust Sortformer adapter
//! against the native HXSD helper, the verified Nemotron-3-Diarization `Q8_0`
//! GGUF, and the real AMI `ES2004a` fixture.
//!
//! Run explicitly with:
//! ```bat
//! cargo test --locked --test sortformer_real_model -- --ignored --nocapture
//! ```

// Diagnostic timestamps in this fixture are < 24,000 ms, exactly representable in f64.
#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::cast_precision_loss
)]

use std::path::{Path, PathBuf};

use prototype_1::adapters::sortformer::mapping::map_segments;
use prototype_1::adapters::sortformer::model::nemotron_3_diarization_q8_0;
use prototype_1::adapters::sortformer::protocol::HOP_SAMPLES;
use prototype_1::adapters::sortformer::{
    SegmentThresholds, SortformerPort, SortformerStreamConfig, resolve_sortformer_helper,
};
use prototype_1::adapters::verify::verify_file;
use prototype_1::domain::{SpeakerAttribution, StreamId};
use prototype_1::ports::{CancellationToken, DiarizationConfig, DiarizationSession};
use prototype_1::settings::{ComputeBackend, ModelSourceHost};

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn resolve_model() -> PathBuf {
    if let Ok(custom) = std::env::var("PROTOTYPE_1_NEMOTRON_GGUF") {
        return PathBuf::from(custom);
    }
    let packaged = workspace().join("var/models/Nemotron-3-Diarization.q8_0.gguf");
    if packaged.is_file() {
        packaged
    } else {
        PathBuf::from(
            r"U:\kimi\hex-vrc\var\lab\vad-artifact-research\gen2\models\Nemotron-3-Diarization.q8_0.gguf",
        )
    }
}

fn read_fixture_pcm() -> Vec<f32> {
    let mut reader =
        hound::WavReader::open(workspace().join("var/fixtures/es2004a-10_5-33_6.wav")).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.sample_rate, 16_000);
    assert_eq!(spec.bits_per_sample, 16);
    reader
        .samples::<i16>()
        .map(|sample| f32::from(sample.unwrap()) / 32_768.0)
        .collect()
}

#[test]
#[ignore = "requires the native Sortformer helper and verified Nemotron Q8_0 GGUF"]
fn real_nemotron_q8_0_ami_es2004a_end_to_end() {
    let helper = resolve_sortformer_helper(&workspace().join("native"));
    assert!(helper.is_file(), "helper missing at {}", helper.display());
    let model_path = resolve_model();
    assert!(
        model_path.is_file(),
        "model missing at {}",
        model_path.display()
    );

    let spec = nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace);
    let verification = verify_file(&model_path, &spec, &|| false).unwrap();
    assert_eq!(verification.bytes, 107_012_128);
    assert_eq!(
        verification.sha256,
        "08456d9e22cd9a323c0364d98375f3746d6e68507ebb705cd46438c534c7a3a1"
    );

    let port = SortformerPort::new(
        &helper,
        model_path.parent().unwrap(),
        prototype_1::adapters::sortformer::process::SortformerHelperConfig {
            threads: 14,
            ..Default::default()
        },
        SortformerStreamConfig::default(),
    )
    .unwrap();

    let pcm = read_fixture_pcm();
    let chunk_pattern = [137_usize, 999, 320, 1_501, 64, 2_048, 333, 1_600, 800];

    // Session 1: arbitrary-chunk pushes, mid-stream get_segments, and flush.
    let mut session_a = port
        .open_session(
            &DiarizationConfig {
                stream_id: StreamId(1),
                model: spec.clone(),
                backend: ComputeBackend::Cpu,
                vulkan_device: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(session_a.info().device, "cpu");
    assert_eq!(session_a.info().slice_samples, 11_520);
    assert_eq!(session_a.info().lookahead_samples, 5_120);
    assert_eq!(session_a.info().input_buffer_latency_samples, 16_640);

    let mut session_b = port
        .open_session(
            &DiarizationConfig {
                stream_id: StreamId(2),
                model: spec.clone(),
                backend: ComputeBackend::Cpu,
                vulkan_device: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();

    let mut offset = 0;
    let mut step = 0;
    let mut mid_segments = Vec::new();
    let mut total_frames = 0_u64;
    while offset < pcm.len() {
        let len = chunk_pattern[step % chunk_pattern.len()].min(pcm.len() - offset);
        step += 1;
        let end = offset + len;
        let reply_a = session_a.push_samples(&pcm[offset..end]).unwrap();
        let reply_b = session_b.push_samples(&pcm[offset..end]).unwrap();
        assert_eq!(reply_a, reply_b, "independent streams diverged");
        total_frames += u64::from(reply_a.frame_count);
        assert_eq!(
            reply_a.first_frame_end_sample,
            (reply_a.first_frame + 1) * HOP_SAMPLES
        );
        let tail_active = reply_a.frame_count.checked_sub(1).is_some_and(|idx| {
            reply_a
                .frame_probabilities(idx as usize)
                .iter()
                .any(|&p| p >= 0.5)
        });
        if tail_active && mid_segments.is_empty() && total_frames >= 500 {
            mid_segments = session_a.get_segments().unwrap();
        }
        offset = end;
    }
    assert!(
        mid_segments.iter().any(|event| !event.is_final),
        "mid-stream tail must expose final=false segments"
    );
    let flushed_b = session_b.flush().unwrap();
    assert!(flushed_b.iter().all(|event| event.is_final));
    assert_eq!(
        session_b.next_frame(),
        (pcm.len() / 160) as u64,
        "flush must emit exactly the remaining tail frames"
    );
    session_b.finish().unwrap();

    let flushed_events = session_a.flush().unwrap();
    assert!(flushed_events.iter().all(|event| event.is_final));
    let final_reply_a = session_a.get_segments_reply().unwrap();
    assert!(final_reply_a.flushed);
    let final_events = map_segments(StreamId(1), &final_reply_a).unwrap();
    assert!(final_events.iter().all(|event| event.is_final));
    session_a.finish().unwrap();

    let distinct_slots: Vec<u8> = {
        let mut slots: Vec<u8> = final_events
            .iter()
            .flat_map(|event| event.active.iter().map(|activity| activity.slot.index()))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    };
    assert!(
        distinct_slots.len() >= 3,
        "expected at least 3 Sortformer slots"
    );

    let overlaps: Vec<SpeakerAttribution> = final_events
        .iter()
        .map(prototype_1::ports::DiarizationEvent::attribution)
        .filter_map(Result::ok)
        .filter(|attr| matches!(attr, SpeakerAttribution::Overlapping { .. }))
        .collect();
    assert!(!overlaps.is_empty(), "expected an explicit overlap span");
    for attr in &overlaps {
        assert_eq!(attr.slot(), None, "overlap must never guess a single slot");
    }

    let thresholds = SegmentThresholds::default();
    println!("AMI ES2004a real Q8_0 run: frames={total_frames}, slots={distinct_slots:?}");
    println!("Thresholds: {thresholds:?}");
    for segment in &final_reply_a.segments {
        println!(
            "  native slot={} {:.3}-{:.3}s mean_p={:.3} peak_p={:.3} overlap_ms={} final={}",
            segment.speaker,
            segment.start_ms as f64 / 1000.0,
            segment.end_ms as f64 / 1000.0,
            segment.mean_probability,
            segment.peak_probability,
            segment.overlap_samples / 16,
            segment.final_segment
        );
    }
    for overlap in &final_reply_a.overlaps {
        println!(
            "  native overlap {:.3}-{:.3}s speakers={:?}",
            overlap.start_ms as f64 / 1000.0,
            overlap.end_ms as f64 / 1000.0,
            overlap.speakers
        );
    }
    for event in &final_events {
        println!(
            "  mapped {:?}..{:?} ms | {:?} | overlap_p={:.3} | final={}",
            event.span.start_ms,
            event.span.end_ms,
            event.attribution().unwrap().display_label(),
            event.overlap_probability,
            event.is_final
        );
    }
    let rttm =
        std::fs::read_to_string(workspace().join("var/fixtures/es2004a-10_5-33_6.rttm")).unwrap();
    for line in rttm.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 8 && parts[0] == "SPEAKER" {
            println!("  rttm {} {}..{}s", parts[7], parts[3], parts[4]);
        }
    }
    for event in &final_events {
        assert!(
            event.span.end_ms <= 23_110,
            "event exceeded fixture duration: {event:?}"
        );
    }
}

#[test]
#[ignore = "requires the native Sortformer helper and verified Nemotron Q8_0 GGUF"]
fn app_core_gui_snapshot_shows_real_sortformer_labels_without_leftover_processes() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use prototype_1::adapters::models::ModelCatalog;
    use prototype_1::adapters::sortformer::process::SortformerHelperConfig;
    use prototype_1::adapters::sortformer::runtime::SortformerPipelineRuntime;
    use prototype_1::app::{AppCore, AppIntent, PipelinePhase};
    use prototype_1::paths::AppPaths;
    use prototype_1::settings::{AppSettings, AudioSourceConfig, SecretsStore, SettingsStore};
    use tempfile::tempdir;

    let helper = resolve_sortformer_helper(&workspace().join("native"));
    let model_path = resolve_model();
    let spec = nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace);
    verify_file(&model_path, &spec, &|| false).unwrap();

    let dir = tempdir().unwrap();
    let paths = AppPaths::for_executable(&dir.path().join("prototype-1.exe")).unwrap();
    paths.ensure_directories().unwrap();
    std::fs::copy(
        workspace().join("var/fixtures/es2004a-10_5-33_6.wav"),
        paths.fixture_path("es2004a-10_5-33_6.wav").unwrap(),
    )
    .unwrap();
    std::fs::copy(
        &model_path,
        paths.models_dir.join("Nemotron-3-Diarization.q8_0.gguf"),
    )
    .unwrap();

    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            let mut next = AppSettings::default();
            next.native.backend = ComputeBackend::Cpu;
            next.native.shutdown_timeout_ms = 3_000;
            next.models.diarization = Some(spec);
            *saved = next;
            Ok(())
        })
        .unwrap();
    settings
        .update(|saved| {
            saved.audio.source = AudioSourceConfig::WavFixture {
                fixture_name: "es2004a-10_5-33_6.wav".to_owned(),
            };
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);

    let port = SortformerPort::new(
        &helper,
        &paths.models_dir,
        SortformerHelperConfig {
            threads: 14,
            ..Default::default()
        },
        SortformerStreamConfig::default(),
    )
    .unwrap();
    let runtime = SortformerPipelineRuntime::new(port, &paths, None);
    let catalog = Arc::new(ModelCatalog::with_default_diarization(&paths.models_dir));
    let mut core =
        AppCore::new(paths, settings, secrets, Box::new(runtime)).with_model_catalog(catalog);

    core.dispatch(AppIntent::StartPipeline).unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while core.snapshot().pipeline.phase != PipelinePhase::Idle && Instant::now() < deadline {
        core.poll();
        std::thread::sleep(Duration::from_millis(100));
    }
    let snapshot = core.snapshot();
    assert_eq!(snapshot.pipeline.phase, PipelinePhase::Idle);
    assert!(
        snapshot.pipeline.error.is_none(),
        "{:?}",
        snapshot.pipeline.error
    );
    let labels: Vec<String> = snapshot
        .utterances
        .iter()
        .map(|row| {
            prototype_1::gui::i18n::speaker_label(
                prototype_1::locale::UiLanguage::English,
                &row.speaker_label,
            )
        })
        .collect();
    println!("GUI snapshot rows: {}", labels.len());
    for row in &snapshot.utterances {
        println!(
            "  {}..{} ms | overlapping={} uncertain={} joined={}",
            row.span.start_ms, row.span.end_ms, row.overlapping, row.uncertain, row.joined
        );
    }
    assert!(snapshot.utterances.len() >= 8);
    assert!(snapshot.utterances.iter().any(|row| row.overlapping));
    assert!(
        snapshot
            .utterances
            .iter()
            .any(|row| row.confidence.is_some_and(|c| c > 0.5))
    );
    assert!(snapshot.utterances.iter().all(|row| !row.joined));

    // No leftover Sortformer helper processes after WAV EOF auto-stop.
    let output = std::process::Command::new("tasklist")
        .args([
            "/FI",
            "IMAGENAME eq prototype-1-sortformer-helper.exe",
            "/NH",
        ])
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&output.stdout);
    assert!(
        !listing.contains("prototype-1-sortformer-helper.exe"),
        "leftover helper process: {listing}"
    );
}
