//! Deterministic fakes for the composed pipeline: lifecycle, parallel STT +
//! embedding execution, resource admission, no silent CPU fallback,
//! cancellation, timeouts, late/stale results, and exact-family identity.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;

use super::admission::AdmissionConfig;
use super::identity::{IdentityResolution, IdentityResolver};
use super::jobs::{JobMessage, JobSupervisor};
use super::{PipelineDependencies, SpeakerPipelineRuntime};
use crate::adapters::models::ModelCatalog;
use crate::adapters::voice_detect::{ECAPA_ENCODER_FAMILY, SpeakerRegistry};
use crate::app::{AppCore, AppIntent, NoticeCode, PipelinePhase, SpeakerLabel};
use crate::domain::{
    EncoderFamily, SpeakerAttribution, SpeakerSlot, StreamId, TimeSpan, UtteranceId,
};
use crate::paths::AppPaths;
use crate::ports::{
    AudioDeviceInfo, AudioInputPort, AudioStream, AudioStreamConfig, CancellationToken,
    DiarizationConfig, DiarizationEvent, DiarizationPort, DiarizationSession, EmbeddingPort,
    EmbeddingRequest, ModelCatalogPort, ModelInstallState, PipelineEvent, PipelineLaunchConfig,
    PipelineRuntime, PortError, SpeakerActivity, SpeechToTextPort, SttRequest, SttResult,
    VoiceEmbedding,
};
use crate::settings::{
    AppSettings, AudioSourceConfig, ComputeBackend, ModelArtifactSpec, ModelRole, ModelSourceHost,
    SecretsStore, SettingsStore, VulkanPciDevice,
};

fn family(name: &str) -> EncoderFamily {
    EncoderFamily::new(name).unwrap()
}

fn spec(role: ModelRole, family_name: Option<&str>) -> ModelArtifactSpec {
    ModelArtifactSpec {
        id: format!("fake-{role:?}"),
        role,
        repository: "fake/models".to_owned(),
        revision: "a".repeat(40),
        remote_path: "model.gguf".to_owned(),
        local_filename: format!("{role:?}.gguf"),
        byte_size: 64,
        sha256: "b".repeat(64),
        encoder_family: family_name.map(family),
    }
}

fn fake_settings(backend: ComputeBackend) -> AppSettings {
    let mut settings = AppSettings::default();
    settings.native.backend = backend;
    settings.native.worker_timeout_ms = 1_000;
    settings.native.shutdown_timeout_ms = 300;
    settings.audio.source = AudioSourceConfig::WavFixture {
        fixture_name: "fixture.wav".to_owned(),
    };
    settings.models.diarization = Some(spec(ModelRole::Diarization, None));
    settings.models.stt = Some(spec(ModelRole::SpeechToText, None));
    settings.models.embeddings = Some(spec(ModelRole::Embeddings, Some(ECAPA_ENCODER_FAMILY)));
    settings
}

fn write_tiny_wav(paths: &AppPaths, samples: usize) {
    paths.ensure_directories().unwrap();
    for role in [ModelRole::SpeechToText, ModelRole::Embeddings] {
        std::fs::write(paths.models_dir.join(format!("{role:?}.gguf")), b"fake").unwrap();
    }
    let mut wav = Vec::new();
    let byte_len = u32::try_from(samples * 2).unwrap();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + byte_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.extend_from_slice(&32_000_u32.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&byte_len.to_le_bytes());
    for index in 0..samples {
        let value = if index % 2 == 0 {
            1_000_i16
        } else {
            -1_000_i16
        };
        wav.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(paths.fixture_path("fixture.wav").unwrap(), wav).unwrap();
}

fn diarization_event(
    stream: u64,
    start_ms: u64,
    end_ms: u64,
    slots: &[u8],
    is_final: bool,
) -> DiarizationEvent {
    let span = TimeSpan::new(start_ms, end_ms).unwrap();
    DiarizationEvent {
        stream_id: StreamId(stream),
        span,
        active: slots
            .iter()
            .map(|&index| SpeakerActivity {
                slot: SpeakerSlot::new(index).unwrap(),
                span,
                probability: 0.9,
            })
            .collect(),
        overlap_probability: if slots.len() > 1 { 0.85 } else { 0.0 },
        is_final,
    }
}

struct ConcurrencyGate {
    arrived: Mutex<usize>,
    changed: Condvar,
    observed_parallel: AtomicBool,
}

impl ConcurrencyGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            arrived: Mutex::new(0),
            changed: Condvar::new(),
            observed_parallel: AtomicBool::new(false),
        })
    }

    /// Wait briefly for a peer worker so a sequential STT->embed barrier is
    /// detected without ever deadlocking if one stage is skipped (overlap).
    fn arrive_and_wait(&self, target: usize) {
        let mut count = self.arrived.lock().unwrap();
        *count += 1;
        if *count >= target {
            self.observed_parallel.store(true, Ordering::SeqCst);
        }
        self.changed.notify_all();
        let _ = self
            .changed
            .wait_timeout_while(count, Duration::from_millis(500), |c| *c < target)
            .unwrap();
    }
}

