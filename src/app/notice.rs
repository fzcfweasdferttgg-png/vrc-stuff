//! Structured, localizable application notices and pipeline errors.

use serde::{Deserialize, Serialize};

/// Stable machine-readable category for a user-visible message.
///
/// The GUI localizes every variant into English, Russian, and Korean; CLI and
/// MCP reports keep the stable `kebab-case` code plus the sanitized English
/// detail for diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoticeCode {
    PipelineUnavailable,
    VulkanDeviceRequired,
    ModelsMissing,
    FixtureMissing,
    AlreadyActive,
    NotRunning,
    StopBeforeSourceChange,
    AudioAdapterUnavailable,
    TranslationAdapterUnavailable,
    ShutdownTimeout,
    InvalidIdentityConfidence,
    SettingsRecovered,
    SettingsReadOnly,
    SettingsInvalid,
    SecretsReadOnly,
    SecretsInvalid,
    SecretEmpty,
    SecretNameInvalid,
    ProviderUrlInvalid,
    ProviderModelInvalid,
    ProviderTimeoutInvalid,
    ProviderTokensInvalid,
    PciDeviceInvalid,
    FixtureNameInvalid,
    MicrophoneNameInvalid,
    SettingsLimitInvalid,
    LoopbackConsentRequired,
    OperationFailed,
    RuntimeFailed,
}

impl NoticeCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PipelineUnavailable => "pipeline-unavailable",
            Self::VulkanDeviceRequired => "vulkan-device-required",
            Self::ModelsMissing => "models-missing",
            Self::FixtureMissing => "fixture-missing",
            Self::AlreadyActive => "already-active",
            Self::NotRunning => "not-running",
            Self::StopBeforeSourceChange => "stop-before-source-change",
            Self::AudioAdapterUnavailable => "audio-adapter-unavailable",
            Self::TranslationAdapterUnavailable => "translation-adapter-unavailable",
            Self::ShutdownTimeout => "shutdown-timeout",
            Self::InvalidIdentityConfidence => "invalid-identity-confidence",
            Self::SettingsRecovered => "settings-recovered",
            Self::SettingsReadOnly => "settings-read-only",
            Self::SecretsReadOnly => "secrets-read-only",
            Self::SecretsInvalid => "secrets-invalid",
            Self::SecretEmpty => "secret-empty",
            Self::SecretNameInvalid => "secret-name-invalid",
            Self::ProviderUrlInvalid => "provider-url-invalid",
            Self::ProviderModelInvalid => "provider-model-invalid",
            Self::ProviderTimeoutInvalid => "provider-timeout-invalid",
            Self::ProviderTokensInvalid => "provider-tokens-invalid",
            Self::PciDeviceInvalid => "pci-device-invalid",
            Self::FixtureNameInvalid => "fixture-name-invalid",
            Self::MicrophoneNameInvalid => "microphone-name-invalid",
            Self::SettingsLimitInvalid => "settings-limit-invalid",
            Self::SettingsInvalid => "settings-invalid",
            Self::LoopbackConsentRequired => "loopback-consent-required",
            Self::OperationFailed => "operation-failed",
            Self::RuntimeFailed => "runtime-failed",
        }
    }

    pub const ALL: [Self; 29] = [
        Self::PipelineUnavailable,
        Self::VulkanDeviceRequired,
        Self::ModelsMissing,
        Self::FixtureMissing,
        Self::AlreadyActive,
        Self::NotRunning,
        Self::StopBeforeSourceChange,
        Self::AudioAdapterUnavailable,
        Self::TranslationAdapterUnavailable,
        Self::ShutdownTimeout,
        Self::InvalidIdentityConfidence,
        Self::SettingsRecovered,
        Self::SettingsReadOnly,
        Self::SecretsReadOnly,
        Self::SecretsInvalid,
        Self::SecretEmpty,
        Self::SecretNameInvalid,
        Self::ProviderUrlInvalid,
        Self::ProviderModelInvalid,
        Self::ProviderTimeoutInvalid,
        Self::ProviderTokensInvalid,
        Self::PciDeviceInvalid,
        Self::FixtureNameInvalid,
        Self::MicrophoneNameInvalid,
        Self::SettingsLimitInvalid,
        Self::SettingsInvalid,
        Self::LoopbackConsentRequired,
        Self::OperationFailed,
        Self::RuntimeFailed,
    ];
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppNotice {
    pub code: NoticeCode,
    /// Sanitized English detail (never contains plaintext secrets).
    pub detail: String,
}

impl AppNotice {
    pub fn new(code: NoticeCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}
