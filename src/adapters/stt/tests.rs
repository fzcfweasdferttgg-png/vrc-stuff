//! Deterministic runtime tests using fake engines: no GPU, model, or network.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};
use transcribe_cpp::CancelToken;

use super::*;
use crate::domain::{TimeSpan, UtteranceId};
use crate::ports::{CancellationToken, PortError, SpeechToTextPort, SttRequest};
use crate::settings::{ComputeBackend, ModelArtifactSpec, ModelRole, VulkanPciDevice};

struct Fixture {
    _dir: TempDir,
    models_dir: PathBuf,
    spec: ModelArtifactSpec,
}

impl Fixture {
    fn new(payload: &[u8]) -> Self {
        let dir = tempdir().unwrap();
        let models_dir = dir.path().join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let local_filename = "fake-stt-q8_0.gguf".to_owned();
        std::fs::write(models_dir.join(&local_filename), payload).unwrap();
        let spec = ModelArtifactSpec {
            id: "fake-whisper".to_owned(),
            role: ModelRole::SpeechToText,
            repository: "owner/models".to_owned(),
            revision: "a".repeat(40),
            remote_path: local_filename.clone(),
            local_filename,
            byte_size: payload.len() as u64,
            sha256: format!("{:x}", Sha256::digest(payload)),
            encoder_family: None,
        };
        Self {
            _dir: dir,
            models_dir,
            spec,
        }
    }

    fn request(&self, id: u64, samples: usize) -> SttRequest {
        SttRequest {
            utterance_id: UtteranceId(id),
            span: TimeSpan::new(0, (samples / 16) as u64).unwrap(),
            pcm: vec![0.0; samples],
            model: self.spec.clone(),
            backend: ComputeBackend::Cpu,
            vulkan_device: None,
            source_language: Some("en".to_owned()),
        }
    }
}

fn test_config() -> SttRuntimeConfig {
    SttRuntimeConfig {
        max_runtimes: 2,
        max_memory_bytes: 1 << 20,
        queue_capacity: 2,
        load_timeout: Duration::from_secs(5),
        inference_timeout: Duration::from_secs(5),
        max_utterance_samples: 1_600,
    }
}

struct FakeLoader {
    calls: Arc<AtomicUsize>,
    make: Arc<dyn Fn() -> Result<Box<dyn SttEngine>, PortError> + Send + Sync>,
}

impl FakeLoader {
    fn new(
        make: impl Fn() -> Result<Box<dyn SttEngine>, PortError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            make: Arc::new(make),
        }
    }

    fn echo() -> Self {
        Self::new(|| {
            Ok(Box::new(EchoEngine {
                seen: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    }
}

impl SttEngineLoader for FakeLoader {
    fn load(
        &self,
        _path: &Path,
        _selection: &BackendSelection,
        _max_samples: usize,
    ) -> Result<Box<dyn SttEngine>, PortError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.make)()
    }
}

struct EchoEngine {
    seen: Arc<Mutex<Vec<usize>>>,
}

impl SttEngine for EchoEngine {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        _cancelled: &CancelToken,
    ) -> Result<String, PortError> {
        self.seen.lock().unwrap().push(samples.len());
        Ok(format!("{}:{}", language.unwrap_or("auto"), samples.len()))
    }
}

#[derive(Default)]
struct Gate {
    started: AtomicBool,
    released: AtomicBool,
}

impl Gate {
    fn wait_started(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "engine never reached the gate");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_released(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.released.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "gate was never released");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Engine that blocks the first call on a gate (ignoring native cancellation)
/// and returns a recognizable stale transcript once released.
struct StaleResultEngine {
    gate: Option<Arc<Gate>>,
    seen: Arc<Mutex<Vec<usize>>>,
}

impl SttEngine for StaleResultEngine {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        _cancelled: &CancelToken,
    ) -> Result<String, PortError> {
        if let Some(gate) = self.gate.take() {
            gate.started.store(true, Ordering::SeqCst);
            gate.wait_released();
        }
        self.seen.lock().unwrap().push(samples.len());
        Ok(format!(
            "stale-or-fresh:{}:{}",
            language.unwrap_or("auto"),
            samples.len()
        ))
    }
}

/// Engine whose first call waits for the native cancel token and then returns
/// a partial transcript that must be discarded as cancelled.
struct CancelAwareEngine {
    observed_native_cancel: Arc<AtomicBool>,
}

impl SttEngine for CancelAwareEngine {
    fn transcribe(
        &mut self,
        _samples: &[f32],
        _language: Option<&str>,
        cancelled: &CancelToken,
    ) -> Result<String, PortError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancelled.is_cancelled() {
            assert!(Instant::now() < deadline, "native cancel token never fired");
            thread::sleep(Duration::from_millis(1));
        }
        self.observed_native_cancel.store(true, Ordering::SeqCst);
        // Even if a native engine returns a partial transcript after abort,
        // the handle must discard it as a cancelled/stale result.
        Ok("partial transcript after abort".to_owned())
    }
}

