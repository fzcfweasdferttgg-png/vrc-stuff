//! Shared STT runtime registry: one bounded owner per exact model key,
//! adapted from `hex-vrc/src/asr_runtime.rs`.
//!
//! - Equal `{ artifact_id, artifact_sha256, backend/device }` keys share one
//!   verified load and one [`SingleOwner`]. Concurrent acquirers wait on the
//!   key's condition variable; every load exit (success, failure, or panic)
//!   wakes them.
//! - Different keys are admitted only within `max_runtimes` and
//!   `max_memory_bytes` (estimated by the verified artifact's byte count),
//!   checked and transitioned under one registry lock.
//! - Verification (exact byte count + SHA-256) always precedes the engine
//!   loader. Missing artifacts report `Unavailable`; inference never performs
//!   hidden network downloads.
//! - Cancellation bridges into the native `CancelToken` and the bounded job
//!   queue. Cancelled or timed-out callers detach immediately after signalling
//!   the worker; any late result lands in the abandoned job slot and can never
//!   be returned to another utterance.
//! - A panicking engine task poisons that key's engine: subsequent jobs fail
//!   fast instead of reusing a possibly half-mutated native session.

use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use transcribe_cpp::CancelToken;

use crate::domain::UtteranceId;
use crate::ports::{PortError, SttResult};
use crate::settings::{ModelArtifactSpec, ModelRole};

use super::engine::{BackendSelection, GgufModel, SttEngine, validate_samples};
use super::owner::{
    Job, JobOutcome, OwnerCancelToken, SingleOwner, SubmitError, lock, panic_message,
};
use crate::adapters::verify::verify_file;

pub const DEFAULT_MAX_RUNTIMES: usize = 2;
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_QUEUE_CAPACITY: usize = 1;
pub const DEFAULT_LOAD_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_INFERENCE_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_UTTERANCE_SAMPLES: usize = super::engine::WHISPER_WINDOW_SAMPLES;

const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(5);

pub type Engine = Box<dyn SttEngine>;

/// Admission, queue, and timeout policy for an [`SttRuntimes`] registry.
#[derive(Clone, Debug)]
pub struct SttRuntimeConfig {
    pub max_runtimes: usize,
    pub max_memory_bytes: u64,
    pub queue_capacity: usize,
    pub load_timeout: Duration,
    pub inference_timeout: Duration,
    pub max_utterance_samples: usize,
}

impl Default for SttRuntimeConfig {
    fn default() -> Self {
        Self {
            max_runtimes: DEFAULT_MAX_RUNTIMES,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            load_timeout: DEFAULT_LOAD_TIMEOUT,
            inference_timeout: DEFAULT_INFERENCE_TIMEOUT,
            max_utterance_samples: DEFAULT_MAX_UTTERANCE_SAMPLES,
        }
    }
}

