use std::path::PathBuf;

use crate::domain::StreamId;
use crate::settings::AudioSourceConfig;

use super::{CancellationToken, PortError};

pub const PCM_SAMPLE_RATE_HZ: u32 = 16_000;
/// One callback/frame may hold at most one second of 16 kHz mono audio.
pub const MAX_FRAME_SAMPLES: usize = 16_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioStreamConfig {
    pub stream_id: StreamId,
    pub source: AudioSourceConfig,
    /// Resolved `var/fixtures/<name>.wav` path when `source` is a WAV fixture.
    pub fixture_path: Option<PathBuf>,
    pub sample_rate_hz: u32,
}

impl AudioStreamConfig {
    pub fn validate(&self) -> Result<(), PortError> {
        if self.sample_rate_hz != PCM_SAMPLE_RATE_HZ {
            return Err(PortError::InvalidConfiguration(format!(
                "pipeline requires {PCM_SAMPLE_RATE_HZ} Hz mono PCM, got {} Hz",
                self.sample_rate_hz
            )));
        }
        if matches!(self.source, AudioSourceConfig::WavFixture { .. })
            && self.fixture_path.is_none()
        {
            return Err(PortError::InvalidConfiguration(
                "WAV fixture source requires a resolved fixture_path".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Mono 16 kHz floating-point PCM window from the shared mixed input.
#[derive(Clone, Debug, PartialEq)]
pub struct PcmFrame {
    pub stream_id: StreamId,
    pub start_ms: u64,
    pub samples: Vec<f32>,
}

impl PcmFrame {
    pub fn validate(&self) -> Result<(), PortError> {
        if self.samples.is_empty() || self.samples.len() > MAX_FRAME_SAMPLES {
            return Err(PortError::InvalidConfiguration(format!(
                "PCM frame must contain 1..={MAX_FRAME_SAMPLES} samples"
            )));
        }
        if self.samples.iter().any(|sample| !sample.is_finite()) {
            return Err(PortError::InvalidConfiguration(
                "PCM frame contains non-finite samples".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Bounded pull-based PCM stream owned by the pipeline worker.
pub trait AudioStream: Send {
    /// Return the next frame, `None` on clean EOF (WAV fixture), or an error.
    fn read_frame(&mut self) -> Result<Option<PcmFrame>, PortError>;

    fn cancel(&mut self);
}

pub trait AudioInputPort: Send + Sync {
    fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError>;

    fn open_stream(
        &self,
        config: AudioStreamConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn pcm_frames_enforce_mono_rate_and_bounded_size() {
        let frame = PcmFrame {
            stream_id: StreamId(1),
            start_ms: 0,
            samples: vec![0.0; 1_600],
        };
        assert!(frame.validate().is_ok());

        let oversized = PcmFrame {
            samples: vec![0.0; MAX_FRAME_SAMPLES + 1],
            ..frame.clone()
        };
        assert!(oversized.validate().is_err());
        let non_finite = PcmFrame {
            samples: vec![f32::NAN],
            ..frame
        };
        assert!(non_finite.validate().is_err());
    }
}
