//! Shared ASR runtime: one bounded owner per model key, admitted explicitly.
//!
//! The composition root builds one [`AsrRuntimes`] and hands cloneable
//! [`AsrHandle`]s to the self and peer pipelines. The runtime owns the
//! model-key contract from `docs/architecture.md`:
//!
//! - **Equal keys share one owner.** A `ModelKey { artifact, backend, device }`
//!   maps to at most one loaded engine. Concurrent acquirers of the same key
//!   never duplicate the load: the first acquirer loads while the others wait
//!   on the key's condition variable, and every load exit — success, failure,
//!   or a panicking loader — wakes them. A failed key stays failed until the
//!   next acquire retries it; a failed load releases its admission footprint.
//! - **Different keys are admitted, not assumed.** A new key gets its own
//!   owner only after passing admission: at most [`DEFAULT_MAX_RUNTIMES`]
//!   owners and [`DEFAULT_MAX_MEMORY_BYTES`] of estimated memory (the verified
//!   artifact's byte count) by default. Admission is checked and the key
//!   transitioned to loading under one registry lock, so two keys cannot race
//!   past the cap.
//! - **Verification precedes loading.** The runtime verifies the artifact
//!   (size + SHA-256 through [`verify_file`]) before the injected engine
//!   loader runs, so a [`GgufModel`] is never loaded from unverified bytes.
//! - **One bounded owner per key.** Each loaded engine lives in a
//!   [`SingleOwner`] with a bounded queue and ordered inference; the cloneable
//!   [`AsrHandle`] implements [`SpeechTranscriber`], so both pipelines use the
//!   shared runtime unchanged.
//! - **No lock around slow work.** Verification, the native load, and
//!   inference never run under the registry or entry lock, and translation
//!   calls stay in the pipelines outside this module entirely.
//!
//! Cancellation and failure mapping:
//!
//! - Utterance audio is bounded ([`DEFAULT_MAX_UTTERANCE_SAMPLES`], the 30 s
//!   ASR decode window); empty or oversized audio is rejected before queueing.
//! - Caller cancellation propagates into the native cancel token and into
//!   queued jobs; queue-full, cancelled, timed-out, panicked, and stopped
//!   outcomes map to distinct error messages. A cancelled queued job never
//!   runs; its outcome resolves when the owner reaches it in the queue, so
//!   the caller's wait stays bounded by the inference timeout even behind a
//!   job that cannot be interrupted.
//! - A panicking engine task is contained by [`SingleOwner`]: the worker
//!   survives and keeps serving. The panicking task may have half-mutated the
//!   native session ([`SingleOwner`] documents the owned value as suspect),
//!   so the engine is **poisoned**: every later job on that owner fails fast
//!   with a poisoned error instead of silently reusing a suspect session.
//!   There is deliberately **no automatic reload machinery**; recovery from a
//!   poisoned or broken engine is an explicit process restart or future
//!   reload work, never a hidden reload. A load that fails (or panics) before
//!   an owner exists is different: that key simply retries on the next
//!   acquire.
//! - [`AsrRuntimes::shutdown`] cancels in-flight work: loading keys are
//!   signalled (verification aborts, a finished load is discarded), queued
//!   jobs resolve as cancelled, and a running job is asked to stop through
//!   its token. A job stuck in a native call is detached rather than joined
//!   forever, preserving [`SingleOwner`]'s existing detach semantics.

use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use transcribe_cpp::CancelToken;

use crate::artifact::{ArtifactSpec, verify_file};
use crate::domain::ModelKey;
use crate::model_catalog::{ModelRole, resolve_artifact};
use crate::model_import::SharedCatalog;
use crate::resample::TARGET_SAMPLE_RATE;
use crate::runtime::{CancelToken as OwnerCancelToken, Job, JobOutcome, SingleOwner, SubmitError};
use crate::self_pipeline::SpeechTranscriber;
use crate::transcribe::{BackendSelection, GgufModel, TranscriptionReport};

/// Default cap on simultaneously admitted runtime owners.
pub const DEFAULT_MAX_RUNTIMES: usize = 2;
/// Default cap on admitted memory, estimated by verified artifact bytes.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default bound on jobs waiting behind the one running on a key's owner:
/// one, Hex's command-capacity-one invariant (`docs/architecture.md`). Each
/// pipeline is synchronous and has at most one outstanding job, so a shared
/// self+peer owner needs exactly one running plus one waiting slot; a full
/// queue is explicit backpressure, not growing caption latency.
pub const DEFAULT_QUEUE_CAPACITY: usize = 1;
/// Default bound on waiting for another acquirer's in-flight load.
pub const DEFAULT_LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Default bound on one utterance's queued-plus-running inference.
pub const DEFAULT_INFERENCE_TIMEOUT: Duration = Duration::from_secs(300);
/// Default cap on one utterance's audio: 30 s at 16 kHz, the ASR decode
/// window (the same bound the peer pipeline applies to utterance assembly).
pub const DEFAULT_MAX_UTTERANCE_SAMPLES: usize = 30 * TARGET_SAMPLE_RATE as usize;

/// Longest single condvar sleep; the wait loop re-checks the deadline after
/// each slice so even an absurd timeout never overflows platform timers.
const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);

/// How often a waiting handle re-checks caller cancellation, owner shutdown,
/// and its deadline while a job runs.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// The loaded engine behind one runtime owner.
pub type Engine = Box<dyn SpeechTranscriber + Send>;

/// Admission, queue, and timeout policy for an [`AsrRuntimes`] registry.
#[derive(Clone, Debug)]
pub struct AsrRuntimeConfig {
    /// Maximum simultaneously admitted owners (loading or ready).
    pub max_runtimes: usize,
    /// Maximum admitted memory, estimated by each key's verified artifact
    /// bytes (a GGUF's resident footprint is dominated by its weights).
    pub max_memory_bytes: u64,
    /// Jobs that may wait behind the one running on a key's owner.
    pub queue_capacity: usize,
    /// How long an acquirer waits for another acquirer's in-flight load.
    pub load_timeout: Duration,
    /// How long one utterance may wait in the queue plus run.
    pub inference_timeout: Duration,
    /// Maximum samples in one utterance (16 kHz mono).
    pub max_utterance_samples: usize,
}

