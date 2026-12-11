//! Primary/backup translation over OpenAI- or Anthropic-compatible HTTP APIs.
//!
//! The adapter deliberately returns errors without the source text, rendered
//! prompts, response bodies, endpoint URLs, or credentials. A total failure is
//! therefore suitable for an overlay-only error; callers must not route it or
//! the untranslated input to OSC. Successful output identifies the provider that
//! produced it. Starting a newer translation, invalidating the service, or
//! replacing its providers makes older completions stale and suppresses them.
//!
//! Requests are synchronous and non-streaming. Each attempt has an independent
//! total timeout. Provider replacement invalidates in-flight work immediately,
//! but a blocking socket already in progress can finish only when it responds or
//! reaches that timeout; its result is discarded.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use serde_json::{Value, json};

use crate::prompt::{InputChannel, PeerRequestKind, PromptSet, build_user_message};
use crate::secret::SecretString;

pub use crate::domain::ProviderSlot;

const ANTHROPIC_VERSION: &str = "2026-10-21";
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranslationProtocol {
    OpenAiChatCompletions,
    AnthropicMessages,
}

impl fmt::Display for TranslationProtocol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenAiChatCompletions => formatter.write_str("OpenAI Chat Completions"),
            Self::AnthropicMessages => formatter.write_str("Anthropic Messages"),
        }
    }
}

/// Connection and model settings for one translation provider.
///
/// Its `Debug` implementation intentionally omits the full endpoint as well as
/// the API key so accidental diagnostic formatting cannot disclose either.
#[derive(Clone)]
pub struct ProviderConfig {
    pub protocol: TranslationProtocol,
    pub base_url: String,
    pub model: String,
    pub api_key: SecretString,
    /// Required by Anthropic and sent to OpenAI-compatible providers as well.
    pub max_tokens: u32,
    /// Total budget for this attempt, including reading the response body.
    pub timeout: Duration,
}

