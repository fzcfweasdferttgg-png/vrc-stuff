use std::fmt;

use serde::{Deserialize, Serialize};

/// One of the two ordered translation provider slots. Primary and backup are
/// configured and validated independently: neither slot can disable the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderSlot {
    Primary,
    Backup,
}

impl ProviderSlot {
    pub const ALL: [Self; 2] = [Self::Primary, Self::Backup];

    pub const fn index(self) -> usize {
        match self {
            Self::Primary => 0,
            Self::Backup => 1,
        }
    }

    /// The default `secrets.json` entry name for this slot. Existing custom
    /// secret names in settings remain untouched.
    pub const fn default_secret_name(self) -> &'static str {
        match self {
            Self::Primary => "translation_primary",
            Self::Backup => "translation_backup",
        }
    }
}

impl fmt::Display for ProviderSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary => formatter.write_str("primary"),
            Self::Backup => formatter.write_str("backup"),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct ModelKey {
    pub artifact: String,
    pub backend: String,
    pub device: String,
}

/// Compute backend selectable for an ASR or VAD channel assignment.
/// Only CPU and Vulkan exist; CUDA/ONNX are intentionally unsupported.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeBackend {
    #[default]
    Cpu,
    Vulkan,
}

/// One enumerated compute device, for diagnostics and settings snapshots.
/// Registry indices are deliberately omitted: they are not stable across
/// processes, and [`DeviceSummary::device_id`] is the persistent identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_type: String,
    pub device_id: Option<String>,
    pub memory_total: u64,
    pub memory_free: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeSharing {
    Shared,
    Independent,
}

pub fn runtime_sharing(self_model: &ModelKey, peer_model: &ModelKey) -> RuntimeSharing {
    if self_model == peer_model {
        RuntimeSharing::Shared
    } else {
        RuntimeSharing::Independent
    }
}

/// Which speech source captured an [`AudioChunk`]. Each source keeps its own
/// capture clock; microphone and peer sample counters are never merged.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AudioSource {
    /// The user's own microphone.
    #[serde(rename = "self")]
    SelfSource,
    /// Desktop/process audio from other VRChat participants.
    #[serde(rename = "peer")]
    Peer,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioChunk {
    /// Which source captured these samples.
    pub source: AudioSource,
    /// Capture run of the source. A restart begins a new epoch so queued
    /// audio from a previous run is recognizable and never merged.
    pub capture_epoch: u64,
    /// Index of this chunk's first sample in the source's own sample stream
    /// for this epoch. The counter advances by captured samples even when a
    /// chunk is dropped, so a jump between delivered chunks marks lost audio.
    pub first_sample: u64,
    /// Sample rate of `samples` in Hz.
    pub sample_rate: u32,
    /// Audio before this chunk was lost or the stream glitched. Stateful
    /// consumers (resampler, VAD) must reset before using these samples.
    pub discontinuity: bool,
    pub samples: Vec<f32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Translation {
    pub source: Transcript,
    pub text: String,
    pub target_language: String,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn key(artifact: &str, device: &str) -> ModelKey {
        ModelKey {
            artifact: artifact.into(),
            backend: "vulkan".into(),
            device: device.into(),
        }
    }

    #[test]
    fn equal_model_keys_share_runtime_but_different_keys_do_not() {
        assert_eq!(
            runtime_sharing(&key("whisper", "gpu-a"), &key("whisper", "gpu-a")),
            RuntimeSharing::Shared
        );
        assert_eq!(
            runtime_sharing(&key("whisper", "gpu-a"), &key("whisper", "gpu-b")),
            RuntimeSharing::Independent
        );
        assert_eq!(
            runtime_sharing(&key("whisper", "gpu-a"), &key("parakeet", "gpu-a")),
            RuntimeSharing::Independent
        );
    }

    #[test]
    fn audio_chunk_carries_source_epoch_counter_and_discontinuity() {
        let chunk = AudioChunk {
            source: AudioSource::SelfSource,
            capture_epoch: 7,
            first_sample: 1_600,
            sample_rate: 48_000,
            discontinuity: true,
            samples: vec![0.0, 0.5],
        };
        let json = serde_json::to_value(&chunk).expect("chunk serializes");
        assert_eq!(json["source"], "self");
        assert_eq!(json["capture_epoch"], 7);
        assert_eq!(json["first_sample"], 1_600);
        assert_eq!(json["sample_rate"], 48_000);
        assert_eq!(json["discontinuity"], true);
        let peer = serde_json::to_value(AudioSource::Peer).expect("source serializes");
        assert_eq!(peer, "peer");
    }
}