struct ScriptedDiarization {
    pushed_samples: u64,
    events: Vec<DiarizationEvent>,
    finished: bool,
    fail_error: Option<PortError>,
}

impl DiarizationSession for ScriptedDiarization {
    fn push_audio(
        &mut self,
        frame: crate::ports::PcmFrame,
    ) -> Result<Vec<DiarizationEvent>, PortError> {
        if let Some(error) = &self.fail_error {
            return Err(error.clone());
        }
        self.pushed_samples += frame.samples.len() as u64;
        let end_ms = (self.pushed_samples * 1_000) / 16_000;
        // Like the real Sortformer adapter, only emit partitions that fit
        // inside the audio timeline processed so far.
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.events)
            .into_iter()
            .partition(|event| event.span.end_ms <= end_ms);
        self.events = waiting;
        Ok(ready)
    }

    fn get_segments(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        Ok(Vec::new())
    }

    fn flush(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    fn finish(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        self.finished = true;
        Ok(std::mem::take(&mut self.events))
    }
}

struct ScriptedDiarizationPort {
    session: Mutex<Option<ScriptedDiarization>>,
    backend_error: Option<PortError>,
}

impl DiarizationPort for ScriptedDiarizationPort {
    fn create_session(
        &self,
        _config: DiarizationConfig,
        _cancellation: CancellationToken,
    ) -> Result<Box<dyn DiarizationSession>, PortError> {
        if let Some(error) = &self.backend_error {
            return Err(error.clone());
        }
        let session =
            self.session.lock().unwrap().take().ok_or_else(|| {
                PortError::Unavailable("fake diarization session exhausted".into())
            })?;
        Ok(Box::new(session))
    }
}

struct SliceAudioInput {
    frame_samples: usize,
}

impl AudioInputPort for SliceAudioInput {
    fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
        Ok(Vec::new())
    }

    fn open_stream(
        &self,
        config: AudioStreamConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        let path = config.fixture_path.unwrap();
        let mut reader = hound::WavReader::open(path).unwrap();
        let pcm: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32_768.0)
            .collect();
        Ok(Box::new(SliceAudioStream {
            stream_id: config.stream_id,
            pcm,
            cursor: 0,
            frame_samples: self.frame_samples,
            cancellation,
        }))
    }
}

struct SliceAudioStream {
    stream_id: StreamId,
    pcm: Vec<f32>,
    cursor: usize,
    frame_samples: usize,
    cancellation: CancellationToken,
}

impl AudioStream for SliceAudioStream {
    fn read_frame(&mut self) -> Result<Option<crate::ports::PcmFrame>, PortError> {
        if self.cancellation.is_cancelled() {
            return Err(PortError::Cancelled);
        }
        if self.cursor >= self.pcm.len() {
            return Ok(None);
        }
        let end = (self.cursor + self.frame_samples).min(self.pcm.len());
        let start_ms = u64::try_from(self.cursor * 1_000 / 16_000).unwrap();
        let samples = self.pcm[self.cursor..end].to_vec();
        self.cursor = end;
        Ok(Some(crate::ports::PcmFrame {
            stream_id: self.stream_id,
            start_ms,
            samples,
        }))
    }

