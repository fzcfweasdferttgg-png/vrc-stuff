//! Default and explicitly named Windows microphone capture via `cpal`.
//!
//! Adapted from `hex-vrc/src/cpal_input.rs`: the device opens in its default
//! configuration. The real-time callback converts interleaved buffers to mono
//! `f32` (integer full scale `2^(bits - 1)`) and offers them to a bounded
//! `sync_channel` without blocking. A full queue drops the whole chunk,
//! increments the drop counter, and flags the next delivered chunk as a
//! discontinuity. Fatal host errors are recorded lock-free with sanitized
//! static messages, and shutdown drops the `cpal::Stream` (joining its worker)
//! before draining the stop-time tail PCM.

use std::sync::atomic::Ordering;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::domain::StreamId;
use crate::ports::{AudioDeviceInfo, AudioStreamConfig, CancellationToken, PortError};
use crate::settings::AudioSourceConfig;

use super::chunk::{
    CaptureFatalKind, CaptureSourceKind, ChunkAssembler, ChunkSender, SharedCaptureMetrics,
    is_fatal_error, is_sample_loss,
};
use super::stream::{CaptureStopper, NormalizedAudioStream};

/// Default queue bound in chunks (~640 ms at a 10 ms WASAPI callback period).
pub const DEFAULT_QUEUE_CHUNKS: usize = 64;
const MAX_ENUMERATED_DEVICES: usize = 256;

/// Enumerate Windows microphone devices for settings display and selection.
pub fn list_microphones() -> Result<Vec<AudioDeviceInfo>, PortError> {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());
    let mut devices = Vec::new();
    for device in host
        .input_devices()
        .map_err(|error| {
            PortError::Unavailable(format!("could not enumerate microphones: {error}"))
        })?
        .take(MAX_ENUMERATED_DEVICES)
    {
        let id = device
            .id()
            .map_or_else(|_| device.to_string(), |id| id.to_string());
        let name = device.description().map_or_else(
            |_| device.to_string(),
            |description| description.name().to_owned(),
        );
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(AudioDeviceInfo {
            id,
            name,
            is_default,
        });
    }
    Ok(devices)
}

fn resolve_microphone(host: &cpal::Host, device_name: Option<&str>) -> Result<Device, PortError> {
    match device_name {
        None => host.default_input_device().ok_or_else(|| {
            PortError::Unavailable("the system reports no default microphone device".to_owned())
        }),
        Some(name) => {
            let devices = host.input_devices().map_err(|error| {
                PortError::Unavailable(format!("could not enumerate microphones: {error}"))
            })?;
            for device in devices {
                let matches_name = device
                    .description()
                    .is_ok_and(|description| description.name() == name)
                    || device.to_string() == name
                    || device.id().is_ok_and(|id| id.to_string() == name);
                if matches_name {
                    return Ok(device);
                }
            }
            Err(PortError::Unavailable(format!(
                "the selected microphone '{name}' is not available; refresh devices or choose the system default"
            )))
        }
    }
}

