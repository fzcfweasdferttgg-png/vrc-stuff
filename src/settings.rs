//! Resilient settings with read-only fallback and atomic saves.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::{ComputeBackend, ModelKey, ProviderSlot};
use crate::durable::atomic_write;
use crate::locale::{DefaultTargets, UiLanguage};
use crate::logging::LogMode;
use crate::model_catalog::{ModelDefinition, ModelRole};
use crate::secret::SecretString;
use crate::translate::ProviderConfig;

/// Maximum length of a named secret entry in `settings.json` / `secrets.json`.
pub const MAX_SECRET_NAME_CHARS: usize = 128;

/// Protocol spoken by one translation provider endpoint. The wire names match
/// the existing `settings.json` values (`openai` and `anthropic`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderProtocol {
    #[default]
    #[serde(rename = "openai")]
    OpenAiChatCompletions,
    #[serde(rename = "anthropic")]
    AnthropicMessages,
}

/// Nonsecret configuration of one translation provider slot. API keys are
/// never stored here: `secret` names the entry in `secrets.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub secret: String,
}

impl ProviderSettings {
    /// Draft defaults for a slot, including its conventional secret entry name.
    pub fn for_slot(slot: ProviderSlot) -> Self {
        Self {
            secret: slot.default_secret_name().to_owned(),
            ..Self::default()
        }
    }

    /// Validate the nonsecret configuration and secret entry name by reusing
    /// the adapter's own [`ProviderConfig`] rules (no network access).
    pub fn validate(&self) -> Result<(), String> {
        validate_secret_name(&self.secret)?;
        let candidate = ProviderConfig::new(
            self.protocol.into(),
            self.base_url.trim(),
            self.model.trim(),
            // Only the field-validation path reads `api_key`; no real secret
            // is needed to validate the nonsecret fields.
            SecretString::new("nonsecret-validation"),
            self.max_tokens,
            Duration::from_millis(self.timeout_ms),
        );
        candidate.validate().map_err(str::to_owned)
    }
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            protocol: ProviderProtocol::OpenAiChatCompletions,
            base_url: String::new(),
            model: String::new(),
            max_tokens: 256,
            timeout_ms: 10_000,
            secret: String::new(),
        }
    }
}

impl From<ProviderProtocol> for crate::translate::TranslationProtocol {
    fn from(protocol: ProviderProtocol) -> Self {
        match protocol {
            ProviderProtocol::OpenAiChatCompletions => Self::OpenAiChatCompletions,
            ProviderProtocol::AnthropicMessages => Self::AnthropicMessages,
        }
    }
}

/// Primary and backup provider configurations. Each slot is optional and
/// independent: removing or invalidating one never disables the other.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSlots {
    pub primary: Option<ProviderSettings>,
    pub backup: Option<ProviderSettings>,
}

impl ProviderSlots {
    pub fn get(&self, slot: ProviderSlot) -> Option<&ProviderSettings> {
        match slot {
            ProviderSlot::Primary => self.primary.as_ref(),
            ProviderSlot::Backup => self.backup.as_ref(),
        }
    }

    pub fn slot_mut(&mut self, slot: ProviderSlot) -> &mut Option<ProviderSettings> {
        match slot {
            ProviderSlot::Primary => &mut self.primary,
            ProviderSlot::Backup => &mut self.backup,
        }
    }
}

/// Validate a `secrets.json` entry name. Existing identifier-like names are
/// retained; surrounding whitespace, control characters, and unbounded names
/// are rejected so hand-edited or typed mistakes surface honestly.
pub fn validate_secret_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("no secret name is configured".into());
    }
    if name.trim() != name {
        return Err("a secret name must not have surrounding whitespace".into());
    }
    if name.chars().count() > MAX_SECRET_NAME_CHARS {
        return Err(format!(
            "a secret name must be at most {MAX_SECRET_NAME_CHARS} characters"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("a secret name must not contain control characters".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default = "settings_schema_version")]
    pub version: u32,
    pub audio: AudioSettings,
    pub transcription: TranscriptionSettings,
    pub vad: VadSettings,
    pub translation: TranslationSettings,
    pub overlay: OverlaySettings,
    pub logging: LoggingSettings,
    pub ui: UiSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: settings_schema_version(),
            audio: AudioSettings::default(),
            transcription: TranscriptionSettings::default(),
            vad: VadSettings::default(),
            translation: TranslationSettings::default(),
            overlay: OverlaySettings::default(),
            logging: LoggingSettings::default(),
            ui: UiSettings::default(),
        }
    }
}

