//! transcribe.cpp speech-to-text adapter for [`SpeechToTextPort`].
//!
//! The adapter accepts bounded 16 kHz mono utterance PCM plus an optional
//! source-language hint and returns the source text paired with the exact
//! [`crate::domain::UtteranceId`]. Model loading is explicit, verified by exact
//! byte count and SHA-256 before loading, and owned by a bounded [`SttRuntimes`]
//! registry (one single-owner worker per exact model/backend/PCI key).
//!
//! Diagnostic privacy: transcript text and PCM samples are never logged, and
//! native transcribe.cpp/ggml stderr logging is disabled at backend init.

mod engine;
mod owner;
mod runtime;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::ports::CancellationToken;
use crate::ports::{PCM_SAMPLE_RATE_HZ, PortError, SpeechToTextPort, SttRequest, SttResult};
use crate::settings::ModelRole;

pub use engine::{BackendSelection, ComputeDeviceInfo, GgufModel, SttEngine, enumerate_devices};
pub use runtime::{
    DEFAULT_INFERENCE_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_MAX_MEMORY_BYTES,
    DEFAULT_MAX_RUNTIMES, DEFAULT_MAX_UTTERANCE_SAMPLES, DEFAULT_QUEUE_CAPACITY, GgufEngineLoader,
    SttEngineLoader, SttHandle, SttModelKey, SttRuntimeConfig, SttRuntimes,
};

/// Production [`SpeechToTextPort`] adapter backed by pinned transcribe.cpp.
pub struct TranscribeSttAdapter {
    runtimes: Arc<SttRuntimes>,
}

impl TranscribeSttAdapter {
    pub fn new(
        models_dir: impl Into<PathBuf>,
        config: SttRuntimeConfig,
    ) -> Result<Self, PortError> {
        Ok(Self {
            runtimes: Arc::new(SttRuntimes::new(
                models_dir,
                Arc::new(GgufEngineLoader),
                config,
            )?),
        })
    }

    pub fn with_defaults(models_dir: impl Into<PathBuf>) -> Result<Self, PortError> {
        Self::new(models_dir, SttRuntimeConfig::default())
    }

    pub fn with_runtimes(runtimes: Arc<SttRuntimes>) -> Self {
        Self { runtimes }
    }

    pub fn runtimes(&self) -> &Arc<SttRuntimes> {
        &self.runtimes
    }

    pub fn shutdown(&self, timeout: Duration) {
        self.runtimes.shutdown(timeout);
    }

    fn validate_request(
        &self,
        request: &SttRequest,
    ) -> Result<(BackendSelection, Option<String>), PortError> {
        if request.model.role != ModelRole::SpeechToText {
            return Err(PortError::InvalidConfiguration(
                "the configured model does not serve the speech-to-text role".to_owned(),
            ));
        }
        request
            .model
            .validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        if request.span.end_ms < request.span.start_ms {
            return Err(PortError::InvalidConfiguration(
                "utterance span end precedes its start".to_owned(),
            ));
        }
        let config = self.runtimes.config();
        let sample_rate = u64::from(PCM_SAMPLE_RATE_HZ);
        let max_samples = u64::try_from(config.max_utterance_samples).unwrap_or(u64::MAX);
        let max_ms = max_samples.saturating_mul(1_000) / sample_rate;
        if request.span.duration_ms() > max_ms {
            return Err(PortError::InvalidConfiguration(format!(
                "utterance span of {} ms exceeds the {max_ms} ms STT bound",
                request.span.duration_ms()
            )));
        }
        engine::validate_samples(&request.pcm, config.max_utterance_samples)?;
        let selection = BackendSelection::from_parts(request.backend, request.vulkan_device)?;
        let language = request
            .source_language
            .as_deref()
            .map(str::trim)
            .filter(|lang| !lang.is_empty() && !lang.eq_ignore_ascii_case("auto"))
            .map(str::to_owned);
        Ok((selection, language))
    }
}

impl SpeechToTextPort for TranscribeSttAdapter {
    fn transcribe(
        &self,
        request: SttRequest,
        cancellation: CancellationToken,
    ) -> Result<SttResult, PortError> {
        cancellation.check()?;
        let (selection, language) = self.validate_request(&request)?;
        let key = SttModelKey {
            artifact_id: request.model.id.clone(),
            artifact_sha256: request.model.sha256.clone(),
            selection,
        };
        let handle = self.runtimes.acquire(&key, &request.model)?;
        handle.transcribe(
            request.utterance_id,
            &request.pcm,
            language.as_deref(),
            &cancellation,
        )
    }
}
