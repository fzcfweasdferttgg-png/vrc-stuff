#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::tempdir;

use super::*;
use crate::domain::UtteranceId;
use crate::ports::{PortError, TranslationPort, TranslationRequest};
use crate::settings::{
    ProviderProtocol, ProviderSettings, ProviderSlot, SecretString, SecretsStore,
    TranslationSettings,
};

struct TestResponse {
    status: u16,
    body: Vec<u8>,
    delay: Duration,
}

impl TestResponse {
    fn json(body: &str) -> Self {
        Self {
            status: 200,
            body: body.as_bytes().to_vec(),
            delay: Duration::ZERO,
        }
    }

    fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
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
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let records = Arc::clone(&server_records);
                workers.push(thread::spawn(move || {
                    serve(stream, &response, &records);
                }));
            }
            for worker in workers {
                let _ = worker.join();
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

    fn url_for_host(&self, host: &str) -> String {
        let port = self
            .base_url
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .unwrap_or(80);
        format!("http://{host}:{port}/v1")
    }

    fn finish(mut self) -> Vec<RecordedRequest> {
        if let Some(thread) = self.accept_thread.take() {
            thread.join().unwrap();
        }
        let records = self.records.0.lock().unwrap();
        records.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(thread) = self.accept_thread.take() {
            if !thread.is_finished()
                && let Ok(address) = self.base_url.parse::<ureq::http::Uri>()
                && let Some(authority) = address.authority()
            {
                // Wake any accept() still waiting after a failed/panicked test
                // so teardown never blocks indefinitely.
                for _ in 0..4 {
                    if let Ok(stream) = TcpStream::connect(authority.as_str()) {
                        drop(stream);
                    } else {
                        break;
                    }
                }
            }
            let _ = thread.join();
        }
    }
}

fn serve(
    mut stream: TcpStream,
    response: &TestResponse,
    records: &(Mutex<Vec<RecordedRequest>>, Condvar),
) {
    let Ok(request) = read_request(&mut stream) else {
        return;
    };
    {
        let (lock, changed) = records;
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
    // A timeout or cancellation test intentionally closes its socket early.
    let _ = stream.write_all(headers.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<RecordedRequest> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before headers",
            ));
        }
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
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < header_end + content_length {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before body",
            ));
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Ok(RecordedRequest {
        method,
        path,
        headers,
        body: bytes[header_end..header_end + content_length].to_vec(),
    })
}

fn prompts() -> PromptSet {
    PromptSet::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts")).unwrap()
}

fn input(text: &str) -> TranslateInput {
    TranslateInput {
        utterance_id: UtteranceId(42),
        text: text.to_owned(),
        source_language: "ko".to_owned(),
        target_language: "en".to_owned(),
        channel: InputChannel::SelfUser,
        context: "[S1] earlier private turn".to_owned(),
        participants: Some(3),
    }
}

fn config(protocol: ProviderProtocol, base_url: &str, key: &str) -> ProviderConfig {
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
        "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}},\"finish_reason\":\"stop\"}}]}}",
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
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            &format!("{}/v1/", server.url()),
            "openai-test-key",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let output = translator
        .translate(&input("private speech"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.translated_text, "translated");
    assert_eq!(output.provider, Some(ProviderSlot::Primary));
    assert_eq!(output.utterance_id, UtteranceId(42));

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
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Target: English")
    );
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(
        body["messages"][1]["content"],
        "<context>\n[S1] earlier private turn\n</context>\n\n<scene>\nPeople: 3\n</scene>\n\n<input>\nprivate speech\n</input>"
    );
}

