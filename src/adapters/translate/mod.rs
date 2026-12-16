//! Optional primary/backup translation provider adapter for
//! [`crate::ports::TranslationPort`], reusing the proven request, endpoint,
//! validation, and sanitization policy from `hex-vrc/src/translate.rs`.
//!
//! - Opt-in: `TranslationSettings.enabled == false` reports
//!   [`TranslationState::Disabled`] and never contacts a provider.
//! - Missing/invalid slots are dropped independently with sanitized problem
//!   notes (naming at most a secret entry name, never a key, URL, or prompt).
//! - Blank source text returns an empty translation immediately without
//!   bumping the generation, admitting work, or calling a provider.
//! - Every request runs on a bounded worker queue with cooperative
//!   cancellation, per-attempt timeouts, a 1 MiB response cap, latest-request-
//!   wins generation checks, and bounded shutdown.

mod client;
mod owner;
pub mod prompt;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;
use std::time::Duration;

use crate::domain::UtteranceId;
use crate::ports::{
    CancellationToken, PortError, TranslationPort, TranslationRequest, TranslationResult,
};
use crate::settings::{ProviderSettings, ProviderSlot, SecretsStore, TranslationSettings};

pub use client::{
    ANTHROPIC_VERSION, MAX_RESPONSE_BYTES, ProviderConfig, ProviderError, ProviderErrorKind,
};
pub use prompt::{
    InputChannel, PeerRequestKind, PromptSet, build_user_message, language_name,
    resolve_prompts_dir,
};

use owner::{Job, JobOutcome, OwnerCancelToken, ShutdownOutcome, SingleOwner, SubmitError};

pub const DEFAULT_QUEUE_CAPACITY: usize = 4;
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(2_000);
pub const MAX_TRANSLATION_TEXT_BYTES: usize = 32 * 1024;
pub const MAX_TRANSLATION_CONTEXT_BYTES: usize = 16 * 1024;
pub const MAX_TRANSLATION_PARTICIPANTS: u32 = 256;
pub const MAX_LANGUAGE_TAG_CHARS: usize = 64;

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Admission and shutdown bounds for the translation worker.
#[derive(Clone, Copy, Debug)]
pub struct TranslateRuntimeConfig {
    pub queue_capacity: usize,
    pub shutdown_timeout: Duration,
}

impl Default for TranslateRuntimeConfig {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }
}