    fn cancel(&mut self) {
        self.cancellation.cancel();
    }
}

struct FakeStt {
    calls: Mutex<Vec<SttRequest>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    delay: Duration,
    gate: Option<Arc<ConcurrencyGate>>,
    ignore_cancel: bool,
    error: Option<PortError>,
    text: String,
}

impl SpeechToTextPort for FakeStt {
    fn transcribe(
        &self,
        request: SttRequest,
        cancellation: CancellationToken,
    ) -> Result<SttResult, PortError> {
        self.calls.lock().unwrap().push(request.clone());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.arrive_and_wait(2);
        }
        if !self.delay.is_zero() {
            let deadline = Instant::now() + self.delay;
            while Instant::now() < deadline {
                if !self.ignore_cancel && cancellation.is_cancelled() {
                    self.active.fetch_sub(1, Ordering::SeqCst);
                    return Err(PortError::Cancelled);
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(SttResult {
            utterance_id: request.utterance_id,
            text: self.text.clone(),
        })
    }
}

struct FakeEmbeddings {
    calls: Mutex<Vec<EmbeddingRequest>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    delay: Duration,
    gate: Option<Arc<ConcurrencyGate>>,
    vector: Vec<f32>,
    override_family: Option<EncoderFamily>,
}

impl EmbeddingPort for FakeEmbeddings {
    fn embed(
        &self,
        request: EmbeddingRequest,
        cancellation: CancellationToken,
    ) -> Result<VoiceEmbedding, PortError> {
        self.calls.lock().unwrap().push(request.clone());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.arrive_and_wait(2);
        }
        if !self.delay.is_zero() {
            let deadline = Instant::now() + self.delay;
            while Instant::now() < deadline {
                if cancellation.is_cancelled() {
                    self.active.fetch_sub(1, Ordering::SeqCst);
                    return Err(PortError::Cancelled);
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(VoiceEmbedding {
            utterance_id: request.utterance_id,
            encoder_family: self
                .override_family
                .clone()
                .unwrap_or_else(|| family(ECAPA_ENCODER_FAMILY)),
            vector: self.vector.clone(),
        })
    }
}

fn dependencies(
    diarization: ScriptedDiarization,
    stt: Arc<FakeStt>,
    embedder: Arc<FakeEmbeddings>,
    registry: SpeakerRegistry,
) -> PipelineDependencies {
    PipelineDependencies {
        diarization: Arc::new(ScriptedDiarizationPort {
            session: Mutex::new(Some(diarization)),
            backend_error: None,
        }),
        stt,
        embeddings: Arc::new(move || -> Result<Arc<dyn EmbeddingPort>, PortError> {
            Ok(embedder.clone() as Arc<dyn EmbeddingPort>)
        }),
        audio_input: Some(Arc::new(SliceAudioInput {
            frame_samples: 3_200,
        })),
        registry: Arc::new(registry),
        admission: AdmissionConfig::default(),
        identity_threshold: 0.85,
        min_confident_ms: 250,
    }
}

fn wait_for_phase(core: &mut AppCore, expected: PipelinePhase, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while core.snapshot().pipeline.phase != expected && Instant::now() < deadline {
        core.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        core.snapshot().pipeline.phase == expected,
        "phase error: {:?}",
        core.snapshot().pipeline.error
    );
    assert_eq!(core.snapshot().pipeline.phase, expected);
}

fn single_slot_registry() -> SpeakerRegistry {
    let mut registry = SpeakerRegistry::new();
    let alice = VoiceEmbedding {
        utterance_id: UtteranceId(1),
        encoder_family: family(ECAPA_ENCODER_FAMILY),
        vector: vec![1.0, 0.0, 0.0],
    };
    registry
        .enroll(
            "Alice",
            &spec(ModelRole::Embeddings, Some(ECAPA_ENCODER_FAMILY)),
            &alice,
        )
        .unwrap();
    registry
}

struct LoopbackAudioInput {
    saw_consented_loopback: Arc<AtomicBool>,
}

impl AudioInputPort for LoopbackAudioInput {
    fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
        Ok(Vec::new())
    }

    fn open_stream(
        &self,
        config: AudioStreamConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        if config.fixture_path.is_some() {
            return Err(PortError::InvalidConfiguration(
                "loopback source must not carry a fixture_path".to_owned(),
            ));
        }
        let AudioSourceConfig::SystemLoopback {
            consent_acknowledged: true,
            ..
        } = &config.source
        else {
            return Err(PortError::InvalidConfiguration(
                "loopback source requires consent_acknowledged".to_owned(),
            ));
        };
        self.saw_consented_loopback.store(true, Ordering::SeqCst);
        Ok(Box::new(SliceAudioStream {
            stream_id: config.stream_id,
            pcm: vec![0.05; 16_000],
            cursor: 0,
            frame_samples: 3_200,
            cancellation,
        }))
    }
}

#[test]
fn system_loopback_routes_through_audio_input_port_without_fixture_path() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 16_000);
    let saw_loopback = Arc::new(AtomicBool::new(false));
    let stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        ignore_cancel: false,
        error: None,
        text: "system playback speech".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        vector: vec![1.0, 0.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(1, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let mut deps = dependencies(diarization, stt, embedder, single_slot_registry());
    deps.audio_input = Some(Arc::new(LoopbackAudioInput {
        saw_consented_loopback: saw_loopback.clone(),
    }));
    let runtime = SpeakerPipelineRuntime::new(&paths, deps);
    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            *saved = fake_settings(ComputeBackend::Cpu);
            saved.audio.source = AudioSourceConfig::SystemLoopback {
                device_name: None,
                consent_acknowledged: true,
            };
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::with_audio_input(
        paths,
        settings,
        secrets,
        Box::new(runtime),
        Some(Box::new(LoopbackAudioInput {
            saw_consented_loopback: saw_loopback.clone(),
        })),
    );

    core.dispatch(AppIntent::StartPipeline).unwrap();
    wait_for_phase(&mut core, PipelinePhase::Idle, Duration::from_secs(5));
    assert!(saw_loopback.load(Ordering::SeqCst));
    let snapshot = core.snapshot();
    assert!(snapshot.pipeline.error.is_none());
    assert_eq!(snapshot.utterances.len(), 1);
    assert_eq!(snapshot.utterances[0].source_text, "system playback speech");
    assert_eq!(
        snapshot.utterances[0].speaker_label,
        SpeakerLabel::Registered("Alice".to_owned())
    );
}

#[test]
fn system_loopback_consent_and_endpoint_reach_real_native_adapter() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 16_000);
    let stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        ignore_cancel: false,
        error: None,
        text: "unused".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        vector: vec![1.0, 0.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(1, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let mut deps = dependencies(diarization, stt.clone(), embedder, single_slot_registry());
    deps.audio_input = Some(Arc::new(crate::adapters::audio::NativeAudioInput::new()));
    let mut runtime = SpeakerPipelineRuntime::new(&paths, deps);
    let mut settings = fake_settings(ComputeBackend::Cpu);
    settings.audio.source = AudioSourceConfig::SystemLoopback {
        device_name: Some("definitely-missing-render-endpoint-000".to_owned()),
        consent_acknowledged: true,
    };
    let (tx, _rx) = mpsc::channel();
    let err = runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(1),
                settings,
            },
            tx,
        )
        .unwrap_err();
    assert!(matches!(err, PortError::Unavailable(_)), "{err}");
    assert!(
        !err.to_string()
            .contains("no microphone/loopback audio adapter"),
        "pipeline must delegate loopback to NativeAudioInput: {err}"
    );
    assert!(stt.calls.lock().unwrap().is_empty());
}

#[test]
fn full_pipeline_runs_stt_and_embeddings_in_parallel_and_joins_immutably() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 16_000); // 1 second

    let gate = ConcurrencyGate::new();
    let stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(20),
        gate: Some(Arc::clone(&gate)),
        ignore_cancel: false,
        error: None,
        text: "hello world".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(20),
        gate: Some(gate.clone()),
        vector: vec![1.0, 0.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![
            diarization_event(1, 0, 300, &[0], true),
            diarization_event(1, 300, 600, &[0, 1], true),
            diarization_event(1, 600, 900, &[0], true),
        ],
        finished: false,
        fail_error: None,
    };
    let deps = dependencies(
        diarization,
        stt.clone(),
        embedder.clone(),
        single_slot_registry(),
    );
    let runtime = SpeakerPipelineRuntime::new(&paths, deps);
    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            *saved = fake_settings(ComputeBackend::Cpu);
            saved.translation.source_language = "en".to_owned();
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(paths.clone(), settings, secrets, Box::new(runtime));

    core.dispatch(AppIntent::StartPipeline).unwrap();
    wait_for_phase(&mut core, PipelinePhase::Idle, Duration::from_secs(5));

    let snapshot = core.snapshot();
    let recorded_events = core.accepted_events_for_test().to_vec();
    let embedding_call_ids: Vec<u64> = embedder
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.utterance_id.0)
        .collect();
    assert!(
        snapshot.pipeline.error.is_none(),
        "{:?}",
        snapshot.pipeline.error
    );
    assert_eq!(
        snapshot.utterances.len(),
        3,
        "overlap separates the two S1 turns"
    );

    let first = &snapshot.utterances[0];
    assert!(
        first.joined,
        "first utterance did not join: {:?}\nevents: {recorded_events:#?}\nembedding calls: {embedding_call_ids:?}",
        snapshot.utterances
    );
    assert_eq!((first.span.start_ms, first.span.end_ms), (0, 300));
    assert_eq!(first.source_text, "hello world");
    assert_eq!(
        first.speaker_label,
        SpeakerLabel::Registered("Alice".to_owned())
    );

    let overlap = &snapshot.utterances[1];
    assert!(
        overlap.joined,
        "overlap utterance did not join: {:?}\nevents: {recorded_events:#?}\nembedding calls: {embedding_call_ids:?}",
        snapshot.utterances
    );
    assert!(overlap.overlapping);
    assert_eq!(
        overlap.speaker_label,
        SpeakerLabel::Overlapping(vec![
            SpeakerSlot::new(0).unwrap(),
            SpeakerSlot::new(1).unwrap(),
        ])
    );

    let third = &snapshot.utterances[2];
    assert!(
        third.joined,
        "third utterance did not join: {:?}\nevents: {recorded_events:#?}\nembedding calls: {embedding_call_ids:?}",
        snapshot.utterances
    );
    assert_eq!((third.span.start_ms, third.span.end_ms), (600, 900));
    assert_eq!(
        third.speaker_label,
        SpeakerLabel::Registered("Alice".to_owned())
    );

    // Overlap ran STT only (1 call); the two S1 turns each ran STT + embedding
    // concurrently after resource admission.
    assert!(gate.observed_parallel.load(Ordering::SeqCst));
    assert_eq!(stt.calls.lock().unwrap().len(), 3);
    assert_eq!(embedder.calls.lock().unwrap().len(), 2);
    let embed_calls = embedder.calls.lock().unwrap();
    assert_eq!(embed_calls[0].pcm.len(), 4_800);
    assert_eq!(embed_calls[1].pcm.len(), 4_800);
    assert!(embed_calls[0].pcm.iter().all(|sample| sample.abs() > 0.01));
}