impl Default for AsrRuntimeConfig {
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

impl AsrRuntimeConfig {
    fn validate(&self) -> Result<(), String> {
        if self.max_runtimes == 0 {
            return Err("the ASR runtime cap must admit at least one runtime".into());
        }
        if self.max_memory_bytes == 0 {
            return Err("the ASR memory cap must admit at least one artifact".into());
        }
        if self.queue_capacity == 0 {
            return Err("the ASR command queue capacity must be at least one".into());
        }
        if self.load_timeout.is_zero() {
            return Err("the ASR load timeout must be positive".into());
        }
        if self.inference_timeout.is_zero() {
            return Err("the ASR inference timeout must be positive".into());
        }
        if self.max_utterance_samples == 0 {
            return Err("the ASR utterance bound must be at least one sample".into());
        }
        Ok(())
    }
}

/// One catalog artifact resolved for loading: the on-disk file and its
/// expected identity. The runtime verifies `spec` before loading `path`.
#[derive(Clone, Debug)]
pub struct AsrArtifact {
    pub path: PathBuf,
    pub spec: ArtifactSpec,
}

/// Resolves a `ModelKey`'s artifact id to its on-disk file and expected
/// identity. Implemented by the composition root's catalog adapter; tests
/// inject fakes.
pub trait AsrArtifactCatalog: Send + Sync {
    fn resolve(&self, artifact: &str) -> Result<AsrArtifact, String>;
}

/// Loads one verified artifact into an engine on the selected backend. The
/// runtime always verifies the artifact before calling this, so an
/// implementation never sees unverified bytes. Tests inject fake engines
/// instead of loading real models.
pub trait AsrEngineLoader: Send + Sync {
    fn load(&self, path: &Path, backend: &BackendSelection) -> Result<Engine, String>;
}

/// The production catalog adapter: artifact ids are built-in
/// [`ModelDefinition`](crate::model_catalog::ModelDefinition) ids or imported [`crate::model_import::ImportedModel`] ids in the injected
/// shared catalog, and files live under the portable `var/models` tree.
pub struct CatalogArtifacts {
    models_dir: PathBuf,
    catalog: Option<SharedCatalog>,
}

impl CatalogArtifacts {
    pub fn new(models_dir: impl Into<PathBuf>) -> Self {
        Self {
            models_dir: models_dir.into(),
            catalog: None,
        }
    }

    /// Built-ins plus the shared imported-model catalog owned by the root.
    pub fn with_catalog(models_dir: impl Into<PathBuf>, catalog: SharedCatalog) -> Self {
        Self {
            models_dir: models_dir.into(),
            catalog: Some(catalog),
        }
    }
}

impl AsrArtifactCatalog for CatalogArtifacts {
    fn resolve(&self, artifact: &str) -> Result<AsrArtifact, String> {
        let (path, spec) = resolve_artifact(
            self.catalog.as_deref(),
            &self.models_dir,
            artifact,
            ModelRole::Asr,
        )
        .map_err(|error| format!("unknown ASR model artifact: {error}"))?;
        Ok(AsrArtifact { path, spec })
    }
}

/// The production engine loader: verified GGUF artifacts load through
/// [`GgufModel`] on the strict CPU/Vulkan contract.
#[derive(Clone, Copy, Debug, Default)]
pub struct GgufEngineLoader;

impl AsrEngineLoader for GgufEngineLoader {
    fn load(&self, path: &Path, backend: &BackendSelection) -> Result<Engine, String> {
        Ok(Box::new(GgufModel::load(path, backend.clone())?))
    }
}

/// Why a key could not be acquired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AcquireError {
    /// The registry was shut down.
    Stopped,
    /// The key's backend string is not `cpu` or `vulkan`.
    UnsupportedBackend(String),
    /// The artifact id is not in the catalog.
    ArtifactUnavailable(String),
    /// The runtime cap already admits `max` owners.
    TooManyRuntimes { max: usize },
    /// Admitting this artifact would exceed the memory cap.
    MemoryLimit {
        requested: u64,
        in_use: u64,
        limit: u64,
    },
    /// Verification or the engine load failed (or the loader panicked).
    LoadFailed(String),
    /// Another acquirer's load did not finish within the load timeout.
    LoadTimedOut,
}

impl fmt::Display for AcquireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => write!(formatter, "the ASR runtime has stopped"),
            Self::UnsupportedBackend(backend) => {
                write!(formatter, "unsupported ASR backend: {backend}")
            }
            Self::ArtifactUnavailable(error) => write!(formatter, "{error}"),
            Self::TooManyRuntimes { max } => {
                write!(
                    formatter,
                    "the ASR runtime cap of {max} is already admitted"
                )
            }
            Self::MemoryLimit {
                requested,
                in_use,
                limit,
            } => write!(
                formatter,
                "admitting a {requested}-byte ASR artifact would exceed the {limit}-byte memory cap ({in_use} bytes already admitted)"
            ),
            Self::LoadFailed(error) => write!(formatter, "{error}"),
            Self::LoadTimedOut => write!(formatter, "timed out waiting for the ASR model load"),
        }
    }
}

impl std::error::Error for AcquireError {}

/// The shared ASR runtime registry. One per process, built in the
/// composition root and shared (for example through `Arc`) by every channel
/// that transcribes.
pub struct AsrRuntimes {
    catalog: Arc<dyn AsrArtifactCatalog>,
    loader: Arc<dyn AsrEngineLoader>,
    config: AsrRuntimeConfig,
    inner: Mutex<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    stopped: bool,
    entries: HashMap<ModelKey, Arc<KeyEntry>>,
}

/// One key's load/owner state. The condvar is signalled on every transition
/// out of `Loading`, so waiters can never sleep through a failure or panic.
struct KeyEntry {
    state: Mutex<EntryState>,
    changed: Condvar,
}

enum EntryState {
    /// A load is in flight on the acquiring thread. `cancel` is set by
    /// shutdown: verification observes it, and the loader discards a finished
    /// engine instead of installing it. `estimate` is the admission footprint
    /// (verified artifact bytes).
    Loading {
        cancel: Arc<AtomicBool>,
        estimate: u64,
    },
    Ready {
        owner: Arc<KeyOwner>,
        estimate: u64,
    },
    /// The last load failed; the next acquire retries. A failed entry holds
    /// no admission footprint.
    Failed {
        error: String,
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

/// The loaded engine plus its poison state. A task that panicked may have
/// half-mutated the native session ([`SingleOwner`] documents the owned value
/// as suspect), so after a panic the engine is never used again: later jobs
/// fail fast instead of silently reusing it. There is deliberately no reload;
/// recovery is an explicit process restart or future reload work.
struct AsrEngine {
    transcriber: Engine,
    poisoned: bool,
}

/// One loaded engine and its [`SingleOwner`]. Shutdown takes the owner out of
/// the mutex so later submits fail fast as stopped while the (bounded) owner
/// shutdown runs without holding the lock.
struct KeyOwner {
    key: ModelKey,
    owner: Mutex<Option<SingleOwner<AsrEngine>>>,
}

impl KeyOwner {
    fn new(key: ModelKey, owner: SingleOwner<AsrEngine>) -> Self {
        Self {
            key,
            owner: Mutex::new(Some(owner)),
        }
    }

    fn submit<R, F>(&self, operation: F) -> Result<Job<R>, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut AsrEngine, &OwnerCancelToken) -> R + Send + 'static,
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
            // Cancels queued jobs, signals the running job through its token,
            // and detaches a job stuck in a native call rather than joining
            // it forever — SingleOwner's existing semantics.
            owner.shutdown(timeout);
        }
    }
}

/// A cloneable handle to one key's runtime owner. Clones share the owner;
/// the handle implements [`SpeechTranscriber`], so the self and peer
/// pipelines use the shared runtime unchanged.
#[derive(Clone)]
pub struct AsrHandle {
    owner: Arc<KeyOwner>,
    timeout: Duration,
    max_samples: usize,
}

impl fmt::Debug for AsrHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsrHandle")
            .field("key", &self.owner.key)
            .finish_non_exhaustive()
    }
}

impl AsrHandle {
    /// The model key this handle's owner serves.
    pub fn key(&self) -> &ModelKey {
        &self.owner.key
    }

