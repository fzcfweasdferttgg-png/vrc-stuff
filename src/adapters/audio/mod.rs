//! Real-time audio input adapters for `prototype-1`.
//!
//! - Registered WAV fixtures: exact RIFF/WAVE PCM parsing and bounded chunk
//!   streaming without loading whole files into memory ([`wav`]).
//! - Default or explicitly named Windows microphone capture through `cpal`
//!   ([`mic`]).
//! - Whole-device Windows WASAPI loopback for system/`YouTube` playback,
//!   requiring an explicit [`LoopbackConsent`] acknowledgement of the
//!   whole-device scope and microphone/self-echo risk ([`wasapi`]).
//! - Stateful 16 kHz mono normalization via `rubato` (`Fft`), preserving exact
//!   capture epochs, source sample counters, timeline `start_ms`,
//!   discontinuities, bounded non-blocking queues, drop counters, stop-tail
//!   PCM, cooperative cancellation, and bounded shutdown ([`chunk`],
//!   [`resample`], [`stream`]).
//!
//! No `VRChat` dependency, per-participant audio claim, or Python runtime.

pub mod chunk;
pub mod mic;
pub mod resample;
pub mod stream;
pub mod wasapi;
pub mod wav;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::domain::StreamId;
use crate::ports::{
    AudioDeviceInfo, AudioInputPort, AudioStream, AudioStreamConfig, CancellationToken, PortError,
};
use crate::settings::AudioSourceConfig;

pub use chunk::{AudioChunk, CaptureSourceKind, CaptureStats};
pub use resample::StreamingResampler;
pub use stream::{CaptureSessionInfo, DEFAULT_FRAME_SAMPLES, NormalizedAudioStream};
pub use wasapi::{
    DEFAULT_SHUTDOWN_TIMEOUT as DEFAULT_LOOPBACK_SHUTDOWN_TIMEOUT, LoopbackConsent,
    LoopbackOpenOptions, WHOLE_DEVICE_LOOPBACK_WARNING, endpoint_matches, start_system_loopback,
};
pub use wav::{WavFixtureMetadata, WavFixtureStream, inspect_wav_fixture};

/// Default bound on queued native-rate capture chunks (~640 ms at 10 ms/callback).
pub const DEFAULT_CAPTURE_QUEUE_CHUNKS: usize = mic::DEFAULT_QUEUE_CHUNKS;

/// Shared `AudioInputPort` implementation for WAV fixtures and live devices.
///
/// Cloneable and safe to share between the device-listing UI action and the
/// pipeline runtime; every `open_stream` allocates a fresh monotonic capture
/// epoch so stale chunks from a previous run can never join the new stream.
#[derive(Clone, Debug)]
pub struct NativeAudioInput {
    queue_chunks: usize,
    next_epoch: Arc<AtomicU64>,
    loopback_shutdown_timeout: Duration,
}

impl Default for NativeAudioInput {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeAudioInput {
    pub fn new() -> Self {
        Self {
            queue_chunks: DEFAULT_CAPTURE_QUEUE_CHUNKS,
            next_epoch: Arc::new(AtomicU64::new(1)),
            loopback_shutdown_timeout: DEFAULT_LOOPBACK_SHUTDOWN_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_queue_chunks(mut self, queue_chunks: usize) -> Self {
        self.queue_chunks = queue_chunks.max(1);
        self
    }

    #[must_use]
    pub fn with_loopback_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.loopback_shutdown_timeout = timeout.max(Duration::from_millis(10));
        self
    }

    fn allocate_epoch(&self) -> u64 {
        self.next_epoch.fetch_add(1, Ordering::Relaxed)
    }

    /// Open whole-device WASAPI system loopback with an explicit user
    /// acknowledgement of the echo/scope warning. This captures all system
    /// playback on the default output device, never per-participant audio.
    pub fn open_system_loopback(
        &self,
        stream_id: StreamId,
        cancellation: CancellationToken,
        consent: LoopbackConsent,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        self.open_system_loopback_device(stream_id, None, cancellation, consent)
    }

    /// Open whole-device WASAPI system loopback on a specific render endpoint
    /// (`None` selects the default Windows output endpoint).
    pub fn open_system_loopback_device(
        &self,
        stream_id: StreamId,
        device_name: Option<String>,
        cancellation: CancellationToken,
        consent: LoopbackConsent,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        let epoch = self.allocate_epoch();
        let stream = start_system_loopback(
            LoopbackOpenOptions {
                stream_id,
                capture_epoch: epoch,
                device_name,
                queue_chunks: self.queue_chunks,
                shutdown_timeout: self.loopback_shutdown_timeout,
            },
            consent,
            cancellation,
        )?;
        Ok(Box::new(stream))
    }
}

impl AudioInputPort for NativeAudioInput {
    fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
        mic::list_microphones()
    }

