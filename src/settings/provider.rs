//! Typed translation provider protocol settings and offline endpoint checks.

use serde::{Deserialize, Serialize};

use super::SettingsError;
use super::secrets::validate_secret_name;

pub const MAX_PROVIDER_MODEL_CHARS: usize = 256;
pub const MAX_PROVIDER_URL_CHARS: usize = 2_048;
pub const MIN_PROVIDER_TIMEOUT_MS: u64 = 100;
pub const MAX_PROVIDER_TIMEOUT_MS: u64 = 120_000;
pub const MAX_PROVIDER_TOKENS: u32 = 65_536;

/// Wire protocol spoken by one translation provider endpoint.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderProtocol {
    #[default]
    #[serde(rename = "openai")]
    OpenAiChatCompletions,
    #[serde(rename = "anthropic")]
    AnthropicMessages,
}

impl ProviderProtocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "OpenAI Chat Completions",
            Self::AnthropicMessages => "Anthropic Messages",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderSlot {
    Primary,
    Backup,
}

impl ProviderSlot {
    pub fn default_secret_name(self) -> &'static str {
        match self {
            Self::Primary => "translation.primary",
            Self::Backup => "translation.backup",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::Backup => "Backup",
        }
    }
}

/// Nonsecret configuration of one translation provider.
///
/// API keys are never stored here; `secret_name` references an entry in
/// `var/config/secrets.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub secret_name: String,
}

impl ProviderSettings {
    pub fn for_slot(slot: ProviderSlot) -> Self {
        Self {
            secret_name: slot.default_secret_name().to_owned(),
            ..Self::default()
        }
    }

    /// Validate endpoint and generation bounds without contacting the provider.
    pub fn validate(&self) -> Result<(), SettingsError> {
        validate_secret_name(&self.secret_name)?;
        validate_base_url(&self.base_url)?;
        if self.model.trim().is_empty() {
            return Err(SettingsError::Validation(
                "provider model must not be empty".to_owned(),
            ));
        }
        if self.model.trim() != self.model {
            return Err(SettingsError::Validation(
                "provider model must not have surrounding whitespace".to_owned(),
            ));
        }
        if self.model.chars().count() > MAX_PROVIDER_MODEL_CHARS
            || self.model.chars().any(char::is_control)
        {
            return Err(SettingsError::Validation(
                "provider model has invalid characters or length".to_owned(),
            ));
        }
        if self.max_tokens == 0 || self.max_tokens > MAX_PROVIDER_TOKENS {
            return Err(SettingsError::Validation(format!(
                "provider max_tokens must be within 1..={MAX_PROVIDER_TOKENS}"
            )));
        }
        if !(MIN_PROVIDER_TIMEOUT_MS..=MAX_PROVIDER_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(SettingsError::Validation(format!(
                "provider timeout_ms must be within {MIN_PROVIDER_TIMEOUT_MS}..={MAX_PROVIDER_TIMEOUT_MS}"
            )));
        }
        Ok(())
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
            secret_name: String::new(),
        }
    }
}