    /// Queue one utterance without waiting. This is the non-blocking core of
    /// [`SpeechTranscriber::transcribe`]; the blocking method adds caller
    /// cancellation, timeout, and outcome mapping on top.
    fn submit(
        &self,
        samples: Vec<f32>,
        language: String,
        native: CancelToken,
    ) -> Result<Job<Result<TranscriptionReport, String>>, String> {
        self.owner
            .submit(move |engine, job_token| {
                if job_token.is_cancelled() {
                    return Err("ASR inference was cancelled".to_string());
                }
                if engine.poisoned {
                    return Err("ASR engine is poisoned by a panicked task".to_string());
                }
                // A panicking task may have half-mutated the native session,
                // so mark the engine poisoned before the panic propagates to
                // SingleOwner (which still reports it as Panicked); later
                // jobs fail fast instead of reusing a suspect session.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    engine.transcriber.transcribe(&samples, &language, &native)
                }));
                match result {
                    Ok(result) => result,
                    Err(payload) => {
                        engine.poisoned = true;
                        resume_unwind(payload);
                    }
                }
            })
            .map_err(|error| match error {
                SubmitError::QueueFull => "ASR runtime queue is full".to_string(),
                SubmitError::Stopped => "ASR runtime has stopped".to_string(),
                SubmitError::Reentrant => {
                    "ASR runtime cannot transcribe from its own worker".to_string()
                }
            })
    }

    /// Wait for one submitted job, bridging cancellation: caller cancellation
    /// and owner shutdown cancel the native token (so a running inference
    /// aborts cooperatively) and the job (so a queued one never runs).
    fn wait_for_job(
        &self,
        job: Job<Result<TranscriptionReport, String>>,
        native: &CancelToken,
        cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String> {
        let deadline = Instant::now().checked_add(self.timeout);
        let mut cancel_sent = false;
        loop {
            if job.is_finished() {
                return match job.wait(Duration::ZERO) {
                    JobOutcome::Completed(result) => result,
                    JobOutcome::Cancelled => Err("ASR inference was cancelled".to_string()),
                    JobOutcome::Panicked(message) => Err(format!("ASR engine panicked: {message}")),
                    // `is_finished` was true, so an outcome is stored; a zero
                    // wait reports it rather than timing out.
                    JobOutcome::TimedOut => Err("ASR inference timed out".to_string()),
                };
            }
            if !cancel_sent && (cancelled.is_cancelled() || job.is_cancelled()) {
                native.cancel();
                job.cancel();
                cancel_sent = true;
            }
            let expired = deadline.is_some_and(|deadline| Instant::now() >= deadline);
            if expired {
                native.cancel();
                job.cancel();
                return Err("ASR inference timed out".to_string());
            }
            thread::sleep(CANCEL_POLL_INTERVAL);
        }
    }
}

impl SpeechTranscriber for AsrHandle {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: &str,
        cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String> {
        if samples.is_empty() {
            return Err("cannot transcribe empty audio".into());
        }
        if samples.len() > self.max_samples {
            return Err(format!(
                "utterance audio of {} samples exceeds the {}-sample ASR bound",
                samples.len(),
                self.max_samples
            ));
        }
        if cancelled.is_cancelled() {
            return Err("ASR inference was cancelled".into());
        }
        let native = CancelToken::new();
        let job = self.submit(samples.to_vec(), language.to_owned(), native.clone())?;
        self.wait_for_job(job, &native, cancelled)
    }
}

