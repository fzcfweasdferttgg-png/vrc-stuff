//! Deterministic fake-helper tests for the HXSD v1 protocol, frame tracker,
//! overlap mapping, cancellation, timeout, and process kill/reap lifecycle.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::manual_let_else
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::Digest as _;
use tempfile::tempdir;

use crate::domain::{SpeakerAttribution, SpeakerSlot, StreamId};
use crate::ports::{
    CancellationToken, DiarizationConfig, DiarizationPort, DiarizationSession, PcmFrame, PortError,
};
use crate::settings::{ComputeBackend, ModelRole};

use super::mapping::map_segments;
use super::model::nemotron_3_diarization_q8_0;
use super::process::{SortformerHelperConfig, enumerate_devices_with_env};
use super::protocol::SegmentsReply;
use super::{SortformerError, SortformerPort, SortformerStreamConfig};

fn fake_helper_exe() -> PathBuf {
    static BUILD: std::sync::Once = std::sync::Once::new();
    let exe = std::env::current_exe().unwrap();
    let profile_dir = exe
        .ancestors()
        .find(|dir| {
            dir.file_name()
                .is_some_and(|name| name == "debug" || name == "release")
        })
        .expect("test executable must live under a Cargo profile directory");
    let candidate = profile_dir.join("examples").join(if cfg!(windows) {
        "fake_sortformer_helper.exe"
    } else {
        "fake_sortformer_helper"
    });
    BUILD.call_once(|| {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--locked", "--example", "fake_sortformer_helper"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("cargo build --example fake_sortformer_helper must spawn");
        assert!(status.success(), "fake helper example failed to build");
    });
    assert!(
        candidate.is_file(),
        "fake helper was not built at {}",
        candidate.display()
    );
    candidate
}

fn test_port(models_dir: &Path) -> SortformerPort {
    SortformerPort::new(
        fake_helper_exe(),
        models_dir,
        SortformerHelperConfig {
            threads: 2,
            startup_timeout: Duration::from_millis(400),
            request_timeout: Duration::from_millis(300),
            shutdown_timeout: Duration::from_millis(250),
        },
        SortformerStreamConfig::default(),
    )
    .unwrap()
}

fn test_config(stream_id: u64, model_dir: &Path) -> DiarizationConfig {
    let mut model = nemotron_3_diarization_q8_0(crate::settings::ModelSourceHost::HuggingFace);
    // Point at a tiny local fixture file so unit tests never read a 107 MB model.
    let tiny = b"tiny-fake-sortformer-gguf";
    std::fs::write(model_dir.join("Nemotron-3-Diarization.q8_0.gguf"), tiny).unwrap();
    model.byte_size = tiny.len() as u64;
    model.sha256 = format!("{:x}", sha2::Sha256::digest(tiny));
    DiarizationConfig {
        stream_id: StreamId(stream_id),
        model,
        backend: ComputeBackend::Cpu,
        vulkan_device: None,
    }
}

fn open_fake_session(
    port: &SortformerPort,
    config: &DiarizationConfig,
    script: &str,
) -> Result<super::SortformerSession, PortError> {
    port.open_session_with_env(
        config,
        &CancellationToken::new(),
        &[(
            "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
            script.to_owned(),
        )],
    )
}