impl TranslateRuntimeConfig {
    fn validate(&self) -> Result<(), PortError> {
        if self.queue_capacity == 0 {
            return Err(PortError::InvalidConfiguration(
                "the translation queue capacity must be at least one".to_owned(),
            ));
        }
        if self.shutdown_timeout.is_zero() {
            return Err(PortError::InvalidConfiguration(
                "the translation shutdown timeout must be positive".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranslationState {
    Disabled,
    Unconfigured,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotReadiness {
    NotConfigured,
    MissingSecret,
    InvalidSettings,
    Ready,
}

/// Honest, secret-free readiness summary for GUI/snapshot composition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslationStatus {
    pub state: TranslationState,
    pub primary: SlotReadiness,
    pub backup: SlotReadiness,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TranslationError {
    Disabled,
    NoProviders,
    /// Sanitized configuration problem (never credentials, full URLs, or
    /// rendered prompts).
    Configuration(String),
    InputTooLarge,
    Stale,
    Cancelled,
    QueueFull,
    WorkerStopped,
    WorkerPanicked(String),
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
            Self::Disabled => formatter.write_str("translation is disabled in settings"),
            Self::NoProviders => {
                formatter.write_str("no usable translation provider is configured")
            }
            Self::Configuration(reason) => {
                write!(formatter, "translation is unavailable: {reason}")
            }
            Self::InputTooLarge => formatter
                .write_str("translation input exceeds the bounded text/context/participant limit"),
            Self::Stale => formatter.write_str("translation completion was stale and discarded"),
            Self::Cancelled => formatter.write_str("translation was cancelled"),
            Self::QueueFull => formatter.write_str("translation queue is full (backpressure)"),
            Self::WorkerStopped => formatter.write_str("translation worker has stopped"),
            Self::WorkerPanicked(message) => {
                write!(formatter, "translation worker panicked: {message}")
            }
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

impl From<PortError> for TranslationError {
    fn from(error: PortError) -> Self {
        match error {
            PortError::Cancelled => Self::Cancelled,
            PortError::Timeout(message) => Self::Configuration(message),
            other => Self::Configuration(other.to_string()),
        }
    }
}

impl From<TranslationError> for PortError {
    fn from(error: TranslationError) -> Self {
        match error {
            TranslationError::Disabled => {
                PortError::Unavailable("translation is disabled in settings".to_owned())
            }
            TranslationError::NoProviders => {
                PortError::Unavailable("no usable translation provider is configured".to_owned())
            }
            TranslationError::Configuration(reason) => PortError::InvalidConfiguration(reason),
            TranslationError::InputTooLarge => {
                PortError::InvalidConfiguration(TranslationError::InputTooLarge.to_string())
            }
            TranslationError::Stale | TranslationError::Cancelled => PortError::Cancelled,
            TranslationError::QueueFull => {
                PortError::Unavailable(TranslationError::QueueFull.to_string())
            }
            TranslationError::WorkerStopped => {
                PortError::Unavailable(TranslationError::WorkerStopped.to_string())
            }
            TranslationError::AllProvidersFailed { ref failures }
                if !failures.is_empty()
                    && failures
                        .iter()
                        .all(|failure| failure.kind == ProviderErrorKind::Timeout) =>
            {
                PortError::Timeout(error.to_string())
            }
            other @ (TranslationError::AllProvidersFailed { .. }
            | TranslationError::WorkerPanicked(_)) => PortError::Backend(other.to_string()),
        }
    }
}

/// Translation job parameters for the adapter's native API, including
/// optional multi-speaker context and scene metadata.
#[derive(Clone)]
pub struct TranslateInput {
    pub utterance_id: UtteranceId,
    pub text: String,
    pub source_language: String,
    pub target_language: String,
    pub channel: InputChannel,
    pub context: String,
    pub participants: Option<u32>,
}

impl fmt::Debug for TranslateInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranslateInput")
            .field("utterance_id", &self.utterance_id)
            .field("text_len", &self.text.len())
            .field("source_language", &self.source_language)
            .field("target_language", &self.target_language)
            .field("channel", &self.channel)
            .field("context_len", &self.context.len())
            .field("participants", &self.participants)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslationOutput {
    pub utterance_id: UtteranceId,
    pub translated_text: String,
    /// `None` when the source text was blank and no provider was called.
    pub provider: Option<ProviderSlot>,
}

#[derive(Default)]
struct ProviderPair {
    primary: Option<ProviderConfig>,
    backup: Option<ProviderConfig>,
}

struct SharedState {
    enabled: bool,
    default_source_language: String,
    default_target_language: String,
    primary_readiness: SlotReadiness,
    backup_readiness: SlotReadiness,
    problems: Vec<String>,
}

/// Latest-request-wins translation adapter over a bounded background worker.
pub struct Translator {
    state: RwLock<SharedState>,
    providers: RwLock<ProviderPair>,
    generation: AtomicU64,
    prompts: Option<Arc<PromptSet>>,
    owner: Mutex<Option<SingleOwner<()>>>,
}

impl fmt::Debug for Translator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Translator")
            .field("status", &self.status())
            .field("generation", &self.generation.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl Translator {
    pub fn new(
        primary: Option<ProviderConfig>,
        backup: Option<ProviderConfig>,
        prompts: PromptSet,
        config: TranslateRuntimeConfig,
    ) -> Result<Self, PortError> {
        config.validate()?;
        let owner = SingleOwner::start((), config.queue_capacity).map_err(|error| {
            PortError::Unavailable(format!("could not start the translation worker: {error}"))
        })?;
        Ok(Self {
            state: RwLock::new(SharedState {
                enabled: true,
                default_source_language: "auto".to_owned(),
                default_target_language: "en".to_owned(),
                primary_readiness: readiness_of(primary.as_ref()),
                backup_readiness: readiness_of(backup.as_ref()),
                problems: Vec::new(),
            }),
            providers: RwLock::new(ProviderPair { primary, backup }),
            generation: AtomicU64::new(0),
            prompts: Some(Arc::new(prompts)),
            owner: Mutex::new(Some(owner)),
        })
    }

    /// Build the opt-in adapter from schema-validated settings and the
    /// plaintext `SecretsStore`. Invalid or keyless slots are dropped without
    /// disabling the other usable slot.
    pub fn from_settings(
        settings: &TranslationSettings,
        secrets: &SecretsStore,
        prompts_dir: &Path,
        config: TranslateRuntimeConfig,
    ) -> Self {
        let (primary, mut problems) =
            select_slot(ProviderSlot::Primary, settings.primary.as_ref(), secrets);
        let (backup, backup_problems) =
            select_slot(ProviderSlot::Backup, settings.backup.as_ref(), secrets);
        problems.extend(backup_problems);
        let has_provider = primary.0.is_some() || backup.0.is_some();

        let mut prompts = None;
        if settings.enabled && has_provider {
            match PromptSet::load(prompts_dir) {
                Ok(loaded) => prompts = Some(Arc::new(loaded)),
                Err(_) => problems.push(
                    "translation prompt resources could not be loaded from assets/prompts"
                        .to_owned(),
                ),
            }
        }

        let owner = match config.validate() {
            Ok(()) => {
                if let Ok(owner) = SingleOwner::start((), config.queue_capacity) {
                    Some(owner)
                } else {
                    problems.push("could not start the translation worker".to_owned());
                    None
                }
            }
            Err(error) => {
                problems.push(error.to_string());
                None
            }
        };

        Self {
            state: RwLock::new(SharedState {
                enabled: settings.enabled,
                default_source_language: settings.source_language.clone(),
                default_target_language: settings.target_language.clone(),
                primary_readiness: primary.1,
                backup_readiness: backup.1,
                problems,
            }),
            providers: RwLock::new(ProviderPair {
                primary: primary.0,
                backup: backup.0,
            }),
            generation: AtomicU64::new(0),
            prompts,
            owner: Mutex::new(owner),
        }
    }

    /// Resolve prompt assets from the packaged or development `assets/prompts`
    /// directory and build the opt-in adapter.
    pub fn portable(
        settings: &TranslationSettings,
        secrets: &SecretsStore,
        config: TranslateRuntimeConfig,
    ) -> Self {
        Self::from_settings(settings, secrets, &resolve_prompts_dir(), config)
    }

    pub fn status(&self) -> TranslationStatus {
        let state = self.read_state();
        let providers = self.read_providers();
        let has_provider = providers.primary.is_some() || providers.backup.is_some();
        let ready = has_provider && self.prompts.is_some() && lock(&self.owner).is_some();
        let state_kind = if !state.enabled {
            TranslationState::Disabled
        } else if ready {
            TranslationState::Ready
        } else {
            TranslationState::Unconfigured
        };
        TranslationStatus {
            state: state_kind,
            primary: if providers.primary.is_some() {
                SlotReadiness::Ready
            } else {
                state.primary_readiness
            },
            backup: if providers.backup.is_some() {
                SlotReadiness::Ready
            } else {
                state.backup_readiness
            },
            problems: state.problems.clone(),
        }
    }

    /// Replace both providers, opt in, and suppress every completion started
    /// earlier.
    pub fn replace_providers(
        &self,
        primary: Option<ProviderConfig>,
        backup: Option<ProviderConfig>,
    ) {
        let mut state = self.write_state();
        let mut providers = self.write_providers();
        self.generation.fetch_add(1, Ordering::AcqRel);
        state.primary_readiness = readiness_of(primary.as_ref());
        state.backup_readiness = readiness_of(backup.as_ref());
        providers.primary = primary;
        providers.backup = backup;
        state.enabled = true;
    }

    /// Enable or disable translation. Disabling invalidates in-flight work.
    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.write_state();
        if state.enabled != enabled {
            state.enabled = enabled;
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Suppress all currently in-flight translations without changing settings.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Cancel queued and in-flight jobs and wait up to `timeout` for the
    /// worker thread. A still-blocked socket is detached, never awaited past
    /// the deadline.
    pub fn shutdown(&self, timeout: Duration) -> bool {
        self.invalidate();
        let owner = lock(&self.owner).take();
        match owner {
            Some(mut owner) => owner.shutdown(timeout) == ShutdownOutcome::Stopped,
            None => true,
        }
    }

    pub fn translate(
        &self,
        input: &TranslateInput,
        cancellation: &CancellationToken,
    ) -> Result<TranslationOutput, TranslationError> {
        self.translate_admitted(input, cancellation, || {})
    }

    /// Translate using primary, then backup only after primary fails.
    ///
    /// `admit` runs at most once, immediately before the first provider
    /// attempt of a current, enabled request that has at least one provider.
    /// It never runs for blank text, disabled/unconfigured state, or a call
    /// superseded before any attempt.
    pub fn translate_admitted(
        &self,
        input: &TranslateInput,
        cancellation: &CancellationToken,
        admit: impl FnOnce(),
    ) -> Result<TranslationOutput, TranslationError> {
        self.translate_with_override(input, None, cancellation, admit)
    }

    fn translate_with_override(
        &self,
        input: &TranslateInput,
        override_primary: Option<ProviderConfig>,
        cancellation: &CancellationToken,
        admit: impl FnOnce(),
    ) -> Result<TranslationOutput, TranslationError> {
        if input.text.trim().is_empty() {
            cancellation.check()?;
            return Ok(TranslationOutput {
                utterance_id: input.utterance_id,
                translated_text: String::new(),
                provider: None,
            });
        }
        validate_input(input)?;
        cancellation.check()?;
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let (enabled, source_default, target_default, problems) = {
            let state = self.read_state();
            (
                state.enabled,
                state.default_source_language.clone(),
                state.default_target_language.clone(),
                state.problems.clone(),
            )
        };
        self.ensure_current(generation)?;
        cancellation.check()?;
        if !enabled {
            return Err(TranslationError::Disabled);
        }
        if let Some(problem) = problems
            .iter()
            .find(|problem| problem.contains("worker") || problem.contains("prompt resources"))
        {
            return Err(TranslationError::Configuration(problem.clone()));
        }
        let configured = {
            let providers = self.read_providers();
            match override_primary {
                Some(primary) => [
                    (ProviderSlot::Primary, Some(primary)),
                    (ProviderSlot::Backup, providers.backup.clone()),
                ],
                None => [
                    (ProviderSlot::Primary, providers.primary.clone()),
                    (ProviderSlot::Backup, providers.backup.clone()),
                ],
            }
        };
        if configured.iter().all(|(_, config)| config.is_none()) {
            return Err(TranslationError::NoProviders);
        }
        let prompts = self.prompts.as_ref().ok_or_else(|| {
            TranslationError::Configuration("translation prompts are unavailable".to_owned())
        })?;
        let (source_name, target_name, source_specified) =
            resolve_languages(input, &source_default, &target_default);
        self.run_fallback(
            generation,
            prompts,
            input,
            &source_name,
            &target_name,
            source_specified,
            configured,
            cancellation,
            admit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_fallback(
        &self,
        generation: u64,
        prompts: &Arc<PromptSet>,
        input: &TranslateInput,
        source_name: &str,
        target_name: &str,
        source_specified: bool,
        configured: [(ProviderSlot, Option<ProviderConfig>); 2],
        cancellation: &CancellationToken,
        admit: impl FnOnce(),
    ) -> Result<TranslationOutput, TranslationError> {
        let mut failures = Vec::new();
        let mut admit = Some(admit);
        for (slot, config) in configured
            .into_iter()
            .filter_map(|(slot, config)| config.map(|config| (slot, config)))
        {
            self.ensure_current(generation)?;
            cancellation.check()?;
            if let Some(admit) = admit.take() {
                admit();
            }
            let attempt = self.attempt(
                generation,
                prompts,
                input,
                source_name,
                target_name,
                source_specified,
                slot,
                &config,
                cancellation,
            );
            self.ensure_current(generation)?;
            cancellation.check()?;
            match attempt {
                Ok(AttemptResult::Translated(text)) => {
                    return Ok(TranslationOutput {
                        utterance_id: input.utterance_id,
                        translated_text: text,
                        provider: Some(slot),
                    });
                }
                Ok(AttemptResult::Cancelled) => {
                    return Err(TranslationError::Cancelled);
                }
                Err(AttemptError::Fatal(error)) => return Err(error),
                Err(AttemptError::Provider(error)) => failures.push(error),
            }
        }
        self.ensure_current(generation)?;
        cancellation.check()?;
        Err(TranslationError::AllProvidersFailed { failures })
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt(
        &self,
        generation: u64,
        prompts: &Arc<PromptSet>,
        input: &TranslateInput,
        source_name: &str,
        target_name: &str,
        source_specified: bool,
        slot: ProviderSlot,
        config: &ProviderConfig,
        cancellation: &CancellationToken,
    ) -> Result<AttemptResult, AttemptError> {
        let text = input.text.clone();
        let context = input.context.clone();
        let participants = input.participants;
        let channel = input.channel;
        let source_name = source_name.to_owned();
        let target_name = target_name.to_owned();
        let prompts = Arc::clone(prompts);
        let config = config.clone();
        let job_cancellation = cancellation.clone();
        let job = {
            let owner = lock(&self.owner);
            let Some(owner) = owner.as_ref() else {
                return Err(AttemptError::Fatal(TranslationError::WorkerStopped));
            };
            owner
                .submit(move |(), job_token: &OwnerCancelToken| {
                    if job_token.is_cancelled() || job_cancellation.is_cancelled() {
                        return Ok(AttemptResult::Cancelled);
                    }
                    let is_cancelled =
                        || job_token.is_cancelled() || job_cancellation.is_cancelled();
                    match client::execute(
                        slot,
                        &config,
                        &prompts,
                        &source_name,
                        &target_name,
                        channel,
                        source_specified,
                        PeerRequestKind::Normal,
                        &context,
                        participants,
                        &text,
                        &is_cancelled,
                    ) {
                        Ok(text) => Ok(AttemptResult::Translated(text)),
                        Err(error) if error.kind == ProviderErrorKind::Cancelled => {
                            Ok(AttemptResult::Cancelled)
                        }
                        Err(error) => Err(error),
                    }
                })
                .map_err(|error| {
                    AttemptError::Fatal(match error {
                        SubmitError::QueueFull => TranslationError::QueueFull,
                        SubmitError::Stopped => TranslationError::WorkerStopped,
                        SubmitError::Reentrant => TranslationError::Configuration(
                            "translation worker cannot call itself".to_owned(),
                        ),
                    })
                })?
        };
        self.wait_for_job(generation, job, cancellation)
    }

    fn wait_for_job(
        &self,
        generation: u64,
        job: Job<Result<AttemptResult, ProviderError>>,
        cancellation: &CancellationToken,
    ) -> Result<AttemptResult, AttemptError> {
        loop {
            if job.is_finished() {
                let outcome = job.wait(Duration::ZERO);
                self.ensure_current(generation)
                    .map_err(AttemptError::Fatal)?;
                cancellation
                    .check()
                    .map_err(|_| AttemptError::Fatal(TranslationError::Cancelled))?;
                return match outcome {
                    JobOutcome::Completed(Ok(result)) => Ok(result),
                    JobOutcome::Completed(Err(error)) => Err(AttemptError::Provider(error)),
                    JobOutcome::Cancelled => Err(AttemptError::Fatal(TranslationError::Cancelled)),
                    JobOutcome::Panicked(message) => Err(AttemptError::Fatal(
                        TranslationError::WorkerPanicked(message),
                    )),
                    JobOutcome::TimedOut => {
                        Err(AttemptError::Fatal(TranslationError::WorkerStopped))
                    }
                };
            }
            if cancellation.is_cancelled() || job.is_cancelled() {
                job.cancel();
                return Err(AttemptError::Fatal(TranslationError::Cancelled));
            }
            if self.generation.load(Ordering::Acquire) != generation {
                job.cancel();
                return Err(AttemptError::Fatal(TranslationError::Stale));
            }
            thread::sleep(CANCEL_POLL_INTERVAL);
        }
    }

    fn ensure_current(&self, generation: u64) -> Result<(), TranslationError> {
        if self.generation.load(Ordering::Acquire) == generation {
            Ok(())
        } else {
            Err(TranslationError::Stale)
        }
    }

    fn read_state(&self) -> RwLockReadGuard<'_, SharedState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, SharedState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

impl TranslationPort for Translator {
    fn translate(
        &self,
        request: TranslationRequest,
        cancellation: CancellationToken,
    ) -> Result<TranslationResult, PortError> {
        let override_primary = if request.base_url.trim().is_empty() {
            None
        } else {
            Some(ProviderConfig::new(
                request.protocol,
                request.base_url,
                request.model,
                request.api_key,
                request.max_tokens,
                Duration::from_millis(request.timeout_ms),
            ))
        };
        let input = TranslateInput {
            utterance_id: request.utterance_id,
            text: request.text,
            source_language: request.source_language,
            target_language: request.target_language,
            channel: InputChannel::SelfUser,
            context: String::new(),
            participants: None,
        };
        self.translate_with_override(&input, override_primary, &cancellation, || {})
            .map(|output| TranslationResult {
                utterance_id: output.utterance_id,
                translated_text: output.translated_text,
            })
            .map_err(PortError::from)
    }
}

impl Drop for Translator {
    fn drop(&mut self) {
        let _ = self.shutdown(DEFAULT_SHUTDOWN_TIMEOUT);
    }
}

enum AttemptResult {
    Translated(String),
    Cancelled,
}

enum AttemptError {
    Provider(ProviderError),
    Fatal(TranslationError),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn readiness_of(config: Option<&ProviderConfig>) -> SlotReadiness {
    if config.is_some() {
        SlotReadiness::Ready
    } else {
        SlotReadiness::NotConfigured
    }
}

fn resolve_languages(
    input: &TranslateInput,
    source_default: &str,
    target_default: &str,
) -> (String, String, bool) {
    let source = if input.source_language.trim().is_empty() {
        source_default
    } else {
        input.source_language.as_str()
    };
    let target = if input.target_language.trim().is_empty() {
        target_default
    } else {
        input.target_language.as_str()
    };
    let source_specified = !source.trim().eq_ignore_ascii_case("auto");
    (
        language_name(source),
        language_name(target),
        source_specified,
    )
}

fn select_slot(
    slot: ProviderSlot,
    settings: Option<&ProviderSettings>,
    secrets: &SecretsStore,
) -> ((Option<ProviderConfig>, SlotReadiness), Vec<String>) {
    let Some(settings) = settings else {
        return ((None, SlotReadiness::NotConfigured), Vec::new());
    };
    if settings.validate().is_err() {
        return (
            (None, SlotReadiness::InvalidSettings),
            vec![format!("{}: invalid provider settings", slot.label())],
        );
    }
    if !secrets.is_configured(&settings.secret_name) {
        return (
            (None, SlotReadiness::MissingSecret),
            vec![format!(
                "{}: API key is not set in secrets.json (entry '{}')",
                slot.label(),
                settings.secret_name
            )],
        );
    }
    match ProviderConfig::from_settings(slot, settings, secrets) {
        Ok(config) => ((Some(config), SlotReadiness::Ready), Vec::new()),
        Err(problem) => ((None, SlotReadiness::InvalidSettings), vec![problem]),
    }
}

fn validate_input(input: &TranslateInput) -> Result<(), TranslationError> {
    if input.text.len() > MAX_TRANSLATION_TEXT_BYTES
        || input.context.len() > MAX_TRANSLATION_CONTEXT_BYTES
        || input
            .participants
            .is_some_and(|count| count > MAX_TRANSLATION_PARTICIPANTS)
    {
        return Err(TranslationError::InputTooLarge);
    }
    if contains_forbidden_control(&input.text) || contains_forbidden_control(&input.context) {
        return Err(TranslationError::InputTooLarge);
    }
    for language in [&input.source_language, &input.target_language] {
        if language.chars().count() > MAX_LANGUAGE_TAG_CHARS
            || language.chars().any(char::is_control)
        {
            return Err(TranslationError::Configuration(
                "translation language tags must be short printable codes".to_owned(),
            ));
        }
    }
    Ok(())
}

fn contains_forbidden_control(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}