struct PanicOnceEngine {
    first: bool,
}

impl SttEngine for PanicOnceEngine {
    fn transcribe(
        &mut self,
        samples: &[f32],
        _language: Option<&str>,
        _cancelled: &CancelToken,
    ) -> Result<String, PortError> {
        if self.first {
            self.first = false;
            panic!("engine exploded");
        }
        Ok(format!("{}", samples.len()))
    }
}

fn build_adapter(
    fixture: &Fixture,
    loader: FakeLoader,
    config: SttRuntimeConfig,
) -> TranscribeSttAdapter {
    let runtimes = SttRuntimes::new(&fixture.models_dir, Arc::new(loader), config).unwrap();
    TranscribeSttAdapter::with_runtimes(Arc::new(runtimes))
}

#[test]
fn missing_or_unverified_artifact_never_reaches_the_engine_loader() {
    let fixture = Fixture::new(b"weights");
    let empty = tempdir().unwrap();
    let loader = FakeLoader::echo();
    let calls = Arc::clone(&loader.calls);
    let runtimes = SttRuntimes::new(empty.path(), Arc::new(loader), test_config()).unwrap();
    let adapter = TranscribeSttAdapter::with_runtimes(Arc::new(runtimes));
    let error = adapter
        .transcribe(fixture.request(1, 16), CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, PortError::Unavailable(_)), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mut bad_spec = fixture.spec.clone();
    bad_spec.sha256 = "00".repeat(32);
    let mut request = fixture.request(2, 16);
    request.model = bad_spec;
    let loader = FakeLoader::echo();
    let adapter = build_adapter(&fixture, loader, test_config());
    let error = adapter
        .transcribe(request, CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, PortError::Backend(_)), "{error}");
}