#[test]
fn admission_bounds_in_flight_jobs_and_vulkan_error_never_falls_back_to_cpu() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 80_000);

    let stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(80),
        gate: None,
        ignore_cancel: false,
        error: None,
        text: "bounded".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(40),
        gate: None,
        vector: vec![0.0, 1.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![
            diarization_event(1, 0, 800, &[0], true),
            diarization_event(1, 1_200, 2_000, &[0], true),
            diarization_event(1, 2_400, 3_200, &[0], true),
        ],
        finished: false,
        fail_error: None,
    };
    let mut deps = dependencies(
        diarization,
        stt.clone(),
        embedder.clone(),
        SpeakerRegistry::new(),
    );
    deps.admission.max_in_flight = 1;
    let runtime = SpeakerPipelineRuntime::new(&paths, deps);
    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            *saved = fake_settings(ComputeBackend::Cpu);
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(paths.clone(), settings, secrets, Box::new(runtime));

    core.dispatch(AppIntent::StartPipeline).unwrap();
    wait_for_phase(&mut core, PipelinePhase::Idle, Duration::from_secs(5));
    assert_eq!(stt.max_active.load(Ordering::SeqCst), 1);
    assert_eq!(embedder.max_active.load(Ordering::SeqCst), 1);
    assert_eq!(stt.calls.lock().unwrap().len(), 3);

    // A Vulkan backend error must fail the run and never issue a CPU request.
    let failing_stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        ignore_cancel: false,
        error: Some(PortError::Backend("Vulkan device lost".to_owned())),
        text: "never".to_owned(),
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(2, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let mut vulkan_deps = dependencies(
        diarization,
        failing_stt.clone(),
        embedder.clone(),
        SpeakerRegistry::new(),
    );
    vulkan_deps.diarization = Arc::new(ScriptedDiarizationPort {
        session: Mutex::new(Some(ScriptedDiarization {
            pushed_samples: 0,
            events: vec![diarization_event(2, 0, 1_000, &[0], true)],
            finished: false,
            fail_error: Some(PortError::Backend(
                "Vulkan initialization failed".to_owned(),
            )),
        })),
        backend_error: None,
    });
    let mut vulkan_runtime = SpeakerPipelineRuntime::new(&paths, vulkan_deps);
    // Missing exact Vulkan PCI selection is rejected synchronously.
    let missing_pci = fake_settings(ComputeBackend::Vulkan);
    let (tx, _rx) = mpsc::channel();
    let err = vulkan_runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(2),
                settings: missing_pci,
            },
            tx,
        )
        .unwrap_err();
    assert!(matches!(err, PortError::InvalidConfiguration(_)));

    // With an exact Vulkan PCI device, a Vulkan failure mid-run surfaces as a
    // fatal pipeline error and never falls back to CPU STT or diarization.
    let mut vulkan_settings = fake_settings(ComputeBackend::Vulkan);
    vulkan_settings.native.vulkan_device = Some(VulkanPciDevice::from_bdf("0000:03:00.0").unwrap());
    let (tx, rx) = mpsc::channel();
    vulkan_runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(2),
                settings: vulkan_settings,
            },
            tx,
        )
        .unwrap();
    let events: Vec<PipelineEvent> = rx
        .into_iter()
        .take_while(|event| !matches!(event, PipelineEvent::Stopped { .. }))
        .collect();
    assert!(events.iter().any(|event| matches!(
        event,
        PipelineEvent::Error { message, .. } if message.contains("Vulkan initialization failed")
    )));
    assert!(failing_stt.calls.lock().unwrap().is_empty());
    vulkan_runtime.stop().unwrap();
}