#[test]
fn openai_content_parts_and_query_preservation_work() {
    let server = TestServer::start(vec![TestResponse::json(
        "{\"choices\":[{\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hello \"},{\"type\":\"text\",\"text\":\"world\"}]}}]}",
    )]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            &format!(
                "{}/proxy/v1/?api-version=2026-01-01&tenant=a%2Fb",
                server.url()
            ),
            "query-key",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let output = translator
        .translate(&input("hi"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.translated_text, "hello world");
    let requests = server.finish();
    assert_eq!(
        requests[0].path,
        "/proxy/v1/chat/completions?api-version=2026-01-01&tenant=a%2Fb"
    );
}

#[test]
fn anthropic_request_uses_api_key_version_top_level_system_and_max_tokens() {
    let server = TestServer::start(vec![anthropic_success("translated")]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::AnthropicMessages,
            &format!("{}/v1", server.url()),
            "anthropic-test-key",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let output = translator
        .translate(&input("private speech"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.translated_text, "translated");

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
    assert!(body["messages"][0].get("system").is_none());
}

#[test]
fn endpoint_policy_rejects_remote_plaintext_fragments_and_userinfo() {
    let prompts = prompts();
    let request = input("private speech");
    for base_url in [
        "http://192.0.2.1:8080/v1",
        "https://example.com/v1#fragment",
        "https://user:pass@example.com/v1",
        "not a url with sk-secret",
    ] {
        let translator = Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                base_url,
                "key",
            )),
            None,
            prompts.clone(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap();
        let error = translator
            .translate(&request.clone(), &CancellationToken::new())
            .unwrap_err();
        assert!(
            !error.to_string().contains("sk-secret"),
            "error leaked secret: {error}"
        );
        assert!(matches!(error, TranslationError::AllProvidersFailed { .. }));
    }
    for host in ["localhost", "127.0.0.1"] {
        let server = TestServer::start(vec![openai_success("ok")]);
        let loopback = server.url_for_host(host);
        let translator = Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                &loopback,
                "key",
            )),
            None,
            prompts.clone(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap();
        assert!(
            translator
                .translate(&request.clone(), &CancellationToken::new())
                .is_ok(),
            "loopback request to {loopback} failed"
        );
        server.finish();
    }
    // IPv6 loopback plaintext HTTP is accepted by endpoint policy even when
    // the host has no IPv6 loopback route configured.
    let ipv6 = config(
        ProviderProtocol::OpenAiChatCompletions,
        "http://[::1]:8080/v1",
        "key",
    );
    assert!(ipv6.validate().is_ok());
}

#[test]
fn truncated_and_refused_primary_responses_fall_back_without_partial_text() {
    let primary = TestServer::start(vec![TestResponse::json(
        "{\"choices\":[{\"message\":{\"content\":\"incomplete\"},\"finish_reason\":\"length\"}]}",
    )]);
    let backup = TestServer::start(vec![anthropic_success("complete backup")]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            primary.url(),
            "primary-key",
        )),
        Some(config(
            ProviderProtocol::AnthropicMessages,
            backup.url(),
            "backup-key",
        )),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let output = translator
        .translate(&input("hello"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.provider, Some(ProviderSlot::Backup));
    assert_eq!(output.translated_text, "complete backup");
    primary.finish();
    backup.finish();

    let primary = TestServer::start(vec![TestResponse::json(
        "{\"content\":[{\"type\":\"text\",\"text\":\"partial\"}],\"stop_reason\":\"max_tokens\"}",
    )]);
    let backup = TestServer::start(vec![openai_success("backup after refusal")]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::AnthropicMessages,
            primary.url(),
            "primary-key",
        )),
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            backup.url(),
            "backup-key",
        )),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let output = translator
        .translate(&input("hello"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.provider, Some(ProviderSlot::Backup));
    assert_eq!(output.translated_text, "backup after refusal");
    primary.finish();
    backup.finish();
}