const fn settings_schema_version() -> u32 {
    1
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub device: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptionSettings {
    pub self_channel: ChannelTranscriptionSettings,
    pub peer_channel: ChannelTranscriptionSettings,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelTranscriptionSettings {
    #[serde(flatten)]
    pub assignment: ModelAssignment,
    pub language: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VadSettings {
    pub self_channel: ModelAssignment,
    pub peer_channel: ModelAssignment,
}

/// One channel's model, backend, and optional persistent Vulkan device choice.
/// `model: None` resolves to the role's pinned default; `device_id: None` on
/// Vulkan means automatic device selection, while on CPU it must be `None`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelAssignment {
    pub model: Option<String>,
    pub backend: ComputeBackend,
    pub device_id: Option<String>,
}

impl ModelAssignment {
    /// The effective catalog model id for `role`.
    pub fn effective_model(&self, role: ModelRole) -> &str {
        self.model
            .as_deref()
            .unwrap_or_else(|| role.default_model())
    }

    /// The canonical runtime key shared by equal `{artifact, backend, device}`
    /// assignments. CPU never carries a device string; Vulkan `None` is empty.
    pub fn model_key(&self, role: ModelRole) -> ModelKey {
        ModelKey {
            artifact: self.effective_model(role).to_owned(),
            backend: match self.backend {
                ComputeBackend::Cpu => "cpu".into(),
                ComputeBackend::Vulkan => "vulkan".into(),
            },
            device: match self.backend {
                ComputeBackend::Cpu => String::new(),
                ComputeBackend::Vulkan => self.device_id.clone().unwrap_or_default(),
            },
        }
    }

    /// Validate the model's role, the backend/device combination, and any
    /// explicit persistent device identifier.
    pub fn validate(&self, role: ModelRole) -> Result<(), String> {
        self.validate_with(role, |id, role| {
            ModelDefinition::for_role(id, role).map(|_| ())
        })
    }

    /// Like [`Self::validate`], resolving model ids through an injected
    /// catalog resolver so imported models validate alongside built-ins.
    pub fn validate_with(
        &self,
        role: ModelRole,
        resolve: impl FnOnce(&str, ModelRole) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(id) = &self.model {
            resolve(id, role)?;
        }
        match self.backend {
            ComputeBackend::Cpu if self.device_id.is_some() => {
                Err("CPU model assignments cannot carry a Vulkan device id".into())
            }
            ComputeBackend::Vulkan => {
                if let Some(device_id) = &self.device_id {
                    validate_device_id(device_id)?;
                }
                Ok(())
            }
            ComputeBackend::Cpu => Ok(()),
        }
    }

    /// Restore invariants on a decoded settings file: CPU never retains a
    /// device id and an empty device id means automatic selection.
    fn sanitize(&mut self) -> bool {
        let mut repaired = false;
        if self.backend == ComputeBackend::Cpu && self.device_id.is_some() {
            self.device_id = None;
            repaired = true;
        }
        if self.device_id.as_deref() == Some("") {
            self.device_id = None;
            repaired = true;
        }
        repaired
    }
}

/// Validate a persistent Vulkan device identifier (`domain:bus:device.function`
/// from `VK_EXT_pci_bus_info`, or another non-empty hardware identifier).
/// Availability is deliberately not checked here: a saved GPU may be
/// temporarily disconnected and must remain representable in settings.
pub fn validate_device_id(device_id: &str) -> Result<(), String> {
    if device_id.is_empty() || device_id.trim() != device_id {
        return Err(
            "a Vulkan device id must be non-empty and have no surrounding whitespace".into(),
        );
    }
    if device_id.chars().count() > 128 {
        return Err("a Vulkan device id must be at most 128 characters".into());
    }
    if device_id
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("a Vulkan device id must not contain whitespace or control characters".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslationSettings {
    pub enabled: bool,
    pub self_target_language: String,
    pub peer_target_language: String,
    pub providers: ProviderSlots,
}

impl Default for TranslationSettings {
    fn default() -> Self {
        let targets = DefaultTargets::for_ui(UiLanguage::system());
        Self {
            enabled: false,
            self_target_language: targets.self_target,
            peer_target_language: targets.peer_target,
            providers: ProviderSlots::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlaySettings {
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingSettings {
    pub mode: LogMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub language: UiLanguage,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            language: UiLanguage::system(),
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    settings: Settings,
    writable: bool,
    warning: Option<String>,
}

impl SettingsStore {
    pub fn load(path: &Path) -> Self {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Self::new(path, Settings::default(), true, None);
            }
            Err(error) => {
                return Self::new(
                    path,
                    Settings::default(),
                    false,
                    Some(format!("settings could not be read: {error}")),
                );
            }
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Self::invalid(path, "settings root must be a JSON object");
            }
            Err(error) => {
                return Self::invalid(path, &format!("settings JSON is invalid: {error}"));
            }
        };
        let (mut settings, mut repaired) = decode_with_repair(value);
        repaired |= sanitize_assignments(&mut settings);
        if !repaired {
            return Self::new(path, settings, true, None);
        }
        let warning = "some settings were invalid; only those fields were reset".to_owned();
        match backup_invalid(path, &bytes) {
            Ok(_) => Self::new(path, settings, true, Some(warning)),
            Err(backup_error) => Self::new(
                path,
                settings,
                false,
                Some(format!("{warning}; backup failed: {backup_error}")),
            ),
        }
    }

    fn new(path: &Path, settings: Settings, writable: bool, warning: Option<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            settings,
            writable,
            warning,
        }
    }

    fn invalid(path: &Path, warning: &str) -> Self {
        Self::new(path, Settings::default(), false, Some(warning.into()))
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn replace(&mut self, settings: Settings) {
        self.settings = settings;
    }

    pub fn save(&self) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "settings were not read successfully; refusing to overwrite the file",
            ));
        }
        let mut value = serde_json::to_value(&self.settings)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        match fs::read(&self.path) {
            Ok(original) => {
                let original: Value = serde_json::from_slice(&original)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if !original.is_object() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "settings root is no longer a JSON object",
                    ));
                }
                preserve_unknown(&mut value, &original);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        atomic_write(&self.path, &bytes)
    }
}