/// Offline URL policy shared by settings validation and the future HTTP adapter:
/// HTTPS everywhere, or plaintext HTTP only on a loopback host; no fragments,
/// userinfo, whitespace, or control characters.
pub fn validate_base_url(base_url: &str) -> Result<(), SettingsError> {
    if base_url.trim() != base_url {
        return Err(SettingsError::Validation(
            "provider base URL must not have surrounding whitespace".to_owned(),
        ));
    }
    let base = base_url;
    if base.is_empty() {
        return Err(SettingsError::Validation(
            "provider base URL must not be empty".to_owned(),
        ));
    }
    if base.chars().count() > MAX_PROVIDER_URL_CHARS {
        return Err(SettingsError::Validation(
            "provider base URL is too long".to_owned(),
        ));
    }
    if base.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(SettingsError::Validation(
            "provider base URL must not contain whitespace or control characters".to_owned(),
        ));
    }
    if base.contains('#') {
        return Err(SettingsError::Validation(
            "provider base URL fragments are not allowed".to_owned(),
        ));
    }
    let Some((scheme, remainder)) = base.split_once("://") else {
        return Err(SettingsError::Validation(
            "provider base URL must include an http or https scheme".to_owned(),
        ));
    };
    let authority_end = remainder.find(['/', '?']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(SettingsError::Validation(
            "provider base URL must include a host and no user information".to_owned(),
        ));
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, port)) = bracketed.split_once(']') else {
            return Err(SettingsError::Validation(
                "provider base URL has an invalid IPv6 host".to_owned(),
            ));
        };
        if !port.is_empty() && !port.strip_prefix(':').is_some_and(is_valid_port) {
            return Err(SettingsError::Validation(
                "provider base URL has an invalid port".to_owned(),
            ));
        }
        host
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        if port.is_some_and(|port| !is_valid_port(port)) {
            return Err(SettingsError::Validation(
                "provider base URL has an invalid port".to_owned(),
            ));
        }
        if host.contains(':') || host.is_empty() {
            return Err(SettingsError::Validation(
                "provider base URL host is invalid".to_owned(),
            ));
        }
        host
    };

    match scheme {
        "https" => Ok(()),
        "http" if is_loopback_host(host) => Ok(()),
        "http" => Err(SettingsError::Validation(
            "plaintext HTTP is allowed only for loopback provider endpoints".to_owned(),
        )),
        _ => Err(SettingsError::Validation(
            "provider base URL must use https (or http on loopback)".to_owned(),
        )),
    }
}

fn is_valid_port(digits: &str) -> bool {
    !digits.is_empty() && digits.parse::<u16>().is_ok_and(|port| port > 0)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.to_canonical().is_loopback())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn provider_protocols_have_stable_wire_names() {
        let openai = serde_json::to_string(&ProviderProtocol::OpenAiChatCompletions).unwrap();
        let anthropic = serde_json::to_string(&ProviderProtocol::AnthropicMessages).unwrap();
        assert_eq!(openai, "\"openai\"");
        assert_eq!(anthropic, "\"anthropic\"");
    }

    #[test]
    fn endpoint_policy_allows_https_and_loopback_http_only() {
        assert!(validate_base_url("https://api.openai.com/v1").is_ok());
        assert!(validate_base_url("http://127.0.0.1:11434/v1").is_ok());
        assert!(validate_base_url("http://localhost:8080").is_ok());
        assert!(validate_base_url("http://[::1]:8080").is_ok());
        assert!(validate_base_url("http://[0:0:0:0:0:0:0:1]:8080/v1").is_ok());
        assert!(validate_base_url("http://[::ffff:127.0.0.1]:8080/v1").is_ok());
        assert!(validate_base_url("http://[0:0:0:0:0:0:0:2]:8080/v1").is_err());
        assert!(validate_base_url("https://api.openai.com/v1 ").is_err());
        assert!(validate_base_url(" https://api.openai.com/v1").is_err());
        assert!(validate_base_url("http://api.example.com/v1").is_err());
        assert!(validate_base_url("https://user:pass@api.example.com").is_err());
        assert!(validate_base_url("https://api.example.com#fragment").is_err());
        assert!(validate_base_url("https://api.example.com:99999").is_err());
        assert!(validate_base_url("ftp://api.example.com").is_err());
    }

    #[test]
    fn provider_validation_rejects_missing_model_or_secret_name() {
        let mut provider = ProviderSettings::for_slot(ProviderSlot::Primary);
        provider.base_url = "https://api.openai.com/v1".to_owned();
        assert!(provider.validate().is_err());
        provider.model = "gpt-4o-mini".to_owned();
        assert!(provider.validate().is_ok());
        provider.model = " gpt-4o-mini".to_owned();
        assert!(provider.validate().is_err());
        provider.model = "gpt-4o-mini ".to_owned();
        assert!(provider.validate().is_err());
        provider.model = "gpt-4o-mini".to_owned();
        provider.timeout_ms = 0;
        assert!(provider.validate().is_err());
    }
}
