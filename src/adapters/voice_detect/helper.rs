//! Supervised `EmbeddingPort` adapter for the standalone voice-detect.cpp helper.

use std::collections::{BTreeMap, VecDeque};
use std::io::BufReader;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::domain::EncoderFamily;
use crate::ports::{
    CancellationToken, EmbeddingPort, EmbeddingRequest, MAX_EMBEDDING_DIMENSIONS,
    ModelInstallState, PortError, VoiceEmbedding,
};
use crate::settings::{ComputeBackend, ModelRole};

use super::VoiceDetectError;
use super::download::verify_file;
use super::protocol::{
    self, HelperEvent, MAX_PENDING_JOBS, MAX_THREADS, MAX_UTTERANCE_SAMPLES, ReadyInfo,
};

pub const VOICE_DETECT_HELPER_EXECUTABLE: &str = "prototype-1-voice-detect-helper.exe";

const TICK_INTERVAL: Duration = Duration::from_millis(25);
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Locate the portable voice-detect.cpp helper under `<install>/native/voice_detect/`
/// (keeping its pinned ggml modules separate from Sortformer's), falling back
/// to the development `CMake` build tree when running under Cargo.
pub fn resolve_voice_detect_helper(native_dir: &std::path::Path) -> PathBuf {
    let isolated = native_dir
        .join("voice_detect")
        .join(VOICE_DETECT_HELPER_EXECUTABLE);
    if isolated.is_file() {
        return isolated;
    }
    let packaged = native_dir.join(VOICE_DETECT_HELPER_EXECUTABLE);
    if packaged.is_file() {
        return packaged;
    }
    if let Ok(executable) = std::env::current_exe() {
        for ancestor in executable.ancestors().skip(1) {
            if ancestor.file_name().is_some_and(|name| name == "target")
                && let Some(root) = ancestor.parent()
            {
                let candidate = root
                    .join("native")
                    .join("voice_detect_helper")
                    .join("build")
                    .join(VOICE_DETECT_HELPER_EXECUTABLE);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    packaged
}

#[derive(Clone, Debug)]
pub struct VoiceDetectConfig {
    pub helper_exe: PathBuf,
    /// Portable `var/models` directory containing prepared GGUF artifacts.
    pub models_dir: PathBuf,
    /// Optional explicit model path override (primarily for native smoke tests).
    pub model_path_override: Option<PathBuf>,
    pub threads: u32,
    pub max_pending_jobs: usize,
    pub startup_timeout: Duration,
    pub job_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub verify_artifact_hash: bool,
    /// Additional environment variables for the child (used by fake helpers).
    pub extra_env: Vec<(String, String)>,
}

impl VoiceDetectConfig {
    pub fn new(helper_exe: PathBuf, models_dir: PathBuf) -> Self {
        Self {
            helper_exe,
            models_dir,
            model_path_override: None,
            threads: 4,
            max_pending_jobs: 8,
            startup_timeout: Duration::from_secs(30),
            job_timeout: Duration::from_secs(15),
            shutdown_timeout: Duration::from_secs(5),
            verify_artifact_hash: true,
            extra_env: Vec::new(),
        }
    }

    fn validate(&self) -> Result<(), VoiceDetectError> {
        if self.helper_exe.as_os_str().is_empty() {
            return Err(VoiceDetectError::InvalidConfig(
                "helper executable path must not be empty".to_owned(),
            ));
        }
        if !(1..=MAX_THREADS).contains(&self.threads) {
            return Err(VoiceDetectError::InvalidConfig(format!(
                "threads must be within 1..={MAX_THREADS}"
            )));
        }
        if !(1..=MAX_PENDING_JOBS).contains(&self.max_pending_jobs) {
            return Err(VoiceDetectError::InvalidConfig(format!(
                "max_pending_jobs must be within 1..={MAX_PENDING_JOBS}"
            )));
        }
        if self.startup_timeout.is_zero()
            || self.job_timeout < Duration::from_millis(protocol::MIN_JOB_TIMEOUT_MS)
            || self.job_timeout > Duration::from_millis(protocol::MAX_JOB_TIMEOUT_MS)
            || self.shutdown_timeout.is_zero()
        {
            return Err(VoiceDetectError::InvalidConfig(
                "timeouts are outside the supported bounded range".to_owned(),
            ));
        }
        Ok(())
    }

    fn resolve_model_path(&self, request: &EmbeddingRequest) -> PathBuf {
        self.model_path_override
            .clone()
            .unwrap_or_else(|| self.models_dir.join(&request.model.local_filename))
    }
}

struct JobRequest {
    request: EmbeddingRequest,
    cancellation: CancellationToken,
    reply: mpsc::SyncSender<Result<VoiceEmbedding, VoiceDetectError>>,
}

enum WorkerMessage {
    Embed(Box<JobRequest>),
    Event(Result<HelperEvent, VoiceDetectError>),
    Shutdown,
}

struct ActiveJob {
    encoder_family: EncoderFamily,
    cancellation: CancellationToken,
    deadline: Instant,
    reply: mpsc::SyncSender<Result<VoiceEmbedding, VoiceDetectError>>,
}

struct HelperSession {
    child: Child,
    stdin: ChildStdin,
    reader: JoinHandle<()>,
    ready: ReadyInfo,
    model_path: PathBuf,
    model_sha256: String,
    backend: ComputeBackend,
    vulkan_device: Option<String>,
}

impl HelperSession {
    fn matches(
        &self,
        model_path: &std::path::Path,
        sha256: &str,
        request: &EmbeddingRequest,
    ) -> bool {
        self.model_path == model_path
            && self.model_sha256 == sha256
            && self.backend == request.backend
            && self.vulkan_device == request.vulkan_device.map(|pci| pci.to_string())
    }

    fn terminate(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.reader.join();
    }

    fn shutdown(mut self, timeout: Duration) -> bool {
        if protocol::send_shutdown(&mut self.stdin).is_ok() {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    let _ = self.reader.join();
                    return true;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.reader.join();
        false
    }
}

/// Thread-safe `EmbeddingPort` backed by a supervised out-of-process helper.
/// Dropping the adapter shuts the helper down within a bounded deadline.
pub struct VoiceDetectHelper {
    sender: mpsc::SyncSender<WorkerMessage>,
    worker: Mutex<Option<JoinHandle<()>>>,
    discarded_stale_results: Arc<AtomicU64>,
    exit_reason: Arc<Mutex<Option<String>>>,
}

impl VoiceDetectHelper {
    pub fn spawn(config: VoiceDetectConfig) -> Result<Self, VoiceDetectError> {
        config.validate()?;
        let capacity = EVENT_CHANNEL_CAPACITY + config.max_pending_jobs + 2;
        let (tx, rx) = mpsc::sync_channel(capacity);
        let discarded = Arc::new(AtomicU64::new(0));
        let worker_discarded = Arc::clone(&discarded);
        let worker_sender = tx.clone();
        let exit_reason = Arc::new(Mutex::new(None));
        let worker_exit_reason = Arc::clone(&exit_reason);
        let handle = thread::Builder::new()
            .name("voice-detect-supervisor".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker_loop(&config, &worker_sender, &rx, &worker_discarded);
                }));
                if let Ok(mut slot) = worker_exit_reason.lock() {
                    *slot = Some(match result {
                        Ok(()) => "worker loop exited".to_owned(),
                        Err(payload) => {
                            let message = payload
                                .downcast_ref::<&str>()
                                .copied()
                                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("non-string panic");
                            format!("worker panicked: {message}")
                        }
                    });
                }
            })
            .map_err(|error| VoiceDetectError::Io(error.to_string()))?;
        Ok(Self {
            sender: tx,
            worker: Mutex::new(Some(handle)),
            discarded_stale_results: discarded,
            exit_reason,
        })
    }

    pub fn discarded_stale_results(&self) -> u64 {
        self.discarded_stale_results.load(Ordering::Relaxed)
    }

    pub fn shutdown(&self) -> Result<(), VoiceDetectError> {
        let handle = self
            .worker
            .lock()
            .map_err(|_| VoiceDetectError::Backend("helper worker lock poisoned".to_owned()))?
            .take();
        let Some(handle) = handle else {
            return Ok(());
        };
        let _ = self.sender.send(WorkerMessage::Shutdown);
        handle
            .join()
            .map_err(|_| VoiceDetectError::Backend("helper worker thread panicked".to_owned()))
    }

    fn map_error(error: VoiceDetectError) -> PortError {
        match error {
            VoiceDetectError::Cancelled => PortError::Cancelled,
            VoiceDetectError::Timeout(msg) => PortError::Timeout(msg),
            VoiceDetectError::InvalidInput(msg) | VoiceDetectError::InvalidConfig(msg) => {
                PortError::InvalidConfiguration(msg)
            }
            VoiceDetectError::ModelMissing(msg) | VoiceDetectError::Unavailable(msg) => {
                PortError::Unavailable(msg)
            }
            VoiceDetectError::Io(msg) => PortError::Io(msg),
            other => PortError::Backend(other.to_string()),
        }
    }
}

