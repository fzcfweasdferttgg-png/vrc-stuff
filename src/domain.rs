use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelKey {
    pub artifact: String,
    pub backend: String,
    pub device: String,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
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
}
