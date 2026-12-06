//! Plaintext secret storage types with accidental-display redaction.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const SECRETS_SCHEMA_VERSION: u32 = 1;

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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretsFile {
    #[serde(default = "secrets_schema_version")]
    pub version: u32,
    pub values: BTreeMap<String, SecretString>,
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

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
}
