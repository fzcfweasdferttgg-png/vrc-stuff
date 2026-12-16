//! Bounded child-process supervision for the native Sortformer helper.
//!
//! One helper process loads one verified model and serves up to 16 independent
//! stream sessions. A dedicated worker thread owns the child, a bounded
//! command channel, a bounded stdout reader thread, and an always-drained
//! stderr thread (whose content is discarded so paths never leak and the child
//! never blocks on a full stderr pipe). Every request has a deadline and
//! cooperative cancellation; timeouts, fatal protocol errors, or drop kill and
//! reap the child before joining all threads.

use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::ports::CancellationToken;
use crate::settings::{ComputeBackend, VulkanPciDevice};

use super::protocol::{
    AudioReply, ControlReply, Envelope, EnvelopeKind, MAX_STREAM_ID, MAX_STREAMS, MAX_THREADS,
    PROTOCOL_VERSION, ShutdownMessage, SortformerDevice, SortformerModelInfo, StartMessage,
    StreamCommand, decode_audio_reply, decode_control_reply, encode_json, encode_push,
    read_envelope, write_envelope,
};
use super::{SortformerError, SortformerStreamConfig};

const REQUEST_CHANNEL_BOUND: usize = 8;
const READER_CHANNEL_BOUND: usize = 8;
const REPLY_CHANNEL_BOUND: usize = 1;
const POLL_SLICE: Duration = Duration::from_millis(10);
const WORKER_IDLE_POLL: Duration = Duration::from_millis(25);
const STDERR_BUFFER_BYTES: usize = 8_192;
const EXIT_REAP_GRACE: Duration = Duration::from_millis(500);

/// Process-level deadlines and CPU thread count for one Sortformer helper.
#[derive(Clone, Debug)]
pub struct SortformerHelperConfig {
    pub threads: u32,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    pub shutdown_timeout: Duration,
}

impl Default for SortformerHelperConfig {
    fn default() -> Self {
        Self {
            threads: 8,
            startup_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(3),
        }
    }
}

