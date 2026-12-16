//! Opt-in real-model CPU smoke test against the verified `whisper-large-v3-turbo`
//! `Q8_0` artifact and the 16 kHz mono JFK fixture.
//!
//! Default `cargo test` skips this test (no GPU, model, network, or user data
//! required). Run explicitly with:
//!
//! ```bat
//! set PROTOTYPE1_STT_SMOKE=1
//! cargo test --locked --test stt_smoke -- --nocapture
//! ```
//!
//! Optional overrides:
//! - `PROTOTYPE1_STT_MODEL`: path to the verified `whisper-large-v3-turbo-Q8_0.gguf`
//! - `PROTOTYPE1_STT_JFK_WAV`: path to the 16 kHz mono JFK WAV fixture
//! - `PROTOTYPE1_STT_VULKAN_PCI`: exact PCI `BDF` (e.g. `0000:03:00.0`) to also
//!   validate Vulkan execution on a host with a Vulkan ICD.

#![allow(clippy::expect_used, clippy::panic, clippy::cast_precision_loss)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use prototype_1::adapters::models::{ModelCatalog, whisper_large_v3_turbo_q8_0};
use prototype_1::adapters::stt::{BackendSelection, SttRuntimeConfig, TranscribeSttAdapter};
use prototype_1::domain::{TimeSpan, UtteranceId};
use prototype_1::ports::{
    CancellationToken, ModelCatalogPort, PortError, SpeechToTextPort, SttRequest,
};
use prototype_1::settings::{ComputeBackend, ModelSourceHost, VulkanPciDevice};

fn workspace_sibling(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(relative)
}

fn read_jfk_pcm(path: &Path) -> Vec<f32> {
    let mut reader = hound::WavReader::open(path).expect("open JFK WAV fixture");
    let spec = reader.spec();
    assert_eq!(spec.channels, 1, "JFK fixture must be mono");
    assert_eq!(spec.sample_rate, 16_000, "JFK fixture must be 16 kHz");
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    reader
        .samples::<i16>()
        .map(|sample| f32::from(sample.expect("valid i16 PCM sample")) / 32768.0)
        .collect()
}

#[test]
fn cpu_jfk_smoke_with_verified_whisper_artifact() {
    if std::env::var("PROTOTYPE1_STT_SMOKE").as_deref() != Ok("1") {
        eprintln!("skipping opt-in STT smoke test (set PROTOTYPE1_STT_SMOKE=1 to run)");
        return;
    }
    let model_path = std::env::var_os("PROTOTYPE1_STT_MODEL").map_or_else(
        || workspace_sibling("hex-vrc/var/models/asr/whisper-large-v3-turbo-Q8_0.gguf"),
        PathBuf::from,
    );
    let fixture_path = std::env::var_os("PROTOTYPE1_STT_JFK_WAV").map_or_else(
        || workspace_sibling("hex-vrc/var/test-fixtures/jfk.wav"),
        PathBuf::from,
    );
    assert!(
        model_path.is_file(),
        "verified model missing at {}",
        model_path.display()
    );
    assert!(
        fixture_path.is_file(),
        "JFK fixture missing at {}",
        fixture_path.display()
    );

    let models_dir = model_path.parent().expect("model parent directory");
    let spec = whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace);
    let catalog = ModelCatalog::with_default_stt(models_dir);
    let status = catalog.verify(&spec).expect("verify whisper artifact");
    assert_eq!(
        status.state,
        prototype_1::ports::ModelInstallState::Ready,
        "whisper artifact must match exact bytes and SHA-256"
    );

    let pcm = read_jfk_pcm(&fixture_path);
    let duration_ms = (pcm.len() as u64 * 1_000) / 16_000;
    let adapter = TranscribeSttAdapter::new(models_dir, SttRuntimeConfig::default())
        .expect("construct STT adapter");
    let request = SttRequest {
        utterance_id: UtteranceId(1),
        span: TimeSpan::new(0, duration_ms).expect("valid span"),
        pcm: pcm.clone(),
        model: spec.clone(),
        backend: ComputeBackend::Cpu,
        vulkan_device: None,
        source_language: Some("en".to_owned()),
    };

    let started = Instant::now();
    let result = adapter
        .transcribe(request, CancellationToken::new())
        .expect("CPU transcription succeeds");
    let elapsed = started.elapsed();
    eprintln!(
        "CPU JFK smoke: {} samples ({duration_ms} ms) in {:.2?} (RTF {:.2}), text_len={}",
        pcm.len(),
        elapsed,
        elapsed.as_secs_f64() / (pcm.len() as f64 / 16_000.0),
        result.text.len()
    );
    assert_eq!(result.utterance_id, UtteranceId(1));
    let normalized = result.text.to_ascii_lowercase();
    assert!(
        normalized.contains("ask not what your country can do for you"),
        "unexpected JFK transcript: {normalized}"
    );

    if let Ok(bdf) = std::env::var("PROTOTYPE1_STT_VULKAN_PCI") {
        let pci = VulkanPciDevice::from_bdf(&bdf).expect("valid PCI BDF");
        let vulkan_request = SttRequest {
            utterance_id: UtteranceId(2),
            span: TimeSpan::new(0, duration_ms).expect("valid span"),
            pcm,
            model: spec,
            backend: ComputeBackend::Vulkan,
            vulkan_device: Some(pci),
            source_language: Some("en".to_owned()),
        };
        let vk_result = adapter.transcribe(vulkan_request, CancellationToken::new());
        match vk_result {
            Ok(vk) => {
                assert_eq!(vk.utterance_id, UtteranceId(2));
                assert!(
                    vk.text
                        .to_ascii_lowercase()
                        .contains("ask not what your country can do for you")
                );
            }
            Err(PortError::Unavailable(message)) => {
                eprintln!("Vulkan device {bdf} unavailable (no silent CPU fallback): {message}");
            }
            Err(error) => panic!("unexpected Vulkan error: {error}"),
        }
    }
    adapter.shutdown(std::time::Duration::from_secs(5));
}

#[test]
fn explicit_vulkan_selection_never_falls_back_to_cpu_without_icd() {
    let selection = BackendSelection::from_parts(ComputeBackend::Vulkan, None);
    assert!(matches!(selection, Err(PortError::InvalidConfiguration(_))));
}