    fn open_stream(
        &self,
        config: AudioStreamConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        config.validate()?;
        config
            .source
            .validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        match &config.source {
            AudioSourceConfig::WavFixture { fixture_name } => {
                let path = config.fixture_path.as_ref().ok_or_else(|| {
                    PortError::InvalidConfiguration(format!(
                        "WAV fixture {fixture_name} has no resolved path"
                    ))
                })?;
                let stream = WavFixtureStream::open(path, config.stream_id, cancellation)?;
                Ok(Box::new(stream))
            }
            AudioSourceConfig::Microphone { .. } => {
                let epoch = self.allocate_epoch();
                let stream =
                    mic::start_microphone(&config, epoch, self.queue_chunks, cancellation)?;
                Ok(Box::new(stream))
            }
            AudioSourceConfig::SystemLoopback {
                device_name,
                consent_acknowledged,
            } => {
                if !consent_acknowledged {
                    return Err(PortError::InvalidConfiguration(
                        "system loopback requires explicit consent_acknowledged before starting"
                            .to_owned(),
                    ));
                }
                self.open_system_loopback_device(
                    config.stream_id,
                    device_name.clone(),
                    cancellation,
                    LoopbackConsent::acknowledge_whole_device_echo_risk(),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ports::PCM_SAMPLE_RATE_HZ;
    use tempfile::tempdir;

    #[test]
    fn wav_fixture_opens_through_the_audio_input_port() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("port-test.wav");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36_u32 + 3_200).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&PCM_SAMPLE_RATE_HZ.to_le_bytes());
        bytes.extend_from_slice(&(PCM_SAMPLE_RATE_HZ * 2).to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&3_200_u32.to_le_bytes());
        bytes.extend_from_slice(&[0_u8; 3_200]);
        std::fs::write(&path, bytes).unwrap();
        let input = NativeAudioInput::new();
        let config = AudioStreamConfig {
            stream_id: StreamId(11),
            source: AudioSourceConfig::WavFixture {
                fixture_name: "port-test.wav".to_owned(),
            },
            fixture_path: Some(path),
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        let mut stream = input.open_stream(config, CancellationToken::new()).unwrap();
        let frame = stream.read_frame().unwrap().unwrap();
        assert_eq!(frame.stream_id, StreamId(11));
        assert_eq!(frame.samples.len(), 1_600);
        assert!(stream.read_frame().unwrap().is_none());
    }

    #[test]
    fn system_loopback_without_consent_is_rejected_before_touching_hardware() -> Result<(), String>
    {
        let input = NativeAudioInput::new();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let config = AudioStreamConfig {
            stream_id: StreamId(12),
            source: AudioSourceConfig::SystemLoopback {
                device_name: None,
                consent_acknowledged: false,
            },
            fixture_path: None,
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        let Err(error) = input.open_stream(config, cancelled) else {
            return Err("loopback without consent must be rejected".to_owned());
        };
        let PortError::InvalidConfiguration(message) = error else {
            return Err(format!("expected InvalidConfiguration, got {error}"));
        };
        assert!(message.contains("system loopback requires explicit consent_acknowledged"));
        Ok(())
    }

    /// Opt-in hardware smoke: enumerates real microphones and, when a default
    /// microphone exists, captures a short window without requiring speech.
    #[test]
    #[ignore = "requires a Windows audio host / optional microphone"]
    fn real_default_microphone_smoke() -> Result<(), String> {
        let input = NativeAudioInput::new();
        let devices = input.list_microphones().map_err(|e| e.to_string())?;
        if !devices.iter().any(|device| device.is_default) {
            eprintln!("no default microphone present; enumeration-only smoke passed");
            return Ok(());
        }
        let config = AudioStreamConfig {
            stream_id: StreamId(90),
            source: AudioSourceConfig::Microphone { device_name: None },
            fixture_path: None,
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        let cancelled = CancellationToken::new();
        let mut stream =
            mic::start_microphone(&config, 1, DEFAULT_CAPTURE_QUEUE_CHUNKS, cancelled.clone())
                .map_err(|e| e.to_string())?;
        let start = std::time::Instant::now();
        let mut frames = 0_usize;
        while start.elapsed() < Duration::from_millis(250) {
            match stream.read_frame() {
                Ok(Some(frame)) => {
                    frame.validate().map_err(|e| e.to_string())?;
                    frames += 1;
                }
                Ok(None) | Err(PortError::Cancelled) => break,
                Err(error) => return Err(format!("microphone smoke failed: {error}")),
            }
        }
        cancelled.cancel();
        let stop_start = std::time::Instant::now();
        let _ = stream.read_frame();
        assert!(stop_start.elapsed() < Duration::from_secs(2));
        eprintln!(
            "microphone smoke received {frames} frames; stats: {:?}",
            stream.stats()
        );
        Ok(())
    }

    /// Opt-in hardware smoke: opens whole-device WASAPI loopback on the
    /// default render endpoint without requiring `YouTube` or user audio, then
    /// verifies that cancellation wakes a blocked `read_frame` promptly even
    /// when the endpoint is idle.
    #[test]
    #[ignore = "requires a Windows default render endpoint"]
    fn real_default_system_loopback_smoke() -> Result<(), String> {
        let cancelled = CancellationToken::new();
        let mut stream = start_system_loopback(
            LoopbackOpenOptions {
                stream_id: StreamId(91),
                capture_epoch: 1,
                device_name: None,
                queue_chunks: DEFAULT_CAPTURE_QUEUE_CHUNKS,
                shutdown_timeout: Duration::from_secs(2),
            },
            LoopbackConsent::acknowledge_whole_device_echo_risk(),
            cancelled.clone(),
        )
        .map_err(|e| e.to_string())?;
        let worker = std::thread::spawn(move || {
            let mut frames = 0_usize;
            loop {
                match stream.read_frame() {
                    Ok(Some(frame)) => {
                        frame.validate().map_err(|e| e.to_string())?;
                        frames += 1;
                    }
                    Ok(None) | Err(PortError::Cancelled) => break,
                    Err(error) => return Err(format!("system loopback smoke failed: {error}")),
                }
            }
            Ok::<_, String>((frames, stream.stats()))
        });
        std::thread::sleep(Duration::from_millis(150));
        let stop_start = std::time::Instant::now();
        cancelled.cancel();
        let (frames, stats) = worker
            .join()
            .map_err(|_| "loopback worker panicked".to_owned())??;
        assert!(stop_start.elapsed() < Duration::from_secs(2));
        eprintln!("system loopback smoke received {frames} frames; stats: {stats:?}");
        Ok(())
    }

    /// Opt-in integration proof: stream the real AMI WAV fixture through
    /// [`WavFixtureStream`] into a real Sortformer session (`push_audio`).
    #[test]
    #[ignore = "requires the native Sortformer helper and verified Nemotron Q8_0 GGUF"]
    fn real_wav_fixture_stream_feeds_sortformer_diarization() {
        use crate::ports::DiarizationSession;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = root.join("var/fixtures/es2004a-10_5-33_6.wav");
        let model = std::env::var_os("PROTOTYPE_1_NEMOTRON_GGUF").map_or_else(
            || {
                std::path::PathBuf::from(
                    r"U:\kimi\hex-vrc\var\lab\vad-artifact-research\gen2\models\Nemotron-3-Diarization.q8_0.gguf",
                )
            },
            std::path::PathBuf::from,
        );
        assert!(fixture.is_file() && model.is_file());
        let spec = crate::adapters::sortformer::model::nemotron_3_diarization_q8_0(
            crate::settings::ModelSourceHost::HuggingFace,
        );
        let port = crate::adapters::sortformer::SortformerPort::new(
            crate::adapters::sortformer::resolve_sortformer_helper(&root.join("native")),
            model.parent().unwrap(),
            crate::adapters::sortformer::process::SortformerHelperConfig::default(),
            crate::adapters::sortformer::SortformerStreamConfig::default(),
        )
        .unwrap();
        let input = NativeAudioInput::new();
        let mut stream = input
            .open_stream(
                AudioStreamConfig {
                    stream_id: StreamId(42),
                    source: AudioSourceConfig::WavFixture {
                        fixture_name: "es2004a-10_5-33_6.wav".to_owned(),
                    },
                    fixture_path: Some(fixture),
                    sample_rate_hz: PCM_SAMPLE_RATE_HZ,
                },
                CancellationToken::new(),
            )
            .unwrap();
        let mut session = port
            .open_session(
                &crate::ports::DiarizationConfig {
                    stream_id: StreamId(42),
                    model: spec,
                    backend: crate::settings::ComputeBackend::Cpu,
                    vulkan_device: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        let mut total_samples = 0_usize;
        let mut frames = 0_usize;
        while let Some(frame) = stream.read_frame().unwrap() {
            total_samples += frame.samples.len();
            frames += 1;
            session.push_audio(frame).unwrap();
        }
        session.flush().unwrap();
        let events = session.get_segments().unwrap();
        session.finish().unwrap();
        let mut slots: Vec<u8> = events
            .iter()
            .flat_map(|event| event.active.iter().map(|a| a.slot.index()))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let has_overlap = events.iter().any(|event| event.active.len() >= 2);
        eprintln!(
            "WavFixtureStream -> Sortformer: {frames} frames, {total_samples} samples, slots={slots:?}, overlap={has_overlap}"
        );
        assert_eq!(total_samples, 369_600);
        assert!(slots.len() >= 3);
        assert!(has_overlap);
    }
}