impl EmbeddingPort for VoiceDetectHelper {
    fn embed(
        &self,
        request: EmbeddingRequest,
        cancellation: CancellationToken,
    ) -> Result<VoiceEmbedding, PortError> {
        cancellation.check().map_err(|_| PortError::Cancelled)?;
        validate_request(&request).map_err(Self::map_error)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.sender
            .send(WorkerMessage::Embed(Box::new(JobRequest {
                request,
                cancellation,
                reply: reply_tx,
            })))
            .map_err(|_| {
                PortError::Unavailable("voice-detect helper worker is not running".to_owned())
            })?;
        reply_rx
            .recv()
            .map_err(|_| {
                let reason = self
                    .exit_reason
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone())
                    .unwrap_or_else(|| "reply dropped without response".to_owned());
                PortError::Unavailable(format!(
                    "voice-detect helper closed the reply channel ({reason})"
                ))
            })?
            .map_err(Self::map_error)
    }
}

impl Drop for VoiceDetectHelper {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn validate_request(request: &EmbeddingRequest) -> Result<(), VoiceDetectError> {
    request
        .model
        .validate()
        .map_err(|error| VoiceDetectError::InvalidConfig(error.to_string()))?;
    if request.model.role != ModelRole::Embeddings {
        return Err(VoiceDetectError::InvalidConfig(
            "embedding request requires an embeddings model artifact".to_owned(),
        ));
    }
    if request.model.encoder_family.is_none() {
        return Err(VoiceDetectError::InvalidConfig(
            "embedding model is missing encoder_family".to_owned(),
        ));
    }
    if request.pcm.is_empty() || request.pcm.len() > MAX_UTTERANCE_SAMPLES {
        return Err(VoiceDetectError::InvalidInput(format!(
            "PCM length must be within 1..={MAX_UTTERANCE_SAMPLES} samples"
        )));
    }
    if request.pcm.iter().any(|value| !value.is_finite()) {
        return Err(VoiceDetectError::InvalidInput(
            "PCM samples must all be finite".to_owned(),
        ));
    }
    if request.backend == ComputeBackend::Vulkan && request.vulkan_device.is_none() {
        return Err(VoiceDetectError::InvalidConfig(
            "select an exact Vulkan PCI device for the vulkan backend".to_owned(),
        ));
    }
    Ok(())
}

fn verify_model_artifact(
    path: &std::path::Path,
    request: &EmbeddingRequest,
) -> Result<(), VoiceDetectError> {
    match verify_file(path, &request.model)? {
        ModelInstallState::Ready => Ok(()),
        ModelInstallState::Missing => Err(VoiceDetectError::ModelMissing(
            "embedding model file is missing; run explicit model preparation".to_owned(),
        )),
        ModelInstallState::Corrupt { reason } => Err(VoiceDetectError::Backend(format!(
            "embedding model artifact verification failed: {reason}"
        ))),
    }
}

fn spawn_reader(
    stdout: ChildStdout,
    worker_tx: &mpsc::SyncSender<WorkerMessage>,
) -> Result<JoinHandle<()>, VoiceDetectError> {
    let reader_tx = worker_tx.clone();
    thread::Builder::new()
        .name("voice-detect-reader".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let event = match protocol::read_event(&mut reader) {
                    Ok(Some(event)) => Ok(event),
                    Ok(None) => Err(VoiceDetectError::Unavailable(
                        "voice-detect helper process exited unexpectedly".to_owned(),
                    )),
                    Err(error) => Err(error),
                };
                let failed = event.is_err();
                if reader_tx.send(WorkerMessage::Event(event)).is_err() || failed {
                    break;
                }
            }
        })
        .map_err(|error| VoiceDetectError::Io(error.to_string()))
}