impl SttRuntimeConfig {
    fn validate(&self) -> Result<(), PortError> {
        if self.max_runtimes == 0 {
            return Err(PortError::InvalidConfiguration(
                "the STT runtime cap must admit at least one runtime".to_owned(),
            ));
        }
        if self.max_memory_bytes == 0 {
            return Err(PortError::InvalidConfiguration(
                "the STT memory cap must admit at least one artifact".to_owned(),
            ));
        }
        if self.queue_capacity == 0 {
            return Err(PortError::InvalidConfiguration(
                "the STT command queue capacity must be at least one".to_owned(),
            ));
        }
        if self.load_timeout.is_zero() {
            return Err(PortError::InvalidConfiguration(
                "the STT load timeout must be positive".to_owned(),
            ));
        }
        if self.inference_timeout.is_zero() {
            return Err(PortError::InvalidConfiguration(
                "the STT inference timeout must be positive".to_owned(),
            ));
        }
        if self.max_utterance_samples == 0 {
            return Err(PortError::InvalidConfiguration(
                "the STT utterance bound must be at least one sample".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Exact identity of one loaded STT owner: model digest plus backend/device.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SttModelKey {
    pub artifact_id: String,
    pub artifact_sha256: String,
    pub selection: BackendSelection,
}

/// Loads a verified artifact into an engine on the selected backend. Tests
/// inject deterministic fake engines instead of loading real GGUFs.
pub trait SttEngineLoader: Send + Sync {
    fn load(
        &self,
        path: &Path,
        selection: &BackendSelection,
        max_samples: usize,
    ) -> Result<Engine, PortError>;
}

/// Production loader backed by transcribe.cpp.
#[derive(Clone, Copy, Debug, Default)]
pub struct GgufEngineLoader;

impl SttEngineLoader for GgufEngineLoader {
    fn load(
        &self,
        path: &Path,
        selection: &BackendSelection,
        max_samples: usize,
    ) -> Result<Engine, PortError> {
        Ok(Box::new(GgufModel::load(
            path,
            selection.clone(),
            max_samples,
        )?))
    }
}

pub struct SttRuntimes {
    models_dir: PathBuf,
    loader: Arc<dyn SttEngineLoader>,
    config: SttRuntimeConfig,
    inner: Mutex<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    stopped: bool,
    entries: HashMap<SttModelKey, Arc<KeyEntry>>,
}

struct KeyEntry {
    state: Mutex<EntryState>,
    changed: Condvar,
}

enum EntryState {
    Loading {
        cancel: Arc<AtomicBool>,
        estimate: u64,
    },
    Ready {
        owner: Arc<KeyOwner>,
        estimate: u64,
    },
    Failed {
        error: PortError,
    },
}

impl KeyEntry {
    fn loading(estimate: u64) -> Self {
        Self {
            state: Mutex::new(EntryState::Loading {
                cancel: Arc::new(AtomicBool::new(false)),
                estimate,
            }),
            changed: Condvar::new(),
        }
    }
}

struct SttEngineState {
    engine: Engine,
    poisoned: bool,
}

struct KeyOwner {
    key: SttModelKey,
    owner: Mutex<Option<SingleOwner<SttEngineState>>>,
}

impl KeyOwner {
    fn new(key: SttModelKey, owner: SingleOwner<SttEngineState>) -> Self {
        Self {
            key,
            owner: Mutex::new(Some(owner)),
        }
    }

    fn submit<R, F>(&self, operation: F) -> Result<Job<R>, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut SttEngineState, &OwnerCancelToken) -> R + Send + 'static,
    {
        let owner = lock(&self.owner);
        match owner.as_ref() {
            Some(owner) => owner.submit(operation),
            None => Err(SubmitError::Stopped),
        }
    }

    fn shutdown(&self, timeout: Duration) {
        let owner = lock(&self.owner).take();
        if let Some(mut owner) = owner {
            owner.shutdown(timeout);
        }
    }
}

/// Cloneable handle to one key's loaded runtime owner.
#[derive(Clone)]
pub struct SttHandle {
    owner: Arc<KeyOwner>,
    timeout: Duration,
    max_samples: usize,
}

impl fmt::Debug for SttHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SttHandle")
            .field("key", &self.owner.key)
            .finish_non_exhaustive()
    }
}

impl SttHandle {
    pub fn key(&self) -> &SttModelKey {
        &self.owner.key
    }

    pub fn transcribe(
        &self,
        utterance_id: UtteranceId,
        samples: &[f32],
        language: Option<&str>,
        cancelled: &crate::ports::CancellationToken,
    ) -> Result<SttResult, PortError> {
        validate_samples(samples, self.max_samples)?;
        cancelled.check()?;
        if language.is_some_and(|lang| lang.len() > 64 || lang.chars().any(char::is_control)) {
            return Err(PortError::InvalidConfiguration(
                "source language must be a short BCP-47 tag".to_owned(),
            ));
        }
        let native = CancelToken::new();
        let job = self.submit(
            samples.to_vec(),
            language.map(str::to_owned),
            native.clone(),
        )?;
        self.wait_for_job(utterance_id, job, &native, cancelled)
    }

    fn submit(
        &self,
        samples: Vec<f32>,
        language: Option<String>,
        native: CancelToken,
    ) -> Result<Job<Result<String, PortError>>, PortError> {
        self.owner
            .submit(move |state, job_token| {
                if job_token.is_cancelled() {
                    return Err(PortError::Cancelled);
                }
                if state.poisoned {
                    return Err(PortError::Backend(
                        "STT engine is poisoned by a panicked task".to_owned(),
                    ));
                }
                let result = catch_unwind(AssertUnwindSafe(|| {
                    state
                        .engine
                        .transcribe(&samples, language.as_deref(), &native)
                }));
                match result {
                    Ok(result) => result,
                    Err(payload) => {
                        state.poisoned = true;
                        resume_unwind(payload);
                    }
                }
            })
            .map_err(|error| match error {
                SubmitError::QueueFull => {
                    PortError::Unavailable("STT runtime queue is full (backpressure)".to_owned())
                }
                SubmitError::Stopped => {
                    PortError::Unavailable("STT runtime has stopped".to_owned())
                }
                SubmitError::Reentrant => PortError::Backend(
                    "STT runtime cannot transcribe from its own worker".to_owned(),
                ),
            })
    }

    fn wait_for_job(
        &self,
        utterance_id: UtteranceId,
        job: Job<Result<String, PortError>>,
        native: &CancelToken,
        cancelled: &crate::ports::CancellationToken,
    ) -> Result<SttResult, PortError> {
        let deadline = Instant::now().checked_add(self.timeout);
        loop {
            if job.is_finished() {
                return match job.wait(Duration::ZERO) {
                    JobOutcome::Completed(Ok(text)) => {
                        // A result that finished concurrently with cancellation
                        // is stale and must never be published as valid text.
                        cancelled.check()?;
                        Ok(SttResult { utterance_id, text })
                    }
                    JobOutcome::Completed(Err(error)) => Err(error),
                    JobOutcome::Cancelled => Err(PortError::Cancelled),
                    JobOutcome::Panicked(message) => Err(PortError::Backend(format!(
                        "STT engine panicked: {message}"
                    ))),
                    JobOutcome::TimedOut => {
                        Err(PortError::Timeout("STT inference timed out".to_owned()))
                    }
                };
            }
            if cancelled.is_cancelled() || job.is_cancelled() {
                native.cancel();
                job.cancel();
                return Err(PortError::Cancelled);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                native.cancel();
                job.cancel();
                return Err(PortError::Timeout("STT inference timed out".to_owned()));
            }
            thread::sleep(CANCEL_POLL_INTERVAL);
        }
    }
}

enum AcquireNext {
    Wait(Arc<KeyEntry>),
    Load(Arc<KeyEntry>),
}

enum ExistingEntry {
    Ready(Arc<KeyOwner>),
    Wait,
    Retry,
}

impl SttRuntimes {
    pub fn new(
        models_dir: impl Into<PathBuf>,
        loader: Arc<dyn SttEngineLoader>,
        config: SttRuntimeConfig,
    ) -> Result<Self, PortError> {
        config.validate()?;
        Ok(Self {
            models_dir: models_dir.into(),
            loader,
            config,
            inner: Mutex::new(RegistryInner::default()),
        })
    }

    pub fn config(&self) -> &SttRuntimeConfig {
        &self.config
    }

    pub fn acquire(
        &self,
        key: &SttModelKey,
        spec: &ModelArtifactSpec,
    ) -> Result<SttHandle, PortError> {
        if spec.role != ModelRole::SpeechToText {
            return Err(PortError::InvalidConfiguration(
                "the model artifact is not configured for speech-to-text".to_owned(),
            ));
        }
        spec.validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        let next = {
            let mut inner = lock(&self.inner);
            if inner.stopped {
                return Err(PortError::Unavailable("STT runtime has stopped".to_owned()));
            }
            let existing = inner.entries.get(key).map(Arc::clone);
            if let Some(entry) = existing {
                let existing = {
                    let state = lock(&entry.state);
                    match &*state {
                        EntryState::Ready { owner, .. } => ExistingEntry::Ready(Arc::clone(owner)),
                        EntryState::Loading { .. } => ExistingEntry::Wait,
                        EntryState::Failed { .. } => ExistingEntry::Retry,
                    }
                };
                match existing {
                    ExistingEntry::Ready(owner) => return Ok(self.handle(&owner)),
                    ExistingEntry::Wait => AcquireNext::Wait(entry),
                    ExistingEntry::Retry => {
                        self.check_admission(&inner, spec.byte_size)?;
                        let mut state = lock(&entry.state);
                        debug_assert!(matches!(*state, EntryState::Failed { .. }));
                        *state = EntryState::Loading {
                            cancel: Arc::new(AtomicBool::new(false)),
                            estimate: spec.byte_size,
                        };
                        drop(state);
                        AcquireNext::Load(entry)
                    }
                }
            } else {
                self.check_admission(&inner, spec.byte_size)?;
                let entry = Arc::new(KeyEntry::loading(spec.byte_size));
                inner.entries.insert(key.clone(), Arc::clone(&entry));
                AcquireNext::Load(entry)
            }
        };
        match next {
            AcquireNext::Wait(entry) => self.wait_for_load(&entry),
            AcquireNext::Load(entry) => self.load_entry(key, spec, &entry),
        }
    }

    pub fn shutdown(&self, timeout: Duration) {
        let entries: Vec<Arc<KeyEntry>> = {
            let mut inner = lock(&self.inner);
            inner.stopped = true;
            inner.entries.drain().map(|(_, entry)| entry).collect()
        };
        let deadline = Instant::now().checked_add(timeout);
        for entry in entries {
            let state = lock(&entry.state);
            match &*state {
                EntryState::Loading { cancel, .. } => {
                    cancel.store(true, Ordering::Release);
                }
                EntryState::Ready { owner, .. } => {
                    let owner = Arc::clone(owner);
                    drop(state);
                    let remaining = deadline.map_or(Duration::ZERO, |deadline| {
                        deadline.saturating_duration_since(Instant::now())
                    });
                    owner.shutdown(remaining);
                }
                EntryState::Failed { .. } => {}
            }
        }
    }

    fn check_admission(&self, inner: &RegistryInner, bytes: u64) -> Result<(), PortError> {
        let mut runtimes = 0_usize;
        let mut in_use = 0_u64;
        for entry in inner.entries.values() {
            let state = lock(&entry.state);
            match &*state {
                EntryState::Loading { estimate, .. } | EntryState::Ready { estimate, .. } => {
                    runtimes += 1;
                    in_use = in_use.saturating_add(*estimate);
                }
                EntryState::Failed { .. } => {}
            }
        }
        if runtimes >= self.config.max_runtimes {
            return Err(PortError::Unavailable(format!(
                "the STT runtime cap of {} is already admitted",
                self.config.max_runtimes
            )));
        }
        if in_use.saturating_add(bytes) > self.config.max_memory_bytes {
            return Err(PortError::Unavailable(format!(
                "admitting a {bytes}-byte STT artifact would exceed the {}-byte memory cap ({in_use} bytes already admitted)",
                self.config.max_memory_bytes
            )));
        }
        Ok(())
    }

    fn load_entry(
        &self,
        key: &SttModelKey,
        spec: &ModelArtifactSpec,
        entry: &Arc<KeyEntry>,
    ) -> Result<SttHandle, PortError> {
        let cancel = match &*lock(&entry.state) {
            EntryState::Loading { cancel, .. } => Arc::clone(cancel),
            _ => {
                return Err(PortError::Backend(
                    "STT loading state was lost before the load started".to_owned(),
                ));
            }
        };
        let path = self.models_dir.join(&spec.local_filename);
        let loaded = catch_unwind(AssertUnwindSafe(|| {
            let is_cancelled = || cancel.load(Ordering::Acquire);
            verify_file(&path, spec, &is_cancelled).map_err(|error| match error {
                crate::adapters::verify::VerifyError::Cancelled => PortError::Cancelled,
                crate::adapters::verify::VerifyError::Io(error)
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    PortError::Unavailable(
                        "the STT model artifact is not prepared; prepare it explicitly before starting"
                            .to_owned(),
                    )
                }
                other => PortError::Backend(other.to_string()),
            })?;
            if cancel.load(Ordering::Acquire) {
                return Err(PortError::Cancelled);
            }
            self.loader
                .load(&path, &key.selection, self.config.max_utterance_samples)
        }));
        let result = match loaded {
            Ok(Ok(engine)) => {
                let state = SttEngineState {
                    engine,
                    poisoned: false,
                };
                SingleOwner::start(state, self.config.queue_capacity)
                    .map(|owner| Arc::new(KeyOwner::new(key.clone(), owner)))
                    .map_err(|error| {
                        PortError::Backend(format!("could not start the STT owner: {error}"))
                    })
            }
            Ok(Err(error)) => Err(error),
            Err(payload) => Err(PortError::Backend(format!(
                "STT engine loader panicked: {}",
                panic_message(payload.as_ref())
            ))),
        };
        let mut state = lock(&entry.state);
        if cancel.load(Ordering::Acquire) {
            let error = PortError::Cancelled;
            *state = EntryState::Failed {
                error: error.clone(),
            };
            entry.changed.notify_all();
            return Err(error);
        }
        match result {
            Ok(owner) => {
                *state = EntryState::Ready {
                    owner: Arc::clone(&owner),
                    estimate: spec.byte_size,
                };
                entry.changed.notify_all();
                Ok(self.handle(&owner))
            }
            Err(error) => {
                *state = EntryState::Failed {
                    error: error.clone(),
                };
                entry.changed.notify_all();
                Err(error)
            }
        }
    }

    fn wait_for_load(&self, entry: &Arc<KeyEntry>) -> Result<SttHandle, PortError> {
        let deadline = Instant::now().checked_add(self.config.load_timeout);
        let mut state = lock(&entry.state);
        loop {
            match &*state {
                EntryState::Ready { owner, .. } => return Ok(self.handle(owner)),
                EntryState::Failed { error } => return Err(error.clone()),
                EntryState::Loading { .. } => {
                    let slice = match deadline {
                        Some(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                return Err(PortError::Timeout(
                                    "timed out waiting for the STT model load".to_owned(),
                                ));
                            }
                            (deadline - now).min(MAX_WAIT_SLICE)
                        }
                        None => MAX_WAIT_SLICE,
                    };
                    let (guard, _) = entry
                        .changed
                        .wait_timeout(state, slice)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = guard;
                }
            }
        }
    }

    fn handle(&self, owner: &Arc<KeyOwner>) -> SttHandle {
        SttHandle {
            owner: Arc::clone(owner),
            timeout: self.config.inference_timeout,
            max_samples: self.config.max_utterance_samples,
        }
    }
}

impl Drop for SttRuntimes {
    fn drop(&mut self) {
        self.shutdown(Duration::from_millis(100));
    }
}
