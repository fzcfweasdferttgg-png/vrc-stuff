//! Plaintext secret storage types with accidental-display redaction and
//! atomic, read-only-on-error persistence.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::durable::atomic_write;
use crate::settings::{SettingsStore, validate_secret_name};

pub const SECRETS_SCHEMA_VERSION: u32 = 1;
/// Bound on `secrets.json` bytes read from disk.
pub const MAX_SECRETS_FILE_BYTES: u64 = 256 * 1024;
/// Bound on one plaintext API key (Unicode scalar values).
pub const MAX_SECRET_VALUE_CHARS: usize = 16_384;
/// Bound on the number of named entries in `secrets.json`.
pub const MAX_SECRET_ENTRIES: usize = 64;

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
    #[serde(default = "secrets_schema_version")]
    pub version: u32,
    pub values: BTreeMap<String, SecretString>,
}

impl fmt::Debug for SecretsFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretsFile")
            .field("version", &self.version)
            .field("entries", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl SecretsFile {
    /// Whether `name` holds a non-empty plaintext value.
    pub fn is_configured(&self, name: &str) -> bool {
        self.values
            .get(name)
            .is_some_and(|value| !value.expose().is_empty())
    }
}

impl Default for SecretsFile {
    fn default() -> Self {
        Self {
            version: secrets_schema_version(),
            values: BTreeMap::new(),
        }
    }
}

const fn secrets_schema_version() -> u32 {
    SECRETS_SCHEMA_VERSION
}

/// Single-owner store for the portable plaintext `secrets.json`.
///
/// Unlike `settings.json`, an unreadable or invalid secrets file is never
/// copied into a recovery backup (which would duplicate plaintext keys) and
/// never silently overwritten: the store becomes read-only and reports a
/// sanitized warning that never quotes file contents.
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
            Ok(None) => return Self::new(path, SecretsFile::default(), true, None),
            Err(reason) => return Self::new(path, SecretsFile::default(), false, Some(reason)),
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
        if let Err(reason) = validate_file_bounds(&secrets) {
            return Self::read_only(path, &format!("{reason}; refusing to overwrite the file"));
        }
        Self::new(path, secrets, true, None)
    }

    fn new(path: &Path, secrets: SecretsFile, writable: bool, warning: Option<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            secrets,
            writable,
            warning,
        }
    }

    fn read_only(path: &Path, warning: &str) -> Self {
        Self::new(
            path,
            SecretsFile::default(),
            false,
            Some(warning.to_owned()),
        )
    }

    pub fn secrets(&self) -> &SecretsFile {
        &self.secrets
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_configured(&self, name: &str) -> bool {
        self.secrets.is_configured(name)
    }

    /// Atomically store one named secret while preserving every other entry.
    /// On write failure the in-memory map stays at its previous complete state.
    pub fn set(&mut self, name: &str, value: SecretString) -> Result<(), String> {
        validate_secret_name(name)?;
        validate_value(value.expose())?;
        if value.expose().is_empty() {
            return Err("an API key must not be empty".to_owned());
        }
        if !self.writable {
            return Err(
                "secrets were not read successfully; refusing to overwrite the file".to_owned(),
            );
        }
        if !self.secrets.values.contains_key(name)
            && self.secrets.values.len() >= MAX_SECRET_ENTRIES
        {
            return Err(format!(
                "secrets file holds at most {MAX_SECRET_ENTRIES} entries"
            ));
        }
        let mut next = self.secrets.clone();
        next.values.insert(name.to_owned(), value);
        self.persist(next).map_err(|error| error.to_string())
    }

    /// Remove one named entry without touching any other secret.
    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        if !self.writable {
            return Err(
                "secrets were not read successfully; refusing to overwrite the file".to_owned(),
            );
        }
        if !self.secrets.values.contains_key(name) {
            return Ok(());
        }
        let mut next = self.secrets.clone();
        next.values.remove(name);
        self.persist(next).map_err(|error| error.to_string())
    }

    fn persist(&mut self, next: SecretsFile) -> io::Result<()> {
        let mut value = serde_json::to_value(&next)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        match fs::read(&self.path) {
            Ok(original) => {
                let original: Value = serde_json::from_slice(&original)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                let Some(original_object) = original.as_object() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "secrets root is no longer a JSON object",
                    ));
                };
                // `values` is a single-owner map where removals are
                // intentional; preserve only unknown top-level metadata.
                if let Some(saved_object) = value.as_object_mut() {
                    for (key, original_value) in original_object {
                        if key != "values" && !saved_object.contains_key(key) {
                            saved_object.insert(key.clone(), original_value.clone());
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let bytes = serde_json::to_vec_pretty(&value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        atomic_write(&self.path, &bytes)?;
        self.secrets = next;
        Ok(())
    }
}

/// Keep a shared reference to `SettingsStore`'s sibling-path convention so the
/// composition root and session agree on where plaintext secrets live.
pub fn sibling_secrets_path(settings: &SettingsStore) -> PathBuf {
    settings.path().with_file_name("secrets.json")
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("secrets could not be read: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SECRETS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("secrets could not be read: {error}"))?;
    if bytes.len() as u64 > MAX_SECRETS_FILE_BYTES {
        return Err(format!(
            "secrets file exceeds the {MAX_SECRETS_FILE_BYTES}-byte limit"
        ));
    }
    Ok(Some(bytes))
}

fn validate_file_bounds(secrets: &SecretsFile) -> Result<(), String> {
    if secrets.values.len() > MAX_SECRET_ENTRIES {
        return Err(format!(
            "secrets file holds more than {MAX_SECRET_ENTRIES} entries"
        ));
    }
    for (name, value) in &secrets.values {
        validate_secret_name(name)?;
        validate_value(value.expose())?;
    }
    Ok(())
}

fn validate_value(value: &str) -> Result<(), String> {
    if value.chars().count() > MAX_SECRET_VALUE_CHARS {
        return Err(format!(
            "an API key must be at most {MAX_SECRET_VALUE_CHARS} characters"
        ));
    }
    if value.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err("an API key must not contain control characters".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-secrets-{label}-{}", std::process::id()));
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
    fn display_is_redacted_but_json_storage_is_explicitly_plaintext() {
        let secret = SecretString::new("test-api-key");
        assert_eq!(format!("{secret}"), "[redacted]");
        assert!(!format!("{secret:?}").contains("test-api-key"));
        let file = SecretsFile {
            values: BTreeMap::from([("translation".into(), secret)]),
            ..SecretsFile::default()
        };
        assert!(!format!("{file:?}").contains("test-api-key"));
        let json = serde_json::to_value(file).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["values"]["translation"], "test-api-key");
    }

    #[test]
    fn secrets_store_writes_atomically_and_preserves_other_entries() {
        let directory = TestDirectory::new("atomic");
        let path = directory.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        assert!(store.is_writable());
        assert!(store.warning().is_none());

        store
            .set(
                "translation_primary",
                SecretString::new("sk-canary-primary"),
            )
            .unwrap();
        store
            .set("custom_other", SecretString::new("sk-canary-other"))
            .unwrap();
        store
            .set(
                "translation_primary",
                SecretString::new("sk-canary-rotated"),
            )
            .unwrap();
        store.remove("custom_other").unwrap();

        let reloaded = SecretsStore::load(&path);
        assert!(reloaded.warning().is_none());
        assert_eq!(
            reloaded
                .secrets()
                .values
                .get("translation_primary")
                .map(SecretString::expose),
            Some("sk-canary-rotated")
        );
        assert!(!reloaded.is_configured("custom_other"));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        assert!(!format!("{store:?}").contains("sk-canary-rotated"));
    }

    #[test]
    fn invalid_secrets_are_never_overwritten_or_backed_up() {
        let directory = TestDirectory::new("invalid");
        let path = directory.path().join("secrets.json");
        let original = br#"{"version":1,"values":{"translation_primary":42}}"#;
        fs::write(&path, original).unwrap();
        let mut store = SecretsStore::load(&path);
        assert!(!store.is_writable());
        let warning = store.warning().unwrap().to_owned();
        assert!(warning.contains("refusing to overwrite"));
        assert!(
            store
                .set("translation_primary", SecretString::new("sk-canary"))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        // A malformed JSON file that mentions a canary in a type error must
        // not echo that canary in the warning or Debug output.
        fs::write(&path, br#"{"version":"sk-canary-in-wrong-field"}"#).unwrap();
        let store = SecretsStore::load(&path);
        assert!(!format!("{:?} {}", store, store.warning().unwrap()).contains("sk-canary"));
    }

    #[test]
    fn oversized_secrets_and_entries_are_refused_without_writing() {
        let directory = TestDirectory::new("bounds");
        let path = directory.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        assert!(
            store
                .set(
                    "translation_primary",
                    SecretString::new("x".repeat(MAX_SECRET_VALUE_CHARS + 1))
                )
                .is_err()
        );
        assert!(store.set("bad\nname", SecretString::new("sk")).is_err());
        assert!(!path.exists());

        fs::write(&path, vec![b' '; MAX_SECRETS_FILE_BYTES as usize + 1]).unwrap();
        let store = SecretsStore::load(&path);
        assert!(!store.is_writable());
        assert!(store.warning().unwrap().contains("limit"));
    }

    #[test]
    fn a_failed_secret_save_rolls_back_in_memory() {
        let directory = TestDirectory::new("rollback");
        let path = directory.path().join("secrets.json");
        let mut store = SecretsStore::load(&path);
        store
            .set("translation_primary", SecretString::new("sk-first"))
            .unwrap();
        // Replace the file on disk with malformed JSON so the next save fails
        // while re-reading the original before merging unknown fields.
        fs::write(&path, b"not json").unwrap();
        let error = store
            .set("translation_primary", SecretString::new("sk-second"))
            .unwrap_err();
        assert!(!error.contains("sk-"));
        assert_eq!(
            store
                .secrets()
                .values
                .get("translation_primary")
                .map(SecretString::expose),
            Some("sk-first")
        );
        assert_eq!(fs::read(&path).unwrap(), b"not json");
    }
}