#[test]
fn equal_keys_share_one_load_and_vulkan_device_keys_are_exact() {
    let fixture = Fixture::new(b"weights");
    let loader = FakeLoader::echo();
    let calls = Arc::clone(&loader.calls);
    let adapter = build_adapter(&fixture, loader, test_config());
    let first = adapter
        .transcribe(fixture.request(1, 16), CancellationToken::new())
        .unwrap();
    let second = adapter
        .transcribe(fixture.request(2, 32), CancellationToken::new())
        .unwrap();
    assert_eq!(first.text, "en:16");
    assert_eq!(second.text, "en:32");
    assert_eq!(first.utterance_id, UtteranceId(1));
    assert_eq!(second.utterance_id, UtteranceId(2));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Distinct model ids in the same models_dir get separate owners until the
    // two-runtime cap is reached.
    let mut second_spec = fixture.spec.clone();
    second_spec.id = "fake-whisper-2".to_owned();
    second_spec.local_filename = "fake-stt-2.gguf".to_owned();
    second_spec.remote_path = second_spec.local_filename.clone();
    std::fs::write(
        fixture.models_dir.join(&second_spec.local_filename),
        b"weights",
    )
    .unwrap();
    let second_key = SttModelKey {
        artifact_id: second_spec.id.clone(),
        artifact_sha256: second_spec.sha256.clone(),
        selection: BackendSelection::Cpu,
    };
    assert!(
        adapter
            .runtimes()
            .acquire(&second_key, &second_spec)
            .is_ok()
    );

    let mut third_spec = second_spec.clone();
    third_spec.id = "fake-whisper-3".to_owned();
    third_spec.local_filename = "fake-stt-3.gguf".to_owned();
    std::fs::write(
        fixture.models_dir.join(&third_spec.local_filename),
        b"weights",
    )
    .unwrap();
    let third_key = SttModelKey {
        artifact_id: third_spec.id.clone(),
        artifact_sha256: third_spec.sha256.clone(),
        selection: BackendSelection::Cpu,
    };
    let error = adapter
        .runtimes()
        .acquire(&third_key, &third_spec)
        .unwrap_err();
    assert!(matches!(error, PortError::Unavailable(_)), "{error}");

    let pci = VulkanPciDevice::from_bdf("0000:03:00.0").unwrap();
    let vk_key = SttModelKey {
        artifact_id: fixture.spec.id.clone(),
        artifact_sha256: fixture.spec.sha256.clone(),
        selection: BackendSelection::Vulkan {
            device_id: pci.to_string(),
        },
    };
    let error = adapter
        .runtimes()
        .acquire(&vk_key, &fixture.spec)
        .unwrap_err();
    // Either the runtime cap is full or Vulkan is unavailable; it never
    // silently falls back to the loaded CPU owner.
    assert!(
        matches!(error, PortError::Unavailable(_) | PortError::Backend(_)),
        "{error}"
    );
}

#[test]
fn audio_duration_is_bounded_before_queueing() {
    let fixture = Fixture::new(b"weights");
    let adapter = build_adapter(&fixture, FakeLoader::echo(), test_config());
    assert!(
        adapter
            .transcribe(fixture.request(1, 0), CancellationToken::new())
            .is_err()
    );
    assert!(
        adapter
            .transcribe(fixture.request(2, 1_601), CancellationToken::new())
            .is_err()
    );
    let mut non_finite = fixture.request(3, 16);
    non_finite.pcm[3] = f32::NAN;
    assert!(
        adapter
            .transcribe(non_finite, CancellationToken::new())
            .is_err()
    );
    let mut long_span = fixture.request(4, 16);
    long_span.span = TimeSpan::new(0, 120_000).unwrap();
    assert!(
        adapter
            .transcribe(long_span, CancellationToken::new())
            .is_err()
    );
    assert_eq!(
        adapter
            .transcribe(fixture.request(5, 1_600), CancellationToken::new())
            .unwrap()
            .text,
        "en:1600"
    );
}

#[test]
fn pre_cancelled_request_never_reaches_the_engine() {
    let fixture = Fixture::new(b"weights");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_in = Arc::clone(&seen);
    let loader = FakeLoader::new(move || {
        Ok(Box::new(EchoEngine {
            seen: Arc::clone(&seen_in),
        }))
    });
    let adapter = build_adapter(&fixture, loader, test_config());
    let token = CancellationToken::new();
    token.cancel();
    let error = adapter
        .transcribe(fixture.request(1, 16), token)
        .unwrap_err();
    assert_eq!(error, PortError::Cancelled);
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn in_flight_cancellation_signals_native_token_and_discards_partial_result() {
    let fixture = Fixture::new(b"weights");
    let observed = Arc::new(AtomicBool::new(false));
    let observed_in = Arc::clone(&observed);
    let loader = FakeLoader::new(move || {
        Ok(Box::new(CancelAwareEngine {
            observed_native_cancel: Arc::clone(&observed_in),
        }))
    });
    let adapter = Arc::new(build_adapter(&fixture, loader, test_config()));
    let token = CancellationToken::new();
    let worker = {
        let adapter = Arc::clone(&adapter);
        let token = token.clone();
        thread::spawn(move || adapter.transcribe(fixture.request(1, 16), token))
    };
    thread::sleep(Duration::from_millis(30));
    token.cancel();
    let error = worker.join().unwrap().unwrap_err();
    assert_eq!(error, PortError::Cancelled);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !observed.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        observed.load(Ordering::SeqCst),
        "native token observed cancellation"
    );
}