impl ProviderConfig {
    pub fn new(
        protocol: TranslationProtocol,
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

    /// Validate the full configuration without contacting the provider,
    /// including endpoint scheme/host/fragment rules. Shared by runtime
    /// attempts and settings transactions so a saved provider is always one
    /// the adapter accepts.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(reason) = self.validation_error() {
            return Err(reason);
        }
        endpoint(self).map(|_| ())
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

/// Input needed by the existing PuriPuly-compatible prompt assembler.
#[derive(Clone)]
pub struct TranslationRequest {
    pub source_name: String,
    pub target_name: String,
    pub channel: InputChannel,
    pub source_specified: bool,
    pub peer_kind: PeerRequestKind,
    pub text: String,
    pub context: String,
    pub participants: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslationOutput {
    pub text: String,
    pub provider: ProviderSlot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderErrorKind {
    InvalidConfiguration(&'static str),
    PromptAssembly,
    Timeout,
    HttpStatus(u16),
    Transport,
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
            Self::Timeout => formatter.write_str("request timed out"),
            Self::HttpStatus(status) => write!(formatter, "HTTP status {status}"),
            Self::Transport => formatter.write_str("transport failure"),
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
    pub protocol: TranslationProtocol,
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
            self.provider, self.protocol, self.kind
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TranslationError {
    NoProviders,
    /// A sanitized provider/prompt configuration or loading error (never
    /// credentials, full URLs, or request payloads).
    Configuration(String),
    Stale,
    AllProvidersFailed {
        failures: Vec<ProviderError>,
    },
}

impl TranslationError {
    pub fn is_stale(&self) -> bool {
        matches!(self, Self::Stale)
    }
}

impl fmt::Display for TranslationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProviders => formatter.write_str("no translation provider is configured"),
            Self::Configuration(reason) => {
                write!(formatter, "translation is unavailable: {reason}")
            }
            Self::Stale => formatter.write_str("translation completion was stale and discarded"),
            Self::AllProvidersFailed { failures } => {
                formatter.write_str("all translation providers failed")?;
                for failure in failures {
                    write!(formatter, "; {failure}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for TranslationError {}

#[derive(Default)]
struct ProviderPair {
    primary: Option<ProviderConfig>,
    backup: Option<ProviderConfig>,
}

/// Ordered translation provider adapter with latest-request-wins semantics.
pub struct Translator {
    providers: RwLock<ProviderPair>,
    generation: AtomicU64,
}

impl Translator {
    pub fn new(primary: Option<ProviderConfig>, backup: Option<ProviderConfig>) -> Self {
        Self {
            providers: RwLock::new(ProviderPair { primary, backup }),
            generation: AtomicU64::new(0),
        }
    }

    /// Replace both providers and suppress every completion started earlier.
    pub fn replace_providers(
        &self,
        primary: Option<ProviderConfig>,
        backup: Option<ProviderConfig>,
    ) {
        let mut providers = self.write_providers();
        self.generation.fetch_add(1, Ordering::AcqRel);
        providers.primary = primary;
        providers.backup = backup;
    }

    /// Suppress all currently in-flight translations without changing settings.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Translate using primary, then backup only after primary fails.
    ///
    /// A newer call supersedes older in-flight calls. `Err` never contains an
    /// untranslated fallback. In particular, `AllProvidersFailed` is intended
    /// for overlay presentation only and must not produce an OSC message.
    pub fn translate(
        &self,
        prompts: &PromptSet,
        request: &TranslationRequest,
    ) -> Result<TranslationOutput, TranslationError> {
        self.translate_admitted(prompts, request, || {})
    }

    /// Translate like [`Self::translate`], invoking `admit` exactly once when
    /// a real provider attempt is about to start.
    ///
    /// The admission decision and the provider attempt share one provider
    /// snapshot and one generation: `admit` runs only after the snapshot holds
    /// at least one provider and this call is still current, immediately
    /// before the first attempt. It never runs for `NoProviders` or for a
    /// call superseded before any attempt, and it runs with no provider or
    /// history lock held, so the closure may record history or take other
    /// locks. A provider replacement after admission still supersedes the
    /// completion; the attempt itself has already started with the admitted
    /// snapshot, so admission and attempt cannot disagree.
    pub fn translate_admitted(
        &self,
        prompts: &PromptSet,
        request: &TranslationRequest,
        admit: impl FnOnce(),
    ) -> Result<TranslationOutput, TranslationError> {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let providers = self.read_providers();
        let configured = [
            (ProviderSlot::Primary, providers.primary.clone()),
            (ProviderSlot::Backup, providers.backup.clone()),
        ];
        drop(providers);
        self.ensure_current(generation)?;

        if configured.iter().all(|(_, config)| config.is_none()) {
            return Err(TranslationError::NoProviders);
        }
        let user = build_user_message(&request.text, &request.context, request.participants);
        let mut failures = Vec::new();
        let mut admit = Some(admit);
        for (slot, config) in configured
            .into_iter()
            .filter_map(|(slot, config)| config.map(|config| (slot, config)))
        {
            self.ensure_current(generation)?;
            if let Some(admit) = admit.take() {
                admit();
            }
            let result = self.attempt(prompts, request, &user, slot, &config);
            self.ensure_current(generation)?;
            match result {
                Ok(text) => {
                    return Ok(TranslationOutput {
                        text,
                        provider: slot,
                    });
                }
                Err(error) => failures.push(error),
            }
        }
        self.ensure_current(generation)?;
        Err(TranslationError::AllProvidersFailed { failures })
    }

    fn attempt(
        &self,
        prompts: &PromptSet,
        request: &TranslationRequest,
        user: &str,
        slot: ProviderSlot,
        config: &ProviderConfig,
    ) -> Result<String, ProviderError> {
        if let Some(reason) = config.validation_error() {
            return Err(ProviderError::new(
                slot,
                config,
                ProviderErrorKind::InvalidConfiguration(reason),
            ));
        }
        let system = prompts
            .render_kind(
                &request.source_name,
                &request.target_name,
                request.channel,
                request.source_specified,
                request.peer_kind,
                Some(&config.model),
            )
            .map_err(|_| ProviderError::new(slot, config, ProviderErrorKind::PromptAssembly))?;
        execute(slot, config, &system, user)
    }

    fn ensure_current(&self, generation: u64) -> Result<(), TranslationError> {
        if self.generation.load(Ordering::Acquire) == generation {
            Ok(())
        } else {
            Err(TranslationError::Stale)
        }
    }

    fn read_providers(&self) -> RwLockReadGuard<'_, ProviderPair> {
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_providers(&self) -> RwLockWriteGuard<'_, ProviderPair> {
        self.providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn execute(
    slot: ProviderSlot,
    config: &ProviderConfig,
    system: &str,
    user: &str,
) -> Result<String, ProviderError> {
    let endpoint = endpoint(config).map_err(|reason| {
        ProviderError::new(
            slot,
            config,
            ProviderErrorKind::InvalidConfiguration(reason),
        )
    })?;
    let body = match config.protocol {
        TranslationProtocol::OpenAiChatCompletions => json!({
            "model": config.model,
            "max_tokens": config.max_tokens,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        }),
        TranslationProtocol::AnthropicMessages => json!({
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
        // Do not forward either Bearer tokens or x-api-key to redirect targets.
        .max_redirects(0)
        .timeout_global(Some(config.timeout))
        .user_agent(concat!("hex-vrc/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let request = agent.post(endpoint).content_type("application/json");
    let request = match config.protocol {
        TranslationProtocol::OpenAiChatCompletions => request.header(
            "Authorization",
            format!("Bearer {}", config.api_key.expose()),
        ),
        TranslationProtocol::AnthropicMessages => request
            .header("x-api-key", config.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION),
    };
    let mut response = request
        .send(body)
        .map_err(|error| ProviderError::new(slot, config, transport_error(error)))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(ProviderError::new(
            slot,
            config,
            ProviderErrorKind::HttpStatus(status),
        ));
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_vec()
        .map_err(|error| ProviderError::new(slot, config, transport_error(error)))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ProviderError::new(slot, config, ProviderErrorKind::InvalidResponse))?;
    parse_response(config.protocol, &value).map_err(|kind| ProviderError::new(slot, config, kind))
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
        TranslationProtocol::OpenAiChatCompletions => ("/v1/chat/completions", "/chat/completions"),
        TranslationProtocol::AnthropicMessages => ("/v1/messages", "/messages"),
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
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

fn transport_error(error: ureq::Error) -> ProviderErrorKind {
    match error {
        ureq::Error::StatusCode(status) => ProviderErrorKind::HttpStatus(status),
        ureq::Error::Timeout(_) => ProviderErrorKind::Timeout,
        ureq::Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            ProviderErrorKind::Timeout
        }
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            ProviderErrorKind::InvalidConfiguration("invalid endpoint or HTTP header")
        }
        _ => ProviderErrorKind::Transport,
    }
}

fn parse_response(
    protocol: TranslationProtocol,
    value: &Value,
) -> Result<String, ProviderErrorKind> {
    match protocol {
        TranslationProtocol::OpenAiChatCompletions => parse_openai_response(value),
        TranslationProtocol::AnthropicMessages => parse_anthropic_response(value),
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Instant;

    struct TestResponse {
        status: u16,
        body: String,
        delay: Duration,
    }

    impl TestResponse {
        fn json(body: &str) -> Self {
            Self {
                status: 200,
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        fn status(status: u16, body: &str) -> Self {
            Self {
                status,
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    #[derive(Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl RecordedRequest {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }

        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }
    }

    struct TestServer {
        base_url: String,
        records: Arc<(Mutex<Vec<RecordedRequest>>, Condvar)>,
        accept_thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start(responses: Vec<TestResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let records = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
            let server_records = Arc::clone(&records);
            let accept_thread = thread::spawn(move || {
                let mut workers = Vec::new();
                for response in responses {
                    let (stream, _) = listener.accept().unwrap();
                    let records = Arc::clone(&server_records);
                    workers.push(thread::spawn(move || {
                        serve(stream, response, records);
                    }));
                }
                for worker in workers {
                    worker.join().unwrap();
                }
            });
            Self {
                base_url: format!("http://{address}"),
                records,
                accept_thread: Some(accept_thread),
            }
        }

        fn url(&self) -> &str {
            &self.base_url
        }

        fn wait_for_requests(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(2);
            let (lock, changed) = &*self.records;
            let mut records = lock.lock().unwrap();
            while records.len() < count {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for loopback request"
                );
                let (next, timeout) = changed.wait_timeout(records, remaining).unwrap();
                records = next;
                assert!(!timeout.timed_out() || records.len() >= count);
            }
        }

        fn finish(mut self) -> Vec<RecordedRequest> {
            self.accept_thread.take().unwrap().join().unwrap();
            let records = self.records.0.lock().unwrap();
            records.clone()
        }
    }

    fn serve(
        mut stream: TcpStream,
        response: TestResponse,
        records: Arc<(Mutex<Vec<RecordedRequest>>, Condvar)>,
    ) {
        let request = read_request(&mut stream);
        {
            let (lock, changed) = &*records;
            lock.lock().unwrap().push(request);
            changed.notify_all();
        }
        if !response.delay.is_zero() {
            thread::sleep(response.delay);
        }
        let reason = if response.status == 200 {
            "OK"
        } else {
            "ERROR"
        };
        let location = if response.status == 302 {
            "Location: http://127.0.0.1:9/credential-leak\r\n"
        } else {
            ""
        };
        let headers = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
            response.status,
            reason,
            response.body.len(),
            location,
        );
        // A timeout test intentionally closes its socket before this write.
        let _ = stream.write_all(headers.as_bytes());
        let _ = stream.write_all(response.body.as_bytes());
        let _ = stream.flush();
    }

    fn read_request(stream: &mut TcpStream) -> RecordedRequest {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers_text = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let mut lines = headers_text.split("\r\n");
        let request_line = lines.next().unwrap();
        let mut request_parts = request_line.split_whitespace();
        let method = request_parts.next().unwrap().to_owned();
        let path = request_parts.next().unwrap().to_owned();
        let mut headers = BTreeMap::new();
        for line in lines.filter(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        RecordedRequest {
            method,
            path,
            headers,
            body: bytes[header_end..header_end + content_length].to_vec(),
        }
    }

    fn prompts() -> PromptSet {
        PromptSet::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
        )
        .unwrap()
    }

    fn request() -> TranslationRequest {
        TranslationRequest {
            source_name: "Korean".into(),
            target_name: "English".into(),
            channel: InputChannel::SelfUser,
            source_specified: true,
            peer_kind: PeerRequestKind::Normal,
            text: "private speech".into(),
            context: "[self] earlier".into(),
            participants: Some(3),
        }
    }

    fn config(protocol: TranslationProtocol, base_url: &str, key: &str) -> ProviderConfig {
        ProviderConfig::new(
            protocol,
            base_url,
            "translation-model",
            SecretString::new(key),
            321,
            Duration::from_secs(2),
        )
    }

    fn openai_success(text: &str) -> TestResponse {
        TestResponse::json(&format!(
            "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
            serde_json::to_string(text).unwrap()
        ))
    }

    fn anthropic_success(text: &str) -> TestResponse {
        TestResponse::json(&format!(
            "{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"stop_reason\":\"end_turn\"}}",
            serde_json::to_string(text).unwrap()
        ))
    }

    #[test]
    fn openai_request_uses_bearer_system_and_user_messages() {
        let server = TestServer::start(vec![openai_success("translated")]);
        let prompts = prompts();
        let request = request();
        let config = config(
            TranslationProtocol::OpenAiChatCompletions,
            &format!("{}/v1/", server.url()),
            "openai-test-key",
        );
        let translator = Translator::new(Some(config), None);
        let output = translator.translate(&prompts, &request).unwrap();
        assert_eq!(output.text, "translated");
        assert_eq!(output.provider, ProviderSlot::Primary);

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        let recorded = &requests[0];
        assert_eq!(recorded.method, "POST");
        assert_eq!(recorded.path, "/v1/chat/completions");
        assert_eq!(
            recorded.header("authorization"),
            Some("Bearer openai-test-key")
        );
        assert_eq!(recorded.header("x-api-key"), None);
        assert_eq!(recorded.header("content-type"), Some("application/json"));
        let body = recorded.json();
        assert_eq!(body["model"], "translation-model");
        assert_eq!(body["max_tokens"], 321);
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"],
            prompts
                .render_kind(
                    "Korean",
                    "English",
                    InputChannel::SelfUser,
                    true,
                    PeerRequestKind::Normal,
                    Some("translation-model"),
                )
                .unwrap()
        );
        assert_eq!(
            body["messages"][1]["content"],
            build_user_message("private speech", "[self] earlier", Some(3))
        );
    }

    #[test]
    fn endpoint_paths_preserve_queries_without_appending_after_them() {
        let server = TestServer::start(vec![openai_success("query preserved")]);
        let config = config(
            TranslationProtocol::OpenAiChatCompletions,
            &format!(
                "{}/proxy/v1/?api-version=2026-01-01&tenant=a%2Fb",
                server.url()
            ),
            "query-key",
        );
        let translator = Translator::new(Some(config), None);
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.text, "query preserved");
        let requests = server.finish();
        assert_eq!(
            requests[0].path,
            "/proxy/v1/chat/completions?api-version=2026-01-01&tenant=a%2Fb"
        );
    }

    #[test]
    fn remote_plaintext_and_fragments_are_rejected_before_network_use() {
        let remote = config(
            TranslationProtocol::OpenAiChatCompletions,
            "http://192.0.2.1:8080/v1?key=private",
            "remote-key",
        );
        assert_eq!(
            endpoint(&remote),
            Err("plaintext HTTP is allowed only for loopback endpoints")
        );
        let fragment = config(
            TranslationProtocol::OpenAiChatCompletions,
            "https://example.com/v1?key=private#fragment",
            "fragment-key",
        );
        assert_eq!(
            endpoint(&fragment),
            Err("base URL fragments are not allowed")
        );

        let secure = config(
            TranslationProtocol::OpenAiChatCompletions,
            "https://example.com/proxy?api-version=1",
            "secure-key",
        );
        assert_eq!(
            endpoint(&secure).as_deref(),
            Ok("https://example.com/proxy/v1/chat/completions?api-version=1")
        );
        for loopback in ["http://localhost:8080/v1", "http://[::1]:8080/v1"] {
            let local = config(
                TranslationProtocol::OpenAiChatCompletions,
                loopback,
                "local-key",
            );
            assert!(
                endpoint(&local).is_ok(),
                "loopback URL was rejected: {loopback}"
            );
        }
    }

    #[test]
    fn anthropic_request_uses_api_key_version_top_level_system_and_max_tokens() {
        let server = TestServer::start(vec![anthropic_success("translated")]);
        let config = config(
            TranslationProtocol::AnthropicMessages,
            &format!("{}/v1", server.url()),
            "anthropic-test-key",
        );
        let translator = Translator::new(Some(config), None);
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.text, "translated");

        let requests = server.finish();
        let recorded = &requests[0];
        assert_eq!(recorded.path, "/v1/messages");
        assert_eq!(recorded.header("x-api-key"), Some("anthropic-test-key"));
        assert_eq!(
            recorded.header("anthropic-version"),
            Some(ANTHROPIC_VERSION)
        );
        assert_eq!(recorded.header("authorization"), None);
        let body = recorded.json();
        assert_eq!(body["max_tokens"], 321);
        assert!(body["system"].as_str().unwrap().contains("Target: English"));
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"],
            "<context>\n[self] earlier\n</context>\n\n<scene>\nPeople: 3\n</scene>\n\n<input>\nprivate speech\n</input>"
        );
        assert!(body["messages"][0].get("system").is_none());
    }

    #[test]
    fn openai_length_finish_falls_back_instead_of_publishing_partial_text() {
        let primary = TestServer::start(vec![TestResponse::json(
            "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"incomplete\"},\"finish_reason\":\"length\"}]}",
        )]);
        let backup = TestServer::start(vec![openai_success("complete backup")]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                primary.url(),
                "truncated-primary",
            )),
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                backup.url(),
                "complete-backup",
            )),
        );
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        assert_eq!(output.text, "complete backup");
        assert_eq!(primary.finish().len(), 1);
        assert_eq!(backup.finish().len(), 1);
    }

    #[test]
    fn anthropic_max_tokens_falls_back_instead_of_publishing_partial_text() {
        let primary = TestServer::start(vec![TestResponse::json(
            "{\"content\":[{\"type\":\"text\",\"text\":\"incomplete\"}],\"stop_reason\":\"max_tokens\"}",
        )]);
        let backup = TestServer::start(vec![anthropic_success("complete backup")]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::AnthropicMessages,
                primary.url(),
                "truncated-primary",
            )),
            Some(config(
                TranslationProtocol::AnthropicMessages,
                backup.url(),
                "complete-backup",
            )),
        );
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        assert_eq!(output.text, "complete backup");
        assert_eq!(primary.finish().len(), 1);
        assert_eq!(backup.finish().len(), 1);
    }

    #[test]
    fn primary_failure_falls_back_sequentially_across_protocols() {
        let primary = TestServer::start(vec![TestResponse::status(503, "unavailable")]);
        let backup = TestServer::start(vec![anthropic_success("backup translation")]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                primary.url(),
                "primary-key",
            )),
            Some(config(
                TranslationProtocol::AnthropicMessages,
                backup.url(),
                "backup-key",
            )),
        );
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        assert_eq!(output.text, "backup translation");
        assert_eq!(primary.finish()[0].path, "/v1/chat/completions");
        assert_eq!(backup.finish()[0].path, "/v1/messages");
    }

    #[test]
    fn primary_timeout_is_bounded_and_backup_still_succeeds() {
        let primary = TestServer::start(vec![
            openai_success("too late").delayed(Duration::from_millis(250)),
        ]);
        let backup = TestServer::start(vec![openai_success("timely backup")]);
        let mut primary_config = config(
            TranslationProtocol::OpenAiChatCompletions,
            primary.url(),
            "primary-key",
        );
        primary_config.timeout = Duration::from_millis(50);
        let translator = Translator::new(
            Some(primary_config),
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                backup.url(),
                "backup-key",
            )),
        );
        let started = Instant::now();
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        assert_eq!(output.text, "timely backup");
        assert!(started.elapsed() < Duration::from_secs(2));
        primary.finish();
        backup.finish();
    }

