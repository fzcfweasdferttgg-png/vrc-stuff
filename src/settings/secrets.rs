//! Intentional plaintext provider secret storage with accidental-display
//! redaction, read-only-on-error loading, and rollback on write failure.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroize;

use super::SettingsError;
use crate::durable::atomic_write;

pub const SECRETS_SCHEMA_VERSION: u32 = 1;
pub const MAX_SECRETS_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_SECRET_VALUE_CHARS: usize = 16_384;
pub const MAX_SECRET_ENTRIES: usize = 64;
pub const MAX_SECRET_NAME_CHARS: usize = 128;

/// Plaintext API key wrapper whose `Debug` and `Display` never leak the key
/// and whose heap allocation is zeroized on drop.
///
/// Only an explicit [`SecretString::expose`] call at the provider adapter
/// boundary can read the underlying string.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString([redacted])")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretsFile {
    pub version: u32,
    pub values: BTreeMap<String, SecretString>,
}

impl Default for SecretsFile {
    fn default() -> Self {
        Self {
            version: SECRETS_SCHEMA_VERSION,
            values: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for SecretsFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretsFile")
            .field("version", &self.version)
            .field("entry_names", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Single-owner store for the portable plaintext `secrets.json`.
///
/// Unlike settings, an unreadable or invalid secrets file is never copied to a
/// recovery backup (which would duplicate plaintext keys) and never silently
/// overwritten: the store becomes read-only with a sanitized warning.
pub struct SecretsStore {
    path: PathBuf,
    secrets: SecretsFile,
    writable: bool,
    warning: Option<String>,
}

impl fmt::Debug for SecretsStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretsStore")
            .field("path", &self.path)
            .field("secrets", &self.secrets)
            .field("writable", &self.writable)
            .field("warning", &self.warning)
            .finish()
    }
}

impl SecretsStore {
    pub fn load(path: &Path) -> Self {
        let bytes = match read_bounded(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Self::empty_at(path),
            Err(reason) => return Self::read_only(path, &reason),
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Self::read_only(
                    path,
                    "secrets root must be a JSON object; refusing to overwrite the file",
                );
            }
            Err(error) => {
                // Never format the raw serde message: it can quote an
                // offending scalar that a user pasted into the wrong field.
                return Self::read_only(
                    path,
                    &format!(
                        "secrets JSON is invalid ({:?} at line {}, column {}); refusing to overwrite the file",
                        error.classify(),
                        error.line(),
                        error.column()
                    ),
                );
            }
        };
        let secrets: SecretsFile = match serde_json::from_value(value) {
            Ok(secrets) => secrets,
            Err(error) => {
                return Self::read_only(
                    path,
                    &format!(
                        "secrets JSON has invalid field types ({:?} at line {}, column {}); refusing to overwrite the file",
                        error.classify(),
                        error.line(),
                        error.column()
                    ),
                );
            }
        };
        if secrets.version != SECRETS_SCHEMA_VERSION {
            return Self::read_only(
                path,
                &format!(
                    "unsupported secrets schema version {} (expected {SECRETS_SCHEMA_VERSION}); refusing to overwrite the file",
                    secrets.version
                ),
            );
        }
        if let Err(error) = validate_file_bounds(&secrets) {
            return Self::read_only(path, &format!("{error}; refusing to overwrite the file"));
        }
        Self {
            path: path.to_path_buf(),
            secrets,
            writable: true,
            warning: None,
        }
    }

    fn empty_at(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            secrets: SecretsFile::default(),
            writable: true,
            warning: None,
        }
    }

    fn read_only(path: &Path, warning: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            secrets: SecretsFile::default(),
            writable: false,
            warning: Some(warning.to_owned()),
        }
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

    pub fn is_configured(&self, name: &str) -> bool {
        self.secrets
            .values
            .get(name)
            .is_some_and(|value| !value.is_empty())
    }

    pub fn entry_names(&self) -> Vec<&str> {
        self.secrets.values.keys().map(String::as_str).collect()
    }

    /// Explicit secret accessor for the translation provider adapter only.
    pub fn secret_for_provider(&self, name: &str) -> Option<&SecretString> {
        self.secrets.values.get(name)
    }

    /// Atomically store one named secret while preserving other entries.
    /// On write failure, the in-memory map keeps its previous complete state.
    pub fn set(&mut self, name: &str, value: SecretString) -> Result<(), SettingsError> {
        validate_secret_name(name)?;
        validate_value(value.expose())?;
        if value.is_empty() {
            return Err(SettingsError::Validation(
                "an API key must not be empty".to_owned(),
            ));
        }
        if !self.writable {
            return Err(SettingsError::ReadOnly(
                self.warning
                    .clone()
                    .unwrap_or_else(|| "secrets store is read-only".to_owned()),
            ));
        }
        if !self.secrets.values.contains_key(name)
            && self.secrets.values.len() >= MAX_SECRET_ENTRIES
        {
            return Err(SettingsError::Validation(format!(
                "secrets file holds at most {MAX_SECRET_ENTRIES} entries"
            )));
        }
        let mut next = self.secrets.clone();
        next.values.insert(name.to_owned(), value);
        self.persist(next)
    }