#[test]
fn missing_helper_is_reported_without_spawning() {
    let dir = tempdir().unwrap();
    let port = SortformerPort::new(
        dir.path().join("missing-helper.exe"),
        dir.path(),
        SortformerHelperConfig::default(),
        SortformerStreamConfig::default(),
    )
    .unwrap();
    let config = test_config(1, dir.path());
    let error = match port.create_session(config, CancellationToken::new()) {
        Ok(_) => panic!("missing helper must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Unavailable(_)));
}

#[test]
fn missing_or_tampered_model_is_rejected_before_spawning() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut config = test_config(1, dir.path());
    std::fs::remove_file(dir.path().join("Nemotron-3-Diarization.q8_0.gguf")).unwrap();
    let error = match open_fake_session(&port, &config, "normal") {
        Ok(_) => panic!("missing model must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Unavailable(_)));

    std::fs::write(
        dir.path().join("Nemotron-3-Diarization.q8_0.gguf"),
        b"tampered",
    )
    .unwrap();
    let error = match open_fake_session(&port, &config, "normal") {
        Ok(_) => panic!("tampered model must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Backend(_)));
    config.model.role = ModelRole::SpeechToText;
    assert!(
        port.create_session(config, CancellationToken::new())
            .is_err()
    );
}

#[test]
fn handshake_rejects_silent_cpu_fallback_and_honors_vulkan_pci_id() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut config = test_config(1, dir.path());
    config.backend = ComputeBackend::Vulkan;
    config.vulkan_device =
        Some(crate::settings::VulkanPciDevice::from_bdf("0000:03:00.0").unwrap());
    let session = open_fake_session(&port, &config, "normal").unwrap();
    assert_eq!(session.info().device, "Vulkan0");
    drop(session);

    config.vulkan_device =
        Some(crate::settings::VulkanPciDevice::from_bdf("0000:05:00.0").unwrap());
    let error = match open_fake_session(&port, &config, "normal") {
        Ok(_) => panic!("wrong PCI device must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Backend(_)));

    config.vulkan_device =
        Some(crate::settings::VulkanPciDevice::from_bdf("0000:03:00.0").unwrap());
    let error = match open_fake_session(&port, &config, "cpu_fallback") {
        Ok(_) => panic!("silent CPU fallback must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Backend(_)));
}

#[test]
fn device_enumeration_returns_bounded_helper_devices() {
    let devices = enumerate_devices_with_env(
        &fake_helper_exe(),
        &SortformerHelperConfig::default(),
        &[(
            "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
            "normal".to_owned(),
        )],
    )
    .unwrap();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().any(|d| d.name == "CPU"));
}

#[test]
fn segments_overlap_and_trailing_non_final_events_are_emitted_until_flush() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut session = open_fake_session(&port, &test_config(7, dir.path()), "normal").unwrap();
    assert_eq!(session.info().slice_samples, 11_520);
    assert_eq!(session.info().lookahead_samples, 5_120);
    assert_eq!(session.info().input_buffer_latency_samples, 16_640);

    // Push 10 frames (0..100 ms) of single-speaker audio in a 1600-sample chunk.
    let first = session
        .push_audio(PcmFrame {
            stream_id: StreamId(7),
            start_ms: 0,
            samples: vec![0.05; 1_600],
        })
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].stream_id, StreamId(7));
    assert_eq!((first[0].span.start_ms, first[0].span.end_ms), (0, 100));
    assert!(
        !first[0].is_final,
        "trailing active segment stays non-final"
    );

    // Push through frame 20: overlap at 100..150 ms finalizes the first span.
    let mut saw_final_single = false;
    let mut saw_overlap = false;
    for step in 1..=2 {
        let events = session
            .push_audio(PcmFrame {
                stream_id: StreamId(7),
                start_ms: u64::try_from(step * 100).unwrap(),
                samples: vec![0.05; 1_600],
            })
            .unwrap();
        for event in &events {
            if event.is_final && event.active.len() == 1 && event.span.end_ms == 100 {
                saw_final_single = true;
            }
            if event.attribution().unwrap().is_overlapping() {
                saw_overlap = true;
                assert_eq!(
                    event.attribution().unwrap(),
                    SpeakerAttribution::Overlapping {
                        active_slots: vec![
                            SpeakerSlot::new(0).unwrap(),
                            SpeakerSlot::new(1).unwrap()
                        ],
                        overlap_probability: 0.85,
                    }
                );
            }
        }
    }
    assert!(saw_final_single);
    assert!(saw_overlap);

    // Flushing marks the trailing segment final without duplicating old finals.
    let flushed = session.flush().unwrap();
    assert!(session.is_flushed());
    assert!(flushed.iter().all(|event| event.is_final));
    assert!(
        session
            .push_audio(PcmFrame {
                stream_id: StreamId(7),
                start_ms: 300,
                samples: vec![0.05; 160],
            })
            .is_err()
    );

    // Reset restarts frame numbering at 0 and clears the final cursor.
    session.reset().unwrap();
    assert_eq!(session.next_frame(), 0);
    assert!(!session.is_flushed());
    let replayed = session
        .push_audio(PcmFrame {
            stream_id: StreamId(7),
            start_ms: 0,
            samples: vec![0.05; 1_600],
        })
        .unwrap();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].span.start_ms, 0);

    let mut finish_session =
        open_fake_session(&port, &test_config(8, dir.path()), "normal").unwrap();
    finish_session
        .push_audio(PcmFrame {
            stream_id: StreamId(8),
            start_ms: 0,
            samples: vec![0.05; 1_600],
        })
        .unwrap();
    let finished = finish_session.finish().unwrap();
    assert_eq!(finished.len(), 1);
    assert!(finished[0].is_final);
}

#[test]
fn independent_stream_ids_on_one_model_do_not_disturb_each_other() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut a = open_fake_session(&port, &test_config(1, dir.path()), "normal").unwrap();
    let mut b = open_fake_session(&port, &test_config(2, dir.path()), "normal").unwrap();
    let frame = PcmFrame {
        stream_id: StreamId(1),
        start_ms: 0,
        samples: vec![0.02; 1_600],
    };
    a.push_audio(frame).unwrap();
    b.push_audio(PcmFrame {
        stream_id: StreamId(2),
        start_ms: 0,
        samples: vec![0.02; 1_600],
    })
    .unwrap();
    b.reset().unwrap();
    assert_eq!(b.next_frame(), 0);
    assert_eq!(a.next_frame(), 10);
}

#[test]
fn frame_gap_aborts_and_resyncs_stream_before_reuse() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut session = open_fake_session(&port, &test_config(1, dir.path()), "frame_gap").unwrap();
    session
        .push_audio(PcmFrame {
            stream_id: StreamId(1),
            start_ms: 0,
            samples: vec![0.0; 1_600],
        })
        .unwrap();
    let error = session
        .push_audio(PcmFrame {
            stream_id: StreamId(1),
            start_ms: 100,
            samples: vec![0.0; 1_600],
        })
        .unwrap_err();
    assert!(matches!(error, PortError::Backend(_)));
    assert_eq!(session.next_frame(), 0, "fault resyncs frame cursor to 0");
}

