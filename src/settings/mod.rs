//! Schema-v1 application settings types and transactional persistence.

mod model;
mod provider;
mod secrets;
mod store;

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use model::{ModelArtifactSpec, ModelRole, ModelSourceHost};
pub use provider::{
    MAX_PROVIDER_TIMEOUT_MS, MAX_PROVIDER_TOKENS, MIN_PROVIDER_TIMEOUT_MS, ProviderProtocol,
    ProviderSettings, ProviderSlot, validate_base_url,
};
pub use secrets::{SECRETS_SCHEMA_VERSION, SecretString, SecretsFile, SecretsStore};
pub use store::SettingsStore;

pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("settings validation failed: {0}")]
    Validation(String),
    #[error("settings are read-only: {0}")]
    ReadOnly(String),
    #[error("settings I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("settings serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

impl SettingsError {
    pub fn notice_code(&self) -> crate::app::NoticeCode {
        use crate::app::NoticeCode;
        match self {
            Self::ReadOnly(message) if message.starts_with("secrets") => {
                NoticeCode::SecretsReadOnly
            }
            Self::ReadOnly(_) => NoticeCode::SettingsReadOnly,
            Self::Io(_) | Self::Json(_) => NoticeCode::SettingsInvalid,
            Self::Validation(message) => {
                if message.contains("select an exact Vulkan PCI device") {
                    NoticeCode::VulkanDeviceRequired
                } else if message.contains("no verified model configured") {
                    NoticeCode::ModelsMissing
                } else if message.contains("Vulkan PCI device") {
                    NoticeCode::PciDeviceInvalid
                } else if message.contains("WAV fixture") {
                    NoticeCode::FixtureNameInvalid
                } else if message.contains("microphone device name") {
                    NoticeCode::MicrophoneNameInvalid
                } else if message.contains("base URL") {
                    NoticeCode::ProviderUrlInvalid
                } else if message.contains("provider model") {
                    NoticeCode::ProviderModelInvalid
                } else if message.contains("provider timeout_ms") {
                    NoticeCode::ProviderTimeoutInvalid
                } else if message.contains("provider max_tokens") {
                    NoticeCode::ProviderTokensInvalid
                } else if message.contains("API key must not be empty") {
                    NoticeCode::SecretEmpty
                } else if message.contains("system loopback requires explicit consent_acknowledged")
                {
                    NoticeCode::LoopbackConsentRequired
                } else if message.contains("secret name") {
                    NoticeCode::SecretNameInvalid
                } else {
                    NoticeCode::SettingsLimitInvalid
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeBackend {
    /// One explicitly selected Vulkan GPU for native heavy models.
    #[default]
    Vulkan,
    /// CPU execution, used only when explicitly selected.
    Cpu,
}

/// Exact Vulkan physical-device PCI bus/device/function address.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct VulkanPciDevice {
    pub domain: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl VulkanPciDevice {
    /// Parse a Linux/Vulkan-style PCI BDF string such as `0000:03:00.0`.
    pub fn from_bdf(value: &str) -> Result<Self, SettingsError> {
        let invalid = || {
            SettingsError::Validation(
                "Vulkan PCI device must be in DDDD:BB:DD.F form (e.g. 0000:03:00.0)".to_owned(),
            )
        };
        let value = value.trim();
        let Some((domain, rest)) = value.split_once(':') else {
            return Err(invalid());
        };
        let Some((bus, rest)) = rest.split_once(':') else {
            return Err(invalid());
        };
        let Some((device, function)) = rest.split_once('.') else {
            return Err(invalid());
        };
        if !(1..=4).contains(&domain.len())
            || bus.len() != 2
            || device.len() != 2
            || function.len() != 1
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':' || byte == b'.')
        {
            return Err(invalid());
        }
        let domain = u16::from_str_radix(domain, 16).map_err(|_| invalid())?;
        let bus = u8::from_str_radix(bus, 16).map_err(|_| invalid())?;
        let device = u8::from_str_radix(device, 16).map_err(|_| invalid())?;
        let function = u8::from_str_radix(function, 16).map_err(|_| invalid())?;
        if function > 7 {
            return Err(invalid());
        }
        Ok(Self {
            domain,
            bus,
            device,
            function,
        })
    }
}

impl fmt::Display for VulkanPciDevice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:04x}:{:02x}:{:02x}.{:x}",
            self.domain, self.bus, self.device, self.function
        )
    }
}

impl From<VulkanPciDevice> for String {
    fn from(device: VulkanPciDevice) -> Self {
        device.to_string()
    }
}

impl TryFrom<String> for VulkanPciDevice {
    type Error = SettingsError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_bdf(&value)
    }
}