fn empty_ready() -> ReadyInfo {
    ReadyInfo {
        protocol: 0,
        abi: 0,
        arch: String::new(),
        encoder_name: String::new(),
        encoder_family: String::new(),
        dim: 0,
        sample_rate: 0,
        selected_device: String::new(),
        active_device: String::new(),
        device_id: None,
        threads: 0,
        max_pending_jobs: 0,
        max_utterance_samples: 0,
    }
}

struct StartupQueue<'a> {
    active_len: usize,
    queue: &'a mut VecDeque<JobRequest>,
    stopping: &'a mut bool,
}

fn launch_session(
    config: &VoiceDetectConfig,
    request: &EmbeddingRequest,
    worker_tx: &mpsc::SyncSender<WorkerMessage>,
    event_rx: &mpsc::Receiver<WorkerMessage>,
    startup: &mut StartupQueue<'_>,
) -> Result<HelperSession, VoiceDetectError> {
    let model_path = config.resolve_model_path(request);
    if config.verify_artifact_hash {
        verify_model_artifact(&model_path, request)?;
    }
    let expected_family = request
        .model
        .encoder_family
        .as_ref()
        .ok_or_else(|| VoiceDetectError::InvalidConfig("missing encoder family".to_owned()))?
        .as_str()
        .to_owned();

    let mut command = Command::new(&config.helper_exe);
    if let Some(dir) = config.helper_exe.parent() {
        command.env("PATH", dir);
    }
    command
        .env_remove("VOICEDETECT_DEVICE")
        .env_remove("VOICEDETECT_THREADS");
    for (key, value) in &config.extra_env {
        command.env(key, value);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| VoiceDetectError::Io("helper stdin pipe unavailable".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| VoiceDetectError::Io("helper stdout pipe unavailable".to_owned()))?;
    let reader = spawn_reader(stdout, worker_tx)?;
    let mut session = HelperSession {
        child,
        stdin,
        reader,
        ready: empty_ready(),
        model_path,
        model_sha256: request.model.sha256.clone(),
        backend: request.backend,
        vulkan_device: request.vulkan_device.map(|pci| pci.to_string()),
    };

    match handshake(
        &mut session,
        config,
        request,
        &expected_family,
        event_rx,
        startup,
    ) {
        Ok(info) => {
            session.ready = info;
            Ok(session)
        }
        Err(error) => {
            session.terminate();
            Err(error)
        }
    }
}

fn handshake(
    session: &mut HelperSession,
    config: &VoiceDetectConfig,
    request: &EmbeddingRequest,
    expected_family: &str,
    event_rx: &mpsc::Receiver<WorkerMessage>,
    startup: &mut StartupQueue<'_>,
) -> Result<ReadyInfo, VoiceDetectError> {
    let model_path = session.model_path.to_str().ok_or_else(|| {
        VoiceDetectError::InvalidConfig("model path must be valid UTF-8".to_owned())
    })?;
    let (device, device_id) = match request.backend {
        ComputeBackend::Cpu => ("cpu", None),
        ComputeBackend::Vulkan => ("vulkan", request.vulkan_device.map(|pci| pci.to_string())),
    };
    protocol::send_start(
        &mut session.stdin,
        &protocol::StartRequest {
            model_path,
            device,
            device_id,
            threads: config.threads,
            max_pending_jobs: config.max_pending_jobs,
            expected_encoder_family: expected_family,
            artifact_sha256: &request.model.sha256,
        },
    )?;
    let deadline = Instant::now() + config.startup_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(VoiceDetectError::Timeout(
                "voice-detect helper startup timed out".to_owned(),
            ));
        }
        match event_rx.recv_timeout(remaining.min(TICK_INTERVAL)) {
            Ok(WorkerMessage::Event(Ok(HelperEvent::Ready(info)))) => {
                if info.encoder_family != expected_family {
                    return Err(VoiceDetectError::Backend(
                        "helper encoder family does not match the model artifact".to_owned(),
                    ));
                }
                if info.dim == 0 || info.dim as usize > MAX_EMBEDDING_DIMENSIONS {
                    return Err(VoiceDetectError::Backend(
                        "helper embedding dimension exceeds the supported bound".to_owned(),
                    ));
                }
                if info.sample_rate != 16_000 || info.max_utterance_samples == 0 {
                    return Err(VoiceDetectError::Backend(
                        "helper reported an unsupported sample rate".to_owned(),
                    ));
                }
                if request.backend == ComputeBackend::Vulkan {
                    let expected_pci = request.vulkan_device.map(|pci| pci.to_string());
                    if info.active_device.to_ascii_lowercase().contains("cpu")
                        || !info.device_id.as_deref().is_some_and(|actual| {
                            expected_pci
                                .as_deref()
                                .is_some_and(|expected| actual.eq_ignore_ascii_case(expected))
                        })
                    {
                        return Err(VoiceDetectError::Backend(
                            "helper did not activate the requested Vulkan PCI device".to_owned(),
                        ));
                    }
                }
                return Ok(info);
            }
            Ok(WorkerMessage::Event(Ok(HelperEvent::Error { message, .. }))) => {
                return Err(VoiceDetectError::Backend(message));
            }
            Ok(WorkerMessage::Event(Err(error))) => return Err(error),
            Ok(WorkerMessage::Embed(job)) => {
                if *startup.stopping {
                    let _ = job.reply.try_send(Err(VoiceDetectError::Cancelled));
                    return Err(VoiceDetectError::Cancelled);
                }
                if let Err(error) = validate_request(&job.request) {
                    let _ = job.reply.try_send(Err(error));
                } else if startup.active_len + startup.queue.len() >= config.max_pending_jobs {
                    let _ = job.reply.try_send(Err(VoiceDetectError::QueueFull));
                } else {
                    startup.queue.push_back(*job);
                }
            }
            Ok(WorkerMessage::Shutdown) => {
                *startup.stopping = true;
                return Err(VoiceDetectError::Cancelled);
            }
            Ok(WorkerMessage::Event(Ok(_))) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(VoiceDetectError::Unavailable(
                    "voice-detect helper event channel closed".to_owned(),
                ));
            }
        }
    }
}

