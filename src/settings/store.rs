//! Resilient schema-v1 settings loading and copy-on-write atomic updates.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use super::{AppSettings, SETTINGS_SCHEMA_VERSION, SettingsError};
use crate::durable::atomic_write;

pub const MAX_SETTINGS_FILE_BYTES: u64 = 1024 * 1024;

/// Single-owner store for `var/config/settings.json`.
///
/// Updates are transactional: the candidate is cloned, mutated, validated, and
/// written atomically before replacing in-memory state. Any failure rolls back
/// to the previous complete settings value.
pub struct SettingsStore {
    path: PathBuf,
    settings: AppSettings,
    writable: bool,
    warning: Option<String>,
}

impl std::fmt::Debug for SettingsStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SettingsStore")
            .field("path", &self.path)
            .field("settings", &self.settings)
            .field("writable", &self.writable)
            .field("warning", &self.warning)
            .finish()
    }
}

impl SettingsStore {
    pub fn load(path: &Path) -> Self {
        let bytes = match read_bounded(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Self::defaults_at(path),
            Err(reason) => return Self::read_only(path, &reason),
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Self::recover_invalid(path, &bytes, "settings root must be a JSON object");
            }
            Err(error) => {
                return Self::recover_invalid(
                    path,
                    &bytes,
                    &format!("settings JSON is invalid: {error}"),
                );
            }
        };
        if value
            .get("schema_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version != u64::from(SETTINGS_SCHEMA_VERSION))
        {
            let found = value
                .get("schema_version")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            return Self::recover_invalid(
                path,
                &bytes,
                &format!(
                    "unsupported settings schema_version {found} (expected {SETTINGS_SCHEMA_VERSION})"
                ),
            );
        }
        match serde_json::from_value::<AppSettings>(value) {
            Ok(settings) => {
                if let Err(error) = settings.validate() {
                    return Self::recover_invalid(path, &bytes, &error.to_string());
                }
                Self {
                    path: path.to_path_buf(),
                    settings,
                    writable: true,
                    warning: None,
                }
            }
            Err(error) => Self::recover_invalid(
                path,
                &bytes,
                &format!("settings have invalid field types: {error}"),
            ),
        }
    }