impl Serialize for VulkanPciDevice {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VulkanPciDevice {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_bdf(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NativeSettings {
    pub backend: ComputeBackend,
    /// Required before starting on `ComputeBackend::Vulkan`; never silently
    /// downgraded to CPU when absent or when Vulkan initialization fails.
    pub vulkan_device: Option<VulkanPciDevice>,
    pub queue_capacity: usize,
    pub worker_timeout_ms: u64,
    pub shutdown_timeout_ms: u64,
}

impl Default for NativeSettings {
    fn default() -> Self {
        Self {
            backend: ComputeBackend::Vulkan,
            vulkan_device: None,
            queue_capacity: 32,
            worker_timeout_ms: 30_000,
            shutdown_timeout_ms: 5_000,
        }
    }
}

impl NativeSettings {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if !(1..=1_024).contains(&self.queue_capacity) {
            return Err(SettingsError::Validation(
                "native queue_capacity must be within 1..=1024".to_owned(),
            ));
        }
        if !(100..=300_000).contains(&self.worker_timeout_ms) {
            return Err(SettingsError::Validation(
                "worker_timeout_ms must be within 100..=300000".to_owned(),
            ));
        }
        if !(100..=60_000).contains(&self.shutdown_timeout_ms) {
            return Err(SettingsError::Validation(
                "shutdown_timeout_ms must be within 100..=60000".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn selected_device_label(&self) -> String {
        match self.backend {
            ComputeBackend::Cpu => "CPU (explicit)".to_owned(),
            ComputeBackend::Vulkan => self.vulkan_device.map_or_else(
                || "Vulkan (no device selected)".to_owned(),
                |pci| format!("Vulkan {pci}"),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AudioSourceConfig {
    Microphone {
        device_name: Option<String>,
    },
    WavFixture {
        fixture_name: String,
    },
    /// Whole-device Windows render-endpoint loopback. Both fields default so
    /// older JSON never implies consent; saving/starting requires explicit
    /// user acknowledgement of whole-device capture and self-echo risk.
    SystemLoopback {
        #[serde(default)]
        device_name: Option<String>,
        #[serde(default)]
        consent_acknowledged: bool,
    },
}

impl AudioSourceConfig {
    pub fn validate(&self) -> Result<(), SettingsError> {
        match self {
            Self::Microphone { device_name } => {
                if device_name.as_ref().is_some_and(|name| {
                    name.trim().is_empty() || name.chars().any(char::is_control)
                }) {
                    return Err(SettingsError::Validation(
                        "microphone device name must not be blank".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::WavFixture { fixture_name } => {
                crate::paths::AppPaths::under_var_root(std::path::PathBuf::from("var"))
                    .fixture_path(fixture_name)
                    .map_err(|error| SettingsError::Validation(error.to_string()))?;
                Ok(())
            }
            Self::SystemLoopback {
                device_name,
                consent_acknowledged,
            } => {
                if device_name.as_ref().is_some_and(|name| {
                    name.trim().is_empty() || name.chars().any(char::is_control)
                }) {
                    return Err(SettingsError::Validation(
                        "loopback render endpoint name must not be blank".to_owned(),
                    ));
                }
                if !consent_acknowledged {
                    return Err(SettingsError::Validation(
                        "system loopback requires explicit consent_acknowledged before saving or starting"
                            .to_owned(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub source: AudioSourceConfig,
    pub history_ms: u32,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            source: AudioSourceConfig::Microphone { device_name: None },
            history_ms: 15_000,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSettings {
    pub diarization: Option<ModelArtifactSpec>,
    pub stt: Option<ModelArtifactSpec>,
    pub embeddings: Option<ModelArtifactSpec>,
}

impl ModelSettings {
    pub fn validate(&self) -> Result<(), SettingsError> {
        for (role, spec) in [
            (ModelRole::Diarization, self.diarization.as_ref()),
            (ModelRole::SpeechToText, self.stt.as_ref()),
            (ModelRole::Embeddings, self.embeddings.as_ref()),
        ] {
            if let Some(spec) = spec {
                if spec.role != role {
                    return Err(SettingsError::Validation(format!(
                        "model {} is configured for the wrong role",
                        spec.id
                    )));
                }
                spec.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslationSettings {
    pub enabled: bool,
    pub source_language: String,
    pub target_language: String,
    pub primary: Option<ProviderSettings>,
    pub backup: Option<ProviderSettings>,
}

impl Default for TranslationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            source_language: "auto".to_owned(),
            target_language: "en".to_owned(),
            primary: None,
            backup: None,
        }
    }
}

impl TranslationSettings {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.target_language.trim().is_empty()
            || self.target_language.chars().any(char::is_control)
        {
            return Err(SettingsError::Validation(
                "target language must not be empty".to_owned(),
            ));
        }
        if self.source_language.trim().is_empty()
            || self.source_language.chars().any(char::is_control)
        {
            return Err(SettingsError::Validation(
                "source language must not be empty".to_owned(),
            ));
        }
        for provider in [self.primary.as_ref(), self.backup.as_ref()]
            .into_iter()
            .flatten()
        {
            provider.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PipelineLimits {
    pub max_utterance_ms: u64,
    pub max_transcript_rows: usize,
    pub max_registry_entries: usize,
}

impl Default for PipelineLimits {
    fn default() -> Self {
        Self {
            max_utterance_ms: 15_000,
            max_transcript_rows: 200,
            max_registry_entries: 128,
        }
    }
}

impl PipelineLimits {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if !(500..=60_000).contains(&self.max_utterance_ms) {
            return Err(SettingsError::Validation(
                "max_utterance_ms must be within 500..=60000".to_owned(),
            ));
        }
        if !(10..=10_000).contains(&self.max_transcript_rows) {
            return Err(SettingsError::Validation(
                "max_transcript_rows must be within 10..=10000".to_owned(),
            ));
        }
        if !(1..=4_096).contains(&self.max_registry_entries) {
            return Err(SettingsError::Validation(
                "max_registry_entries must be within 1..=4096".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub schema_version: u32,
    pub audio: AudioSettings,
    pub native: NativeSettings,
    pub models: ModelSettings,
    pub translation: TranslationSettings,
    pub limits: PipelineLimits,
    pub ui: crate::locale::UiSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            audio: AudioSettings::default(),
            native: NativeSettings::default(),
            models: ModelSettings::default(),
            translation: TranslationSettings::default(),
            limits: PipelineLimits::default(),
            ui: crate::locale::UiSettings::default(),
        }
    }
}

impl AppSettings {
    /// Structural validation applied on load and before every atomic save.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.schema_version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsError::Validation(format!(
                "unsupported settings schema_version {} (expected {SETTINGS_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        self.audio.source.validate()?;
        if !(1_000..=120_000).contains(&self.audio.history_ms) {
            return Err(SettingsError::Validation(
                "audio history_ms must be within 1000..=120000".to_owned(),
            ));
        }
        self.native.validate()?;
        self.models.validate()?;
        self.translation.validate()?;
        self.limits.validate()?;
        Ok(())
    }

    /// Readiness checks for a diarization-only Sortformer run: structural
    /// validity, an explicit backend/device selection, and a configured
    /// diarization artifact. STT and embedding models are not required for
    /// diarization-only preview mode.
    pub fn validate_for_diarization_start(&self) -> Result<(), SettingsError> {
        self.validate()?;
        if self.native.backend == ComputeBackend::Vulkan && self.native.vulkan_device.is_none() {
            return Err(SettingsError::Validation(
                "select an exact Vulkan PCI device or explicitly choose CPU before starting"
                    .to_owned(),
            ));
        }
        if self.models.diarization.is_none() {
            return Err(SettingsError::Validation(
                "no verified model configured for: diarization".to_owned(),
            ));
        }
        Ok(())
    }

    /// Additional readiness checks required before a pipeline run can start.
    /// Never falls back from Vulkan to CPU implicitly.
    pub fn validate_for_pipeline_start(&self) -> Result<(), SettingsError> {
        self.validate_for_diarization_start()?;
        let missing: Vec<&str> = [
            (self.models.stt.is_none(), "STT"),
            (self.models.embeddings.is_none(), "embeddings"),
        ]
        .into_iter()
        .filter_map(|(missing, label)| missing.then_some(label))
        .collect();
        if !missing.is_empty() {
            return Err(SettingsError::Validation(format!(
                "no verified model configured for: {}",
                missing.join(", ")
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn vulkan_pci_device_round_trips_exact_bdf() {
        let device = VulkanPciDevice::from_bdf("0000:03:00.0").unwrap();
        assert_eq!(device.to_string(), "0000:03:00.0");
        let json = serde_json::to_string(&device).unwrap();
        assert_eq!(json, "\"0000:03:00.0\"");
        assert_eq!(
            serde_json::from_str::<VulkanPciDevice>(&json).unwrap(),
            device
        );
        assert!(VulkanPciDevice::from_bdf("03:00.0").is_err());
        assert!(VulkanPciDevice::from_bdf("0000:03:00.8").is_err());
    }

    #[test]
    fn default_settings_are_valid_but_start_requires_device_and_models() {
        let settings = AppSettings::default();
        assert!(settings.validate().is_ok());
        assert!(settings.validate_for_pipeline_start().is_err());

        let mut explicit_cpu = settings.clone();
        explicit_cpu.native.backend = ComputeBackend::Cpu;
        assert!(explicit_cpu.validate_for_pipeline_start().is_err());
    }

    #[test]
    fn system_loopback_json_defaults_to_no_consent_and_requires_acknowledgement() {
        let source: AudioSourceConfig =
            serde_json::from_str(r#"{"kind":"system-loopback"}"#).unwrap();
        assert_eq!(
            source,
            AudioSourceConfig::SystemLoopback {
                device_name: None,
                consent_acknowledged: false,
            }
        );
        assert_eq!(
            source.validate().unwrap_err().notice_code(),
            crate::app::NoticeCode::LoopbackConsentRequired
        );

        let acknowledged = AudioSourceConfig::SystemLoopback {
            device_name: Some("Speakers (Realtek)".to_owned()),
            consent_acknowledged: true,
        };
        assert!(acknowledged.validate().is_ok());
        let blank = AudioSourceConfig::SystemLoopback {
            device_name: Some("  ".to_owned()),
            consent_acknowledged: true,
        };
        assert!(blank.validate().is_err());
    }
}