#[test]
fn cancelled_and_timed_out_jobs_never_leak_stale_results_into_later_utterances() {
    let fixture = Fixture::new(b"weights");
    let gate = Arc::new(Gate::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let gate_in = Arc::clone(&gate);
    let seen_in = Arc::clone(&seen);
    let loader = FakeLoader::new(move || {
        Ok(Box::new(StaleResultEngine {
            gate: Some(Arc::clone(&gate_in)),
            seen: Arc::clone(&seen_in),
        }))
    });
    let config = SttRuntimeConfig {
        queue_capacity: 1,
        inference_timeout: Duration::from_millis(80),
        ..test_config()
    };
    let adapter = Arc::new(build_adapter(&fixture, loader, config));

    // 1) First job blocks in the engine; it will time out on the caller side.
    let first = adapter
        .clone()
        .transcribe(fixture.request(1, 16), CancellationToken::new());
    gate.wait_started();
    let error = first.unwrap_err();
    assert_eq!(
        error,
        PortError::Timeout("STT inference timed out".to_owned())
    );

    // 2) Queue a second job behind the stuck first job, then cancel it while
    //    it is still queued: it must return Cancelled promptly and never run.
    let queued_adapter = Arc::clone(&adapter);
    let queued_token = CancellationToken::new();
    let queued_token_in = queued_token.clone();
    let (queued_tx, queued_rx) = std::sync::mpsc::channel();
    let queued_request = fixture.request(2, 32);
    let queued = thread::spawn(move || {
        let result = queued_adapter.transcribe(queued_request, queued_token_in);
        queued_tx.send(result).unwrap();
    });
    thread::sleep(Duration::from_millis(30));
    queued_token.cancel();
    let error = queued_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap_err();
    assert_eq!(error, PortError::Cancelled);
    queued.join().unwrap();

    // 3) Release the stuck engine. Its late "stale" result for utterance 1 is
    //    discarded; once the worker pops the cancelled queued closure from the
    //    bounded channel, utterance 3 gets only its own fresh result.
    gate.released.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(2);
    let fresh = loop {
        match adapter.transcribe(fixture.request(3, 64), CancellationToken::new()) {
            Ok(result) => break result,
            Err(PortError::Unavailable(message))
                if message.contains("queue is full") && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("unexpected transcription error: {error}"),
        }
    };
    assert_eq!(fresh.utterance_id, UtteranceId(3));
    assert_eq!(fresh.text, "stale-or-fresh:en:64");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![16, 64],
        "cancelled queued job never ran"
    );
}

#[test]
fn panicking_engine_is_contained_and_poisoned() {
    let fixture = Fixture::new(b"weights");
    let loader = FakeLoader::new(|| Ok(Box::new(PanicOnceEngine { first: true })));
    let adapter = build_adapter(&fixture, loader, test_config());
    let error = adapter
        .transcribe(fixture.request(1, 16), CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, PortError::Backend(ref message) if message.contains("panicked")));
    let error = adapter
        .transcribe(fixture.request(2, 16), CancellationToken::new())
        .unwrap_err();
    assert!(matches!(error, PortError::Backend(ref message) if message.contains("poisoned")));
}

#[test]
fn backend_and_model_role_mismatches_are_rejected() {
    let fixture = Fixture::new(b"weights");
    let adapter = build_adapter(&fixture, FakeLoader::echo(), test_config());
    let mut request = fixture.request(1, 16);
    request.backend = ComputeBackend::Vulkan;
    request.vulkan_device = None;
    assert!(matches!(
        adapter.transcribe(request, CancellationToken::new()),
        Err(PortError::InvalidConfiguration(_))
    ));
    let mut request = fixture.request(2, 16);
    request.model.role = ModelRole::Embeddings;
    assert!(matches!(
        adapter.transcribe(request, CancellationToken::new()),
        Err(PortError::InvalidConfiguration(_))
    ));
}