fn sanitize_assignments(settings: &mut Settings) -> bool {
    let mut repaired = false;
    for assignment in [
        &mut settings.transcription.self_channel.assignment,
        &mut settings.transcription.peer_channel.assignment,
        &mut settings.vad.self_channel,
        &mut settings.vad.peer_channel,
    ] {
        if assignment.sanitize() {
            repaired = true;
        }
    }
    repaired
}

fn decode_with_repair<T>(value: Value) -> (T, bool)
where
    T: DeserializeOwned + Default,
{
    let mut candidate = value;
    let mut repaired = false;
    for _ in 0..64 {
        let deserializer = candidate.clone().into_deserializer();
        let decoded: Result<T, _> = serde_path_to_error::deserialize(deserializer);
        match decoded {
            Ok(settings) => return (settings, repaired),
            Err(error) => {
                let path = error.path().to_string();
                if !remove_invalid_path(&mut candidate, &path) {
                    return (T::default(), true);
                }
                repaired = true;
            }
        }
    }
    (T::default(), true)
}

fn remove_invalid_path(value: &mut Value, path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    let Some((last, parents)) = parts.split_last() else {
        return false;
    };
    let mut current = value;
    for part in parents {
        let Some(next) = current.get_mut(part) else {
            return false;
        };
        current = next;
    }
    current
        .as_object_mut()
        .and_then(|object| object.remove(*last))
        .is_some()
}