#[test]
fn worker_timeout_and_bounded_shutdown_do_not_hang_on_stuck_worker() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 16_000);

    let stuck_stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(800),
        gate: None,
        ignore_cancel: true,
        error: None,
        text: "too late".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        vector: vec![1.0, 0.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(1, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let mut deps = dependencies(diarization, stuck_stt, embedder, SpeakerRegistry::new());
    deps.embeddings = Arc::new(|| -> Result<Arc<dyn EmbeddingPort>, PortError> {
        Ok(Arc::new(FakeEmbeddings {
            calls: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            delay: Duration::ZERO,
            gate: None,
            vector: vec![1.0, 0.0, 0.0],
            override_family: None,
        }))
    });
    let mut runtime = SpeakerPipelineRuntime::new(&paths, deps);
    let mut settings = fake_settings(ComputeBackend::Cpu);
    settings.native.worker_timeout_ms = 120;
    settings.native.shutdown_timeout_ms = 150;
    let (tx, rx) = mpsc::channel();
    runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(1),
                settings,
            },
            tx,
        )
        .unwrap();
    let events: Vec<PipelineEvent> = rx
        .into_iter()
        .take_while(|event| !matches!(event, PipelineEvent::Stopped { .. }))
        .collect();
    assert!(events.iter().any(|event| matches!(
        event,
        PipelineEvent::Error { message, .. } if message.contains("timed out")
    )));

    let stop_started = Instant::now();
    runtime.stop().unwrap();
    assert!(stop_started.elapsed() < Duration::from_millis(250));
}