/// Open and start microphone capture for `config`, returning a normalized
/// 16 kHz mono stream. `capture_epoch` must increase across capture restarts.
// Integer PCM samples wider than 24 bits and f64 device buffers convert to
// f32 full-scale floats by design (matching hex-vrc's exact scaling).
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn start_microphone(
    config: &AudioStreamConfig,
    capture_epoch: u64,
    queue_chunks: usize,
    cancellation: CancellationToken,
) -> Result<NormalizedAudioStream, PortError> {
    cancellation.check()?;
    let AudioSourceConfig::Microphone { device_name } = &config.source else {
        return Err(PortError::InvalidConfiguration(
            "microphone capture requires AudioSourceConfig::Microphone".to_owned(),
        ));
    };
    let host = cpal::default_host();
    let device = resolve_microphone(&host, device_name.as_deref())?;
    let supported = device.default_input_config().map_err(|error| {
        PortError::Unavailable(format!(
            "could not read the microphone configuration: {error}"
        ))
    })?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let (stream, receiver, metrics) = build_typed_stream(
        &device,
        stream_config,
        sample_format,
        config.stream_id,
        capture_epoch,
        queue_chunks,
    )?;
    stream.play().map_err(|error| {
        PortError::Unavailable(format!("could not start microphone capture: {error}"))
    })?;

    let stopper = CpalStopper {
        stream: Some(stream),
        metrics: metrics.clone(),
    };
    Ok(NormalizedAudioStream::new(
        config.stream_id,
        CaptureSourceKind::Microphone,
        capture_epoch,
        receiver,
        metrics,
        cancellation,
        Some(Box::new(stopper)),
    ))
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn build_typed_stream(
    device: &Device,
    stream_config: StreamConfig,
    sample_format: SampleFormat,
    stream_id: StreamId,
    capture_epoch: u64,
    queue_chunks: usize,
) -> Result<
    (
        Stream,
        std::sync::mpsc::Receiver<super::chunk::AudioChunk>,
        SharedCaptureMetrics,
    ),
    PortError,
> {
    let native_rate = stream_config.sample_rate;
    let (sender, receiver, metrics) = ChunkSender::channel(queue_chunks);
    let telemetry = StreamTelemetry {
        metrics: metrics.clone(),
        glitched: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let make_state = || {
        ChunkAssembler::new(
            CaptureSourceKind::Microphone,
            stream_id,
            capture_epoch,
            native_rate,
        )
    };
    let stream = match sample_format {
        SampleFormat::F32 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: f32| s,
        ),
        SampleFormat::I16 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: i16| f32::from(s) / 32_768.0,
        ),
        SampleFormat::U16 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: u16| (f32::from(s) - 32_768.0) / 32_768.0,
        ),
        SampleFormat::I32 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: i32| s as f32 / 2_147_483_648.0,
        ),
        SampleFormat::I24 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: cpal::I24| s.inner() as f32 / 8_388_608.0,
        ),
        SampleFormat::I8 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: i8| f32::from(s) / 128.0,
        ),
        SampleFormat::U8 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: u8| (f32::from(s) - 128.0) / 128.0,
        ),
        SampleFormat::F64 => build_stream(
            device,
            stream_config,
            make_state(),
            sender,
            &telemetry,
            |s: f64| s as f32,
        ),
        format => {
            return Err(PortError::InvalidConfiguration(format!(
                "unsupported microphone sample format: {format:?}"
            )));
        }
    }?;
    Ok((stream, receiver, metrics))
}

/// Average interleaved frames to mono, tolerating a truncated trailing frame.
/// Non-finite driver samples are zeroed so one glitch never poisons the FFT
/// resampler; callers flag a discontinuity when sanitization occurs.
#[allow(clippy::cast_precision_loss)]
pub fn to_mono_f32<T: Copy>(
    data: &[T],
    channels: usize,
    convert: impl Fn(T) -> f32,
) -> (Vec<f32>, bool) {
    if channels == 0 {
        return (Vec::new(), false);
    }
    let mut sanitized = false;
    let samples = data
        .chunks(channels)
        .map(|frame| {
            let mut sum = 0.0_f32;
            for sample in frame {
                let value = convert(*sample);
                if value.is_finite() {
                    sum += value;
                } else {
                    sanitized = true;
                }
            }
            let mixed = sum / frame.len() as f32;
            if mixed.is_finite() {
                mixed
            } else {
                sanitized = true;
                0.0
            }
        })
        .collect();
    (samples, sanitized)
}

#[derive(Clone)]
struct StreamTelemetry {
    metrics: SharedCaptureMetrics,
    glitched: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct CpalStopper {
    stream: Option<Stream>,
    metrics: SharedCaptureMetrics,
}

impl CaptureStopper for CpalStopper {
    fn terminate_and_join(&mut self) {
        // `Stream::pause` on WASAPI is asynchronous; submit it best-effort as
        // an immediate hint unless a fatal error already killed the worker.
        // Dropping `Stream` synchronously terminates and joins cpal's worker
        // before the consumer drains the stop-time tail PCM.
        if let Some(stream) = self.stream.as_ref()
            && self.metrics.fatal_error().is_none()
        {
            let _ = stream.pause();
        }
        drop(self.stream.take());
    }
}

fn build_stream<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    mut state: ChunkAssembler,
    mut sender: ChunkSender,
    telemetry: &StreamTelemetry,
    convert: impl Fn(T) -> f32 + Send + 'static,
) -> Result<Stream, PortError> {
    let channels = usize::from(config.channels);
    if channels == 0 {
        return Err(PortError::InvalidConfiguration(
            "microphone reported zero channels".to_owned(),
        ));
    }
    let data_glitched = std::sync::Arc::clone(&telemetry.glitched);
    let data_metrics = telemetry.metrics.clone();
    let error_glitched = std::sync::Arc::clone(&telemetry.glitched);
    let error_metrics = telemetry.metrics.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], _info| {
                if data_glitched.swap(false, Ordering::AcqRel) {
                    state.mark_discontinuity();
                }
                let (mono, sanitized) = to_mono_f32(data, channels, &convert);
                if sanitized {
                    data_metrics.note_stream_error();
                    data_metrics.note_discontinuity();
                    state.mark_discontinuity();
                }
                sender.offer(&mut state, mono);
            },
            move |error| {
                // Runs on the audio thread: count and flag only, never log,
                // allocate, or lock. First fatal kind wins via CAS.
                error_metrics.note_stream_error();
                let kind = error.kind();
                if is_sample_loss(kind) {
                    error_metrics.note_discontinuity();
                    error_glitched.store(true, Ordering::Release);
                }
                if is_fatal_error(kind) {
                    error_metrics.record_fatal(CaptureFatalKind::from_cpal_kind(kind));
                }
            },
            None,
        )
        .map_err(|error| PortError::Unavailable(format!("could not open the microphone: {error}")))
}