#[test]
fn refusal_and_empty_response_kinds_are_classified_without_fallback() {
    let server = TestServer::start(vec![TestResponse::json(
        "{\"choices\":[{\"message\":{\"refusal\":\"no\"}}]}",
    )]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            server.url(),
            "k",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    match translator
        .translate(&input("x"), &CancellationToken::new())
        .unwrap_err()
    {
        TranslationError::AllProvidersFailed { failures } => {
            assert_eq!(failures[0].kind, ProviderErrorKind::Refused);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    server.finish();

    let server = TestServer::start(vec![TestResponse::json(
        "{\"content\":[{\"type\":\"text\",\"text\":\"   \"}],\"stop_reason\":\"end_turn\"}",
    )]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::AnthropicMessages,
            server.url(),
            "k",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    match translator
        .translate(&input("x"), &CancellationToken::new())
        .unwrap_err()
    {
        TranslationError::AllProvidersFailed { failures } => {
            assert_eq!(failures[0].kind, ProviderErrorKind::EmptyResponse);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    server.finish();
}

#[test]
fn primary_timeout_is_bounded_and_backup_still_succeeds() {
    let primary = TestServer::start(vec![
        openai_success("too late").delayed(Duration::from_millis(250)),
    ]);
    let backup = TestServer::start(vec![openai_success("timely backup")]);
    let mut primary_config = config(
        ProviderProtocol::OpenAiChatCompletions,
        primary.url(),
        "primary-key",
    );
    primary_config.timeout = Duration::from_millis(50);
    let translator = Translator::new(
        Some(primary_config),
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            backup.url(),
            "backup-key",
        )),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let started = Instant::now();
    let output = translator
        .translate(&input("hello"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.provider, Some(ProviderSlot::Backup));
    assert_eq!(output.translated_text, "timely backup");
    assert!(started.elapsed() < Duration::from_secs(2));
    primary.finish();
    backup.finish();
}

#[test]
fn oversized_response_is_rejected_without_parsing() {
    let oversized = format!(
        "{{\"choices\":[{{\"message\":{{\"content\":\"{}\"}}}}]}}",
        "x".repeat(usize::try_from(MAX_RESPONSE_BYTES).unwrap())
    );
    let server = TestServer::start(vec![TestResponse::json(&oversized)]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            server.url(),
            "k",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    match translator
        .translate(&input("x"), &CancellationToken::new())
        .unwrap_err()
    {
        TranslationError::AllProvidersFailed { failures } => {
            assert_eq!(failures[0].kind, ProviderErrorKind::ResponseTooLarge);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    server.finish();
}

#[test]
fn redirects_are_not_followed_or_parsed_as_success() {
    let server = TestServer::start(vec![TestResponse::status(
        302,
        "{\"content\":[{\"type\":\"text\",\"text\":\"must not be published\"}],\"stop_reason\":\"end_turn\"}",
    )]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::AnthropicMessages,
            server.url(),
            "redirect-secret",
        )),
        None,
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    match translator
        .translate(&input("x"), &CancellationToken::new())
        .unwrap_err()
    {
        TranslationError::AllProvidersFailed { failures } => {
            assert_eq!(failures[0].kind, ProviderErrorKind::HttpStatus(302));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn blank_text_never_calls_a_provider_or_invalidates_inflight_work() {
    let server = TestServer::start(vec![
        openai_success("slow").delayed(Duration::from_millis(150)),
    ]);
    let translator = Arc::new(
        Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                server.url(),
                "k",
            )),
            None,
            prompts(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap(),
    );
    let running = {
        let translator = Arc::clone(&translator);
        thread::spawn(move || {
            translator.translate(&input("real speech"), &CancellationToken::new())
        })
    };
    server.wait_for_requests(1);
    let blank = TranslationPort::translate(
        translator.as_ref(),
        TranslationRequest {
            utterance_id: UtteranceId(99),
            text: "  \n\t ".to_owned(),
            source_language: "auto".to_owned(),
            target_language: "en".to_owned(),
            protocol: ProviderProtocol::OpenAiChatCompletions,
            base_url: String::new(),
            model: String::new(),
            max_tokens: 256,
            timeout_ms: 10_000,
            api_key: SecretString::new("unused"),
        },
        CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(blank.translated_text, "");
    assert_eq!(blank.utterance_id, UtteranceId(99));
    assert_eq!(translator.generation.load(Ordering::Acquire), 1);
    assert_eq!(running.join().unwrap().unwrap().translated_text, "slow");
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn disabled_and_unconfigured_states_never_touch_network() {
    let dir = tempdir().unwrap();
    let mut secrets = SecretsStore::load(&dir.path().join("secrets.json"));
    let mut settings = TranslationSettings::default();
    let translator = Translator::from_settings(
        &settings,
        &secrets,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts"),
        TranslateRuntimeConfig::default(),
    );
    assert_eq!(translator.status().state, TranslationState::Disabled);
    assert_eq!(
        translator.translate(&input("hi"), &CancellationToken::new()),
        Err(TranslationError::Disabled)
    );

    settings.enabled = true;
    let translator = Translator::from_settings(
        &settings,
        &secrets,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts"),
        TranslateRuntimeConfig::default(),
    );
    assert_eq!(translator.status().state, TranslationState::Unconfigured);
    assert_eq!(
        translator.translate(&input("hi"), &CancellationToken::new()),
        Err(TranslationError::NoProviders)
    );

    settings.primary = Some(ProviderSettings {
        base_url: "https://api.example.com/v1".to_owned(),
        model: "gpt-4o-mini".to_owned(),
        secret_name: "translation.primary".to_owned(),
        ..ProviderSettings::for_slot(ProviderSlot::Primary)
    });
    let translator = Translator::from_settings(
        &settings,
        &secrets,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts"),
        TranslateRuntimeConfig::default(),
    );
    assert_eq!(translator.status().state, TranslationState::Unconfigured);
    assert_eq!(translator.status().primary, SlotReadiness::MissingSecret);
    assert!(translator.status().problems[0].contains("translation.primary"));
    assert_eq!(
        translator.translate(&input("hi"), &CancellationToken::new()),
        Err(TranslationError::NoProviders)
    );

    secrets
        .set("translation.primary", SecretString::new("sk-real-secret"))
        .unwrap();
    let missing_prompts = Translator::from_settings(
        &settings,
        &secrets,
        dir.path(),
        TranslateRuntimeConfig::default(),
    );
    assert_eq!(
        missing_prompts.status().state,
        TranslationState::Unconfigured
    );
    assert!(matches!(
        missing_prompts.translate(&input("hi"), &CancellationToken::new()),
        Err(TranslationError::Configuration(_))
    ));
}

#[test]
fn missing_primary_secret_uses_backup_from_settings() {
    let dir = tempdir().unwrap();
    let mut secrets = SecretsStore::load(&dir.path().join("secrets.json"));
    let backup = TestServer::start(vec![anthropic_success("from backup")]);
    let mut settings = TranslationSettings {
        enabled: true,
        ..TranslationSettings::default()
    };
    settings.primary = Some(ProviderSettings {
        base_url: "https://api.example.com/v1".to_owned(),
        model: "gpt-4o-mini".to_owned(),
        secret_name: "translation.primary".to_owned(),
        ..ProviderSettings::for_slot(ProviderSlot::Primary)
    });
    settings.backup = Some(ProviderSettings {
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: backup.url().to_owned(),
        model: "claude-haiku-4-5".to_owned(),
        secret_name: "translation.backup".to_owned(),
        ..ProviderSettings::for_slot(ProviderSlot::Backup)
    });
    secrets
        .set("translation.backup", SecretString::new("sk-backup-only"))
        .unwrap();
    let translator = Translator::from_settings(
        &settings,
        &secrets,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts"),
        TranslateRuntimeConfig::default(),
    );
    assert_eq!(translator.status().state, TranslationState::Ready);
    assert_eq!(translator.status().primary, SlotReadiness::MissingSecret);
    assert_eq!(translator.status().backup, SlotReadiness::Ready);
    let output = translator
        .translate(&input("hello"), &CancellationToken::new())
        .unwrap();
    assert_eq!(output.provider, Some(ProviderSlot::Backup));
    assert_eq!(output.translated_text, "from backup");
    assert!(!format!("{translator:?}").contains("sk-backup-only"));
    backup.finish();
}

#[test]
fn translation_port_uses_request_provider_and_adapter_backup() {
    let primary = TestServer::start(vec![TestResponse::status(500, "boom")]);
    let backup = TestServer::start(vec![openai_success("backup via port")]);
    let translator = Translator::new(
        None,
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            backup.url(),
            "backup-port-key",
        )),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let result = TranslationPort::translate(
        &translator,
        TranslationRequest {
            utterance_id: UtteranceId(77),
            text: "hello".to_owned(),
            source_language: "ko".to_owned(),
            target_language: "en".to_owned(),
            protocol: ProviderProtocol::OpenAiChatCompletions,
            base_url: primary.url().to_owned(),
            model: "gpt-4o-mini".to_owned(),
            max_tokens: 128,
            timeout_ms: 2_000,
            api_key: SecretString::new("primary-port-key"),
        },
        CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(result.utterance_id, UtteranceId(77));
    assert_eq!(result.translated_text, "backup via port");
    assert_eq!(
        primary.finish()[0].header("authorization"),
        Some("Bearer primary-port-key")
    );
    assert_eq!(
        backup.finish()[0].header("authorization"),
        Some("Bearer backup-port-key")
    );
}

#[test]
fn bounded_queue_rejects_excess_jobs_and_cancellation_returns_promptly() {
    let server = TestServer::start(vec![
        openai_success("one").delayed(Duration::from_millis(300)),
    ]);
    let translator = Arc::new(
        Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                server.url(),
                "k",
            )),
            None,
            prompts(),
            TranslateRuntimeConfig {
                queue_capacity: 1,
                shutdown_timeout: Duration::from_millis(50),
            },
        )
        .unwrap(),
    );
    let first = {
        let translator = Arc::clone(&translator);
        thread::spawn(move || translator.translate(&input("first"), &CancellationToken::new()))
    };
    server.wait_for_requests(1);
    let second = {
        let translator = Arc::clone(&translator);
        thread::spawn(move || translator.translate(&input("second"), &CancellationToken::new()))
    };
    while translator.generation.load(Ordering::Acquire) < 2 {
        thread::yield_now();
    }
    thread::sleep(Duration::from_millis(20));
    let third = translator.translate(&input("third"), &CancellationToken::new());
    assert_eq!(third, Err(TranslationError::QueueFull));
    assert!(matches!(
        TranslationPort::translate(
            translator.as_ref(),
            TranslationRequest {
                utterance_id: UtteranceId(1),
                text: "fourth".to_owned(),
                source_language: "auto".to_owned(),
                target_language: "en".to_owned(),
                protocol: ProviderProtocol::OpenAiChatCompletions,
                base_url: String::new(),
                model: String::new(),
                max_tokens: 256,
                timeout_ms: 10_000,
                api_key: SecretString::new(""),
            },
            CancellationToken::new(),
        ),
        Err(PortError::Unavailable(_))
    ));
    assert_eq!(second.join().unwrap(), Err(TranslationError::Stale));
    assert_eq!(first.join().unwrap(), Err(TranslationError::Stale));
    server.finish();

    let server = TestServer::start(vec![
        openai_success("late").delayed(Duration::from_millis(300)),
    ]);
    let translator = Arc::new(
        Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                server.url(),
                "k",
            )),
            None,
            prompts(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap(),
    );
    let token = CancellationToken::new();
    let started = Instant::now();
    let running = {
        let translator = Arc::clone(&translator);
        let token = token.clone();
        thread::spawn(move || translator.translate(&input("cancel me"), &token))
    };
    server.wait_for_requests(1);
    token.cancel();
    assert_eq!(running.join().unwrap(), Err(TranslationError::Cancelled));
    assert!(started.elapsed() < Duration::from_millis(200));
    let shutdown_started = Instant::now();
    assert!(!translator.shutdown(Duration::from_millis(20)));
    assert!(shutdown_started.elapsed() < Duration::from_millis(200));
    server.finish();
}

#[test]
fn newer_translation_and_provider_replacement_discard_stale_completions() {
    let server = TestServer::start(vec![
        openai_success("stale").delayed(Duration::from_millis(200)),
        openai_success("current"),
    ]);
    let translator = Arc::new(
        Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                server.url(),
                "k",
            )),
            None,
            prompts(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap(),
    );
    let old = {
        let translator = Arc::clone(&translator);
        thread::spawn(move || translator.translate(&input("old"), &CancellationToken::new()))
    };
    server.wait_for_requests(1);
    let current = translator
        .translate(&input("new"), &CancellationToken::new())
        .unwrap();
    assert_eq!(current.translated_text, "current");
    assert_eq!(old.join().unwrap(), Err(TranslationError::Stale));
    server.finish();

    let server = TestServer::start(vec![
        openai_success("must not escape").delayed(Duration::from_millis(150)),
    ]);
    let translator = Arc::new(
        Translator::new(
            Some(config(
                ProviderProtocol::OpenAiChatCompletions,
                server.url(),
                "k",
            )),
            None,
            prompts(),
            TranslateRuntimeConfig::default(),
        )
        .unwrap(),
    );
    let running = {
        let translator = Arc::clone(&translator);
        thread::spawn(move || translator.translate(&input("old"), &CancellationToken::new()))
    };
    server.wait_for_requests(1);
    translator.invalidate();
    assert_eq!(running.join().unwrap(), Err(TranslationError::Stale));
    server.finish();
}

#[test]
fn admission_runs_once_across_fallback_and_never_when_unconfigured() {
    let primary = TestServer::start(vec![TestResponse::status(503, "unavailable")]);
    let backup = TestServer::start(vec![openai_success("backup")]);
    let translator = Translator::new(
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            primary.url(),
            "pk",
        )),
        Some(config(
            ProviderProtocol::OpenAiChatCompletions,
            backup.url(),
            "bk",
        )),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let admissions = AtomicUsize::new(0);
    translator
        .translate_admitted(&input("hello"), &CancellationToken::new(), || {
            admissions.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
    assert_eq!(admissions.load(Ordering::SeqCst), 1);
    primary.finish();
    backup.finish();

    let empty = Translator::new(None, None, prompts(), TranslateRuntimeConfig::default()).unwrap();
    assert_eq!(
        empty.translate_admitted(&input("hello"), &CancellationToken::new(), || {
            admissions.fetch_add(1, Ordering::SeqCst);
        }),
        Err(TranslationError::NoProviders)
    );
    assert_eq!(admissions.load(Ordering::SeqCst), 1);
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
        ProviderProtocol::OpenAiChatCompletions,
        primary.url(),
        primary_secret,
    );
    let backup_config = config(
        ProviderProtocol::AnthropicMessages,
        backup.url(),
        backup_secret,
    );
    let config_debug = format!("{primary_config:?} {backup_config:?}");
    let translator = Translator::new(
        Some(primary_config),
        Some(backup_config),
        prompts(),
        TranslateRuntimeConfig::default(),
    )
    .unwrap();
    let request_input = input("private speech");
    let input_debug = format!("{request_input:?}");
    let error = translator
        .translate(&request_input, &CancellationToken::new())
        .unwrap_err();
    let rendered = format!("{error}\n{error:?}\n{config_debug}\n{input_debug}\n{translator:?}");
    for forbidden in [
        primary_secret,
        backup_secret,
        "private speech",
        "[S1] earlier private turn",
        "127.0.0.1",
    ] {
        assert!(
            !rendered.contains(forbidden),
            "output disclosed {forbidden}"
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
fn prompt_templates_render_without_unresolved_placeholders() {
    let prompts = prompts();
    for channel in [InputChannel::SelfUser, InputChannel::Peer] {
        let generic = prompts
            .render("Korean", "English", channel, true, None)
            .unwrap();
        assert!(generic.contains("Target: English"));
        assert!(!generic.contains("${"));
        let luna = prompts
            .render("English", "Russian", channel, true, Some("gpt-6-luna"))
            .unwrap();
        assert!(luna.contains("Target: Russian"));
        assert!(!luna.contains("${"));
    }
    assert_eq!(language_name("ko"), "Korean");
    assert_eq!(language_name("zh_CN"), "Chinese (Simplified)");
    assert_eq!(language_name("tlh"), "tlh");
}