fn backup_invalid(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let backup = path.with_file_name(format!("{name}.unreadable-{digest}"));
    if backup.exists() {
        let existing = fs::read(backup)?;
        if existing != bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the existing settings recovery backup does not match the original bytes",
            ));
        }
        return Ok(());
    }
    atomic_write(&backup, bytes)
}

pub(crate) fn preserve_unknown(saved: &mut Value, original: &Value) {
    if let (Value::Object(saved), Value::Object(original)) = (saved, original) {
        for (key, value) in original {
            match saved.get_mut(key) {
                Some(known) => preserve_unknown(known, value),
                None => {
                    saved.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-settings-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_settings_can_be_saved_and_loaded() {
        let directory = TestDirectory::new("missing");
        let path = directory.path().join("settings.json");
        let store = SettingsStore::load(&path);
        assert!(store.warning().is_none());
        store.save().unwrap();
        assert_eq!(SettingsStore::load(&path).settings(), &Settings::default());
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
    }

    #[test]
    fn malformed_json_is_never_overwritten_by_defaults() {
        let directory = TestDirectory::new("malformed");
        let path = directory.path().join("settings.json");
        fs::write(&path, b"not json").unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.save().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn an_invalid_typed_setting_is_backed_up_before_a_save() {
        let directory = TestDirectory::new("typed");
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            br#"{"audio":{"device":"USB Mic"},"overlay":{"enabled":"yes"}}"#,
        )
        .unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.warning().is_some());
        assert_eq!(store.settings().audio.device.as_deref(), Some("USB Mic"));
        store.save().unwrap();
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_mismatched_existing_backup_blocks_overwriting_the_original() {
        let directory = TestDirectory::new("backup-mismatch");
        let path = directory.path().join("settings.json");
        let original = br#"{"overlay":{"enabled":"yes"}}"#;
        fs::write(&path, original).unwrap();
        let _ = SettingsStore::load(&path);
        let digest = format!("{:x}", Sha256::digest(original));
        let backup = path.with_file_name(format!("settings.json.unreadable-{digest}"));
        fs::write(backup, b"wrong backup").unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.save().is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn self_and_peer_models_are_independent_settings() {
        let mut settings = Settings::default();
        settings.transcription.self_channel.assignment.model = Some("whisper".into());
        settings.transcription.peer_channel.assignment.model = Some("parakeet".into());
        assert_ne!(
            settings.transcription.self_channel.assignment.model,
            settings.transcription.peer_channel.assignment.model
        );
        assert_eq!(settings.vad.self_channel, settings.vad.peer_channel);
        assert_eq!(
            settings.vad.self_channel.effective_model(ModelRole::Vad),
            "silero-vad-v6.2"
        );
        assert_eq!(
            settings.transcription.self_channel.assignment.backend,
            ComputeBackend::Cpu
        );
        assert_eq!(settings.vad.self_channel.device_id, None);
    }

    #[test]
    fn model_assignments_round_trip_and_enforce_role_and_device_rules() {
        let assignment = ModelAssignment {
            model: Some("silero-vad-v6.2".into()),
            backend: ComputeBackend::Vulkan,
            device_id: Some("0000:03:00.0".into()),
        };
        assert!(assignment.validate(ModelRole::Vad).is_ok());
        assert!(assignment.validate(ModelRole::Asr).is_err());
        assert_eq!(
            assignment.model_key(ModelRole::Vad),
            ModelKey {
                artifact: "silero-vad-v6.2".into(),
                backend: "vulkan".into(),
                device: "0000:03:00.0".into(),
            }
        );
        assert_eq!(
            ModelAssignment::default().model_key(ModelRole::Asr),
            ModelKey {
                artifact: "whisper-large-v3-turbo".into(),
                backend: "cpu".into(),
                device: String::new(),
            }
        );
        let cpu_with_device = ModelAssignment {
            backend: ComputeBackend::Cpu,
            device_id: Some("0000:03:00.0".into()),
            ..ModelAssignment::default()
        };
        assert!(cpu_with_device.validate(ModelRole::Asr).is_err());
        for bad in ["", " 0000:01:00.0", "0000:01:00.0 ", "has space", "bad\nid"] {
            assert!(validate_device_id(bad).is_err(), "{bad:?}");
        }
        assert!(validate_device_id(&"x".repeat(129)).is_err());
    }

    #[test]
    fn loading_repairs_invalid_backends_and_strips_cpu_device_ids() {
        let directory = TestDirectory::new("repair-compute");
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            br#"{
                "transcription": {"self_channel": {"backend": "cuda"}},
                "vad": {"peer_channel": {"backend": "cpu", "device_id": "0000:01:00.0"}}
            }"#,
        )
        .unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.warning().is_some());
        assert_eq!(
            store
                .settings()
                .transcription
                .self_channel
                .assignment
                .backend,
            ComputeBackend::Cpu
        );
        assert_eq!(store.settings().vad.peer_channel.device_id, None);
        assert_eq!(
            store.settings().vad.peer_channel.backend,
            ComputeBackend::Cpu
        );
        store.save().unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["transcription"]["self_channel"]["backend"], "cpu");
        assert_eq!(saved["vad"]["peer_channel"]["device_id"], Value::Null);
    }

    #[test]
    fn saves_keep_fields_from_a_newer_version() {
        let directory = TestDirectory::new("unknown");
        let path = directory.path().join("settings.json");
        fs::write(&path, br#"{"future":{"answer":42}}"#).unwrap();
        let store = SettingsStore::load(&path);
        store.save().unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["future"]["answer"], 42);
    }

    #[test]
    fn provider_settings_validate_with_provider_config_rules() {
        let valid = ProviderSettings {
            protocol: ProviderProtocol::AnthropicMessages,
            base_url: "https://api.anthropic.com/v1".into(),
            model: "claude-sonnet".into(),
            max_tokens: 512,
            timeout_ms: 5_000,
            secret: "translation_primary".into(),
        };
        assert!(valid.validate().is_ok());

        for (base_url, model, max_tokens, timeout_ms, secret) in [
            ("", "m", 256, 10_000, "translation_primary"),
            (
                "http://example.com",
                "m",
                256,
                10_000,
                "translation_primary",
            ),
            (
                "https://example.com/#frag",
                "m",
                256,
                10_000,
                "translation_primary",
            ),
            (
                "https://example.com",
                " ",
                256,
                10_000,
                "translation_primary",
            ),
            ("https://example.com", "m", 0, 10_000, "translation_primary"),
            ("https://example.com", "m", 256, 0, "translation_primary"),
            ("https://example.com", "m", 256, 10_000, ""),
            ("https://example.com", "m", 256, 10_000, " padded "),
        ] {
            let invalid = ProviderSettings {
                base_url: base_url.into(),
                model: model.into(),
                max_tokens,
                timeout_ms,
                secret: secret.into(),
                ..ProviderSettings::default()
            };
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
        assert!(
            ProviderSettings::for_slot(ProviderSlot::Primary)
                .secret
                .eq("translation_primary")
        );
        assert!(
            ProviderSettings::for_slot(ProviderSlot::Backup)
                .secret
                .eq("translation_backup")
        );
    }

    #[test]
    fn provider_slots_load_and_repair_independently() {
        let directory = TestDirectory::new("provider-slots");
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            br#"{
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "anthropic",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "max_tokens": "not-a-number",
                            "secret": "custom_primary"
                        },
                        "backup": {
                            "protocol": "openai",
                            "base_url": "https://backup.invalid",
                            "model": "backup-model",
                            "secret": "custom_backup"
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.warning().is_some());
        let primary = store
            .settings()
            .translation
            .providers
            .primary
            .as_ref()
            .unwrap();
        assert_eq!(primary.protocol, ProviderProtocol::AnthropicMessages);
        assert_eq!(primary.max_tokens, 256);
        assert_eq!(primary.secret, "custom_primary");
        let backup = store
            .settings()
            .translation
            .providers
            .backup
            .as_ref()
            .unwrap();
        assert_eq!(backup.protocol, ProviderProtocol::OpenAiChatCompletions);
        assert_eq!(backup.secret, "custom_backup");
    }
}