#[test]
fn nonfatal_rejection_then_reset_recovers_session() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut session = open_fake_session(&port, &test_config(1, dir.path()), "reject_once").unwrap();
    let error = session
        .push_audio(PcmFrame {
            stream_id: StreamId(1),
            start_ms: 0,
            samples: vec![0.0; 1_600],
        })
        .unwrap_err();
    assert!(matches!(error, PortError::Backend(_)));
    session.reset().unwrap();
    let events = session
        .push_audio(PcmFrame {
            stream_id: StreamId(1),
            start_ms: 0,
            samples: vec![0.0; 1_600],
        })
        .unwrap();
    assert_eq!(events.len(), 1);
}

#[test]
fn timeouts_and_fatal_errors_kill_and_reap_hung_children() {
    for (script, expected_timeout) in [
        ("hang_start", true),
        ("hang_push", true),
        ("hang_reset", true),
        ("fatal_no_exit", false),
    ] {
        let dir = tempdir().unwrap();
        let port = test_port(dir.path());
        let started = Instant::now();
        let mut session = match open_fake_session(&port, &test_config(1, dir.path()), script) {
            Ok(session) => session,
            Err(error) => {
                assert!(expected_timeout, "unexpected error in {script}: {error}");
                assert!(matches!(error, PortError::Timeout(_)));
                assert!(started.elapsed() < Duration::from_secs(5));
                continue;
            }
        };
        let error = if script == "hang_reset" {
            session.reset().unwrap_err()
        } else {
            session
                .push_audio(PcmFrame {
                    stream_id: StreamId(1),
                    start_ms: 0,
                    samples: vec![0.0; 1_600],
                })
                .unwrap_err()
        };
        if expected_timeout {
            assert!(matches!(error, PortError::Timeout(_)), "{script}: {error}");
        } else {
            assert!(matches!(error, PortError::Backend(_)), "{script}: {error}");
        }
        assert!(
            session
                .push_audio(PcmFrame {
                    stream_id: StreamId(1),
                    start_ms: 0,
                    samples: vec![0.0; 160],
                })
                .is_err()
        );
        drop(session);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{script} took too long to reap"
        );
    }
}