    /// Remove one named entry without touching any other secret.
    pub fn remove(&mut self, name: &str) -> Result<(), SettingsError> {
        if !self.writable {
            return Err(SettingsError::ReadOnly(
                self.warning
                    .clone()
                    .unwrap_or_else(|| "secrets store is read-only".to_owned()),
            ));
        }
        if !self.secrets.values.contains_key(name) {
            return Ok(());
        }
        let mut next = self.secrets.clone();
        next.values.remove(name);
        self.persist(next)
    }

    fn persist(&mut self, next: SecretsFile) -> Result<(), SettingsError> {
        let mut value = serde_json::to_value(&next)?;
        match fs::read(&self.path) {
            Ok(original) => {
                let original: Value = serde_json::from_slice(&original)?;
                let Some(original_object) = original.as_object() else {
                    return Err(SettingsError::Validation(
                        "secrets root is no longer a JSON object".to_owned(),
                    ));
                };
                if let Some(saved_object) = value.as_object_mut() {
                    for (key, original_value) in original_object {
                        if key != "values" && key != "version" && !saved_object.contains_key(key) {
                            saved_object.insert(key.clone(), original_value.clone());
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let bytes = serde_json::to_vec_pretty(&value)?;
        atomic_write(&self.path, &bytes)?;
        self.secrets = next;
        Ok(())
    }
}

pub fn validate_secret_name(name: &str) -> Result<(), SettingsError> {
    if name.is_empty() {
        return Err(SettingsError::Validation(
            "no secret name is configured".to_owned(),
        ));
    }
    if name.trim() != name {
        return Err(SettingsError::Validation(
            "a secret name must not have surrounding whitespace".to_owned(),
        ));
    }
    if name.chars().count() > MAX_SECRET_NAME_CHARS {
        return Err(SettingsError::Validation(format!(
            "a secret name must be at most {MAX_SECRET_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(SettingsError::Validation(
            "a secret name must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("secrets could not be read: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SECRETS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("secrets could not be read: {error}"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_SECRETS_FILE_BYTES {
        return Err(format!(
            "secrets file exceeds the {MAX_SECRETS_FILE_BYTES}-byte limit"
        ));
    }
    Ok(Some(bytes))
}

fn validate_file_bounds(secrets: &SecretsFile) -> Result<(), SettingsError> {
    if secrets.values.len() > MAX_SECRET_ENTRIES {
        return Err(SettingsError::Validation(format!(
            "secrets file holds more than {MAX_SECRET_ENTRIES} entries"
        )));
    }
    for (name, value) in &secrets.values {
        validate_secret_name(name)?;
        validate_value(value.expose())?;
    }
    Ok(())
}

fn validate_value(value: &str) -> Result<(), SettingsError> {
    if value.chars().count() > MAX_SECRET_VALUE_CHARS {
        return Err(SettingsError::Validation(format!(
            "an API key must be at most {MAX_SECRET_VALUE_CHARS} characters"
        )));
    }
    if value.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(SettingsError::Validation(
            "an API key must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn debug_and_display_redact_plaintext_everywhere() {
        let secret = SecretString::new("sk-live-super-private-key-123");
        assert!(!format!("{secret:?}").contains("super-private"));
        assert!(!format!("{secret}").contains("super-private"));
        assert_eq!(secret.expose(), "sk-live-super-private-key-123");

        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        store
            .set(
                "translation.primary",
                SecretString::new("sk-live-super-private-key-123"),
            )
            .unwrap();
        let reloaded = SecretsStore::load(&path);
        for rendered in [
            format!("{store:?}"),
            format!("{:?}", store.secrets),
            format!("{reloaded:?}"),
        ] {
            assert!(
                !rendered.contains("super-private"),
                "leaked key in {rendered}"
            );
            assert!(rendered.contains("translation.primary"));
        }
        assert!(reloaded.is_configured("translation.primary"));
    }

    #[test]
    fn persisted_plaintext_round_trips_and_removes_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        store
            .set("translation.primary", SecretString::new("key-one"))
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("key-one"),
            "plaintext JSON storage is intentional"
        );

        let mut reloaded = SecretsStore::load(&path);
        reloaded.remove("translation.primary").unwrap();
        assert!(!SecretsStore::load(&path).is_configured("translation.primary"));
    }

    #[test]
    fn corrupt_secrets_file_is_never_overwritten_or_backed_up() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        fs::write(&path, b"{ not valid json with secret-value ").unwrap();
        let mut store = SecretsStore::load(&path);
        assert!(!store.is_writable());
        assert!(store.warning().is_some());
        assert!(
            store
                .set("translation.primary", SecretString::new("replacement"))
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{ not valid json with secret-value "
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_atomic_write_rolls_back_in_memory_secrets() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        store
            .set("translation.primary", SecretString::new("first-key"))
            .unwrap();
        // Replace the file with a directory so atomic promotion fails.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child"), b"lock").unwrap();

        assert!(store.remove("translation.primary").is_err());
        assert!(store.is_configured("translation.primary"));
        assert_eq!(
            store.secrets_for_test("translation.primary"),
            Some("first-key")
        );
    }

    impl SecretsStore {
        fn secrets_for_test(&self, name: &str) -> Option<&str> {
            self.secret_for_provider(name).map(SecretString::expose)
        }
    }
}
