use std::fmt;

use crate::domain::UtteranceId;
use crate::settings::{ProviderProtocol, SecretString};

use super::{CancellationToken, PortError};

/// Opt-in translation request. Carries the provider credential for one call;
/// `Debug` never exposes `api_key`.
#[derive(Clone, PartialEq)]
pub struct TranslationRequest {
    pub utterance_id: UtteranceId,
    pub text: String,
    pub source_language: String,
    pub target_language: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub api_key: SecretString,
}

impl fmt::Debug for TranslationRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranslationRequest")
            .field("utterance_id", &self.utterance_id)
            .field("text_len", &self.text.len())
            .field("source_language", &self.source_language)
            .field("target_language", &self.target_language)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("timeout_ms", &self.timeout_ms)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranslationResult {
    pub utterance_id: UtteranceId,
    pub translated_text: String,
}

pub trait TranslationPort: Send + Sync {
    fn translate(
        &self,
        request: TranslationRequest,
        cancellation: CancellationToken,
    ) -> Result<TranslationResult, PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_request_debug_redacts_api_key() {
        let request = TranslationRequest {
            utterance_id: UtteranceId(1),
            text: "hello".to_owned(),
            source_language: "en".to_owned(),
            target_language: "ja".to_owned(),
            protocol: ProviderProtocol::OpenAiChatCompletions,
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-4o-mini".to_owned(),
            max_tokens: 256,
            timeout_ms: 10_000,
            api_key: SecretString::new("sk-super-secret-key"),
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("sk-super-secret-key"));
        assert!(debug.contains("[redacted]"));
    }
}