    #[test]
    fn a_newer_translation_suppresses_the_delayed_older_completion() {
        let server = TestServer::start(vec![
            openai_success("stale translation").delayed(Duration::from_millis(250)),
            openai_success("current translation"),
        ]);
        let translator = Arc::new(Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                server.url(),
                "generation-key",
            )),
            None,
        ));
        let prompts = Arc::new(prompts());
        let old_translator = Arc::clone(&translator);
        let old_prompts = Arc::clone(&prompts);
        let old_request = request();
        let old = thread::spawn(move || old_translator.translate(&old_prompts, &old_request));
        server.wait_for_requests(1);
        let current = translator.translate(&prompts, &request()).unwrap();
        assert_eq!(current.text, "current translation");
        assert_eq!(old.join().unwrap(), Err(TranslationError::Stale));
        assert_eq!(server.finish().len(), 2);
    }

    #[test]
    fn explicit_invalidation_discards_an_inflight_success() {
        let server = TestServer::start(vec![
            openai_success("must not escape").delayed(Duration::from_millis(150)),
        ]);
        let translator = Arc::new(Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                server.url(),
                "invalidation-key",
            )),
            None,
        ));
        let prompts = Arc::new(prompts());
        let running = {
            let translator = Arc::clone(&translator);
            let prompts = Arc::clone(&prompts);
            thread::spawn(move || translator.translate(&prompts, &request()))
        };
        server.wait_for_requests(1);
        translator.invalidate();
        assert_eq!(running.join().unwrap(), Err(TranslationError::Stale));
        server.finish();
    }

    #[test]
    fn invalidation_before_the_no_provider_return_wins_with_stale() {
        let translator = Arc::new(Translator::new(None, None));
        let prompts = Arc::new(prompts());
        let providers = translator.write_providers();
        let running = {
            let translator = Arc::clone(&translator);
            let prompts = Arc::clone(&prompts);
            thread::spawn(move || translator.translate(&prompts, &request()))
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while translator.generation.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "translation did not start");
            thread::yield_now();
        }
        translator.invalidate();
        drop(providers);
        assert_eq!(running.join().unwrap(), Err(TranslationError::Stale));
    }

    #[test]
    fn redirects_are_not_followed_or_parsed_as_success() {
        let server = TestServer::start(vec![TestResponse::status(
            302,
            "{\"content\":[{\"type\":\"text\",\"text\":\"must not be published\"}],\"stop_reason\":\"end_turn\"}",
        )]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::AnthropicMessages,
                server.url(),
                "redirect-secret",
            )),
            None,
        );
        let error = translator.translate(&prompts(), &request()).unwrap_err();
        match error {
            TranslationError::AllProvidersFailed { failures } => {
                assert_eq!(failures[0].kind, ProviderErrorKind::HttpStatus(302));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(server.finish().len(), 1);
    }

    #[test]
    fn total_failure_and_debug_output_disclose_no_secrets_or_private_payloads() {
        let primary_secret = "sk-primary-very-secret";
        let backup_secret = "sk-backup-very-secret";
        let primary = TestServer::start(vec![TestResponse::status(
            401,
            "{\"error\":{\"message\":\"sk-primary-very-secret\"}}",
        )]);
        let backup = TestServer::start(vec![TestResponse::status(
            200,
            "not-json-sk-backup-very-secret",
        )]);
        let primary_config = config(
            TranslationProtocol::OpenAiChatCompletions,
            primary.url(),
            primary_secret,
        );
        let backup_config = config(
            TranslationProtocol::AnthropicMessages,
            backup.url(),
            backup_secret,
        );
        let config_debug = format!("{primary_config:?} {backup_config:?}");
        let translator = Translator::new(Some(primary_config), Some(backup_config));
        let error = translator.translate(&prompts(), &request()).unwrap_err();
        let rendered = format!("{error}\n{error:?}\n{config_debug}");
        for forbidden in [
            primary_secret,
            backup_secret,
            "private speech",
            "[self] earlier",
            "127.0.0.1",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "error/debug output disclosed {forbidden}"
            );
        }
        match error {
            TranslationError::AllProvidersFailed { failures } => {
                assert_eq!(failures.len(), 2);
                assert_eq!(failures[0].kind, ProviderErrorKind::HttpStatus(401));
                assert_eq!(failures[1].kind, ProviderErrorKind::InvalidResponse);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        primary.finish();
        backup.finish();
    }

    #[test]
    fn invalid_primary_configuration_can_still_use_backup() {
        let backup = TestServer::start(vec![openai_success("valid backup")]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                "not a URL with a secret",
                "primary-key",
            )),
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                backup.url(),
                "backup-key",
            )),
        );
        let output = translator.translate(&prompts(), &request()).unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        backup.finish();
    }

    #[test]
    fn admission_runs_once_before_the_first_attempt_across_fallback() {
        let primary = TestServer::start(vec![TestResponse::status(503, "unavailable")]);
        let backup = TestServer::start(vec![openai_success("backup translation")]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                primary.url(),
                "primary-key",
            )),
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                backup.url(),
                "backup-key",
            )),
        );
        let admissions = AtomicUsize::new(0);
        let output = translator
            .translate_admitted(&prompts(), &request(), || {
                admissions.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        assert_eq!(output.provider, ProviderSlot::Backup);
        // Admitted once before the primary attempt; the backup attempt of
        // the same call does not re-admit.
        assert_eq!(admissions.load(Ordering::SeqCst), 1);
        assert_eq!(primary.finish().len(), 1);
        assert_eq!(backup.finish().len(), 1);
    }

    #[test]
    fn no_providers_never_admits() {
        let translator = Translator::new(None, None);
        let admitted = AtomicBool::new(false);
        let result = translator.translate_admitted(&prompts(), &request(), || {
            admitted.store(true, Ordering::SeqCst);
        });
        assert_eq!(result, Err(TranslationError::NoProviders));
        assert!(!admitted.load(Ordering::SeqCst));
    }

    #[test]
    fn replacement_at_admission_keeps_admission_and_attempt_on_one_snapshot() {
        let admitted_server = TestServer::start(vec![openai_success("admitted snapshot")]);
        // No queued responses: a correct run never connects here, and the
        // accept thread exits immediately.
        let replacement_server = TestServer::start(vec![]);
        let translator = Translator::new(
            Some(config(
                TranslationProtocol::OpenAiChatCompletions,
                admitted_server.url(),
                "admitted-key",
            )),
            None,
        );
        let admissions = AtomicUsize::new(0);
        let result = translator.translate_admitted(&prompts(), &request(), || {
            admissions.fetch_add(1, Ordering::SeqCst);
            // A settings change landing exactly at admission: the attempt
            // still uses the snapshot admission was based on, and the
            // completion is superseded.
            translator.replace_providers(
                Some(config(
                    TranslationProtocol::OpenAiChatCompletions,
                    replacement_server.url(),
                    "replacement-key",
                )),
                None,
            );
        });
        assert_eq!(result, Err(TranslationError::Stale));
        assert_eq!(admissions.load(Ordering::SeqCst), 1);
        // The attempt went to the admitted snapshot, never the replacement.
        assert_eq!(admitted_server.finish().len(), 1);
        assert!(replacement_server.finish().is_empty());
    }
}
