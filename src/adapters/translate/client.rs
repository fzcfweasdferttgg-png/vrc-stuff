//! Synchronous, non-streaming HTTP client for OpenAI-compatible Chat
//! Completions and Anthropic-compatible Messages endpoints, adapted from
//! `hex-vrc/src/translate.rs`.
//!
//! Errors never carry endpoint URLs, request/response bodies, rendered prompts,
//! or credentials: only the provider slot, protocol, and a sanitized error kind.

use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::time::Duration;

use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::settings::{
    ProviderProtocol, ProviderSettings, ProviderSlot, SecretString, SecretsStore, validate_base_url,
};

use super::prompt::{InputChannel, PeerRequestKind, PromptSet, build_user_message};

pub const ANTHROPIC_VERSION: &str = "2026-10-21";
pub const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

const READ_CHUNK_BYTES: usize = 16 * 1024;

/// Connection and model settings for one translation provider.
///
/// `Debug` omits the endpoint as well as the API key so diagnostic formatting
/// cannot disclose either.
#[derive(Clone)]
pub struct ProviderConfig {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub api_key: SecretString,
    pub max_tokens: u32,
    pub timeout: Duration,
}

impl ProviderConfig {
    pub fn new(
        protocol: ProviderProtocol,
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: SecretString,
        max_tokens: u32,
        timeout: Duration,
    ) -> Self {
        Self {
            protocol,
            base_url: base_url.into(),
            model: model.into(),
            api_key,
            max_tokens,
            timeout,
        }
    }