#[test]
fn cancellation_and_early_exit_never_hang_or_leak_stderr_paths() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = match port.create_session(test_config(1, dir.path()), cancelled) {
        Ok(_) => panic!("cancelled token must fail fast"),
        Err(error) => error,
    };
    assert_eq!(error, PortError::Cancelled);

    let error = match open_fake_session(&port, &test_config(1, dir.path()), "early_exit") {
        Ok(_) => panic!("early exit must fail"),
        Err(error) => error,
    };
    let rendered = error.to_string();
    assert!(matches!(error, PortError::Backend(_)));
    assert!(
        !rendered.contains("private"),
        "stderr path leaked: {rendered}"
    );
    assert!(
        !rendered.contains(".gguf"),
        "stderr model name leaked: {rendered}"
    );

    let helper_exe = fake_helper_exe();
    let error = SortformerPort::new(
        &helper_exe,
        dir.path(),
        SortformerHelperConfig {
            threads: 2,
            startup_timeout: Duration::from_millis(300),
            request_timeout: Duration::from_millis(300),
            shutdown_timeout: Duration::from_millis(200),
        },
        SortformerStreamConfig::default(),
    )
    .unwrap();
    let error = match open_fake_session(&error, &test_config(1, dir.path()), "hang_start") {
        Ok(_) => panic!("hang_start must time out"),
        Err(error) => error,
    };
    assert!(matches!(error, PortError::Timeout(_)));
}

