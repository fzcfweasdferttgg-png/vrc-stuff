//! Opt-in bounded live-audio proof through the complete production pipeline.
//!
//! Requires real models, native helpers, and physical audio. No GUI is used.
//! Environment:
//! - `PROTOTYPE_1_LIVE_SOURCE`: `microphone` or `loopback` (required).
//! - `PROTOTYPE_1_LIVE_DEVICE`: optional exact friendly device name; default otherwise.
//! - `PROTOTYPE_1_LIVE_VULKAN_PCI`: exact BDF; omit for explicit CPU.
//! - `PROTOTYPE_1_LIVE_CAPTURE_MS`: 1,000..120,000 (default 30,000).
//! - `PROTOTYPE_1_LIVE_MIN_JOINED`: 1..20 (default 1).
//! - `PROTOTYPE_1_LIVE_MIN_SLOTS`: 1..8 (default 1).
//! - `PROTOTYPE_1_LIVE_MIN_ELAPSED_MS`: minimum capture before early success.
//! - `PROTOTYPE_1_LIVE_LANGUAGE`: STT language hint (default `auto`).

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    clippy::too_many_lines
)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use prototype_1::adapters::audio::NativeAudioInput;
use prototype_1::adapters::models::{ModelCatalog, whisper_large_v3_turbo_q8_0};
use prototype_1::adapters::sortformer::model::nemotron_3_diarization_q8_0;
use prototype_1::adapters::voice_detect::ecapa_tdnn_spec;
use prototype_1::app::{AppCore, AppIntent, PipelinePhase};
use prototype_1::paths::AppPaths;
use prototype_1::pipeline::build_pipeline_runtime;
use prototype_1::ports::ModelCatalogPort;
use prototype_1::settings::{
    AppSettings, AudioSourceConfig, ComputeBackend, ModelSourceHost, SecretsStore, SettingsStore,
    VulkanPciDevice,
};
use tempfile::tempdir_in;

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn bounded_env<T>(name: &str, default: T, min: T, max: T) -> T
where
    T: std::str::FromStr + PartialOrd + Copy,
    T::Err: std::fmt::Display,
{
    let value = std::env::var(name).map_or(default, |raw| {
        raw.parse::<T>().unwrap_or_else(|error| {
            panic!("{name} must be a valid value: {error}");
        })
    });
    assert!((min..=max).contains(&value), "{name} is outside its bounds");
    value
}

fn selected_backend() -> (ComputeBackend, Option<VulkanPciDevice>) {
    std::env::var("PROTOTYPE_1_LIVE_VULKAN_PCI").map_or((ComputeBackend::Cpu, None), |bdf| {
        let device = VulkanPciDevice::from_bdf(&bdf).expect("valid live Vulkan PCI BDF");
        (ComputeBackend::Vulkan, Some(device))
    })
}

fn stage_model(source: &Path, destination: &Path) {
    assert!(source.is_file(), "model missing at {}", source.display());
    if std::fs::hard_link(source, destination).is_err() {
        std::fs::copy(source, destination).unwrap();
    }
}

fn helper_processes() -> BTreeSet<(String, u32)> {
    let mut processes = BTreeSet::new();
    for image in [
        "prototype-1-sortformer-helper.exe",
        "prototype-1-voice-detect-helper.exe",
    ] {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"])
            .output()
            .unwrap();
        assert!(output.status.success(), "tasklist failed for {image}");
        let listing = String::from_utf8_lossy(&output.stdout);
        let prefix = format!("\"{image}\",");
        for line in listing.lines() {
            if let Some(rest) = line.strip_prefix(&prefix) {
                let pid = rest
                    .split(',')
                    .next()
                    .and_then(|field| field.trim_matches('"').parse::<u32>().ok())
                    .unwrap_or_else(|| panic!("unexpected tasklist row for {image}: {line}"));
                processes.insert((image.to_owned(), pid));
            }
        }
    }
    processes
}

