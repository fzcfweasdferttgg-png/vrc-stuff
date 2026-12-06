//! Resilient settings with read-only fallback and atomic saves.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::durable::atomic_write;
use crate::locale::{DefaultTargets, UiLanguage};
use crate::logging::LogMode;
use crate::vad::PURIPULY_VAD_MODEL_ID;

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
    pub model: Option<String>,
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VadSettings {
    pub self_model: Option<String>,
    pub peer_model: Option<String>,
}

impl Default for VadSettings {
    fn default() -> Self {
        Self {
            self_model: Some(PURIPULY_VAD_MODEL_ID.into()),
            peer_model: Some(PURIPULY_VAD_MODEL_ID.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslationSettings {
    pub enabled: bool,
    pub self_target_language: String,
    pub peer_target_language: String,
}

impl Default for TranslationSettings {
    fn default() -> Self {
        let targets = DefaultTargets::for_ui(UiLanguage::system());
        Self {
            enabled: false,
            self_target_language: targets.self_target,
            peer_target_language: targets.peer_target,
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
        let (settings, repaired) = decode_with_repair(value);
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

fn preserve_unknown(saved: &mut Value, original: &Value) {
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
        settings.transcription.self_channel.model = Some("whisper".into());
        settings.transcription.peer_channel.model = Some("parakeet".into());
        assert_ne!(
            settings.transcription.self_channel.model,
            settings.transcription.peer_channel.model
        );
        assert_eq!(settings.vad.self_model, settings.vad.peer_model);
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
}