#[test]
fn late_and_duplicate_results_never_overwrite_joined_state_or_new_epoch() {
    let mut supervisor = JobSupervisor::new(4);
    let first = JobMessage::Stt {
        utterance_id: UtteranceId(1),
        result: Ok(SttResult {
            utterance_id: UtteranceId(1),
            text: "first".to_owned(),
        }),
    };
    assert!(supervisor.accept_fresh(&first));
    assert!(!supervisor.accept_fresh(&first));

    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    write_tiny_wav(&paths, 16_000);
    let stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::from_millis(40),
        gate: None,
        ignore_cancel: false,
        error: None,
        text: "embedding arrived first".to_owned(),
    });
    let embedder = Arc::new(FakeEmbeddings {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        vector: vec![1.0, 0.0, 0.0],
        override_family: None,
    });
    let diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(1, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let runtime = SpeakerPipelineRuntime::new(
        &paths,
        dependencies(diarization, stt, embedder, single_slot_registry()),
    );
    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|saved| {
            *saved = fake_settings(ComputeBackend::Cpu);
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(paths.clone(), settings, secrets, Box::new(runtime));

    core.dispatch(AppIntent::StartPipeline).unwrap();
    wait_for_phase(&mut core, PipelinePhase::Idle, Duration::from_secs(5));
    let snapshot = core.snapshot();
    assert_eq!(snapshot.utterances.len(), 1);
    assert!(snapshot.utterances[0].joined);
    assert_eq!(
        snapshot.utterances[0].source_text,
        "embedding arrived first"
    );

    // Late attribution/duplicate text after the run cannot rewrite the join.
    core.apply_event(PipelineEvent::AttributionUpdated {
        stream_id: StreamId(1),
        id: UtteranceId(1),
        attribution: SpeakerAttribution::SlotOnly {
            slot: SpeakerSlot::new(5).unwrap(),
        },
    });
    assert_eq!(
        core.snapshot().utterances[0].speaker_label,
        SpeakerLabel::Registered("Alice".to_owned())
    );

    // Restart under StreamId(2): stale StreamId(1) completions are discarded.
    let second_stt = Arc::new(FakeStt {
        calls: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
        delay: Duration::ZERO,
        gate: None,
        ignore_cancel: false,
        error: None,
        text: "second run".to_owned(),
    });
    let second_diarization = ScriptedDiarization {
        pushed_samples: 0,
        events: vec![diarization_event(2, 0, 1_000, &[0], true)],
        finished: false,
        fail_error: None,
    };
    let mut runtime = SpeakerPipelineRuntime::new(
        &paths,
        dependencies(
            second_diarization,
            second_stt,
            Arc::new(FakeEmbeddings {
                calls: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                delay: Duration::ZERO,
                gate: None,
                vector: vec![0.0, 1.0, 0.0],
                override_family: None,
            }),
            SpeakerRegistry::new(),
        ),
    );
    let (tx2, rx2) = mpsc::channel();
    runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(2),
                settings: fake_settings(ComputeBackend::Cpu),
            },
            tx2,
        )
        .unwrap();
    let events2: Vec<PipelineEvent> = rx2
        .into_iter()
        .take_while(|event| !matches!(event, PipelineEvent::Stopped { .. }))
        .collect();
    assert!(events2.iter().any(|event| matches!(
        event,
        PipelineEvent::SttCompleted { stream_id: StreamId(2), text, .. } if text == "second run"
    )));
    runtime.stop().unwrap();

    core.apply_event(PipelineEvent::UtteranceDetected {
        stream_id: StreamId(1),
        id: UtteranceId(1),
        span: TimeSpan::new(0, 1_000).unwrap(),
    });
    core.apply_event(PipelineEvent::SttCompleted {
        stream_id: StreamId(1),
        id: UtteranceId(1),
        text: "stale text".to_owned(),
    });
    core.apply_event(PipelineEvent::Stopped {
        stream_id: StreamId(1),
    });
    core.poll();
    let snapshot = core.snapshot();
    assert_eq!(snapshot.pipeline.phase, PipelinePhase::Idle);
    assert_eq!(snapshot.utterances.len(), 1);
    assert_eq!(
        snapshot.utterances[0].source_text,
        "embedding arrived first"
    );
}