fn assert_no_new_helper_processes(baseline: &BTreeSet<(String, u32)>) {
    let current = helper_processes();
    let leaked: Vec<_> = current.difference(baseline).collect();
    assert!(
        leaked.is_empty(),
        "native helper processes introduced by this run remain alive: {leaked:?}"
    );
}

#[test]
#[ignore = "requires physical audio, native helpers, and verified real models"]
fn bounded_live_microphone_or_loopback_pipeline() {
    let helper_baseline = helper_processes();
    let source_kind = std::env::var("PROTOTYPE_1_LIVE_SOURCE")
        .expect("set PROTOTYPE_1_LIVE_SOURCE to microphone or loopback");
    let device_name = std::env::var("PROTOTYPE_1_LIVE_DEVICE").ok();
    let source = match source_kind.to_ascii_lowercase().as_str() {
        "microphone" | "mic" => AudioSourceConfig::Microphone { device_name },
        "loopback" => AudioSourceConfig::SystemLoopback {
            device_name,
            consent_acknowledged: true,
        },
        _ => panic!("PROTOTYPE_1_LIVE_SOURCE must be microphone or loopback"),
    };
    source.validate().unwrap();
    let capture_ms = bounded_env("PROTOTYPE_1_LIVE_CAPTURE_MS", 30_000_u64, 1_000, 120_000);
    let min_joined = bounded_env("PROTOTYPE_1_LIVE_MIN_JOINED", 1_usize, 1, 20);
    let min_slots = bounded_env("PROTOTYPE_1_LIVE_MIN_SLOTS", 1_usize, 1, 8);
    let min_elapsed_ms = bounded_env("PROTOTYPE_1_LIVE_MIN_ELAPSED_MS", 0_u64, 0, 120_000);
    assert!(
        min_elapsed_ms <= capture_ms,
        "PROTOTYPE_1_LIVE_MIN_ELAPSED_MS exceeds the capture limit"
    );
    let language = std::env::var("PROTOTYPE_1_LIVE_LANGUAGE").unwrap_or_else(|_| "auto".to_owned());
    let (backend, vulkan_device) = selected_backend();

    let target_dir = workspace().join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let dir = tempdir_in(&target_dir).unwrap();
    let paths = AppPaths::for_executable(&dir.path().join("prototype-1.exe")).unwrap();
    paths.ensure_directories().unwrap();

    let diarization_spec = nemotron_3_diarization_q8_0(ModelSourceHost::HuggingFace);
    let stt_spec = whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace);
    let embedding_spec = ecapa_tdnn_spec(ModelSourceHost::HuggingFace).unwrap();
    let sources = [
        (
            workspace().join(
                "../hex-vrc/var/lab/vad-artifact-research/gen2/models/Nemotron-3-Diarization.q8_0.gguf",
            ),
            &diarization_spec,
        ),
        (
            workspace().join("../hex-vrc/var/models/asr/whisper-large-v3-turbo-Q8_0.gguf"),
            &stt_spec,
        ),
        (
            workspace().join("../prototype-1-vendors/voice-detect-lab/models/ecapa-tdnn-voxceleb.gguf"),
            &embedding_spec,
        ),
    ];
    for (source_path, spec) in &sources {
        let destination = paths.models_dir.join(&spec.local_filename);
        stage_model(source_path, &destination);
        let catalog = ModelCatalog::new(&paths.models_dir, vec![(*spec).clone()]);
        assert_eq!(
            catalog.verify(spec).unwrap().state,
            prototype_1::ports::ModelInstallState::Ready
        );
    }

    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            let mut next = AppSettings::default();
            next.native.backend = backend;
            next.native.vulkan_device = vulkan_device;
            next.native.worker_timeout_ms = 120_000;
            next.native.shutdown_timeout_ms = 5_000;
            next.audio.source = source.clone();
            next.translation.source_language = language.clone();
            next.models.diarization = Some(diarization_spec);
            next.models.stt = Some(stt_spec);
            next.models.embeddings = Some(embedding_spec);
            *saved = next;
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let runtime = build_pipeline_runtime(&paths, Some(Box::new(NativeAudioInput::new()))).unwrap();
    let mut core = AppCore::with_audio_input(
        paths,
        settings,
        secrets,
        Box::new(runtime),
        Some(Box::new(NativeAudioInput::new())),
    );

    println!(
        "LIVE_CAPTURE_STARTED source={source_kind} backend={backend:?} device={vulkan_device:?} capture_ms={capture_ms}"
    );
    std::io::stdout().flush().unwrap();
    let started = Instant::now();
    core.dispatch(AppIntent::StartPipeline).unwrap();
    let capture_deadline = started + Duration::from_millis(capture_ms);
    let mut last_progress = Instant::now();
    loop {
        core.poll();
        let current = core.snapshot();
        if matches!(
            current.pipeline.phase,
            PipelinePhase::Idle | PipelinePhase::Failed
        ) {
            break;
        }
        let joined = current.utterances.iter().filter(|row| row.joined).count();
        if joined >= min_joined
            && current.speakers.len() >= min_slots
            && started.elapsed() >= Duration::from_millis(min_elapsed_ms)
        {
            break;
        }
        if Instant::now() >= capture_deadline {
            break;
        }
        if last_progress.elapsed() >= Duration::from_secs(5) {
            println!(
                "LIVE_CAPTURE_PROGRESS rows={} joined={joined} speakers={} elapsed_ms={}",
                current.utterances.len(),
                current.speakers.len(),
                started.elapsed().as_millis()
            );
            last_progress = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if core.snapshot().pipeline.can_stop {
        core.dispatch(AppIntent::StopPipeline).unwrap();
    }
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while core.snapshot().pipeline.phase.is_active() && Instant::now() < stop_deadline {
        core.poll();
        std::thread::sleep(Duration::from_millis(25));
    }

    let snapshot = core.snapshot();
    drop(core);
    assert_no_new_helper_processes(&helper_baseline);
    assert_eq!(
        snapshot.pipeline.phase,
        PipelinePhase::Idle,
        "live pipeline failed or did not stop: {:?}",
        snapshot.pipeline.error
    );
    assert!(
        snapshot.pipeline.error.is_none(),
        "{:?}",
        snapshot.pipeline.error
    );

    let joined: Vec<_> = snapshot
        .utterances
        .iter()
        .filter(|row| row.joined)
        .collect();
    let mut slots: Vec<u8> = snapshot
        .speakers
        .iter()
        .map(|speaker| speaker.slot.index())
        .collect();
    slots.sort_unstable();
    slots.dedup();
    let overlap_rows = snapshot
        .utterances
        .iter()
        .filter(|row| row.overlapping)
        .count();
    println!(
        "{}",
        serde_json::json!({
            "synthetic": false,
            "source": source_kind,
            "backend": backend,
            "vulkan_device": vulkan_device,
            "capture_limit_ms": capture_ms,
            "elapsed_ms": started.elapsed().as_millis(),
            "rows": snapshot.utterances.len(),
            "joined": joined.len(),
            "speaker_slots": slots,
            "overlap_rows": overlap_rows,
        })
    );
    for row in &snapshot.utterances {
        println!(
            "  utt-{} {}..{} ms | {:?} | overlap={} | {:?}",
            row.id.0,
            row.span.start_ms,
            row.span.end_ms,
            row.speaker_label,
            row.overlapping,
            row.source_text
        );
    }
    assert!(
        joined.len() >= min_joined,
        "expected at least {min_joined} joined live utterances, got {}",
        joined.len()
    );
    assert!(
        slots.len() >= min_slots,
        "expected at least {min_slots} live speaker slots, got {slots:?}"
    );
    assert!(
        joined.iter().all(|row| !row.source_text.trim().is_empty()),
        "a joined live utterance contained no STT text"
    );
}