impl SortformerHelperConfig {
    pub fn validate(&self) -> Result<(), SortformerError> {
        if !(1..=MAX_THREADS).contains(&self.threads) {
            return Err(SortformerError::InvalidConfiguration(format!(
                "Sortformer helper thread count must be within 1..={MAX_THREADS}"
            )));
        }
        if self.startup_timeout.is_zero()
            || self.request_timeout.is_zero()
            || self.shutdown_timeout.is_zero()
        {
            return Err(SortformerError::InvalidConfiguration(
                "Sortformer helper timeouts must be positive".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
enum ReaderMessage {
    Envelope(Envelope),
    Ended,
}

#[derive(Debug)]
pub enum Outgoing {
    Control(Vec<u8>),
    Push { stream_id: u32, samples: Vec<f32> },
}

#[derive(Debug)]
pub enum HelperReply {
    Control(ControlReply),
    Audio(AudioReply),
}

struct PendingRequest {
    outgoing: Outgoing,
    reply: SyncSender<Result<HelperReply, SortformerError>>,
}

struct Connection {
    child: Child,
    stdin: Option<ChildStdin>,
    reader_rx: Receiver<Result<ReaderMessage, String>>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

fn drain_stderr<R: Read>(mut stderr: R) {
    let mut buffer = [0_u8; STDERR_BUFFER_BYTES];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    // Deliberately discard stderr: native ggml diagnostics can embed model or
    // source paths. Protocol error objects are already static and sanitized.
}

pub fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Connection {
    fn spawn(helper_exe: &Path, extra_env: &[(String, String)]) -> Result<Self, SortformerError> {
        if !helper_exe.is_file() {
            return Err(SortformerError::Unavailable(
                "the Sortformer helper executable was not found".to_owned(),
            ));
        }
        let mut command = Command::new(helper_exe);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|_| {
            SortformerError::Protocol("could not start the Sortformer helper".to_owned())
        })?;
        let Some(stdin) = child.stdin.take() else {
            kill_and_reap(&mut child);
            return Err(SortformerError::Protocol(
                "the helper has no stdin pipe".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(SortformerError::Protocol(
                "the helper has no stdout pipe".to_owned(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err(SortformerError::Protocol(
                "the helper has no stderr pipe".to_owned(),
            ));
        };

        let stderr_thread = thread::Builder::new()
            .name("sortformer-stderr".to_owned())
            .spawn(move || drain_stderr(stderr))
            .map_err(|_| {
                kill_and_reap(&mut child);
                SortformerError::Protocol("could not start the helper stderr drain".to_owned())
            })?;

        let (reader_tx, reader_rx) = mpsc::sync_channel(READER_CHANNEL_BOUND);
        let reader_spawn = thread::Builder::new()
            .name("sortformer-reader".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_envelope(&mut reader) {
                        Ok(Some(envelope)) => {
                            if reader_tx
                                .send(Ok(ReaderMessage::Envelope(envelope)))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => {
                            let _ = reader_tx.send(Ok(ReaderMessage::Ended));
                            break;
                        }
                        Err(error) => {
                            let _ = reader_tx.send(Err(error));
                            break;
                        }
                    }
                }
            });
        let Ok(reader_thread) = reader_spawn else {
            kill_and_reap(&mut child);
            let _ = stderr_thread.join();
            return Err(SortformerError::Protocol(
                "could not start the helper stdout reader".to_owned(),
            ));
        };

        Ok(Self {
            child,
            stdin: Some(stdin),
            reader_rx,
            reader_thread: Some(reader_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    fn send(&mut self, outgoing: &Outgoing) -> Result<(), SortformerError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(SortformerError::Protocol(
                "the helper stdin is closed".to_owned(),
            ));
        };
        match outgoing {
            Outgoing::Control(bytes) => write_envelope(stdin, EnvelopeKind::Control, bytes),
            Outgoing::Push { stream_id, samples } => {
                let payload = encode_push(*stream_id, samples)?;
                write_envelope(stdin, EnvelopeKind::Audio, &payload)
            }
        }
    }

    fn roundtrip(
        &mut self,
        outgoing: &Outgoing,
        timeout: Duration,
        stage: &'static str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<HelperReply, SortformerError> {
        self.send(outgoing)?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancelled() {
                return Err(SortformerError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SortformerError::Timeout(stage));
            }
            match self.reader_rx.recv_timeout(remaining.min(POLL_SLICE)) {
                Ok(Ok(ReaderMessage::Envelope(envelope))) => {
                    return Self::decode_reply(&envelope);
                }
                Ok(Ok(ReaderMessage::Ended)) | Err(RecvTimeoutError::Disconnected) => {
                    let code = self
                        .child
                        .try_wait()
                        .ok()
                        .flatten()
                        .and_then(|status| status.code());
                    return Err(SortformerError::Protocol(format!(
                        "the helper closed stdout unexpectedly (exit code {code:?})"
                    )));
                }
                Ok(Err(protocol_error)) => return Err(SortformerError::Protocol(protocol_error)),
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(SortformerError::Protocol(format!(
                            "the helper exited unexpectedly (code {:?})",
                            status.code()
                        )));
                    }
                }
            }
        }
    }

    fn decode_reply(envelope: &Envelope) -> Result<HelperReply, SortformerError> {
        match envelope.kind {
            EnvelopeKind::Control => match decode_control_reply(&envelope.payload)? {
                ControlReply::Error {
                    code,
                    message,
                    fatal,
                } => Err(SortformerError::Rejected {
                    code,
                    message,
                    fatal,
                }),
                other => Ok(HelperReply::Control(other)),
            },
            EnvelopeKind::Audio => decode_audio_reply(&envelope.payload).map(HelperReply::Audio),
        }
    }

    fn child_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    fn shutdown(mut self, timeout: Duration) {
        if !self.child_exited()
            && let Some(stdin) = self.stdin.take()
        {
            let mut stdin = stdin;
            if let Ok(bytes) = encode_json(&ShutdownMessage { kind: "shutdown" }) {
                let _ = write_envelope(&mut stdin, EnvelopeKind::Control, &bytes);
            }
            let _ = self.roundtrip_shutdown(stdin, timeout);
        }
        drop(self.stdin.take());
        if !self.child_exited() {
            kill_and_reap(&mut self.child);
        }
        drop(self.reader_rx);
        if let Some(reader) = self.reader_thread.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr_thread.take() {
            let _ = stderr.join();
        }
    }

    fn roundtrip_shutdown(
        &mut self,
        mut stdin: ChildStdin,
        timeout: Duration,
    ) -> Option<ChildStdin> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.child_exited() {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Some(stdin);
            }
            match self.reader_rx.recv_timeout(remaining.min(POLL_SLICE)) {
                Ok(Ok(ReaderMessage::Envelope(envelope))) => {
                    if matches!(
                        decode_control_reply(&envelope.payload),
                        Ok(ControlReply::Shutdown)
                    ) {
                        let _ = stdin.flush();
                        let reap_deadline = Instant::now() + EXIT_REAP_GRACE;
                        while Instant::now() < reap_deadline {
                            if self.child_exited() {
                                return None;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        return Some(stdin);
                    }
                }
                Ok(Err(_)) => return Some(stdin),
                Ok(Ok(ReaderMessage::Ended)) | Err(RecvTimeoutError::Disconnected) => {
                    return Some(stdin);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// One supervised Sortformer helper process serving independent streams.
pub struct SortformerHelperProcess {
    info: SortformerModelInfo,
    tx: Option<SyncSender<PendingRequest>>,
    worker: Option<JoinHandle<()>>,
    aborted: Arc<AtomicBool>,
}

impl SortformerHelperProcess {
    pub fn launch(
        helper_exe: &Path,
        model_path: &Path,
        selection: (ComputeBackend, Option<VulkanPciDevice>),
        stream: &SortformerStreamConfig,
        config: &SortformerHelperConfig,
        cancellation: &CancellationToken,
    ) -> Result<Self, SortformerError> {
        Self::launch_with_env(
            helper_exe,
            model_path,
            selection,
            stream,
            config,
            cancellation,
            &[],
        )
    }

    #[doc(hidden)]
    pub fn launch_with_env(
        helper_exe: &Path,
        model_path: &Path,
        selection: (ComputeBackend, Option<VulkanPciDevice>),
        stream: &SortformerStreamConfig,
        config: &SortformerHelperConfig,
        cancellation: &CancellationToken,
        extra_env: &[(String, String)],
    ) -> Result<Self, SortformerError> {
        let (backend, vulkan_device) = selection;
        config.validate()?;
        stream.validate()?;
        cancellation.check()?;
        let model = model_path.to_str().ok_or_else(|| {
            SortformerError::InvalidConfiguration(
                "the model path is not valid UTF-8 for the helper".to_owned(),
            )
        })?;
        let (device, device_id) = match backend {
            ComputeBackend::Cpu => ("cpu", None),
            ComputeBackend::Vulkan => ("vulkan", vulkan_device.map(|pci| pci.to_string())),
        };
        let start = encode_json(&StartMessage {
            kind: "start",
            protocol: PROTOCOL_VERSION,
            model,
            device,
            device_id,
            threads: config.threads,
            slice_samples: stream.slice_samples,
            lookahead_samples: stream.lookahead_samples,
            segment_history_seconds: stream.segment_history_seconds,
        })?;

        let mut connection = Connection::spawn(helper_exe, extra_env)?;
        let handshake = connection.roundtrip(
            &Outgoing::Control(start),
            config.startup_timeout,
            "model loading",
            &|| cancellation.is_cancelled(),
        );
        let info = match handshake {
            Ok(HelperReply::Control(ControlReply::Ready(info))) => {
                if let Err(error) = validate_ready(&info, backend, vulkan_device) {
                    connection.shutdown(Duration::from_millis(200));
                    return Err(error);
                }
                info
            }
            Ok(_) => {
                connection.shutdown(Duration::from_millis(200));
                return Err(SortformerError::Protocol(
                    "the helper did not reply with ready after start".to_owned(),
                ));
            }
            Err(error) => {
                connection.shutdown(Duration::from_millis(200));
                return Err(error);
            }
        };

        let (tx, rx) = mpsc::sync_channel(REQUEST_CHANNEL_BOUND);
        let aborted = Arc::new(AtomicBool::new(false));
        let worker_aborted = Arc::clone(&aborted);
        let worker_config = config.clone();
        let worker = thread::Builder::new()
            .name("sortformer-worker".to_owned())
            .spawn(move || run_worker(connection, &rx, &worker_config, &worker_aborted))
            .map_err(|_| {
                SortformerError::Protocol("could not start the Sortformer worker thread".to_owned())
            })?;

        Ok(Self {
            info,
            tx: Some(tx),
            worker: Some(worker),
            aborted,
        })
    }

    pub fn info(&self) -> &SortformerModelInfo {
        &self.info
    }

    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
    }

    pub fn request(
        &self,
        outgoing: Outgoing,
        cancellation: Option<&CancellationToken>,
    ) -> Result<HelperReply, SortformerError> {
        if self.is_aborted() {
            return Err(SortformerError::Protocol(
                "the Sortformer helper is stopped".to_owned(),
            ));
        }
        if let Some(token) = cancellation {
            token.check()?;
        }
        let tx = self.tx.as_ref().ok_or_else(|| {
            SortformerError::Protocol("the Sortformer helper has shut down".to_owned())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(REPLY_CHANNEL_BOUND);
        tx.try_send(PendingRequest {
            outgoing,
            reply: reply_tx,
        })
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => {
                SortformerError::Timeout("command queue admission (backpressure)")
            }
            mpsc::TrySendError::Disconnected(_) => {
                SortformerError::Protocol("the Sortformer helper has stopped".to_owned())
            }
        })?;
        loop {
            if let Some(token) = cancellation
                && token.is_cancelled()
            {
                self.abort();
                return Err(SortformerError::Cancelled);
            }
            match reply_rx.recv_timeout(POLL_SLICE) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(result) = reply_rx.try_recv() {
                        return result;
                    }
                    if self.is_aborted() {
                        return Err(SortformerError::Protocol(
                            "the Sortformer helper stopped".to_owned(),
                        ));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(SortformerError::Protocol(
                        "the Sortformer helper worker exited".to_owned(),
                    ));
                }
            }
        }
    }

    pub fn allocate_stream_id(&self, active: &[u32]) -> Result<u32, SortformerError> {
        if self.is_aborted() {
            return Err(SortformerError::Protocol(
                "the Sortformer helper is stopped".to_owned(),
            ));
        }
        if active.len() >= MAX_STREAMS {
            return Err(SortformerError::Protocol(
                "the Sortformer helper supports at most 16 concurrent streams".to_owned(),
            ));
        }
        (1..=MAX_STREAM_ID)
            .find(|id| !active.contains(id))
            .ok_or_else(|| SortformerError::Protocol("no free Sortformer stream id".to_owned()))
    }
}

impl Drop for SortformerHelperProcess {
    fn drop(&mut self) {
        self.aborted.store(true, Ordering::Release);
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    mut connection: Connection,
    rx: &Receiver<PendingRequest>,
    config: &SortformerHelperConfig,
    aborted: &AtomicBool,
) {
    loop {
        if aborted.load(Ordering::Acquire) {
            break;
        }
        match rx.recv_timeout(WORKER_IDLE_POLL) {
            Ok(request) => {
                let result = connection.roundtrip(
                    &request.outgoing,
                    config.request_timeout,
                    "Sortformer inference",
                    &|| aborted.load(Ordering::Acquire),
                );
                let fatal = aborted.load(Ordering::Acquire)
                    || match &result {
                        Err(error) => error.is_transport_fatal(),
                        _ => false,
                    };
                // Publish the bounded reply before flagging abort so a caller
                // waking on the abort flag always observes the true error.
                let _ = request.reply.send(result);
                if fatal {
                    aborted.store(true, Ordering::Release);
                }
                if fatal || connection.child_exited() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if connection.child_exited() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    connection.shutdown(config.shutdown_timeout);
}

/// Verify the `ready` handshake activated the exact requested backend and
/// device. Vulkan requests never silently fall back to CPU or another GPU.
pub fn validate_ready(
    info: &SortformerModelInfo,
    backend: ComputeBackend,
    vulkan_device: Option<VulkanPciDevice>,
) -> Result<(), SortformerError> {
    match backend {
        ComputeBackend::Cpu => {
            if info.device != "cpu" {
                return Err(SortformerError::Protocol(format!(
                    "the helper activated '{}' for a CPU assignment",
                    info.device
                )));
            }
        }
        ComputeBackend::Vulkan => {
            if info.device.is_empty() || matches!(info.device.as_str(), "cpu" | "ggml-cpu") {
                return Err(SortformerError::Protocol(
                    "the helper fell back to CPU for a Vulkan assignment".to_owned(),
                ));
            }
            if let Some(expected) = vulkan_device {
                let matches_id = info
                    .device_id
                    .as_deref()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(&expected.to_string()));
                if !matches_id {
                    return Err(SortformerError::Protocol(
                        "the helper did not activate the requested Vulkan PCI device".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Enumerate compute devices visible to the helper without loading a model.
pub fn enumerate_devices(
    helper_exe: &Path,
    config: &SortformerHelperConfig,
) -> Result<Vec<SortformerDevice>, SortformerError> {
    enumerate_devices_with_env(helper_exe, config, &[])
}

#[doc(hidden)]
pub fn enumerate_devices_with_env(
    helper_exe: &Path,
    config: &SortformerHelperConfig,
    extra_env: &[(String, String)],
) -> Result<Vec<SortformerDevice>, SortformerError> {
    config.validate()?;
    let mut connection = Connection::spawn(helper_exe, extra_env)?;
    let reply = connection.roundtrip(
        &Outgoing::Control(b"{\"type\":\"list_devices\"}".to_vec()),
        config.startup_timeout,
        "device enumeration",
        &|| false,
    );
    connection.shutdown(config.shutdown_timeout.min(Duration::from_millis(500)));
    match reply {
        Ok(HelperReply::Control(ControlReply::Devices(devices))) => Ok(devices),
        Ok(_) => Err(SortformerError::Protocol(
            "unexpected reply to list_devices".to_owned(),
        )),
        Err(error) => Err(error),
    }
}

pub fn encode_stream_command(
    kind: &'static str,
    stream_id: u32,
) -> Result<Vec<u8>, SortformerError> {
    super::protocol::validate_stream_id(stream_id)?;
    encode_json(&StreamCommand { kind, stream_id })
}