impl AsrRuntimes {
    /// Build the registry over an artifact catalog and an engine loader.
    pub fn new(
        catalog: Arc<dyn AsrArtifactCatalog>,
        loader: Arc<dyn AsrEngineLoader>,
        config: AsrRuntimeConfig,
    ) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            catalog,
            loader,
            config,
            inner: Mutex::new(RegistryInner::default()),
        })
    }

    /// Acquire the runtime owner for one model key, loading and verifying the
    /// artifact on first use. Equal keys share one owner; a different key is
    /// admitted only within the configured caps.
    pub fn acquire(&self, key: &ModelKey) -> Result<AsrHandle, AcquireError> {
        let backend = backend_selection(key).map_err(AcquireError::UnsupportedBackend)?;
        let artifact = self
            .catalog
            .resolve(&key.artifact)
            .map_err(AcquireError::ArtifactUnavailable)?;
        enum Next {
            Wait(Arc<KeyEntry>),
            Load(Arc<KeyEntry>),
        }
        let next = {
            let mut inner = lock(&self.inner);
            if inner.stopped {
                return Err(AcquireError::Stopped);
            }
            let existing = inner.entries.get(key).map(Arc::clone);
            match existing {
                Some(entry) => {
                    enum Existing {
                        Ready(Arc<KeyOwner>),
                        Wait,
                        Retry,
                    }
                    let existing = {
                        let state = lock(&entry.state);
                        match &*state {
                            EntryState::Ready { owner, .. } => Existing::Ready(Arc::clone(owner)),
                            EntryState::Loading { .. } => Existing::Wait,
                            EntryState::Failed { .. } => Existing::Retry,
                        }
                    };
                    match existing {
                        Existing::Ready(owner) => return Ok(self.handle(&owner)),
                        Existing::Wait => Next::Wait(entry),
                        Existing::Retry => {
                            // A failed entry holds no admission footprint.
                            // Its state lock is released while admission
                            // re-locks every entry; the registry lock is still
                            // held, so no other acquirer can race this retry,
                            // and a failed entry has no running loader that
                            // could change it.
                            self.check_admission(&inner, &artifact.spec)?;
                            let mut state = lock(&entry.state);
                            debug_assert!(matches!(*state, EntryState::Failed { .. }));
                            *state = EntryState::Loading {
                                cancel: Arc::new(AtomicBool::new(false)),
                                estimate: artifact.spec.bytes,
                            };
                            drop(state);
                            Next::Load(entry)
                        }
                    }
                }
                None => {
                    self.check_admission(&inner, &artifact.spec)?;
                    let entry = Arc::new(KeyEntry::loading(artifact.spec.bytes));
                    inner.entries.insert(key.clone(), Arc::clone(&entry));
                    Next::Load(entry)
                }
            }
        };
        match next {
            Next::Wait(entry) => self.wait_for_load(&entry),
            Next::Load(entry) => self.load_entry(key, &backend, &artifact, &entry),
        }
    }

    /// Cancel in-flight work and stop every owner. Loading keys are
    /// signalled (verification aborts; a finished load is discarded rather
    /// than installed); ready owners cancel queued jobs, signal the running
    /// job, and detach a job stuck in a native call. The total wait across
    /// all owners is bounded by `timeout`; this call never blocks forever.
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
                    // Set under the entry lock: the loader checks the flag
                    // under the same lock before installing a ready owner,
                    // so a load can never publish after shutdown passed it.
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

    /// Admission check for one new or retried key. Runs under the registry
    /// lock so the check and the transition to loading are atomic.
    fn check_admission(
        &self,
        inner: &RegistryInner,
        spec: &ArtifactSpec,
    ) -> Result<(), AcquireError> {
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
            return Err(AcquireError::TooManyRuntimes {
                max: self.config.max_runtimes,
            });
        }
        if in_use.saturating_add(spec.bytes) > self.config.max_memory_bytes {
            return Err(AcquireError::MemoryLimit {
                requested: spec.bytes,
                in_use,
                limit: self.config.max_memory_bytes,
            });
        }
        Ok(())
    }

    /// Verify and load the artifact on the acquiring thread, with no registry
    /// or entry lock held. Every exit publishes a terminal state and wakes
    /// waiters; a panicking loader is contained and reported as a load
    /// failure rather than unwinding into the caller or hanging waiters.
    fn load_entry(
        &self,
        key: &ModelKey,
        backend: &BackendSelection,
        artifact: &AsrArtifact,
        entry: &Arc<KeyEntry>,
    ) -> Result<AsrHandle, AcquireError> {
        let cancel = match &*lock(&entry.state) {
            EntryState::Loading { cancel, .. } => Arc::clone(cancel),
            _ => {
                return Err(AcquireError::LoadFailed(
                    "ASR loading state was lost before the load started".into(),
                ));
            }
        };
        let loaded = catch_unwind(AssertUnwindSafe(|| {
            verify_file(&artifact.path, &artifact.spec, &cancel)
                .map_err(|error| error.to_string())?;
            if cancel.load(Ordering::Acquire) {
                return Err("ASR model load was cancelled".to_string());
            }
            self.loader.load(&artifact.path, backend)
        }));
        let result = match loaded {
            Ok(Ok(engine)) => {
                let engine = AsrEngine {
                    transcriber: engine,
                    poisoned: false,
                };
                SingleOwner::start(engine, self.config.queue_capacity)
                    .map(|owner| Arc::new(KeyOwner::new(key.clone(), owner)))
                    .map_err(|error| format!("could not start the ASR owner: {error}"))
            }
            Ok(Err(error)) => Err(error),
            Err(payload) => Err(format!(
                "ASR engine loader panicked: {}",
                panic_message(payload)
            )),
        };
        let mut state = lock(&entry.state);
        if cancel.load(Ordering::Acquire) {
            // Shutdown won the race with the load: discard the engine (its
            // owner is dropped, never installed) and report the stop.
            let error = "the ASR runtime stopped while the model was loading".to_string();
            *state = EntryState::Failed {
                error: error.clone(),
            };
            entry.changed.notify_all();
            return Err(AcquireError::LoadFailed(error));
        }
        match result {
            Ok(owner) => {
                *state = EntryState::Ready {
                    owner: Arc::clone(&owner),
                    estimate: artifact.spec.bytes,
                };
                entry.changed.notify_all();
                Ok(self.handle(&owner))
            }
            Err(error) => {
                *state = EntryState::Failed {
                    error: error.clone(),
                };
                entry.changed.notify_all();
                Err(AcquireError::LoadFailed(error))
            }
        }
    }

    /// Wait for another acquirer's in-flight load, bounded by the load
    /// timeout. Every terminal state wakes the waiter, so a failed or
    /// panicked load can never leave it hanging.
    fn wait_for_load(&self, entry: &Arc<KeyEntry>) -> Result<AsrHandle, AcquireError> {
        let deadline = Instant::now().checked_add(self.config.load_timeout);
        let mut state = lock(&entry.state);
        loop {
            match &*state {
                EntryState::Ready { owner, .. } => return Ok(self.handle(owner)),
                EntryState::Failed { error } => {
                    return Err(AcquireError::LoadFailed(error.clone()));
                }
                EntryState::Loading { .. } => {
                    let slice = match deadline {
                        Some(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                return Err(AcquireError::LoadTimedOut);
                            }
                            (deadline - now).min(MAX_WAIT_SLICE)
                        }
                        // Unrepresentable deadline: keep waiting in bounded slices.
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

    fn handle(&self, owner: &Arc<KeyOwner>) -> AsrHandle {
        AsrHandle {
            owner: Arc::clone(owner),
            timeout: self.config.inference_timeout,
            max_samples: self.config.max_utterance_samples,
        }
    }
}

/// Build the canonical [`ModelKey`] for one artifact on one backend. The
/// artifact id is the catalog id (for example `whisper-large-v3-turbo`), not
/// a path, so every channel resolving the same downloaded file gets an equal
/// key and shares one owner. The device string is the persistent PCI id for
/// Vulkan and empty for automatic selection or CPU; [`backend_selection`]
/// parses the same convention, so `model_key` and `backend_selection` round
/// trip.
pub fn model_key(artifact: impl Into<String>, backend: &BackendSelection) -> ModelKey {
    let (backend_name, device) = match backend {
        BackendSelection::Cpu => ("cpu", String::new()),
        BackendSelection::Vulkan {
            device_id: Some(device_id),
        } => ("vulkan", device_id.clone()),
        BackendSelection::Vulkan { device_id: None } => ("vulkan", String::new()),
    };
    ModelKey {
        artifact: artifact.into(),
        backend: backend_name.into(),
        device,
    }
}

/// Map a key's backend/device strings to the strict backend selection. A CPU
/// key ignores its device string (the key still distinguishes owners); a
/// Vulkan key uses the device string as the persistent PCI id, empty meaning
/// automatic selection.
pub(crate) fn backend_selection(key: &ModelKey) -> Result<BackendSelection, String> {
    match key.backend.as_str() {
        "cpu" => Ok(BackendSelection::Cpu),
        "vulkan" => Ok(BackendSelection::Vulkan {
            device_id: if key.device.is_empty() {
                None
            } else {
                Some(key.device.clone())
            },
        }),
        other => Err(other.to_owned()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "task panicked with a non-string payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    const SAMPLE_RATE: u32 = TARGET_SAMPLE_RATE;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-asr-runtime-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn artifact_file(directory: &TestDirectory, name: &str, contents: &[u8]) -> AsrArtifact {
        let path = directory.path().join(name);
        std::fs::write(&path, contents).unwrap();
        AsrArtifact {
            path,
            spec: ArtifactSpec {
                bytes: contents.len() as u64,
                sha256: format!("{:x}", Sha256::digest(contents)),
            },
        }
    }

    fn test_key(artifact: &str, backend: &str, device: &str) -> ModelKey {
        ModelKey {
            artifact: artifact.into(),
            backend: backend.into(),
            device: device.into(),
        }
    }

    fn test_config() -> AsrRuntimeConfig {
        AsrRuntimeConfig {
            max_runtimes: 2,
            max_memory_bytes: 1 << 20,
            // Room for one running plus two queued jobs so the FIFO test can
            // queue two behind a gated one; production defaults to one.
            queue_capacity: 2,
            load_timeout: Duration::from_secs(5),
            inference_timeout: Duration::from_secs(5),
            max_utterance_samples: DEFAULT_MAX_UTTERANCE_SAMPLES,
        }
    }

    fn report(text: String, samples: usize) -> TranscriptionReport {
        TranscriptionReport {
            text,
            detected_language: Some("en".into()),
            audio_seconds: samples as f64 / f64::from(SAMPLE_RATE),
            decode_seconds: 0.0,
            real_time_factor: 0.0,
        }
    }

    struct FakeCatalog {
        artifacts: Mutex<HashMap<String, AsrArtifact>>,
    }

    impl FakeCatalog {
        fn new(artifacts: Vec<(&str, AsrArtifact)>) -> Self {
            Self {
                artifacts: Mutex::new(
                    artifacts
                        .into_iter()
                        .map(|(id, artifact)| (id.to_owned(), artifact))
                        .collect(),
                ),
            }
        }
    }

    impl AsrArtifactCatalog for FakeCatalog {
        fn resolve(&self, artifact: &str) -> Result<AsrArtifact, String> {
            lock(&self.artifacts)
                .get(artifact)
                .cloned()
                .ok_or_else(|| format!("unknown ASR model artifact: {artifact}"))
        }
    }

    struct FakeLoader {
        calls: Arc<AtomicUsize>,
        make: Box<dyn Fn() -> Result<Engine, String> + Send + Sync>,
    }

    impl FakeLoader {
        fn new(make: impl Fn() -> Result<Engine, String> + Send + Sync + 'static) -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                make: Box::new(make),
            }
        }

        fn echo() -> Self {
            Self::new(|| Ok(Box::new(EchoEngine)))
        }

        fn counter(&self) -> Arc<AtomicUsize> {
            Arc::clone(&self.calls)
        }
    }

    impl AsrEngineLoader for FakeLoader {
        fn load(&self, _path: &Path, _backend: &BackendSelection) -> Result<Engine, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            (self.make)()
        }
    }

    /// Engine that encodes the sample count in the text, like the pipeline
    /// stubs.
    struct EchoEngine;

    impl SpeechTranscriber for EchoEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(report(
                format!("{language}:{}", samples.len()),
                samples.len(),
            ))
        }
    }

    /// Shared gate for deterministic queue tests: the first engine call
    /// signals `started` and blocks until `released`.
    #[derive(Default)]
    struct Gate {
        started: AtomicBool,
        released: AtomicBool,
    }

    impl Gate {
        fn wait_started(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.started.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "the engine did not reach the gate"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait_released(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.released.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "the test never released the engine gate"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
        }
    }

    /// Engine that records the first byte of each utterance in execution
    /// order; the first call passes through the gate.
    struct ProbeEngine {
        order: Arc<Mutex<Vec<u8>>>,
        gate: Option<Arc<Gate>>,
    }

    impl ProbeEngine {
        fn new(order: Arc<Mutex<Vec<u8>>>, gate: Option<Arc<Gate>>) -> Self {
            Self { order, gate }
        }
    }

    impl SpeechTranscriber for ProbeEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            let marker = samples.first().copied().unwrap_or_default() as u8;
            if let Some(gate) = self.gate.take() {
                gate.started.store(true, Ordering::SeqCst);
                gate.wait_released();
            }
            lock(&self.order).push(marker);
            Ok(report(format!("{language}:{marker}"), samples.len()))
        }
    }

    /// Engine whose first call blocks until the native cancel token fires
    /// (proving cancellation reached the native side), then fails; later
    /// calls succeed immediately.
    struct CancelAwareEngine {
        order: Arc<Mutex<Vec<u8>>>,
        first: bool,
    }

    impl CancelAwareEngine {
        fn new(order: Arc<Mutex<Vec<u8>>>) -> Self {
            Self { order, first: true }
        }
    }

    impl SpeechTranscriber for CancelAwareEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            let marker = samples.first().copied().unwrap_or_default() as u8;
            if self.first {
                self.first = false;
                let deadline = Instant::now() + Duration::from_secs(5);
                while !cancelled.is_cancelled() {
                    assert!(
                        Instant::now() < deadline,
                        "cancellation never reached the native token"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                lock(&self.order).push(marker);
                return Err("ASR inference was cancelled".into());
            }
            lock(&self.order).push(marker);
            Ok(report(format!("{language}:{marker}"), samples.len()))
        }
    }

    /// Engine that panics on the first call and recovers afterward.
    struct PanicOnceEngine {
        first: bool,
    }

    impl SpeechTranscriber for PanicOnceEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            if self.first {
                self.first = false;
                panic!("engine exploded");
            }
            let marker = samples.first().copied().unwrap_or_default() as u8;
            Ok(report(format!("{language}:{marker}"), samples.len()))
        }
    }

    /// Engine whose first call blocks on the gate and ignores cancellation,
    /// simulating a native call that cannot be interrupted; later calls
    /// succeed immediately.
    struct StuckEngine {
        order: Arc<Mutex<Vec<u8>>>,
        gate: Option<Arc<Gate>>,
    }

    impl StuckEngine {
        fn new(order: Arc<Mutex<Vec<u8>>>, gate: Arc<Gate>) -> Self {
            Self {
                order,
                gate: Some(gate),
            }
        }
    }

    impl SpeechTranscriber for StuckEngine {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            let marker = samples.first().copied().unwrap_or_default() as u8;
            if let Some(gate) = self.gate.take() {
                gate.started.store(true, Ordering::SeqCst);
                gate.wait_released();
            }
            lock(&self.order).push(marker);
            Ok(report(format!("{language}:{marker}"), samples.len()))
        }
    }

    fn build_registry(
        catalog: FakeCatalog,
        loader: FakeLoader,
        config: AsrRuntimeConfig,
    ) -> AsrRuntimes {
        AsrRuntimes::new(Arc::new(catalog), Arc::new(loader), config).unwrap()
    }

    fn wait_for_job<R>(job: Job<R>) -> JobOutcome<R> {
        job.wait(Duration::from_secs(5))
    }

    #[test]
    fn equal_keys_share_one_load_and_one_owner() {
        let directory = TestDirectory::new("shared");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let loader = FakeLoader::echo();
        let calls = loader.counter();
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let key = test_key("whisper", "cpu", "");
        let first = runtimes.acquire(&key).unwrap();
        let second = runtimes.acquire(&key).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one load for one key");
        assert!(Arc::ptr_eq(&first.owner, &second.owner));
        assert_eq!(first.key(), &key);

        let mut first = first;
        let mut second = second;
        let cancel = CancelToken::new();
        assert_eq!(
            first.transcribe(&[0.0; 16], "en", &cancel).unwrap().text,
            "en:16"
        );
        assert_eq!(
            second.transcribe(&[0.0; 32], "en", &cancel).unwrap().text,
            "en:32"
        );
    }

    #[test]
    fn different_keys_get_separate_owners_within_the_runtime_cap() {
        let directory = TestDirectory::new("separate");
        let first_artifact = artifact_file(&directory, "a.gguf", b"aaa");
        let second_artifact = artifact_file(&directory, "b.gguf", b"bbb");
        let loader = FakeLoader::echo();
        let calls = loader.counter();
        let runtimes = build_registry(
            FakeCatalog::new(vec![("a", first_artifact), ("b", second_artifact)]),
            loader,
            test_config(),
        );
        let first = runtimes.acquire(&test_key("a", "cpu", "")).unwrap();
        let second = runtimes.acquire(&test_key("b", "cpu", "")).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!Arc::ptr_eq(&first.owner, &second.owner));

        // The third distinct key exceeds the two-runtime cap.
        let third_artifact = artifact_file(&directory, "c.gguf", b"ccc");
        let loader = FakeLoader::echo();
        let runtimes = build_registry(
            FakeCatalog::new(vec![
                ("a", artifact_file(&directory, "a2.gguf", b"aaa")),
                ("b", artifact_file(&directory, "b2.gguf", b"bbb")),
                ("c", third_artifact),
            ]),
            loader,
            test_config(),
        );
        runtimes.acquire(&test_key("a", "cpu", "")).unwrap();
        runtimes.acquire(&test_key("b", "cpu", "")).unwrap();
        assert_eq!(
            runtimes.acquire(&test_key("c", "cpu", "")).unwrap_err(),
            AcquireError::TooManyRuntimes { max: 2 }
        );
    }

    #[test]
    fn memory_admission_uses_verified_artifact_bytes() {
        let directory = TestDirectory::new("memory");
        let config = AsrRuntimeConfig {
            max_memory_bytes: 150,
            ..test_config()
        };
        let loader = FakeLoader::echo();
        let runtimes = build_registry(
            FakeCatalog::new(vec![
                ("a", artifact_file(&directory, "a.gguf", &[0_u8; 100])),
                ("b", artifact_file(&directory, "b.gguf", &[0_u8; 100])),
            ]),
            loader,
            config,
        );
        runtimes.acquire(&test_key("a", "cpu", "")).unwrap();
        let error = runtimes.acquire(&test_key("b", "cpu", "")).unwrap_err();
        assert_eq!(
            error,
            AcquireError::MemoryLimit {
                requested: 100,
                in_use: 100,
                limit: 150,
            }
        );
    }

    #[test]
    fn a_failed_load_releases_its_admission_footprint() {
        let directory = TestDirectory::new("release");
        let config = AsrRuntimeConfig {
            max_memory_bytes: 150,
            ..test_config()
        };
        // The first artifact fails verification (wrong hash), so its 100
        // bytes never stay admitted and the second key fits afterward.
        let mut bad = artifact_file(&directory, "a.gguf", &[0_u8; 100]);
        bad.spec.sha256 = "00".repeat(32);
        let loader = FakeLoader::echo();
        let runtimes = build_registry(
            FakeCatalog::new(vec![
                ("a", bad),
                ("b", artifact_file(&directory, "b.gguf", &[0_u8; 100])),
            ]),
            loader,
            config,
        );
        assert!(matches!(
            runtimes.acquire(&test_key("a", "cpu", "")),
            Err(AcquireError::LoadFailed(_))
        ));
        runtimes.acquire(&test_key("b", "cpu", "")).unwrap();
    }

    #[test]
    fn verification_precedes_the_engine_load() {
        let directory = TestDirectory::new("verify");
        let mut artifact = artifact_file(&directory, "model.gguf", b"weights");
        artifact.spec.sha256 = "00".repeat(32);
        let loader = FakeLoader::echo();
        let calls = loader.counter();
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let error = runtimes
            .acquire(&test_key("whisper", "cpu", ""))
            .unwrap_err();
        let AcquireError::LoadFailed(message) = error else {
            panic!("expected a load failure, got {error:?}");
        };
        assert!(message.contains("SHA-256"), "unexpected error: {message}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the engine loader never sees unverified bytes"
        );
    }

    #[test]
    fn concurrent_acquires_share_one_failed_load_and_waiters_wake() {
        let directory = TestDirectory::new("failed-load");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        // mpsc::Receiver is not Sync, so the loader closure shares it through
        // a mutex to satisfy the loader port's Send + Sync bound.
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = FakeLoader::new({
            let calls = Arc::clone(&calls);
            move || {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    started_tx.send(()).unwrap();
                    lock(&release_rx).recv().unwrap();
                }
                Err("disk exploded".to_string())
            }
        });
        let runtimes = Arc::new(build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        ));
        let key = test_key("whisper", "cpu", "");

        let loading = {
            let runtimes = Arc::clone(&runtimes);
            let key = key.clone();
            thread::spawn(move || runtimes.acquire(&key))
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The second acquirer arrives while the first load is in flight and
        // waits instead of starting a duplicate load. It reports through a
        // channel so the test can prove it is still waiting before releasing
        // the first load: a second load would fail fast and complete here.
        let (result_tx, result_rx) = mpsc::channel();
        let waiting = {
            let runtimes = Arc::clone(&runtimes);
            let key = key.clone();
            thread::spawn(move || result_tx.send(runtimes.acquire(&key)).unwrap())
        };
        thread::sleep(Duration::from_millis(50));
        assert!(
            result_rx.try_recv().is_err(),
            "the concurrent acquirer waited instead of loading"
        );
        release_tx.send(()).unwrap();
        let error = loading.join().unwrap().unwrap_err();
        assert_eq!(error, AcquireError::LoadFailed("disk exploded".into()));
        let error = result_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        assert_eq!(error, AcquireError::LoadFailed("disk exploded".into()));
        waiting.join().unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the load was not duplicated"
        );

        // A later acquire retries the failed key.
        let error = runtimes.acquire(&key).unwrap_err();
        assert_eq!(error, AcquireError::LoadFailed("disk exploded".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_panicking_loader_wakes_waiters_and_the_key_recovers() {
        let directory = TestDirectory::new("loader-panic");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = FakeLoader::new({
            let calls = Arc::clone(&calls);
            move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("loader exploded");
                }
                Ok(Box::new(EchoEngine))
            }
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let key = test_key("whisper", "cpu", "");
        let error = runtimes.acquire(&key).unwrap_err();
        let AcquireError::LoadFailed(message) = error else {
            panic!("expected a load failure, got {error:?}");
        };
        assert!(message.contains("panicked"), "unexpected error: {message}");
        assert!(message.contains("loader exploded"));

        // The panic did not wedge the key: the next acquire retries and loads.
        let mut handle = runtimes.acquire(&key).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let cancel = CancelToken::new();
        assert_eq!(
            handle.transcribe(&[0.0; 16], "en", &cancel).unwrap().text,
            "en:16"
        );
    }

    #[test]
    fn a_waiter_times_out_instead_of_hanging_on_a_stuck_load() {
        let directory = TestDirectory::new("load-timeout");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        // mpsc::Receiver is not Sync, so the loader closure shares it through
        // a mutex to satisfy the loader port's Send + Sync bound.
        let release_rx = Arc::new(Mutex::new(release_rx));
        let loader = FakeLoader::new(move || {
            started_tx.send(()).unwrap();
            lock(&release_rx).recv().unwrap();
            Ok(Box::new(EchoEngine))
        });
        let config = AsrRuntimeConfig {
            load_timeout: Duration::from_millis(50),
            ..test_config()
        };
        let runtimes = Arc::new(build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            config,
        ));
        let key = test_key("whisper", "cpu", "");

        let loading = {
            let runtimes = Arc::clone(&runtimes);
            let key = key.clone();
            thread::spawn(move || runtimes.acquire(&key))
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let error = runtimes.acquire(&key).unwrap_err();
        assert_eq!(error, AcquireError::LoadTimedOut);
        // The stuck load still finishes once released; the key recovers.
        release_tx.send(()).unwrap();
        loading.join().unwrap().unwrap();
        runtimes.acquire(&key).unwrap();
    }

    #[test]
    fn inference_runs_in_submission_order() {
        let directory = TestDirectory::new("fifo");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            let gate = Arc::clone(&gate);
            move || {
                Ok(Box::new(ProbeEngine::new(
                    Arc::clone(&order),
                    Some(Arc::clone(&gate)),
                )))
            }
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();

        let first = handle
            .submit(vec![1.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        gate.wait_started();
        // The worker is busy with the first job, so these queue in order.
        let second = handle
            .submit(vec![2.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        let third = handle
            .submit(vec![3.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        gate.release();
        for job in [first, second, third] {
            assert!(matches!(wait_for_job(job), JobOutcome::Completed(Ok(_))));
        }
        assert_eq!(*lock(&order), vec![1, 2, 3]);
    }

    #[test]
    fn a_full_queue_is_reported_not_queued() {
        let directory = TestDirectory::new("queue-full");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            let gate = Arc::clone(&gate);
            move || {
                Ok(Box::new(ProbeEngine::new(
                    Arc::clone(&order),
                    Some(Arc::clone(&gate)),
                )))
            }
        });
        let config = AsrRuntimeConfig {
            queue_capacity: 1,
            ..test_config()
        };
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            config,
        );
        let handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();

        let running = handle
            .submit(vec![1.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        gate.wait_started();
        let queued = handle
            .submit(vec![2.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        let rejected = handle.submit(vec![3.0; 16], "en".into(), CancelToken::new());
        let Err(rejected) = rejected else {
            panic!("a full queue must reject the submission");
        };
        assert_eq!(rejected, "ASR runtime queue is full");
        gate.release();
        assert!(matches!(
            wait_for_job(running),
            JobOutcome::Completed(Ok(_))
        ));
        assert!(matches!(wait_for_job(queued), JobOutcome::Completed(Ok(_))));
        assert_eq!(*lock(&order), vec![1, 2]);
    }

    #[test]
    fn utterance_audio_is_bounded_before_queueing() {
        let directory = TestDirectory::new("bounded");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            move || Ok(Box::new(ProbeEngine::new(Arc::clone(&order), None)))
        });
        let config = AsrRuntimeConfig {
            max_utterance_samples: 100,
            ..test_config()
        };
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            config,
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();

        let error = handle.transcribe(&[0.0; 101], "en", &cancel).unwrap_err();
        assert!(error.contains("exceeds the 100-sample ASR bound"));
        let error = handle.transcribe(&[], "en", &cancel).unwrap_err();
        assert_eq!(error, "cannot transcribe empty audio");
        assert!(lock(&order).is_empty(), "oversized audio never queued");

        assert_eq!(
            handle.transcribe(&[0.0; 100], "en", &cancel).unwrap().text,
            "en:0"
        );
    }

    #[test]
    fn a_pre_cancelled_caller_never_reaches_the_engine() {
        let directory = TestDirectory::new("pre-cancelled");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            move || Ok(Box::new(ProbeEngine::new(Arc::clone(&order), None)))
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = handle.transcribe(&[0.0; 16], "en", &cancel).unwrap_err();
        assert_eq!(error, "ASR inference was cancelled");
        assert!(lock(&order).is_empty());
    }

    #[test]
    fn caller_cancellation_reaches_the_native_token() {
        let directory = TestDirectory::new("cancel-native");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            move || Ok(Box::new(CancelAwareEngine::new(Arc::clone(&order))))
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();
        let worker = {
            let cancel = cancel.clone();
            thread::spawn(move || handle.transcribe(&[1.0; 16], "en", &cancel))
        };
        // Let the inference start, then cancel: the handle's poll loop
        // cancels the native token, which the engine observes.
        thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error, "ASR inference was cancelled");
        assert_eq!(*lock(&order), vec![1], "the engine saw the cancellation");
    }

    #[test]
    fn caller_cancellation_removes_a_queued_job() {
        let directory = TestDirectory::new("cancel-queued");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            let gate = Arc::clone(&gate);
            move || {
                Ok(Box::new(ProbeEngine::new(
                    Arc::clone(&order),
                    Some(Arc::clone(&gate)),
                )))
            }
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();

        let running = handle
            .submit(vec![1.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        gate.wait_started();
        // Queue a second utterance through the blocking API, then cancel its
        // caller token while it waits behind the gated first job.
        let cancel = CancelToken::new();
        let worker = {
            let mut handle = handle.clone();
            let cancel = cancel.clone();
            thread::spawn(move || handle.transcribe(&[2.0; 16], "en", &cancel))
        };
        thread::sleep(Duration::from_millis(50));
        // Cancel the queued job, then give the handle's poll loop (5 ms
        // interval) ample time to observe the cancellation and mark the job
        // before the running job completes and the owner dequeues it.
        cancel.cancel();
        thread::sleep(Duration::from_millis(100));
        // A cancelled queued job resolves when the owner reaches it, and it
        // must never run.
        gate.release();
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error, "ASR inference was cancelled");
        assert!(matches!(
            wait_for_job(running),
            JobOutcome::Completed(Ok(_))
        ));
        assert_eq!(*lock(&order), vec![1], "the cancelled queued job never ran");
    }

    #[test]
    fn inference_timeout_is_reported_and_the_worker_recovers() {
        let directory = TestDirectory::new("timeout");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            move || Ok(Box::new(CancelAwareEngine::new(Arc::clone(&order))))
        });
        let config = AsrRuntimeConfig {
            inference_timeout: Duration::from_millis(50),
            ..test_config()
        };
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            config,
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();
        // The first call blocks until the native token fires; the deadline
        // cancels it and reports the timeout.
        let error = handle.transcribe(&[1.0; 16], "en", &cancel).unwrap_err();
        assert_eq!(error, "ASR inference timed out");
        // The timed-out job wound down through the cancelled native token, so
        // the worker is free for the next utterance.
        assert_eq!(
            handle.transcribe(&[2.0; 16], "en", &cancel).unwrap().text,
            "en:2"
        );
    }

    #[test]
    fn a_panicking_engine_is_contained_and_poisoned() {
        let directory = TestDirectory::new("engine-panic");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let loader = FakeLoader::new(|| Ok(Box::new(PanicOnceEngine { first: true })));
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();
        let error = handle.transcribe(&[1.0; 16], "en", &cancel).unwrap_err();
        assert!(error.contains("panicked"), "unexpected error: {error}");
        assert!(error.contains("engine exploded"));
        // The worker contained the panic and stays alive, but the engine is
        // poisoned: the next job fails fast instead of reusing a session that
        // may have been half-mutated (the PanicOnceEngine would have
        // succeeded here had it been called again).
        let error = handle.transcribe(&[2.0; 16], "en", &cancel).unwrap_err();
        assert_eq!(error, "ASR engine is poisoned by a panicked task");
        // The owner keeps serving fail-fast answers rather than wedging.
        let error = handle.transcribe(&[3.0; 16], "en", &cancel).unwrap_err();
        assert_eq!(error, "ASR engine is poisoned by a panicked task");
    }

    #[test]
    fn shutdown_cancels_in_flight_inference_cooperatively() {
        let directory = TestDirectory::new("shutdown-cooperative");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            move || Ok(Box::new(CancelAwareEngine::new(Arc::clone(&order))))
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let mut handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();
        let cancel = CancelToken::new();
        let worker = thread::spawn(move || handle.transcribe(&[1.0; 16], "en", &cancel));
        thread::sleep(Duration::from_millis(50));
        // Shutdown signals the owner; the handle's poll loop cancels the
        // native token and the running inference aborts cooperatively.
        runtimes.shutdown(Duration::from_secs(5));
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error, "ASR inference was cancelled");
    }

    #[test]
    fn shutdown_detaches_stuck_work_and_cancels_queued_jobs() {
        let directory = TestDirectory::new("shutdown-detach");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let loader = FakeLoader::new({
            let order = Arc::clone(&order);
            let gate = Arc::clone(&gate);
            move || {
                Ok(Box::new(StuckEngine::new(
                    Arc::clone(&order),
                    Arc::clone(&gate),
                )))
            }
        });
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            loader,
            test_config(),
        );
        let handle = runtimes.acquire(&test_key("whisper", "cpu", "")).unwrap();

        // The first job is stuck in a call that ignores cancellation.
        let stuck = handle
            .submit(vec![1.0; 16], "en".into(), CancelToken::new())
            .unwrap();
        gate.wait_started();
        let worker = {
            let mut handle = handle.clone();
            thread::spawn(move || handle.transcribe(&[2.0; 16], "en", &CancelToken::new()))
        };
        thread::sleep(Duration::from_millis(50));
        // Shutdown cannot join the stuck job, so it detaches after the
        // timeout instead of blocking forever.
        runtimes.shutdown(Duration::from_millis(100));
        // New work is rejected as stopped.
        let mut handle = handle;
        let error = handle
            .transcribe(&[3.0; 16], "en", &CancelToken::new())
            .unwrap_err();
        assert_eq!(error, "ASR runtime has stopped");
        assert_eq!(
            runtimes
                .acquire(&test_key("whisper", "cpu", ""))
                .unwrap_err(),
            AcquireError::Stopped
        );
        // The detached job still completes once the native call returns, and
        // the queued job then resolves as cancelled without ever running.
        gate.release();
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error, "ASR inference was cancelled");
        assert!(matches!(wait_for_job(stuck), JobOutcome::Completed(Ok(_))));
        assert_eq!(*lock(&order), vec![1]);
    }

    #[test]
    fn unknown_backends_and_artifacts_are_rejected() {
        let directory = TestDirectory::new("rejected");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let runtimes = build_registry(
            FakeCatalog::new(vec![("whisper", artifact)]),
            FakeLoader::echo(),
            test_config(),
        );
        assert_eq!(
            runtimes
                .acquire(&test_key("whisper", "cuda", ""))
                .unwrap_err(),
            AcquireError::UnsupportedBackend("cuda".into())
        );
        assert_eq!(
            runtimes
                .acquire(&test_key("parakeet", "cpu", ""))
                .unwrap_err(),
            AcquireError::ArtifactUnavailable("unknown ASR model artifact: parakeet".into())
        );
    }

    #[test]
    fn vulkan_keys_map_the_device_to_a_persistent_id() {
        assert_eq!(
            backend_selection(&test_key("whisper", "cpu", "ignored")).unwrap(),
            BackendSelection::Cpu
        );
        assert_eq!(
            backend_selection(&test_key("whisper", "vulkan", "")).unwrap(),
            BackendSelection::Vulkan { device_id: None }
        );
        assert_eq!(
            backend_selection(&test_key("whisper", "vulkan", "0000:01:00.0")).unwrap(),
            BackendSelection::Vulkan {
                device_id: Some("0000:01:00.0".into())
            }
        );
    }

    #[test]
    fn model_key_round_trips_through_backend_selection() {
        for backend in [
            BackendSelection::Cpu,
            BackendSelection::Vulkan { device_id: None },
            BackendSelection::Vulkan {
                device_id: Some("0000:01:00.0".into()),
            },
        ] {
            let key = model_key("whisper-large-v3-turbo", &backend);
            assert_eq!(key.artifact, "whisper-large-v3-turbo");
            assert_eq!(backend_selection(&key).unwrap(), backend);
        }
        // Equal artifact + backend produce equal keys, so both channels share
        // one owner; a different device is a different key.
        assert_eq!(
            model_key("whisper-large-v3-turbo", &BackendSelection::Cpu),
            model_key("whisper-large-v3-turbo", &BackendSelection::Cpu)
        );
        assert_ne!(
            model_key("whisper-large-v3-turbo", &BackendSelection::Cpu),
            model_key(
                "whisper-large-v3-turbo",
                &BackendSelection::Vulkan { device_id: None }
            )
        );
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        let directory = TestDirectory::new("config");
        let artifact = artifact_file(&directory, "model.gguf", b"weights");
        let catalog = || FakeCatalog::new(vec![("whisper", artifact.clone())]);
        for config in [
            AsrRuntimeConfig {
                max_runtimes: 0,
                ..test_config()
            },
            AsrRuntimeConfig {
                max_memory_bytes: 0,
                ..test_config()
            },
            AsrRuntimeConfig {
                queue_capacity: 0,
                ..test_config()
            },
            AsrRuntimeConfig {
                load_timeout: Duration::ZERO,
                ..test_config()
            },
            AsrRuntimeConfig {
                inference_timeout: Duration::ZERO,
                ..test_config()
            },
            AsrRuntimeConfig {
                max_utterance_samples: 0,
                ..test_config()
            },
        ] {
            assert!(
                AsrRuntimes::new(Arc::new(catalog()), Arc::new(FakeLoader::echo()), config)
                    .is_err()
            );
        }
    }

    #[test]
    fn catalog_artifacts_resolve_imported_models_with_exact_spec() {
        struct Allow;
        impl crate::model_import::GgufRoleValidator for Allow {
            fn validate_role(
                &self,
                _: &Path,
                _: ModelRole,
                _: &AtomicBool,
            ) -> Result<crate::model_catalog::InferenceProvider, String> {
                Ok(crate::model_catalog::InferenceProvider::TranscribeCpp)
            }
        }
        let root =
            std::env::temp_dir().join(format!("hex-vrc-asr-import-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("secret-source.gguf");
        let bytes = b"GGUF-imported-asr-weights";
        std::fs::write(&source, bytes).unwrap();
        let catalog =
            crate::model_import::CatalogStore::load(root.join("catalog.json"), root.join("models"));
        let outcome = catalog
            .import(
                &crate::model_import::ImportRequest {
                    source: &source,
                    role: ModelRole::Asr,
                    name: "Imported ASR",
                    imported_at: "2026-12-11T00:00:00Z",
                },
                &Allow,
                &AtomicBool::new(false),
            )
            .unwrap();
        let record = outcome.record().unwrap().clone();
        let artifacts = CatalogArtifacts::with_catalog(root.join("models"), catalog.clone());
        let resolved = artifacts.resolve(&record.id).unwrap();
        assert_eq!(resolved.path, record.installed_path(&root.join("models")));
        assert_eq!(resolved.spec.bytes, bytes.len() as u64);
        assert_eq!(resolved.spec.sha256, format!("{:x}", Sha256::digest(bytes)));
        assert!(artifacts.resolve("silero-vad-v6.2").is_err());
        assert!(artifacts.resolve("missing").is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