fn handle_message(
    message: WorkerMessage,
    session: &mut Option<HelperSession>,
    active: &mut BTreeMap<u64, ActiveJob>,
    queue: &mut VecDeque<JobRequest>,
    stopping: &mut bool,
    config: &VoiceDetectConfig,
    discarded: &AtomicU64,
) {
    match message {
        WorkerMessage::Shutdown => *stopping = true,
        WorkerMessage::Embed(job) => {
            if *stopping {
                let _ = job.reply.try_send(Err(VoiceDetectError::Unavailable(
                    "helper is shutting down".to_owned(),
                )));
            } else if let Err(error) = validate_request(&job.request) {
                let _ = job.reply.try_send(Err(error));
            } else if active.len() + queue.len() >= config.max_pending_jobs {
                let _ = job.reply.try_send(Err(VoiceDetectError::QueueFull));
            } else {
                queue.push_back(*job);
            }
        }
        WorkerMessage::Event(Ok(HelperEvent::Embedding {
            utterance_id,
            encoder_family,
            vector,
        })) => {
            let Some(job) = active.remove(&utterance_id) else {
                discarded.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let embedding = VoiceEmbedding {
                utterance_id: crate::domain::UtteranceId(utterance_id),
                encoder_family: job.encoder_family.clone(),
                vector,
            };
            let result = if job.cancellation.is_cancelled() {
                Err(VoiceDetectError::Cancelled)
            } else if encoder_family != job.encoder_family.as_str() {
                Err(VoiceDetectError::Backend(
                    "helper returned an unexpected encoder family".to_owned(),
                ))
            } else {
                embedding
                    .validate()
                    .map(|()| embedding)
                    .map_err(|error| VoiceDetectError::Backend(error.to_string()))
            };
            let _ = job.reply.try_send(result);
        }
        WorkerMessage::Event(Ok(HelperEvent::Cancelled { utterance_id })) => {
            if let Some(job) = active.remove(&utterance_id) {
                let _ = job.reply.try_send(Err(VoiceDetectError::Cancelled));
            } else {
                discarded.fetch_add(1, Ordering::Relaxed);
            }
        }
        WorkerMessage::Event(Ok(HelperEvent::Error {
            code,
            message,
            fatal,
            utterance_id,
        })) => {
            let error = VoiceDetectError::Backend(format!("{code}: {message}"));
            if let Some(id) = utterance_id {
                if let Some(job) = active.remove(&id) {
                    let _ = job.reply.try_send(Err(error));
                }
            } else if fatal {
                fail_active(active, &error);
            }
        }
        WorkerMessage::Event(Err(error)) => {
            if let Some(dead) = session.take() {
                dead.terminate();
            }
            fail_active(active, &error);
        }
        WorkerMessage::Event(Ok(_)) => {}
    }
}

fn enforce_job_limits(
    session: &mut Option<HelperSession>,
    active: &mut BTreeMap<u64, ActiveJob>,
) -> bool {
    let mut cancelled_ids = Vec::new();
    for (id, job) in active.iter() {
        if job.cancellation.is_cancelled() {
            cancelled_ids.push(*id);
        } else if Instant::now() >= job.deadline {
            if let Some(dead) = session.take() {
                dead.terminate();
            }
            fail_active(
                active,
                &VoiceDetectError::Timeout("voice-detect embedding job timed out".to_owned()),
            );
            return false;
        }
    }
    if let Some(live) = session.as_mut() {
        for id in cancelled_ids {
            if let Some(job) = active.remove(&id) {
                let _ = protocol::send_cancel(&mut live.stdin, id);
                let _ = job.reply.try_send(Err(VoiceDetectError::Cancelled));
            }
        }
    }
    true
}

fn dispatch_queued(
    session: &mut Option<HelperSession>,
    active: &mut BTreeMap<u64, ActiveJob>,
    queue: &mut VecDeque<JobRequest>,
    config: &VoiceDetectConfig,
    tx: &mpsc::SyncSender<WorkerMessage>,
    rx: &mpsc::Receiver<WorkerMessage>,
    stopping: &mut bool,
) {
    while active.len() < config.max_pending_jobs {
        let Some(next) = queue.pop_front() else {
            break;
        };
        if next.cancellation.is_cancelled() {
            let _ = next.reply.try_send(Err(VoiceDetectError::Cancelled));
            continue;
        }
        let model_path = config.resolve_model_path(&next.request);
        let needs_launch = session.as_ref().is_none_or(|live| {
            !live.matches(&model_path, &next.request.model.sha256, &next.request)
        });
        if needs_launch {
            if let Some(old) = session.take() {
                old.terminate();
            }
            match launch_session(
                config,
                &next.request,
                tx,
                rx,
                &mut StartupQueue {
                    active_len: active.len(),
                    queue,
                    stopping,
                },
            ) {
                Ok(live) => *session = Some(live),
                Err(error) => {
                    let _ = next.reply.try_send(Err(error));
                    break;
                }
            }
        }
        let Some(live) = session.as_mut() else {
            let _ = next.reply.try_send(Err(VoiceDetectError::Unavailable(
                "helper session is not running".to_owned(),
            )));
            break;
        };
        let utterance_id = next.request.utterance_id.0;
        let Some(family) = next.request.model.encoder_family.clone() else {
            let _ = next.reply.try_send(Err(VoiceDetectError::InvalidConfig(
                "embedding model is missing encoder_family".to_owned(),
            )));
            continue;
        };
        if let Err(error) = protocol::send_embed(
            &mut live.stdin,
            utterance_id,
            &next.request.pcm,
            config.job_timeout,
        ) {
            let _ = next.reply.try_send(Err(error));
            if let Some(dead) = session.take() {
                dead.terminate();
            }
            break;
        }
        active.insert(
            utterance_id,
            ActiveJob {
                encoder_family: family,
                cancellation: next.cancellation,
                deadline: Instant::now() + config.job_timeout,
                reply: next.reply,
            },
        );
    }
}

fn worker_loop(
    config: &VoiceDetectConfig,
    tx: &mpsc::SyncSender<WorkerMessage>,
    rx: &mpsc::Receiver<WorkerMessage>,
    discarded: &AtomicU64,
) {
    let mut session: Option<HelperSession> = None;
    let mut active: BTreeMap<u64, ActiveJob> = BTreeMap::new();
    let mut queue: VecDeque<JobRequest> = VecDeque::new();
    let mut stopping = false;

    loop {
        match rx.recv_timeout(TICK_INTERVAL) {
            Ok(message) => handle_message(
                message,
                &mut session,
                &mut active,
                &mut queue,
                &mut stopping,
                config,
                discarded,
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => stopping = true,
        }
        if stopping {
            if let Some(live) = session.take() {
                live.shutdown(config.shutdown_timeout);
            }
            fail_active(&mut active, &VoiceDetectError::Cancelled);
            for queued in queue.drain(..) {
                let _ = queued.reply.try_send(Err(VoiceDetectError::Cancelled));
            }
            break;
        }
        if enforce_job_limits(&mut session, &mut active) {
            dispatch_queued(
                &mut session,
                &mut active,
                &mut queue,
                config,
                tx,
                rx,
                &mut stopping,
            );
        }
    }
}

fn fail_active(active: &mut BTreeMap<u64, ActiveJob>, error: &VoiceDetectError) {
    for (_, job) in std::mem::take(active) {
        let _ = job.reply.try_send(Err(error.clone()));
    }
}