#[test]
fn drop_kills_child_that_ignores_shutdown() {
    let dir = tempdir().unwrap();
    let port = test_port(dir.path());
    let mut session =
        open_fake_session(&port, &test_config(1, dir.path()), "hang_shutdown").unwrap();
    let started = Instant::now();
    session
        .push_audio(PcmFrame {
            stream_id: StreamId(1),
            start_ms: 0,
            samples: vec![0.0; 1_600],
        })
        .unwrap();
    drop(session);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn helper_error_sanitizes_path_bearing_messages() {
    let (code, message) = super::protocol::sanitize_helper_error(
        "bad_path",
        "cannot load C:\\Users\\alice\\model.gguf",
    );
    assert_eq!(code, "bad_path");
    assert!(!message.contains("alice"));
    let error = SortformerError::Rejected {
        code,
        message,
        fatal: false,
    };
    assert!(!error.is_transport_fatal());
}

#[test]
fn protocol_rejects_invalid_segments_and_slice_configs() {
    let reply = SegmentsReply {
        stream_id: 1,
        history_start_frame: 0,
        history_end_frame: 10,
        history_end_sample: 1_600,
        truncated: false,
        segments_truncated: false,
        overlaps_truncated: false,
        flushed: true,
        segments: vec![super::protocol::NativeSegment {
            speaker: 9,
            start_sample: 0,
            end_sample: 160,
            start_ms: 0,
            end_ms: 10,
            mean_probability: 0.9,
            peak_probability: 0.9,
            overlap: false,
            overlap_samples: 0,
            final_segment: true,
        }],
        overlaps: Vec::new(),
    };
    assert!(map_segments(StreamId(1), &reply).is_err());

    let dir = tempdir().unwrap();
    let bad = SortformerStreamConfig {
        lookahead_samples: 52_000,
        ..SortformerStreamConfig::default()
    };
    assert!(
        SortformerPort::new(
            fake_helper_exe(),
            dir.path(),
            SortformerHelperConfig::default(),
            bad,
        )
        .is_err()
    );
}

#[test]
fn pipeline_runtime_emits_unique_ids_and_real_overlap_attribution() {
    use crate::adapters::sortformer::runtime::SortformerPipelineRuntime;
    use crate::paths::AppPaths;
    use crate::ports::{PipelineEvent, PipelineLaunchConfig, PipelineRuntime};
    use crate::settings::{AppSettings, AudioSourceConfig};
    use std::collections::BTreeSet;

    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    paths.ensure_directories().unwrap();
    let wav_path = paths.fixture_path("fake-two-speakers.wav").unwrap();
    let samples = 3_200_u32; // 200 ms -> 20 frames including the 100..150 ms overlap
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.extend_from_slice(&32_000_u32.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(samples * 2).to_le_bytes());
    for i in 0..samples {
        let value: i16 = if i % 2 == 0 { 1_000 } else { -1_000 };
        wav.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&wav_path, wav).unwrap();

    let config = test_config(1, dir.path());
    let port = test_port(dir.path());
    let mut runtime = SortformerPipelineRuntime::new(port, &paths, None).with_helper_env(vec![(
        "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
        "normal".to_owned(),
    )]);
    let mut settings = AppSettings::default();
    settings.native.backend = ComputeBackend::Cpu;
    settings.models.diarization = Some(config.model);
    settings.audio.source = AudioSourceConfig::WavFixture {
        fixture_name: "fake-two-speakers.wav".to_owned(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(1),
                settings,
            },
            tx,
        )
        .unwrap();

    let mut detected_ids = BTreeSet::new();
    let mut saw_overlap = false;
    let mut stopped = false;
    for _ in 0..100 {
        let event = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        match event {
            PipelineEvent::UtteranceDetected { id, .. } => {
                detected_ids.insert(id);
            }
            PipelineEvent::AttributionUpdated { attribution, .. } => {
                if attribution.is_overlapping() {
                    saw_overlap = true;
                }
            }
            PipelineEvent::Stopped { .. } => {
                stopped = true;
                break;
            }
            PipelineEvent::Error { message, .. } => panic!("runtime error: {message}"),
            _ => {}
        }
    }
    assert!(stopped);
    assert!(saw_overlap);
    assert_eq!(
        detected_ids.len(),
        3,
        "expected slot 0 segment, slot 1 segment, and one explicit overlap interval"
    );
    runtime.stop().unwrap();
}

#[test]
#[allow(clippy::too_many_lines)]
fn stop_detaches_blocked_audio_reader_and_late_events_do_not_disturb_restart() {
    use std::collections::VecDeque;
    use std::sync::mpsc as std_mpsc;
    use std::sync::{Arc, Mutex};

    use crate::adapters::sortformer::runtime::SortformerPipelineRuntime;
    use crate::app::{AppCore, AppIntent, PipelinePhase};
    use crate::paths::AppPaths;
    use crate::ports::{
        AudioDeviceInfo, AudioInputPort, AudioStream, AudioStreamConfig, PipelineEvent,
        PipelineLaunchConfig, PipelineRuntime,
    };
    use crate::settings::{AppSettings, AudioSourceConfig, SecretsStore, SettingsStore};

    struct BlockingStream {
        stream_id: StreamId,
        cancelled: CancellationToken,
        sleep: Duration,
        entered_tx: std_mpsc::Sender<()>,
    }

    impl AudioStream for BlockingStream {
        fn read_frame(&mut self) -> Result<Option<PcmFrame>, PortError> {
            if self.cancelled.is_cancelled() {
                return Err(PortError::Cancelled);
            }
            let _ = self.entered_tx.send(());
            if self.sleep.is_zero() {
                return Ok(None);
            }
            // Simulate a wedged third-party callback that ignores cancellation.
            std::thread::sleep(self.sleep);
            // Even if the driver returns samples after cancellation, the
            // pipeline worker must drop them rather than running inference.
            Ok(Some(PcmFrame {
                stream_id: self.stream_id,
                start_ms: 0,
                samples: vec![0.02; 1_600],
            }))
        }

        fn cancel(&mut self) {
            self.cancelled.cancel();
        }
    }

    struct BlockingAudioInput {
        sleeps: Arc<Mutex<VecDeque<Duration>>>,
        entered_tx: std_mpsc::Sender<()>,
    }

    impl AudioInputPort for BlockingAudioInput {
        fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
            Ok(Vec::new())
        }

        fn open_stream(
            &self,
            config: AudioStreamConfig,
            cancellation: CancellationToken,
        ) -> Result<Box<dyn AudioStream>, PortError> {
            let sleep = self
                .sleeps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Duration::ZERO);
            Ok(Box::new(BlockingStream {
                stream_id: config.stream_id,
                cancelled: cancellation,
                sleep,
                entered_tx: self.entered_tx.clone(),
            }))
        }
    }

    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    paths.ensure_directories().unwrap();
    let config = test_config(1, dir.path());

    // Direct runtime drop must also stay within the bounded shutdown deadline.
    let (direct_tx, _direct_rx) = std_mpsc::channel();
    let (direct_entered_tx, direct_entered_rx) = std_mpsc::channel();
    let mut direct_runtime = SortformerPipelineRuntime::new(
        test_port(dir.path()),
        &paths,
        Some(Box::new(BlockingAudioInput {
            sleeps: Arc::new(Mutex::new(VecDeque::from([Duration::from_millis(600)]))),
            entered_tx: direct_entered_tx,
        })),
    )
    .with_helper_env(vec![(
        "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
        "normal".to_owned(),
    )]);
    let mut settings = AppSettings::default();
    settings.native.backend = ComputeBackend::Cpu;
    settings.native.shutdown_timeout_ms = 100;
    settings.models.diarization = Some(config.model.clone());
    settings.audio.source = AudioSourceConfig::Microphone { device_name: None };
    direct_runtime
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(1),
                settings: settings.clone(),
            },
            direct_tx,
        )
        .unwrap();
    direct_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let drop_started = Instant::now();
    drop(direct_runtime);
    assert!(drop_started.elapsed() < Duration::from_millis(350));

    // Through AppCore: stop returns early, the watchdog fails the stuck run,
    // and a restart rejects the old run's late Stopped/utterance events.
    let (core_entered_tx, core_entered_rx) = std_mpsc::channel();
    let core_runtime = SortformerPipelineRuntime::new(
        test_port(dir.path()),
        &paths,
        Some(Box::new(BlockingAudioInput {
            sleeps: Arc::new(Mutex::new(VecDeque::from([
                Duration::from_millis(600),
                Duration::from_millis(1_200),
            ]))),
            entered_tx: core_entered_tx,
        })),
    )
    .with_helper_env(vec![(
        "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
        "normal".to_owned(),
    )]);
    let mut store = SettingsStore::load(&paths.settings_file);
    store
        .update(|saved| {
            *saved = settings;
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(paths, store, secrets, Box::new(core_runtime));

    core.dispatch(AppIntent::StartPipeline).unwrap();
    core_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let first_run = core.snapshot().pipeline.active_stream.unwrap();

    let stop_started = Instant::now();
    core.dispatch(AppIntent::StopPipeline).unwrap();
    assert!(stop_started.elapsed() < Duration::from_millis(350));
    assert!(matches!(
        core.snapshot().pipeline.phase,
        PipelinePhase::Stopping | PipelinePhase::Failed
    ));

    // Watchdog expires at 100 ms so a new run can start before the old read returns.
    if core.snapshot().pipeline.phase == PipelinePhase::Stopping {
        std::thread::sleep(Duration::from_millis(130));
        core.poll();
    }
    assert_eq!(core.snapshot().pipeline.phase, PipelinePhase::Failed);
    core.dispatch(AppIntent::StartPipeline).unwrap();
    let second_run = core.snapshot().pipeline.active_stream.unwrap();
    assert_ne!(first_run, second_run);

    // Wait for the first run's blocked read_frame to return and finish.
    std::thread::sleep(Duration::from_millis(550));
    core.poll();
    let snapshot = core.snapshot();
    assert_eq!(snapshot.pipeline.phase, PipelinePhase::Running);
    assert_eq!(snapshot.pipeline.active_stream, Some(second_run));
    assert_eq!(snapshot.utterances, []);

    // Direct channel check: the old worker never emitted utterances after cancel.
    let (tx, rx) = std_mpsc::channel();
    let (late_tx, _late_rx) = std_mpsc::channel();
    let mut direct = SortformerPipelineRuntime::new(
        test_port(dir.path()),
        core.paths(),
        Some(Box::new(BlockingAudioInput {
            sleeps: Arc::new(Mutex::new(VecDeque::from([Duration::from_millis(150)]))),
            entered_tx: late_tx,
        })),
    )
    .with_helper_env(vec![(
        "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT".to_owned(),
        "normal".to_owned(),
    )]);
    direct
        .start(
            PipelineLaunchConfig {
                stream_id: StreamId(9),
                settings: core.snapshot().settings.settings.clone(),
            },
            tx,
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    direct.stop().unwrap();
    let mut saw_utterance = false;
    while let Ok(event) = rx.recv_timeout(Duration::from_millis(400)) {
        if matches!(
            event,
            PipelineEvent::UtteranceDetected { .. } | PipelineEvent::Error { .. }
        ) {
            saw_utterance = true;
        }
    }
    assert!(!saw_utterance, "cancelled run emitted post-stop utterances");
}