    fn defaults_at(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            settings: AppSettings::default(),
            writable: true,
            warning: None,
        }
    }

    fn read_only(path: &Path, warning: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            settings: AppSettings::default(),
            writable: false,
            warning: Some(warning.to_owned()),
        }
    }

    /// Back up an invalid settings file (never done for secrets), then
    /// atomically write recovered defaults so the next `update` can parse and
    /// merge normally instead of failing on the invalid file or backing up on
    /// every launch. If either step fails, stay read-only.
    fn recover_invalid(path: &Path, original: &[u8], reason: &str) -> Self {
        let backup = backup_path(path);
        if let Err(error) = fs::write(&backup, original) {
            return Self::read_only(
                path,
                &format!("{reason}; backup failed ({error}), refusing to overwrite settings"),
            );
        }
        let recovered = AppSettings::default();
        let bytes = match serde_json::to_vec_pretty(&recovered) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Self::read_only(
                    path,
                    &format!("{reason}; could not serialize defaults ({error})"),
                );
            }
        };
        match atomic_write(path, &bytes) {
            Ok(()) => Self {
                path: path.to_path_buf(),
                settings: recovered,
                writable: true,
                warning: Some(format!(
                    "{reason}; backed up invalid file to {} and wrote recovered defaults",
                    backup.display()
                )),
            },
            Err(error) => Self::read_only(
                path,
                &format!(
                    "{reason}; backed up invalid file to {} but recovery write failed ({error}), refusing to overwrite settings",
                    backup.display()
                ),
            ),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> &AppSettings {
        &self.settings
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// Apply a transactional update with rollback on validation or write error.
    pub fn update<F>(&mut self, mutate: F) -> Result<(), SettingsError>
    where
        F: FnOnce(&mut AppSettings) -> Result<(), SettingsError>,
    {
        if !self.writable {
            return Err(SettingsError::ReadOnly(
                self.warning
                    .clone()
                    .unwrap_or_else(|| "settings store is read-only".to_owned()),
            ));
        }
        let mut candidate = self.settings.clone();
        mutate(&mut candidate)?;
        candidate.validate()?;
        self.persist(&candidate)?;
        self.settings = candidate;
        Ok(())
    }

    /// Persist an already-validated candidate, preserving unknown top-level
    /// keys during development. In-memory state is replaced only on success.
    fn persist(&self, candidate: &AppSettings) -> Result<(), SettingsError> {
        let mut value = serde_json::to_value(candidate)?;
        match fs::read(&self.path) {
            Ok(original) => {
                let original: Value = serde_json::from_slice(&original)?;
                if let (Some(target), Some(source)) = (value.as_object_mut(), original.as_object())
                {
                    for (key, original_value) in source {
                        if !target.contains_key(key) {
                            target.insert(key.clone(), original_value.clone());
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let bytes = serde_json::to_vec_pretty(&value)?;
        atomic_write(&self.path, &bytes)?;
        Ok(())
    }
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("settings could not be read: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("settings could not be read: {error}"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_SETTINGS_FILE_BYTES {
        return Err(format!(
            "settings file exceeds the {MAX_SETTINGS_FILE_BYTES}-byte limit"
        ));
    }
    Ok(Some(bytes))
}

fn backup_path(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".invalid-{}-{sequence}.bak", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::settings::{ComputeBackend, VulkanPciDevice};
    use tempfile::tempdir;

    #[test]
    fn missing_settings_load_defaults_without_touching_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = SettingsStore::load(&path);
        assert!(store.is_writable());
        assert_eq!(store.settings(), &AppSettings::default());
        assert!(!path.exists());
    }

    #[test]
    fn atomic_update_persists_and_preserves_unknown_fields() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"schema_version":1,"future_field":{"keep":true}}"#,
        )
        .unwrap();
        let mut store = SettingsStore::load(&path);
        store
            .update(|settings| {
                settings.native.backend = ComputeBackend::Cpu;
                settings.native.vulkan_device = Some(VulkanPciDevice::from_bdf("0000:04:00.0")?);
                Ok(())
            })
            .unwrap();

        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["future_field"]["keep"], Value::Bool(true));
        let reloaded = SettingsStore::load(&path);
        assert_eq!(
            reloaded
                .settings()
                .native
                .vulkan_device
                .unwrap()
                .to_string(),
            "0000:04:00.0"
        );
        assert_eq!(reloaded.settings().native.backend, ComputeBackend::Cpu);
    }

    #[test]
    fn failed_atomic_write_rolls_back_in_memory_settings() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut store = SettingsStore::load(&path);
        store
            .update(|settings| {
                settings.native.backend = ComputeBackend::Cpu;
                Ok(())
            })
            .unwrap();
        let before = store.settings().clone();

        // Replace settings.json with a non-empty directory to force rename failure.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child"), b"lock").unwrap();

        let result = store.update(|settings| {
            settings.native.backend = ComputeBackend::Vulkan;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(store.settings(), &before);
    }

    #[test]
    fn invalid_update_rolls_back_without_writing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut store = SettingsStore::load(&path);
        let before = store.settings().clone();
        assert!(
            store
                .update(|settings| {
                    settings.native.queue_capacity = 0;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(store.settings(), &before);
        assert!(!path.exists());
    }

    #[test]
    fn corrupt_or_newer_schema_settings_back_up_and_recover() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"schema_version":99}"#).unwrap();
        let store = SettingsStore::load(&path);
        assert!(store.is_writable());
        assert_eq!(store.settings(), &AppSettings::default());
        assert!(
            store
                .warning()
                .unwrap()
                .contains("unsupported settings schema_version 99")
        );
        assert_eq!(backup_count(dir.path()), 1);
        assert!(serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).is_ok());
    }

    #[test]
    fn malformed_json_load_then_update_succeeds_without_endless_backups() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ this is not valid json").unwrap();

        let mut store = SettingsStore::load(&path);
        assert!(store.is_writable());
        assert_eq!(backup_count(dir.path()), 1);

        store
            .update(|settings| {
                settings.native.backend = ComputeBackend::Cpu;
                settings.native.queue_capacity = 48;
                Ok(())
            })
            .unwrap();
        assert_eq!(backup_count(dir.path()), 1);

        let reloaded = SettingsStore::load(&path);
        assert!(reloaded.warning().is_none());
        assert_eq!(reloaded.settings().native.backend, ComputeBackend::Cpu);
        assert_eq!(reloaded.settings().native.queue_capacity, 48);
        assert_eq!(backup_count(dir.path()), 1);
    }

    #[test]
    fn failed_recovery_write_leaves_store_read_only() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ broken json").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();

        let mut store = SettingsStore::load(&path);
        assert!(!store.is_writable());
        assert!(store.warning().unwrap().contains("recovery write failed"));
        assert!(
            store
                .update(|settings| {
                    settings.native.backend = ComputeBackend::Cpu;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(store.settings(), &AppSettings::default());
        assert_eq!(backup_count(dir.path()), 1);

        #[cfg(windows)]
        {
            // Windows-only cleanup of the read-only fixture above; not world-writable.
            #[allow(clippy::permissions_set_readonly_false)]
            let restore = |permissions: &mut fs::Permissions| permissions.set_readonly(false);
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            restore(&mut permissions);
            fs::set_permissions(&path, permissions).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn backup_count(directory: &Path) -> usize {
        fs::read_dir(directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".invalid-"))
            .count()
    }
}