#[test]
fn identity_resolver_enforces_exact_family_and_preserves_uncertainty_and_overlap() {
    let artifact = spec(ModelRole::Embeddings, Some(ECAPA_ENCODER_FAMILY));
    let alice_emb = VoiceEmbedding {
        utterance_id: UtteranceId(1),
        encoder_family: family(ECAPA_ENCODER_FAMILY),
        vector: vec![1.0, 0.0, 0.0],
    };
    let other_family = family("voicedetect:campplus:other:192");
    let cross_emb = VoiceEmbedding {
        utterance_id: UtteranceId(2),
        encoder_family: other_family.clone(),
        vector: vec![1.0, 0.0, 0.0],
    };
    let mut combined = SpeakerRegistry::new();
    let alice = combined.enroll("Alice", &artifact, &alice_emb).unwrap();
    combined
        .enroll(
            "Mallory",
            &spec(
                ModelRole::Embeddings,
                Some("voicedetect:campplus:other:192"),
            ),
            &cross_emb,
        )
        .unwrap();

    let resolver =
        IdentityResolver::new(Arc::new(combined), family(ECAPA_ENCODER_FAMILY), 0.85, 500).unwrap();
    let slot0 = SpeakerSlot::new(0).unwrap();
    let slot_attr = SpeakerAttribution::SlotOnly { slot: slot0 };

    let matched = resolver.resolve(&alice_emb, &slot_attr, 1_200).unwrap();
    assert!(matches!(matched, IdentityResolution::Matched(ref s) if s.identity_id == alice));

    // Identical vector from a different family is rejected, never matched.
    let rejected = resolver.resolve(&cross_emb, &slot_attr, 1_200).unwrap();
    assert_eq!(rejected, IdentityResolution::FamilyRejected { slot: slot0 });

    // Orthogonal same-family embedding is unresolved with honest low score.
    let unknown_emb = VoiceEmbedding {
        utterance_id: UtteranceId(3),
        encoder_family: family(ECAPA_ENCODER_FAMILY),
        vector: vec![0.0, 1.0, 0.0],
    };
    let unresolved = resolver.resolve(&unknown_emb, &slot_attr, 1_200).unwrap();
    assert!(matches!(
        unresolved,
        IdentityResolution::Unresolved { slot, .. } if slot == slot0
    ));

    // Short utterance stays uncertain even with an identical vector.
    let short = resolver.resolve(&alice_emb, &slot_attr, 200).unwrap();
    assert!(matches!(short, IdentityResolution::Unresolved { .. }));

    // Overlap never guesses an identity.
    let overlap =
        SpeakerAttribution::overlapping(vec![slot0, SpeakerSlot::new(1).unwrap()], 0.9).unwrap();
    assert_eq!(
        resolver.resolve(&alice_emb, &overlap, 1_200).unwrap(),
        IdentityResolution::OverlapPreserved
    );
}

#[test]
fn default_catalog_wires_all_three_models_without_bundling() {
    let dir = tempdir().unwrap();
    let catalog = ModelCatalog::with_default_models(dir.path()).unwrap();
    let statuses = catalog.list().unwrap();
    assert_eq!(statuses.len(), 3);
    assert!(
        statuses
            .iter()
            .all(|s| s.state == ModelInstallState::Missing)
    );
    for role in [
        ModelRole::Diarization,
        ModelRole::SpeechToText,
        ModelRole::Embeddings,
    ] {
        assert!(statuses.iter().any(|s| s.spec.role == role));
    }
    let ms = ModelCatalog::source_for(&statuses[2].spec, ModelSourceHost::ModelScope);
    assert_eq!(
        ms.revision,
        crate::adapters::voice_detect::ECAPA_MODELSCOPE_REVISION
    );
    assert!(ms.validate().is_ok());
    let _ = NoticeCode::RuntimeFailed;
}