/// Deterministic capture fixture producing phase-continuous 440 Hz chunks at
/// the same assembly path as live capture, without opening hardware.
pub struct FixtureInput {
    assembler: ChunkAssembler,
    emitted: u64,
}

impl FixtureInput {
    pub fn new(
        source: CaptureSourceKind,
        stream_id: StreamId,
        epoch: u64,
        sample_rate: u32,
    ) -> Self {
        Self {
            assembler: ChunkAssembler::new(source, stream_id, epoch, sample_rate),
            emitted: 0,
        }
    }

    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn next_chunk(&mut self, frames: usize) -> super::chunk::AudioChunk {
        let rate = f64::from(self.assembler.sample_rate());
        let start = self.emitted;
        let samples = (0..frames)
            .map(|index| {
                ((start + index as u64) as f64 * 440.0 * std::f64::consts::TAU / rate).sin() as f32
                    * 0.5
            })
            .collect();
        self.emitted = self.emitted.saturating_add(frames as u64);
        self.assembler.assemble(samples)
    }

    pub fn skip(&mut self, frames: usize) {
        self.assembler.note_dropped(frames);
        self.emitted = self.emitted.saturating_add(frames as u64);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ports::PCM_SAMPLE_RATE_HZ;

    #[test]
    fn mono_downmix_averages_frames_and_sanitizes_non_finite_samples() {
        let stereo = [1_i16, -1, 3, -3, 5];
        let (mono, sanitized) = to_mono_f32(&stereo, 2, |s| f32::from(s) / 32_768.0);
        assert!(!sanitized);
        assert_eq!(mono, vec![0.0, 0.0, 5.0 / 32_768.0]);

        let (mono, sanitized) = to_mono_f32(&[f32::NAN, 0.5], 1, |s| s);
        assert!(sanitized);
        assert_eq!(mono, vec![0.0, 0.5]);
        assert_eq!(to_mono_f32(&[1_i16], 0, f32::from).0, Vec::<f32>::new());
    }

    #[test]
    fn fixture_input_is_deterministic_and_reproduces_dropped_chunk_gap() {
        let mut one = FixtureInput::new(CaptureSourceKind::Microphone, StreamId(1), 9, 48_000);
        let mut two = FixtureInput::new(CaptureSourceKind::Microphone, StreamId(1), 9, 48_000);
        let a = one.next_chunk(96);
        let b = two.next_chunk(96);
        assert_eq!(a, b);
        one.skip(48);
        let after = one.next_chunk(96);
        assert!(after.discontinuity);
        assert_eq!(after.first_sample, 144);
        let continuous = FixtureInput::new(CaptureSourceKind::Microphone, StreamId(1), 9, 48_000)
            .next_chunk(240);
        assert_eq!(a.samples, &continuous.samples[..96]);
        assert_eq!(after.samples, &continuous.samples[144..]);
    }

    #[test]
    fn stream_config_requires_microphone_variant() {
        let config = AudioStreamConfig {
            stream_id: StreamId(1),
            source: crate::settings::AudioSourceConfig::WavFixture {
                fixture_name: "test.wav".to_owned(),
            },
            fixture_path: Some(std::path::PathBuf::from("test.wav")),
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        assert!(
            start_microphone(&config, 1, DEFAULT_QUEUE_CHUNKS, CancellationToken::new()).is_err()
        );
    }
}