    /// Resolve one slot from schema-validated settings and the plaintext
    /// secret store. An invalid or incomplete slot returns a sanitized problem
    /// naming only the slot and secret entry name, never a key or URL.
    pub fn from_settings(
        slot: ProviderSlot,
        settings: &ProviderSettings,
        secrets: &SecretsStore,
    ) -> Result<Self, String> {
        settings
            .validate()
            .map_err(|error| format!("{}: {error}", slot.label()))?;
        let api_key = secrets
            .secret_for_provider(&settings.secret_name)
            .filter(|key| !key.is_empty())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{}: API key is not set in secrets.json (entry '{}')",
                    slot.label(),
                    settings.secret_name
                )
            })?;
        Ok(Self::new(
            settings.protocol,
            settings.base_url.clone(),
            settings.model.clone(),
            api_key,
            settings.max_tokens,
            Duration::from_millis(settings.timeout_ms),
        ))
    }

    fn validation_error(&self) -> Option<&'static str> {
        if self.base_url.trim().is_empty() {
            return Some("base URL is empty");
        }
        if self.model.trim().is_empty() {
            return Some("model is empty");
        }
        if self.api_key.expose().is_empty() {
            return Some("API key is empty");
        }
        if self.max_tokens == 0 {
            return Some("max_tokens must be positive");
        }
        if self.timeout.is_zero() {
            return Some("timeout must be positive");
        }
        None
    }

    pub fn validate(&self) -> Result<(), ProviderErrorKind> {
        if let Some(reason) = self.validation_error() {
            return Err(ProviderErrorKind::InvalidConfiguration(reason));
        }
        if validate_base_url(self.base_url.trim()).is_err() {
            return Err(ProviderErrorKind::InvalidConfiguration(
                "base URL violates endpoint policy (HTTPS, or HTTP on loopback only)",
            ));
        }
        endpoint(self)
            .map(|_| ())
            .map_err(ProviderErrorKind::InvalidConfiguration)
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderConfig")
            .field("protocol", &self.protocol)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("timeout", &self.timeout)
            .field("base_url", &"[omitted]")
            .field("api_key", &self.api_key)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderErrorKind {
    InvalidConfiguration(&'static str),
    PromptAssembly,
    Cancelled,
    Timeout,
    HttpStatus(u16),
    Transport,
    ResponseTooLarge,
    InvalidResponse,
    EmptyResponse,
    Truncated,
    Refused,
}

impl fmt::Display for ProviderErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(reason) => {
                write!(formatter, "invalid configuration: {reason}")
            }
            Self::PromptAssembly => formatter.write_str("prompt assembly failed"),
            Self::Cancelled => formatter.write_str("request cancelled"),
            Self::Timeout => formatter.write_str("request timed out"),
            Self::HttpStatus(status) => write!(formatter, "HTTP status {status}"),
            Self::Transport => formatter.write_str("transport failure"),
            Self::ResponseTooLarge => formatter.write_str("response exceeded the byte limit"),
            Self::InvalidResponse => formatter.write_str("invalid response"),
            Self::EmptyResponse => formatter.write_str("empty translation"),
            Self::Truncated => formatter.write_str("translation reached the provider token limit"),
            Self::Refused => formatter.write_str("provider refused the request"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    pub provider: ProviderSlot,
    pub protocol: ProviderProtocol,
    pub kind: ProviderErrorKind,
}

impl ProviderError {
    fn new(provider: ProviderSlot, config: &ProviderConfig, kind: ProviderErrorKind) -> Self {
        Self {
            provider,
            protocol: config.protocol,
            kind,
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} provider: {}",
            self.provider.label(),
            self.protocol.label(),
            self.kind
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute(
    slot: ProviderSlot,
    config: &ProviderConfig,
    prompts: &PromptSet,
    source_name: &str,
    target_name: &str,
    channel: InputChannel,
    source_specified: bool,
    peer_kind: PeerRequestKind,
    context: &str,
    participants: Option<u32>,
    text: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<String, ProviderError> {
    if is_cancelled() {
        return Err(ProviderError::new(
            slot,
            config,
            ProviderErrorKind::Cancelled,
        ));
    }
    config
        .validate()
        .map_err(|kind| ProviderError::new(slot, config, kind))?;
    let endpoint = endpoint(config).map_err(|reason| {
        ProviderError::new(
            slot,
            config,
            ProviderErrorKind::InvalidConfiguration(reason),
        )
    })?;
    let system = prompts
        .render_kind(
            source_name,
            target_name,
            channel,
            source_specified,
            peer_kind,
            Some(&config.model),
        )
        .map_err(|_| ProviderError::new(slot, config, ProviderErrorKind::PromptAssembly))?;
    let user = build_user_message(text, context, participants);

    let body = match config.protocol {
        ProviderProtocol::OpenAiChatCompletions => json!({
            "model": config.model,
            "max_tokens": config.max_tokens,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        }),
        ProviderProtocol::AnthropicMessages => json!({
            "model": config.model,
            "max_tokens": config.max_tokens,
            "system": system,
            "messages": [
                {"role": "user", "content": user},
            ],
        }),
    };
    let body = serde_json::to_vec(&body).map_err(|_| {
        ProviderError::new(
            slot,
            config,
            ProviderErrorKind::InvalidConfiguration("request serialization failed"),
        )
    })?;

    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        // Never forward Bearer tokens or x-api-key to redirect targets.
        .max_redirects(0)
        .timeout_global(Some(config.timeout))
        .user_agent(concat!("prototype-1/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let request = agent.post(&endpoint).content_type("application/json");
    let request = match config.protocol {
        ProviderProtocol::OpenAiChatCompletions => {
            let bearer = Zeroizing::new(format!("Bearer {}", config.api_key.expose()));
            request.header("Authorization", bearer.as_str())
        }
        ProviderProtocol::AnthropicMessages => request
            .header("x-api-key", config.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION),
    };
    if is_cancelled() {
        return Err(ProviderError::new(
            slot,
            config,
            ProviderErrorKind::Cancelled,
        ));
    }
    let mut response = request
        .send(body)
        .map_err(|error| ProviderError::new(slot, config, transport_error(&error)))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(ProviderError::new(
            slot,
            config,
            ProviderErrorKind::HttpStatus(status),
        ));
    }
    let bytes = read_bounded_body(response.body_mut(), is_cancelled)
        .map_err(|kind| ProviderError::new(slot, config, kind))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ProviderError::new(slot, config, ProviderErrorKind::InvalidResponse))?;
    parse_response(config.protocol, &value).map_err(|kind| ProviderError::new(slot, config, kind))
}

fn read_bounded_body(
    body: &mut ureq::Body,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, ProviderErrorKind> {
    let mut reader = body.with_config().limit(MAX_RESPONSE_BYTES).reader();
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    loop {
        if is_cancelled() {
            return Err(ProviderErrorKind::Cancelled);
        }
        let read = reader.read(&mut chunk).map_err(|error| {
            if let Some(ureq_error) = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<ureq::Error>())
            {
                transport_error(ureq_error)
            } else if error.kind() == std::io::ErrorKind::TimedOut {
                ProviderErrorKind::Timeout
            } else {
                ProviderErrorKind::Transport
            }
        })?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

fn endpoint(config: &ProviderConfig) -> Result<String, &'static str> {
    let base = config.base_url.trim();
    if base.contains('#') {
        return Err("base URL fragments are not allowed");
    }
    let uri: ureq::http::Uri = base.parse().map_err(|_| "base URL is invalid")?;
    let scheme = uri.scheme_str().ok_or("base URL must include a scheme")?;
    let authority = uri.authority().ok_or("base URL must include a host")?;
    if authority.as_str().contains('@') {
        return Err("base URL user information is not allowed");
    }
    match scheme {
        "https" => {}
        "http" if is_loopback_host(authority.host()) => {}
        "http" => return Err("plaintext HTTP is allowed only for loopback endpoints"),
        _ => return Err("base URL must use HTTP or HTTPS"),
    }

    let path = uri.path().trim_end_matches('/');
    let (versioned, full) = match config.protocol {
        ProviderProtocol::OpenAiChatCompletions => ("/v1/chat/completions", "/chat/completions"),
        ProviderProtocol::AnthropicMessages => ("/v1/messages", "/messages"),
    };
    let path = if path.ends_with(full) {
        path.to_owned()
    } else if path.ends_with("/v1") {
        format!("{path}{}", &versioned[3..])
    } else {
        format!("{path}{versioned}")
    };
    let mut endpoint = format!("{scheme}://{authority}{path}");
    if let Some(query) = uri.query() {
        endpoint.push('?');
        endpoint.push_str(query);
    }
    Ok(endpoint)
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let address = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    address
        .parse::<IpAddr>()
        .is_ok_and(|address| address.to_canonical().is_loopback())
}

fn transport_error(error: &ureq::Error) -> ProviderErrorKind {
    match error {
        ureq::Error::StatusCode(status) => ProviderErrorKind::HttpStatus(*status),
        ureq::Error::Timeout(_) => ProviderErrorKind::Timeout,
        ureq::Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            ProviderErrorKind::Timeout
        }
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            ProviderErrorKind::InvalidConfiguration("invalid endpoint or HTTP header")
        }
        ureq::Error::BodyExceedsLimit(_) => ProviderErrorKind::ResponseTooLarge,
        _ => ProviderErrorKind::Transport,
    }
}

fn parse_response(protocol: ProviderProtocol, value: &Value) -> Result<String, ProviderErrorKind> {
    match protocol {
        ProviderProtocol::OpenAiChatCompletions => parse_openai_response(value),
        ProviderProtocol::AnthropicMessages => parse_anthropic_response(value),
    }
}

fn parse_openai_response(value: &Value) -> Result<String, ProviderErrorKind> {
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or(ProviderErrorKind::InvalidResponse)?;
    if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
        return Err(ProviderErrorKind::Truncated);
    }
    let message = choice
        .get("message")
        .ok_or(ProviderErrorKind::InvalidResponse)?;
    if message
        .get("refusal")
        .and_then(Value::as_str)
        .is_some_and(|refusal| !refusal.is_empty())
    {
        return Err(ProviderErrorKind::Refused);
    }
    let content = message
        .get("content")
        .ok_or(ProviderErrorKind::InvalidResponse)?;
    let text = if let Some(text) = content.as_str() {
        text.to_owned()
    } else if let Some(parts) = content.as_array() {
        parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect()
    } else {
        return Err(ProviderErrorKind::InvalidResponse);
    };
    nonempty(text)
}

fn parse_anthropic_response(value: &Value) -> Result<String, ProviderErrorKind> {
    match value.get("stop_reason").and_then(Value::as_str) {
        Some("refusal") => return Err(ProviderErrorKind::Refused),
        Some("max_tokens") => return Err(ProviderErrorKind::Truncated),
        _ => {}
    }
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or(ProviderErrorKind::InvalidResponse)?;
    let text = content
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<String>();
    nonempty(text)
}

fn nonempty(text: String) -> Result<String, ProviderErrorKind> {
    if text.trim().is_empty() {
        Err(ProviderErrorKind::EmptyResponse)
    } else {
        Ok(text)
    }
}
