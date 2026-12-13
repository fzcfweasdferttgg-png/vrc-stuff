//! Safe Rust parent adapter for the optional `hex-vrc-vad-helper` (vad.cpp)
//! behind the same [`FrameEngine`] boundary as transcribe.cpp VAD.
//!
//! - **Explicit catalog provider:** [`VadCppModel`] is constructed only when
//!   `model_catalog` resolves a VAD record whose provider is
//!   `InferenceProvider::VadCpp`. CPU uses vad.cpp's built-in kernels; Vulkan
//!   resolves an optional persistent PCI device id through the helper's live
//!   ggml device list, and missing devices or modules fail explicitly rather
//!   than silently falling back to CPU.
//! - **Causal single-output speech only:** the HXVD v1 `ready` handshake must
//!   report protocol 1, 16 kHz, `output_kind == "speech"`, `output_count == 1`,
//!   and `max_lookahead_samples == 0` for a known causal architecture
//!   (`silero` or `firered`). Diarization, smart-turn, and lookahead models
//!   are rejected before any stream is opened.
//! - **Bounded process supervision:** one helper process owns one verified
//!   model. A dedicated worker thread owns the child, a bounded request queue,
//!   a bounded stdout reader thread, and an always-drained stderr thread. Every
//!   request has a deadline; timeouts or fatal protocol errors kill and reap
//!   the child. Dropping the last model/engine reference shuts the worker down
//!   gracefully (or kills and reaps it) and joins every thread.
//! - **Independent streams:** equal self/peer model keys share one
//!   [`VadCppModel`] and open independent `stream_id`s with separate frame
//!   trackers and recurrent state. Resetting or closing one stream never
//!   disturbs the other.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::artifact::{ArtifactSpec, verify_file};
use crate::model_catalog::{InferenceProvider, ModelRole};
use crate::model_import::GgufRoleValidator;
use crate::resample::TARGET_SAMPLE_RATE;
use crate::transcribe::{BackendSelection, CpuGgufRoleValidator};
use crate::vad_runtime::{FrameEngine, VadError, VadGating, VadGatingConfig};

pub use crate::domain::DeviceSummary;

/// Executable name of the optional vad.cpp helper in the portable layout.
pub const VAD_HELPER_EXECUTABLE: &str = "hex-vrc-vad-helper.exe";
/// Subdirectory under `native/` holding the helper and its license notices.
pub const VAD_HELPER_SUBDIR: &str = "vad";

const MAGIC: &[u8; 4] = b"HXVD";
const PROTOCOL_VERSION: u16 = 1;
const KIND_CONTROL: u16 = 1;
const KIND_AUDIO: u16 = 2;
const HEADER_LEN: usize = 12;
const MAX_CONTROL_BYTES: usize = 16 * 1024;
const MAX_PUSH_SAMPLES: usize = 65_536;
const MAX_AUDIO_PAYLOAD: usize = 8 + MAX_PUSH_SAMPLES * 4;
const MAX_STREAMS: usize = 16;
const MAX_STREAM_ID: u32 = 65_535;
const MAX_THREADS: u32 = 64;

const READER_CHANNEL_BOUND: usize = 8;
const REQUEST_CHANNEL_BOUND: usize = 8;
const REPLY_CHANNEL_BOUND: usize = 1;
const POLL_SLICE: Duration = Duration::from_millis(10);
const WORKER_IDLE_POLL: Duration = Duration::from_millis(25);
const STDERR_BUFFER_BYTES: usize = 8192;
const MAX_HELPER_CODE_CHARS: usize = 64;
const MAX_HELPER_MESSAGE_CHARS: usize = 256;

/// How to launch and supervise one `hex-vrc-vad-helper` process.
#[derive(Clone, Debug)]
pub struct VadHelperConfig {
    /// CPU inference threads passed to `start` (1..=64).
    pub threads: u32,
    /// Deadline for the `start` / model-load handshake.
    pub startup_timeout: Duration,
    /// Deadline for one stream command or exact-hop push.
    pub request_timeout: Duration,
    /// Grace period for the `shutdown` handshake before kill + reap.
    pub shutdown_timeout: Duration,
}

impl Default for VadHelperConfig {
    fn default() -> Self {
        Self {
            threads: 4,
            startup_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(2),
        }
    }
}

impl VadHelperConfig {
    fn validate(&self) -> Result<(), VadCppError> {
        if !(1..=MAX_THREADS).contains(&self.threads) {
            return Err(VadCppError::Protocol(
                "vad.cpp helper thread count must be between 1 and 64".into(),
            ));
        }
        if self.startup_timeout.is_zero()
            || self.request_timeout.is_zero()
            || self.shutdown_timeout.is_zero()
        {
            return Err(VadCppError::Protocol(
                "vad.cpp helper timeouts must be positive".into(),
            ));
        }
        Ok(())
    }
}

/// Sanitized failure of the vad.cpp helper adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VadCppError {
    /// The optional helper executable is not present in `native/vad/`.
    Unavailable,
    /// The caller cancelled model loading.
    Cancelled,
    /// A bounded startup or request deadline expired.
    Timeout(&'static str),
    /// The helper returned a sanitized protocol error object. `fatal`
    /// preserves the wire flag even if a misbehaving helper keeps running.
    Rejected {
        code: String,
        message: String,
        fatal: bool,
    },
    /// Framing/JSON violation, unexpected response, or early child exit.
    Protocol(String),
}

impl VadCppError {
    pub const fn is_transport_fatal(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_)
                | Self::Protocol(_)
                | Self::Cancelled
                | Self::Rejected { fatal: true, .. }
        )
    }
}

impl fmt::Display for VadCppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => write!(
                formatter,
                "the optional vad.cpp helper ({VAD_HELPER_SUBDIR}/{VAD_HELPER_EXECUTABLE}) is not installed"
            ),
            Self::Cancelled => write!(formatter, "vad.cpp model loading was cancelled"),
            Self::Timeout(stage) => write!(formatter, "vad.cpp helper timed out during {stage}"),
            Self::Rejected {
                code,
                message,
                fatal,
            } => {
                let kind = if *fatal { "fatal error" } else { "error" };
                write!(
                    formatter,
                    "vad.cpp helper reported a {kind} ({code}): {message}"
                )
            }
            Self::Protocol(message) => {
                write!(formatter, "vad.cpp helper protocol failure: {message}")
            }
        }
    }
}

impl std::error::Error for VadCppError {}

/// Validated model facts from the HXVD v1 `ready` handshake.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VadModelInfo {
    pub arch: String,
    /// Actual device activated by vad.cpp (`"cpu"` or a ggml device such as
    /// `"Vulkan0"`).
    pub device: String,
    pub device_description: String,
    /// Persistent PCI bus identifier reported by ggml, when available.
    pub device_id: Option<String>,
    pub sample_rate: u32,
    pub hop_samples: u32,
    pub warmup_samples: u32,
}

/// Resolve the portable helper path beside the install root.
pub fn vad_helper_path(native_dir: &Path) -> PathBuf {
    native_dir
        .join(VAD_HELPER_SUBDIR)
        .join(VAD_HELPER_EXECUTABLE)
}

/// Resolve the shipped helper first; in a development checkout where the
/// binary runs from `target/<profile>/`, also accept the CMake output under
/// `<workspace>/native/vad_helper/build/`. Paths are derived from the running
/// executable and injected `native_dir`, never from `CARGO_MANIFEST_DIR`.
pub fn resolve_vad_helper(native_dir: &Path) -> PathBuf {
    let packaged = vad_helper_path(native_dir);
    if packaged.is_file() {
        return packaged;
    }
    if let Some(dev) = dev_helper_path(native_dir) {
        return dev;
    }
    packaged
}

fn dev_helper_path(native_dir: &Path) -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    for ancestor in executable.ancestors().skip(1) {
        if ancestor.file_name().is_some_and(|name| name == "target") {
            let candidate = ancestor
                .parent()?
                .join("native")
                .join("vad_helper")
                .join("build")
                .join(VAD_HELPER_EXECUTABLE);
            return candidate.is_file().then_some(candidate);
        }
    }
    // Also allow a caller that points `native_dir` at a staged directory
    // inside the workspace (for example `<root>/target/debug/native`).
    let candidate = native_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|root| {
            root.join("native")
                .join("vad_helper")
                .join("build")
                .join(VAD_HELPER_EXECUTABLE)
        });
    candidate.filter(|path| path.is_file())
}

// ---------------------------------------------------------------------------
// HXVD v1 wire codec (safe, bounded)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EnvelopeKind {
    Control,
    Audio,
}

impl EnvelopeKind {
    fn from_raw(raw: u16) -> Result<Self, String> {
        match raw {
            KIND_CONTROL => Ok(Self::Control),
            KIND_AUDIO => Ok(Self::Audio),
            _ => Err("unknown envelope kind".to_owned()),
        }
    }

    const fn raw(self) -> u16 {
        match self {
            Self::Control => KIND_CONTROL,
            Self::Audio => KIND_AUDIO,
        }
    }
}

#[derive(Debug)]
struct Envelope {
    kind: EnvelopeKind,
    payload: Vec<u8>,
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
fn write_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut array = [0_u8; 8];
    array.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(array)
}

fn read_envelope<R: Read>(reader: &mut R) -> Result<Option<Envelope>, String> {
    let mut header = [0_u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err("truncated envelope header".to_owned()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("could not read the helper response header".to_owned()),
        }
    }
    if &header[..4] != MAGIC {
        return Err("response magic is not HXVD".to_owned());
    }
    let version = read_u16(&header[4..6]);
    if version != PROTOCOL_VERSION {
        return Err(format!("unsupported helper envelope version {version}"));
    }
    let kind = EnvelopeKind::from_raw(read_u16(&header[6..8]))?;
    let length = read_u32(&header[8..12]) as usize;
    let max_len = match kind {
        EnvelopeKind::Control => MAX_CONTROL_BYTES,
        EnvelopeKind::Audio => MAX_AUDIO_PAYLOAD,
    };
    if length > max_len {
        return Err("helper response payload exceeds the protocol limit".to_owned());
    }
    let mut payload = vec![0_u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|_| "truncated helper response payload".to_owned())?;
    Ok(Some(Envelope { kind, payload }))
}

fn write_envelope<W: Write>(
    writer: &mut W,
    kind: EnvelopeKind,
    payload: &[u8],
) -> Result<(), VadCppError> {
    let length = u32::try_from(payload.len())
        .map_err(|_| VadCppError::Protocol("outgoing payload is too large".into()))?;
    let mut header = [0_u8; HEADER_LEN];
    header[..4].copy_from_slice(MAGIC);
    header[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&kind.raw().to_le_bytes());
    header[8..12].copy_from_slice(&length.to_le_bytes());
    writer
        .write_all(&header)
        .and_then(|()| writer.write_all(payload))
        .and_then(|()| writer.flush())
        .map_err(|_| VadCppError::Protocol("could not write to the helper stdin".to_owned()))
}

fn encode_push(stream_id: u32, samples: &[f32]) -> Result<Vec<u8>, VadCppError> {
    if !(1..=MAX_STREAM_ID).contains(&stream_id) {
        return Err(VadCppError::Protocol("invalid stream id".to_owned()));
    }
    if samples.is_empty() || samples.len() > MAX_PUSH_SAMPLES {
        return Err(VadCppError::Protocol(
            "push sample count is out of range".to_owned(),
        ));
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(VadCppError::Protocol(
            "push samples must be finite".to_owned(),
        ));
    }
    let mut payload = Vec::with_capacity(8 + samples.len() * 4);
    write_u32(&mut payload, stream_id);
    write_u32(
        &mut payload,
        u32::try_from(samples.len())
            .map_err(|_| VadCppError::Protocol("push sample count overflow".into()))?,
    );
    for &sample in samples {
        payload.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(payload)
}

#[derive(Debug)]
struct AudioReply {
    stream_id: u32,
    first_frame: u64,
    probs: Vec<f32>,
}

fn decode_audio_reply(payload: &[u8]) -> Result<AudioReply, VadCppError> {
    if payload.len() < 16 {
        return Err(VadCppError::Protocol(
            "audio reply is shorter than 16 bytes".to_owned(),
        ));
    }
    let stream_id = read_u32(&payload[0..4]);
    let first_frame = read_u64(&payload[4..12]);
    let frame_count = read_u32(&payload[12..16]) as usize;
    if !(1..=MAX_STREAM_ID).contains(&stream_id)
        || frame_count > MAX_PUSH_SAMPLES
        || payload.len() != 16 + frame_count * 4
    {
        return Err(VadCppError::Protocol(
            "audio reply header does not match its payload length".to_owned(),
        ));
    }
    let mut probs = Vec::with_capacity(frame_count);
    for chunk in payload[16..].as_chunks::<4>().0 {
        let bits = u32::from_le_bytes(*chunk);
        let prob = f32::from_bits(bits);
        if !prob.is_finite() || !(-1e-6..=1.0 + 1e-6).contains(&prob) {
            return Err(VadCppError::Protocol(
                "audio reply contained an invalid probability".to_owned(),
            ));
        }
        probs.push(prob.clamp(0.0, 1.0));
    }
    Ok(AudioReply {
        stream_id,
        first_frame,
        probs,
    })
}

#[derive(Debug)]
enum ControlReply {
    Ready(VadModelInfo),
    Devices(Vec<DeviceSummary>),
    StreamCreated(u32),
    StreamReset,
    StreamClosed,
    Shutdown,
    Error {
        code: String,
        message: String,
        fatal: bool,
    },
}

fn control_type<'a>(value: &'a Value, field: &str) -> Result<&'a str, VadCppError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| VadCppError::Protocol(format!("control reply is missing '{field}'")))
}

fn control_u32(value: &Value, field: &str) -> Result<u32, VadCppError> {
    let number = value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| VadCppError::Protocol(format!("control reply is missing '{field}'")))?;
    u32::try_from(number)
        .map_err(|_| VadCppError::Protocol(format!("control reply '{field}' is out of range")))
}

fn control_stream_id(value: &Value) -> Result<u32, VadCppError> {
    let id = control_u32(value, "stream_id")?;
    if !(1..=MAX_STREAM_ID).contains(&id) {
        return Err(VadCppError::Protocol(
            "control reply carried an invalid stream_id".to_owned(),
        ));
    }
    Ok(id)
}

fn decode_control_reply(payload: &[u8]) -> Result<ControlReply, VadCppError> {
    if payload.len() > MAX_CONTROL_BYTES {
        return Err(VadCppError::Protocol(
            "control reply is too large".to_owned(),
        ));
    }
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| VadCppError::Protocol("control reply is not valid JSON".to_owned()))?;
    if !value.is_object() {
        return Err(VadCppError::Protocol(
            "control reply must be a JSON object".to_owned(),
        ));
    }
    match control_type(&value, "type")? {
        "ready" => {
            if control_u32(&value, "protocol")? != u32::from(PROTOCOL_VERSION) {
                return Err(VadCppError::Protocol(
                    "helper reported an unsupported protocol version".to_owned(),
                ));
            }
            let arch = control_type(&value, "arch")?.to_owned();
            if !matches!(arch.as_str(), "silero" | "firered") {
                return Err(VadCppError::Protocol(
                    "helper reported an unsupported VAD architecture".to_owned(),
                ));
            }
            if control_type(&value, "output_kind")? != "speech"
                || control_u32(&value, "output_count")? != 1
                || control_u32(&value, "max_lookahead_samples")? != 0
            {
                return Err(VadCppError::Protocol(
                    "helper reported a non-causal or non-speech VAD output".to_owned(),
                ));
            }
            let sample_rate = control_u32(&value, "sample_rate")?;
            let hop_samples = control_u32(&value, "hop_samples")?;
            if sample_rate != TARGET_SAMPLE_RATE
                || hop_samples == 0
                || hop_samples > MAX_PUSH_SAMPLES as u32
            {
                return Err(VadCppError::Protocol(
                    "helper reported invalid VAD sample rate or hop size".to_owned(),
                ));
            }
            let warmup_samples = match value.get("warmup_samples") {
                None => 0,
                Some(_) => control_u32(&value, "warmup_samples")?,
            };
            let device = control_type(&value, "device")?.to_owned();
            let device_description = value
                .get("device_description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let device_id = match value.get("device_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
                Some(_) => {
                    return Err(VadCppError::Protocol(
                        "helper reported an invalid device_id".to_owned(),
                    ));
                }
            };
            Ok(ControlReply::Ready(VadModelInfo {
                arch,
                device,
                device_description,
                device_id,
                sample_rate,
                hop_samples,
                warmup_samples,
            }))
        }
        "devices" => {
            if control_u32(&value, "protocol")? != u32::from(PROTOCOL_VERSION) {
                return Err(VadCppError::Protocol(
                    "helper reported an unsupported protocol version".to_owned(),
                ));
            }
            let raw_devices = value
                .get("devices")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    VadCppError::Protocol("devices reply is missing its list".to_owned())
                })?;
            let mut devices = Vec::with_capacity(raw_devices.len().min(64));
            for entry in raw_devices.iter().take(64) {
                let kind = control_type(entry, "backend")?.to_ascii_lowercase();
                let device_type = control_type(entry, "device_type")?.to_owned();
                let device_id = match entry.get("device_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
                    Some(_) => {
                        return Err(VadCppError::Protocol(
                            "helper reported an invalid device_id".to_owned(),
                        ));
                    }
                };
                devices.push(DeviceSummary {
                    name: control_type(entry, "name")?.to_owned(),
                    description: entry
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    kind,
                    device_type,
                    device_id,
                    memory_total: entry
                        .get("memory_total")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    memory_free: entry
                        .get("memory_free")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                });
            }
            Ok(ControlReply::Devices(devices))
        }
        "stream_created" => Ok(ControlReply::StreamCreated(control_stream_id(&value)?)),
        "stream_reset" => {
            control_stream_id(&value)?;
            Ok(ControlReply::StreamReset)
        }
        "stream_closed" => {
            control_stream_id(&value)?;
            Ok(ControlReply::StreamClosed)
        }
        "shutdown" => Ok(ControlReply::Shutdown),
        "error" => {
            let raw_code = value.get("code").and_then(Value::as_str).unwrap_or("error");
            let raw_message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the helper reported an error");
            let fatal = value.get("fatal").and_then(Value::as_bool).unwrap_or(true);
            let (code, message) = sanitize_helper_error(raw_code, raw_message);
            Ok(ControlReply::Error {
                code,
                message,
                fatal,
            })
        }
        _ => Err(VadCppError::Protocol(
            "helper sent an unknown control reply type".to_owned(),
        )),
    }
}

fn sanitize_helper_error(raw_code: &str, raw_message: &str) -> (String, String) {
    let code: String = raw_code
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .take(MAX_HELPER_CODE_CHARS)
        .collect();
    let code = if code.is_empty() {
        "error".to_owned()
    } else {
        code
    };
    let has_path = raw_message.contains(":\\")
        || raw_message.contains(":/")
        || raw_message.contains('/')
        || raw_message.contains('\\');
    let message = if has_path {
        "the helper reported a model or runtime error".to_owned()
    } else {
        raw_message
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_HELPER_MESSAGE_CHARS)
            .collect()
    };
    let message = if message.trim().is_empty() {
        "the helper reported an error".to_owned()
    } else {
        message
    };
    (code, message)
}

#[derive(Serialize)]
struct StartMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    protocol: u16,
    model: String,
    device: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<String>,
    threads: u32,
}

#[derive(Serialize)]
struct StreamMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    stream_id: u32,
}

#[derive(Serialize)]
struct ShutdownMessage {
    #[serde(rename = "type")]
    kind: &'static str,
}

fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, VadCppError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| VadCppError::Protocol("could not encode a control message".to_owned()))?;
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(VadCppError::Protocol(
            "control message exceeds 16 KiB".to_owned(),
        ));
    }
    Ok(bytes)
}

fn encode_stream_command(kind: &'static str, stream_id: u32) -> Result<Vec<u8>, VadCppError> {
    if !(1..=MAX_STREAM_ID).contains(&stream_id) {
        return Err(VadCppError::Protocol("invalid stream id".to_owned()));
    }
    encode_json(&StreamMessage { kind, stream_id })
}

// ---------------------------------------------------------------------------
// Child process + worker supervision
// ---------------------------------------------------------------------------

enum ReaderMessage {
    Envelope(Envelope),
    Ended,
}

enum Outgoing {
    Control(Vec<u8>),
    Push { stream_id: u32, samples: Vec<f32> },
}

enum HelperReply {
    Control(ControlReply),
    Audio(AudioReply),
}

struct PendingRequest {
    outgoing: Outgoing,
    reply: SyncSender<Result<HelperReply, VadCppError>>,
}

struct Connection {
    child: Child,
    stdin: Option<ChildStdin>,
    reader_rx: Receiver<Result<ReaderMessage, String>>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<StderrStats>>,
}

#[derive(Default)]
struct StderrStats {
    lines: u64,
    bytes: u64,
}

fn drain_stderr<R: Read>(mut stderr: R) -> StderrStats {
    let mut stats = StderrStats::default();
    let mut buffer = [0_u8; STDERR_BUFFER_BYTES];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                stats.bytes = stats.bytes.saturating_add(count as u64);
                stats.lines = stats.lines.saturating_add(
                    buffer[..count]
                        .iter()
                        .filter(|&&byte| byte == b'\n')
                        .count() as u64,
                );
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // Content is deliberately discarded: native ggml diagnostics can mention
    // filesystem paths, and protocol errors carry the sanitized failure.
    stats
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl Connection {
    fn send(&mut self, outgoing: &Outgoing) -> Result<(), VadCppError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(VadCppError::Protocol(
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
        cancelled: Option<&AtomicBool>,
    ) -> Result<HelperReply, VadCppError> {
        self.send(outgoing)?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(VadCppError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(VadCppError::Timeout(stage));
            }
            let wait = remaining.min(POLL_SLICE);
            match self.reader_rx.recv_timeout(wait) {
                Ok(Ok(ReaderMessage::Envelope(envelope))) => {
                    return Self::decode_reply(envelope);
                }
                Ok(Ok(ReaderMessage::Ended)) | Err(RecvTimeoutError::Disconnected) => {
                    let code = self
                        .child
                        .try_wait()
                        .ok()
                        .flatten()
                        .and_then(|status| status.code());
                    return Err(VadCppError::Protocol(format!(
                        "the helper closed stdout unexpectedly (exit code {code:?})"
                    )));
                }
                Ok(Err(protocol_error)) => return Err(VadCppError::Protocol(protocol_error)),
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(VadCppError::Protocol(format!(
                            "the helper exited unexpectedly (code {:?})",
                            status.code()
                        )));
                    }
                }
            }
        }
    }

    fn decode_reply(envelope: Envelope) -> Result<HelperReply, VadCppError> {
        match envelope.kind {
            EnvelopeKind::Control => {
                let reply = decode_control_reply(&envelope.payload)?;
                match reply {
                    ControlReply::Error {
                        code,
                        message,
                        fatal,
                    } => Err(VadCppError::Rejected {
                        code,
                        message,
                        fatal,
                    }),
                    other => Ok(HelperReply::Control(other)),
                }
            }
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
        // Dropping the receiver unblocks a reader thread that might otherwise
        // be parked on a full bounded channel (for example a flooding child).
        drop(self.reader_rx);
        if let Some(reader) = self.reader_thread.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr_thread.take()
            && let Ok(stats) = stderr.join()
        {
            log::debug!(
                target: "vad_cpp_helper",
                "vad.cpp helper stderr drained ({} bytes, {} lines)",
                stats.bytes,
                stats.lines
            );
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
                        let reap_deadline = Instant::now() + Duration::from_millis(500);
                        while Instant::now() < reap_deadline {
                            if self.child_exited() {
                                return None;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        return Some(stdin);
                    }
                }
                Ok(_) => return Some(stdin),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Some(stdin),
            }
        }
    }
}

/// Verify that the helper activated the exact requested backend/device rather
/// than silently falling back to CPU or to another GPU.
fn validate_ready_device(
    info: &VadModelInfo,
    selection: &BackendSelection,
) -> Result<(), VadCppError> {
    match selection {
        BackendSelection::Cpu => {
            if info.device != "cpu" {
                return Err(VadCppError::Protocol(format!(
                    "vad.cpp helper activated '{}' for a CPU assignment",
                    info.device
                )));
            }
        }
        BackendSelection::Vulkan { device_id } => {
            if info.device.is_empty() || matches!(info.device.as_str(), "cpu" | "ggml-cpu") {
                return Err(VadCppError::Protocol(
                    "vad.cpp helper fell back to CPU for a Vulkan assignment".to_owned(),
                ));
            }
            if let Some(expected) = device_id {
                let matches_id = info
                    .device_id
                    .as_deref()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected));
                if !matches_id {
                    return Err(VadCppError::Protocol(
                        "vad.cpp helper did not activate the requested Vulkan device id".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Enumerate compute devices visible to the vad.cpp helper (including its
/// loadable Vulkan module) without loading a model.
pub fn enumerate_helper_devices(helper_exe: &Path) -> Result<Vec<DeviceSummary>, VadCppError> {
    enumerate_helper_devices_with_env(helper_exe, &[], VadHelperConfig::default().startup_timeout)
}

fn enumerate_helper_devices_with_env(
    helper_exe: &Path,
    extra_env: &[(String, String)],
    timeout: Duration,
) -> Result<Vec<DeviceSummary>, VadCppError> {
    if !helper_exe.is_file() {
        return Err(VadCppError::Unavailable);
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
    let mut child = command
        .spawn()
        .map_err(|_| VadCppError::Protocol("could not start the vad.cpp helper".to_owned()))?;
    let Some(stdin) = child.stdin.take() else {
        kill_and_reap(&mut child);
        return Err(VadCppError::Protocol(
            "the helper has no stdin pipe".to_owned(),
        ));
    };
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(VadCppError::Protocol(
            "the helper has no stdout pipe".to_owned(),
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        kill_and_reap(&mut child);
        return Err(VadCppError::Protocol(
            "the helper has no stderr pipe".to_owned(),
        ));
    };
    let stderr_thread = thread::Builder::new()
        .name("vad-cpp-stderr".to_owned())
        .spawn(move || drain_stderr(stderr))
        .map_err(|_| {
            kill_and_reap(&mut child);
            VadCppError::Protocol("could not start the helper stderr drain".to_owned())
        })?;
    let (reader_tx, reader_rx) = mpsc::sync_channel(READER_CHANNEL_BOUND);
    let reader_thread = match thread::Builder::new()
        .name("vad-cpp-reader".to_owned())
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
        }) {
        Ok(handle) => handle,
        Err(_) => {
            kill_and_reap(&mut child);
            let _ = stderr_thread.join();
            return Err(VadCppError::Protocol(
                "could not start the helper stdout reader".to_owned(),
            ));
        }
    };
    let mut connection = Connection {
        child,
        stdin: Some(stdin),
        reader_rx,
        reader_thread: Some(reader_thread),
        stderr_thread: Some(stderr_thread),
    };
    let reply = connection.roundtrip(
        &Outgoing::Control(b"{\"type\":\"list_devices\"}".to_vec()),
        timeout,
        "device enumeration",
        None,
    );
    connection.shutdown(Duration::from_millis(500));
    match reply {
        Ok(HelperReply::Control(ControlReply::Devices(devices))) => Ok(devices),
        Ok(_) => Err(VadCppError::Protocol(
            "unexpected reply to list_devices".to_owned(),
        )),
        Err(error) => Err(error),
    }
}

/// One supervised `hex-vrc-vad-helper` process serving independent streams.
struct VadHelperProcess {
    info: VadModelInfo,
    tx: Option<SyncSender<PendingRequest>>,
    worker: Option<JoinHandle<()>>,
    /// Shared poison/cancellation flag. Setting it interrupts an in-flight
    /// worker roundtrip within one poll slice so the worker kills and reaps
    /// the child instead of leaving a suspect native session alive.
    aborted: Arc<AtomicBool>,
}

impl VadHelperProcess {
    fn launch(
        helper_exe: &Path,
        model_path: &Path,
        selection: &BackendSelection,
        config: &VadHelperConfig,
        cancelled: &AtomicBool,
        extra_env: &[(String, String)],
    ) -> Result<Arc<Self>, VadCppError> {
        config.validate()?;
        if !helper_exe.is_file() {
            return Err(VadCppError::Unavailable);
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(VadCppError::Cancelled);
        }
        let model = model_path.to_str().ok_or_else(|| {
            VadCppError::Protocol("the model path is not valid UTF-8 for the helper".to_owned())
        })?;
        let (device, device_id) = match selection {
            BackendSelection::Cpu => ("cpu", None),
            BackendSelection::Vulkan { device_id } => ("vulkan", device_id.clone()),
        };
        let start = encode_json(&StartMessage {
            kind: "start",
            protocol: PROTOCOL_VERSION,
            model: model.to_owned(),
            device,
            device_id,
            threads: config.threads,
        })?;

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
        let mut child = command
            .spawn()
            .map_err(|_| VadCppError::Protocol("could not start the vad.cpp helper".to_owned()))?;
        let Some(stdin) = child.stdin.take() else {
            kill_and_reap(&mut child);
            return Err(VadCppError::Protocol(
                "the helper has no stdin pipe".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(VadCppError::Protocol(
                "the helper has no stdout pipe".to_owned(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err(VadCppError::Protocol(
                "the helper has no stderr pipe".to_owned(),
            ));
        };

        let stderr_thread = thread::Builder::new()
            .name("vad-cpp-stderr".to_owned())
            .spawn(move || drain_stderr(stderr))
            .map_err(|_| {
                kill_and_reap(&mut child);
                VadCppError::Protocol("could not start the helper stderr drain".to_owned())
            })?;

        let (reader_tx, reader_rx) = mpsc::sync_channel(READER_CHANNEL_BOUND);
        let reader_thread = match thread::Builder::new()
            .name("vad-cpp-reader".to_owned())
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
            }) {
            Ok(handle) => handle,
            Err(_) => {
                kill_and_reap(&mut child);
                let _ = stderr_thread.join();
                return Err(VadCppError::Protocol(
                    "could not start the helper stdout reader".to_owned(),
                ));
            }
        };

        let mut connection = Connection {
            child,
            stdin: Some(stdin),
            reader_rx,
            reader_thread: Some(reader_thread),
            stderr_thread: Some(stderr_thread),
        };

        let handshake = connection.roundtrip(
            &Outgoing::Control(start),
            config.startup_timeout,
            "model loading",
            Some(cancelled),
        );
        let info = match handshake {
            Ok(HelperReply::Control(ControlReply::Ready(info))) => {
                if let Err(error) = validate_ready_device(&info, selection) {
                    connection.shutdown(Duration::from_millis(200));
                    return Err(error);
                }
                info
            }
            Ok(_) => {
                connection.shutdown(Duration::from_millis(200));
                return Err(VadCppError::Protocol(
                    "the helper did not reply with ready after start".to_owned(),
                ));
            }
            Err(error) => {
                connection.shutdown(Duration::from_millis(200));
                return Err(error);
            }
        };

        let (tx, rx) = mpsc::sync_channel(REQUEST_CHANNEL_BOUND);
        let worker_config = config.clone();
        let aborted = Arc::new(AtomicBool::new(false));
        let worker_aborted = Arc::clone(&aborted);
        let worker = thread::Builder::new()
            .name("vad-cpp-worker".to_owned())
            .spawn(move || run_worker(connection, rx, worker_config, &worker_aborted))
            .map_err(|_| {
                VadCppError::Protocol("could not start the vad.cpp worker thread".to_owned())
            })?;

        Ok(Arc::new(Self {
            info,
            tx: Some(tx),
            worker: Some(worker),
            aborted,
        }))
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Poison the connection so the worker kills the child and every later
    /// request fails fast without touching suspect native stream state.
    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
    }

    fn request(&self, outgoing: Outgoing) -> Result<HelperReply, VadCppError> {
        if self.is_aborted() {
            return Err(VadCppError::Protocol(
                "the vad.cpp helper is stopped".to_owned(),
            ));
        }
        let tx = self.tx.as_ref().ok_or(VadCppError::Protocol(
            "the vad.cpp helper is shut down".to_owned(),
        ))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(REPLY_CHANNEL_BOUND);
        tx.try_send(PendingRequest {
            outgoing,
            reply: reply_tx,
        })
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => VadCppError::Timeout("request queue admission"),
            mpsc::TrySendError::Disconnected(_) => {
                VadCppError::Protocol("the vad.cpp helper has stopped".to_owned())
            }
        })?;
        reply_rx
            .recv()
            .map_err(|_| VadCppError::Protocol("the vad.cpp helper worker exited".to_owned()))?
    }
}

impl Drop for VadHelperProcess {
    fn drop(&mut self) {
        // Interrupt any in-flight roundtrip, then disconnect the last sender
        // so the worker runs its bounded shutdown -> kill/reap -> join sequence.
        self.aborted.store(true, Ordering::Release);
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    mut connection: Connection,
    rx: Receiver<PendingRequest>,
    config: VadHelperConfig,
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
                    "VAD inference",
                    Some(aborted),
                );
                let fatal = aborted.load(Ordering::Acquire)
                    || match &result {
                        Err(error) => error.is_transport_fatal(),
                        _ => false,
                    };
                if fatal {
                    // Mark poisoned before waking the caller so subsequent
                    // requests fail fast even if the child never exits.
                    aborted.store(true, Ordering::Release);
                }
                let _ = request.reply.send(result);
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

// ---------------------------------------------------------------------------
// Model + FrameEngine implementation
// ---------------------------------------------------------------------------

/// A verified causal VAD GGUF loaded once in one `hex-vrc-vad-helper` process.
pub struct VadCppModel {
    process: Arc<VadHelperProcess>,
    streams: Arc<Mutex<BTreeSet<u32>>>,
}

impl VadCppModel {
    /// Verify exact artifact identity, then load it through the vad.cpp helper
    /// on the selected CPU or Vulkan device. Missing Vulkan devices or modules
    /// fail explicitly, never downgrading to CPU.
    pub fn load_verified_on(
        path: &Path,
        spec: &ArtifactSpec,
        selection: &BackendSelection,
        helper_exe: &Path,
        config: &VadHelperConfig,
        cancelled: &AtomicBool,
    ) -> Result<Self, VadCppError> {
        verify_file(path, spec, cancelled).map_err(|error| {
            if cancelled.load(Ordering::Acquire) {
                VadCppError::Cancelled
            } else {
                VadCppError::Protocol(format!("VAD artifact verification failed: {error}"))
            }
        })?;
        Self::load_on(path, selection, helper_exe, config, cancelled)
    }

    /// Load an unverified VAD GGUF through the helper (test fixtures only).
    pub fn load_on(
        path: &Path,
        selection: &BackendSelection,
        helper_exe: &Path,
        config: &VadHelperConfig,
        cancelled: &AtomicBool,
    ) -> Result<Self, VadCppError> {
        Self::load_with_env(path, selection, helper_exe, config, cancelled, &[])
    }

    pub(crate) fn load_with_env(
        path: &Path,
        selection: &BackendSelection,
        helper_exe: &Path,
        config: &VadHelperConfig,
        cancelled: &AtomicBool,
        extra_env: &[(String, String)],
    ) -> Result<Self, VadCppError> {
        let process =
            VadHelperProcess::launch(helper_exe, path, selection, config, cancelled, extra_env)?;
        let hop_samples = process.info.hop_samples as usize;
        if hop_samples == 0 {
            return Err(VadCppError::Protocol(
                "helper reported a zero hop size".to_owned(),
            ));
        }
        Ok(Self {
            process,
            streams: Arc::new(Mutex::new(BTreeSet::new())),
        })
    }

    /// Samples per scored frame, from the helper's `ready` metadata.
    pub fn frame_samples(&self) -> usize {
        self.process.info.hop_samples as usize
    }

    pub fn info(&self) -> &VadModelInfo {
        &self.process.info
    }

    pub fn model_description(&self) -> String {
        let info = &self.process.info;
        let device = if info.device_description.is_empty() {
            info.device.clone()
        } else {
            format!("{} ({})", info.device, info.device_description)
        };
        match &info.device_id {
            Some(id) => format!(
                "vad.cpp {device} [{id}] ({} arch, {} Hz, {}-sample hop)",
                info.arch, info.sample_rate, info.hop_samples
            ),
            None => format!(
                "vad.cpp {device} ({} arch, {} Hz, {}-sample hop)",
                info.arch, info.sample_rate, info.hop_samples
            ),
        }
    }

    /// Open an independent helper stream (`create_stream`). Up to 16 streams
    /// may be live at once, matching the helper's bound.
    pub fn open_engine(&self) -> Result<VadCppEngine, VadCppError> {
        let stream_id = {
            let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
            if streams.len() >= MAX_STREAMS {
                return Err(VadCppError::Protocol(
                    "the vad.cpp helper supports at most 16 concurrent VAD streams".to_owned(),
                ));
            }
            let candidate = (1..=MAX_STREAM_ID)
                .find(|id| !streams.contains(id))
                .ok_or_else(|| VadCppError::Protocol("no free VAD stream id".to_owned()))?;
            streams.insert(candidate);
            candidate
        };
        let created = self
            .process
            .request(Outgoing::Control(encode_stream_command(
                "create_stream",
                stream_id,
            )?));
        match created {
            Ok(HelperReply::Control(ControlReply::StreamCreated(id))) if id == stream_id => {
                Ok(VadCppEngine {
                    process: Arc::clone(&self.process),
                    streams: Arc::clone(&self.streams),
                    stream_id,
                    frame_samples: self.frame_samples(),
                    next_frame: 0,
                    closed: false,
                })
            }
            Ok(_) => {
                self.release_stream(stream_id);
                Err(VadCppError::Protocol(
                    "unexpected reply to create_stream".to_owned(),
                ))
            }
            Err(error) => {
                self.release_stream(stream_id);
                Err(error)
            }
        }
    }

    pub fn open_gating(
        &self,
        config: VadGatingConfig,
    ) -> Result<VadGating<VadCppEngine>, VadCppError> {
        VadGating::new(self.open_engine()?, config).map_err(VadCppError::Protocol)
    }

    fn release_stream(&self, stream_id: u32) {
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&stream_id);
    }
}

/// One independent `vad_stream` session inside a shared [`VadCppModel`].
pub struct VadCppEngine {
    process: Arc<VadHelperProcess>,
    streams: Arc<Mutex<BTreeSet<u32>>>,
    stream_id: u32,
    frame_samples: usize,
    next_frame: u64,
    closed: bool,
}

impl VadCppEngine {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Synchronously reset the native stream to frame 0. If the reset cannot
    /// be confirmed, abort the helper process so a live native stream at an
    /// unknown frame offset can never diverge from Rust's frame 0 tracker.
    fn resync(&mut self) {
        self.next_frame = 0;
        if self.closed || self.process.is_aborted() {
            return;
        }
        let reset = encode_stream_command("reset_stream", self.stream_id)
            .map_err(|_| ())
            .and_then(
                |bytes| match self.process.request(Outgoing::Control(bytes)) {
                    Ok(HelperReply::Control(ControlReply::StreamReset)) => Ok(()),
                    _ => Err(()),
                },
            );
        if reset.is_err() {
            self.process.abort();
        }
    }

    /// Flush the stream's zero-padded partial tail hop through the helper.
    pub fn flush(&mut self) -> Result<Vec<f32>, VadError> {
        let reply = self
            .process
            .request(Outgoing::Control(
                encode_stream_command("flush_stream", self.stream_id)
                    .map_err(|error| VadError::Engine(error.to_string()))?,
            ))
            .map_err(|error| VadError::Engine(error.to_string()))?;
        match reply {
            HelperReply::Audio(reply) if reply.stream_id == self.stream_id => {
                if reply.first_frame != self.next_frame {
                    let expected = self.next_frame;
                    let observed = reply.first_frame;
                    self.resync();
                    return Err(VadError::Engine(format!(
                        "VAD frame gap: expected frame {expected}, stream is at {observed}"
                    )));
                }
                self.next_frame = self.next_frame.saturating_add(reply.probs.len() as u64);
                Ok(reply.probs)
            }
            _ => Err(VadError::Engine(
                "unexpected reply to flush_stream".to_owned(),
            )),
        }
    }

    /// Close this stream and release its id for reuse. If closing cannot be
    /// confirmed (and the native stream is not already known to be gone), the
    /// helper process is aborted so a still-live native stream can never
    /// collide with a reassigned id.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if self.process.is_aborted() {
            return;
        }
        let closed = encode_stream_command("close_stream", self.stream_id)
            .map_err(|_| ())
            .and_then(
                |bytes| match self.process.request(Outgoing::Control(bytes)) {
                    Ok(HelperReply::Control(ControlReply::StreamClosed)) => Ok(()),
                    Ok(_) => Err(()),
                    Err(VadCppError::Rejected {
                        fatal: false,
                        ref code,
                        ..
                    }) if code == "unknown_stream" => Ok(()),
                    Err(_) => Err(()),
                },
            );
        if closed.is_ok() {
            self.streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.stream_id);
        } else {
            self.process.abort();
        }
    }
}

impl FrameEngine for VadCppEngine {
    fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
        if frame.len() != self.frame_samples {
            return Err(VadError::Engine(format!(
                "expected a {}-sample VAD frame, got {}",
                self.frame_samples,
                frame.len()
            )));
        }
        if frame.iter().any(|sample| !sample.is_finite()) {
            return Err(VadError::NonFiniteInput);
        }
        let reply = self
            .process
            .request(Outgoing::Push {
                stream_id: self.stream_id,
                samples: frame.to_vec(),
            })
            .map_err(|error| match error {
                VadCppError::Cancelled if self.process.is_aborted() => {
                    self.next_frame = 0;
                    VadError::Aborted
                }
                VadCppError::Cancelled => {
                    self.resync();
                    VadError::Aborted
                }
                VadCppError::Rejected { fatal: false, .. } => {
                    // A nonfatal rejection may or may not have advanced the
                    // native stream. Confirm a native reset before any later
                    // push, or poison the process if reset cannot complete.
                    let message = error.to_string();
                    self.resync();
                    VadError::Engine(message)
                }
                other => {
                    self.next_frame = 0;
                    VadError::Engine(other.to_string())
                }
            })?;
        match reply {
            HelperReply::Audio(reply) if reply.stream_id == self.stream_id => {
                if reply.first_frame != self.next_frame {
                    let expected = self.next_frame;
                    let observed = reply.first_frame;
                    self.resync();
                    return Err(VadError::Engine(format!(
                        "VAD frame gap: expected frame {expected}, stream is at {observed}"
                    )));
                }
                match reply.probs.len() {
                    0 => {
                        // Causal models with `warmup_samples > 0` (for example
                        // FireRed Stream-VAD's 240-sample context) emit no
                        // probability until the warmup window is filled.
                        // Treat those initial gating frames as silence; the
                        // 500 ms pre-roll ring still preserves onset audio.
                        Ok(0.0)
                    }
                    1 => {
                        self.next_frame += 1;
                        Ok(reply.probs[0])
                    }
                    count => {
                        self.resync();
                        Err(VadError::Engine(format!(
                            "one exact-hop VAD push returned {count} probabilities"
                        )))
                    }
                }
            }
            _ => Err(VadError::Engine(
                "unexpected reply to audio push".to_owned(),
            )),
        }
    }

    fn reset(&mut self) {
        self.resync();
    }
}

impl Drop for VadCppEngine {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Import validation (real helper on CPU)
// ---------------------------------------------------------------------------

/// VAD role validator that loads the staged GGUF through the real vad.cpp
/// helper on CPU and returns `InferenceProvider::VadCpp` only after the
/// causal single-output speech handshake succeeds.
pub struct VadCppRoleValidator {
    helper_exe: PathBuf,
    config: VadHelperConfig,
}

impl VadCppRoleValidator {
    pub fn new(helper_exe: PathBuf) -> Self {
        Self {
            helper_exe,
            config: VadHelperConfig::default(),
        }
    }

    pub fn with_config(helper_exe: PathBuf, config: VadHelperConfig) -> Self {
        Self { helper_exe, config }
    }

    fn validate_vad(&self, path: &Path, cancelled: &AtomicBool) -> Result<(), VadCppError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(VadCppError::Cancelled);
        }
        let model = VadCppModel::load_on(
            path,
            &BackendSelection::Cpu,
            &self.helper_exe,
            &self.config,
            cancelled,
        )?;
        drop(model);
        if cancelled.load(Ordering::Acquire) {
            return Err(VadCppError::Cancelled);
        }
        Ok(())
    }

    fn format_error(error: &VadCppError) -> String {
        match error {
            VadCppError::Unavailable => {
                "the optional vad.cpp helper is unavailable to validate this VAD GGUF".to_owned()
            }
            VadCppError::Cancelled => "model import was cancelled".to_owned(),
            VadCppError::Rejected { code, .. } => match code.as_str() {
                "non_causal_model" => {
                    "the selected VAD model uses lookahead; only causal streaming speech VAD models are supported".to_owned()
                }
                "unsupported_output" => {
                    "the selected GGUF is not a single-output speech VAD model (diarization and smart-turn models are unsupported)".to_owned()
                }
                "unsupported_sample_rate" => {
                    "the selected VAD model must produce speech frames from 16000 Hz mono audio".to_owned()
                }
                "vulkan_unavailable" => {
                    "the optional vad.cpp helper found no Vulkan device on this host".to_owned()
                }
                "unknown_device" => {
                    "the selected Vulkan device is not available in the optional vad.cpp helper".to_owned()
                }
                _ => "the selected GGUF is not a supported causal speech VAD model for vad.cpp".to_owned(),
            },
            VadCppError::Timeout(_) => {
                "vad.cpp validation timed out loading the selected GGUF".to_owned()
            }
            VadCppError::Protocol(_) => {
                "vad.cpp could not validate the selected GGUF".to_owned()
            }
        }
    }
}

impl GgufRoleValidator for VadCppRoleValidator {
    fn validate_role(
        &self,
        path: &Path,
        role: ModelRole,
        cancelled: &AtomicBool,
    ) -> Result<InferenceProvider, String> {
        if role != ModelRole::Vad {
            return Err("vad.cpp validates VAD models only".to_owned());
        }
        self.validate_vad(path, cancelled)
            .map(|()| InferenceProvider::VadCpp)
            .map_err(|error| Self::format_error(&error))
    }
}

/// Production import validator: ASR and transcribe.cpp-compatible VAD models
/// load on CPU through transcribe.cpp; other VAD candidates are validated on
/// CPU through the real vad.cpp helper.
pub struct CompositeGgufRoleValidator {
    vad_helper: PathBuf,
}

impl CompositeGgufRoleValidator {
    pub fn new(vad_helper: PathBuf) -> Self {
        Self { vad_helper }
    }
}

impl GgufRoleValidator for CompositeGgufRoleValidator {
    fn validate_role(
        &self,
        path: &Path,
        role: ModelRole,
        cancelled: &AtomicBool,
    ) -> Result<InferenceProvider, String> {
        if role == ModelRole::Asr {
            return CpuGgufRoleValidator.validate_role(path, role, cancelled);
        }
        match CpuGgufRoleValidator.validate_role(path, role, cancelled) {
            Ok(provider) => Ok(provider),
            Err(primary) => {
                if cancelled.load(Ordering::Acquire) {
                    return Err("model import was cancelled".to_owned());
                }
                match VadCppRoleValidator::new(self.vad_helper.clone())
                    .validate_vad(path, cancelled)
                {
                    Ok(()) => Ok(InferenceProvider::VadCpp),
                    Err(VadCppError::Unavailable) => Err(primary),
                    Err(VadCppError::Cancelled) => Err("model import was cancelled".to_owned()),
                    Err(error) => Err(VadCppRoleValidator::format_error(&error)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn audio_reply_codec_rejects_malformed_lengths_and_non_finite_probs() {
        let mut payload = Vec::new();
        write_u32(&mut payload, 1);
        write_u64(&mut payload, 7);
        write_u32(&mut payload, 1);
        payload.extend_from_slice(&0.75_f32.to_le_bytes());
        let reply = decode_audio_reply(&payload).unwrap();
        assert_eq!(reply.stream_id, 1);
        assert_eq!(reply.first_frame, 7);
        assert_eq!(reply.probs, vec![0.75]);

        assert!(decode_audio_reply(&payload[..15]).is_err());
        let mut trailing = payload.clone();
        trailing.push(0);
        assert!(decode_audio_reply(&trailing).is_err());
        let mut nan = payload.clone();
        nan[16..20].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_audio_reply(&nan).is_err());
        let mut over_one = payload;
        over_one[16..20].copy_from_slice(&1.5_f32.to_le_bytes());
        assert!(decode_audio_reply(&over_one).is_err());
    }

    #[test]
    fn ready_handshake_enforces_causal_single_output_speech_contract() {
        let base = serde_json::json!({
            "type": "ready",
            "protocol": 1,
            "arch": "firered",
            "device": "cpu",
            "device_description": "CPU",
            "device_id": null,
            "sample_rate": 16000,
            "hop_samples": 160,
            "frame_samples": 160,
            "warmup_samples": 240,
            "output_kind": "speech",
            "output_count": 1,
            "max_lookahead_samples": 0,
        });
        let decode = |value: Value| decode_control_reply(&serde_json::to_vec(&value).unwrap());
        assert!(matches!(decode(base.clone()), Ok(ControlReply::Ready(_))));
        for (field, bad) in [
            ("protocol", serde_json::json!(2)),
            ("arch", serde_json::json!("sortformer")),
            ("sample_rate", serde_json::json!(48000)),
            ("hop_samples", serde_json::json!(0)),
            ("output_kind", serde_json::json!("turn")),
            ("output_count", serde_json::json!(2)),
            ("max_lookahead_samples", serde_json::json!(160)),
        ] {
            let mut mutated = base.clone();
            mutated[field] = bad;
            assert!(decode(mutated).is_err(), "{field} must be enforced");
        }
    }

    #[test]
    fn helper_error_text_never_echoes_paths() {
        let (code, message) = sanitize_helper_error(
            "model_load_failed",
            "failed to open C:\\Users\\secret\\model.gguf",
        );
        assert_eq!(code, "model_load_failed");
        assert!(!message.contains("secret"));
        assert!(!message.contains('\\'));
    }

    #[test]
    fn framing_rejects_bad_magic_version_and_oversized_payloads() {
        let mut good = Vec::new();
        write_envelope(&mut good, EnvelopeKind::Control, b"{\"type\":\"shutdown\"}").unwrap();
        let mut cursor = good.as_slice();
        let env = read_envelope(&mut cursor).unwrap().unwrap();
        assert_eq!(env.kind, EnvelopeKind::Control);
        assert_eq!(env.payload, b"{\"type\":\"shutdown\"}");

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert!(read_envelope(&mut bad_magic.as_slice()).is_err());
        let mut bad_version = good.clone();
        bad_version[4] = 2;
        assert!(read_envelope(&mut bad_version.as_slice()).is_err());
        let mut oversized = good;
        oversized[8..12].copy_from_slice(&((MAX_CONTROL_BYTES + 1) as u32).to_le_bytes());
        assert!(read_envelope(&mut oversized.as_slice()).is_err());
        assert!(read_envelope(&mut [0_u8; 5].as_slice()).is_err());
        assert!(read_envelope(&mut [].as_slice()).unwrap().is_none());
    }

    fn fake_helper_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("fake_vad_helper{}", std::env::consts::EXE_SUFFIX);
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("examples").join(&name);
            if candidate.is_file() {
                return candidate;
            }
        }
        panic!("fake_vad_helper example missing; run full cargo test");
    }

    fn fake_helper_model(script: &str) -> Result<VadCppModel, VadCppError> {
        fake_helper_model_on(script, &BackendSelection::Cpu)
    }

    fn fake_helper_model_on(
        script: &str,
        selection: &BackendSelection,
    ) -> Result<VadCppModel, VadCppError> {
        VadCppModel::load_with_env(
            Path::new("fake.gguf"),
            selection,
            &fake_helper_exe(),
            &VadHelperConfig {
                startup_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_millis(400),
                shutdown_timeout: Duration::from_millis(400),
                ..VadHelperConfig::default()
            },
            &AtomicBool::new(false),
            &[("HEX_VRC_FAKE_VAD_SCRIPT".to_owned(), script.to_owned())],
        )
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-vad-cpp-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn composite_validator_preserves_primary_error_when_helper_is_missing() {
        let dir = TestDirectory::new("composite-primary");
        let corrupt = dir.0.join("corrupt.gguf");
        std::fs::write(&corrupt, b"GGUF-not-a-real-model").unwrap();
        let cancel = AtomicBool::new(false);
        let primary = CpuGgufRoleValidator
            .validate_role(&corrupt, ModelRole::Vad, &cancel)
            .unwrap_err();
        let missing_helper = dir.0.join("native/vad/hex-vrc-vad-helper.exe");
        let composite = CompositeGgufRoleValidator::new(missing_helper);
        let error = composite
            .validate_role(&corrupt, ModelRole::Vad, &cancel)
            .unwrap_err();
        assert_eq!(error, primary);
        assert!(!error.contains("vad.cpp helper is unavailable"), "{error}");
        assert!(!error.contains("corrupt.gguf"), "{error}");
    }

    #[test]
    fn fake_helper_fatal_rejection_terminates_worker_without_child_exit() {
        let model = fake_helper_model("fatal_no_exit").unwrap();
        let mut engine = model.open_engine().unwrap();
        let error = engine.score_frame(&[0.1; 512]).unwrap_err();
        assert!(matches!(error, VadError::Engine(_)), "{error:?}");
        assert!(
            model.process.is_aborted(),
            "fatal wire flag must poison the process even while the child is parked"
        );
        let started = Instant::now();
        assert!(model.open_engine().is_err());
        assert!(engine.score_frame(&[0.1; 512]).is_err());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn fake_helper_nonfatal_rejection_resyncs_or_aborts_before_next_push() {
        let model = fake_helper_model("reject_once").unwrap();
        let mut engine = model.open_engine().unwrap();
        let error = engine.score_frame(&[0.2; 512]).unwrap_err();
        assert!(
            matches!(&error, VadError::Engine(message) if message.contains("transient inference rejection")),
            "{error:?}"
        );
        assert_eq!(engine.next_frame, 0);
        assert!(
            !model.process.is_aborted(),
            "successful synchronous reset keeps the stream usable"
        );
        assert_eq!(engine.score_frame(&[0.4; 512]).unwrap(), 0.4);
        assert_eq!(engine.next_frame, 1);

        let broken = fake_helper_model("reset_fail").unwrap();
        let mut broken_engine = broken.open_engine().unwrap();
        assert!(broken_engine.score_frame(&[0.2; 512]).is_err());
        assert!(
            broken.process.is_aborted(),
            "an unconfirmed reset must abort the helper instead of risking frame divergence"
        );
        let started = Instant::now();
        assert!(broken_engine.score_frame(&[0.4; 512]).is_err());
        assert!(broken.open_engine().is_err());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn fake_helper_reuses_stream_ids_after_close_and_aborts_on_close_hang() {
        let model = fake_helper_model("normal").unwrap();
        for _ in 0..16 {
            let mut engine = model.open_engine().unwrap();
            engine.close();
        }
        let mut seventeenth = model.open_engine().unwrap_or_else(|error| {
            panic!("16 sequential open/close cycles must release every stream id: {error}")
        });

        let mut peer = model.open_engine().unwrap();
        assert_eq!(seventeenth.score_frame(&[0.2; 512]).unwrap(), 0.2);
        assert_eq!(peer.score_frame(&[0.5; 512]).unwrap(), 0.5);
        assert_eq!(peer.score_frame(&[0.6; 512]).unwrap(), 0.6);
        seventeenth.close();
        drop(seventeenth);

        let mut replacement = model.open_engine().unwrap();
        assert_eq!(replacement.score_frame(&[0.3; 512]).unwrap(), 0.3);
        assert_eq!(peer.score_frame(&[0.7; 512]).unwrap(), 0.7);

        let hung = fake_helper_model("close_hang").unwrap();
        let mut stuck = hung.open_engine().unwrap();
        let mut survivor = hung.open_engine().unwrap();
        assert_eq!(survivor.score_frame(&[0.5; 512]).unwrap(), 0.5);
        stuck.close();
        assert!(
            hung.process.is_aborted(),
            "a failed close must abort the process so the old native id cannot collide"
        );
        let started = Instant::now();
        assert!(survivor.score_frame(&[0.5; 512]).is_err());
        assert!(hung.open_engine().is_err());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn fake_helper_scores_exact_hops_and_isolates_self_and_peer_streams() {
        let model = fake_helper_model("normal").unwrap();
        assert_eq!(model.frame_samples(), 512);
        let mut self_engine = model.open_engine().unwrap();
        let mut peer_engine = model.open_engine().unwrap();
        assert_ne!(self_engine.stream_id(), peer_engine.stream_id());

        let frame_a = vec![0.25_f32; 512];
        let frame_b = vec![0.75_f32; 512];
        assert_eq!(self_engine.score_frame(&frame_a).unwrap(), 0.25);
        assert_eq!(peer_engine.score_frame(&frame_b).unwrap(), 0.75);
        assert_eq!(self_engine.score_frame(&frame_a).unwrap(), 0.25);

        peer_engine.reset();
        assert_eq!(peer_engine.score_frame(&frame_b).unwrap(), 0.75);
        assert_eq!(self_engine.score_frame(&frame_a).unwrap(), 0.25);

        assert_eq!(self_engine.flush().unwrap(), vec![0.25]);
        self_engine.close();
        assert_eq!(peer_engine.score_frame(&frame_b).unwrap(), 0.75);
    }

    #[test]
    fn fake_helper_rejects_vulkan_without_icd_or_unknown_device_and_accepts_auto_or_pci() {
        let no_icd = fake_helper_model_on(
            "vulkan_no_icd",
            &BackendSelection::Vulkan { device_id: None },
        );
        assert!(
            matches!(no_icd, Err(VadCppError::Rejected { ref code, fatal: true, .. }) if code == "vulkan_unavailable")
        );

        let missing = fake_helper_model_on(
            "vulkan_ok",
            &BackendSelection::Vulkan {
                device_id: Some("0000:99:00.0".to_owned()),
            },
        );
        assert!(
            matches!(missing, Err(VadCppError::Rejected { ref code, fatal: true, .. }) if code == "unknown_device")
        );

        // Auto Vulkan selects the first real Vulkan device reported by the helper.
        let auto = fake_helper_model_on("vulkan_ok", &BackendSelection::Vulkan { device_id: None })
            .unwrap();
        assert_eq!(auto.info().device, "Vulkan0");
        assert_eq!(auto.info().device_id.as_deref(), Some("0000:09:00.0"));
        assert!(auto.model_description().contains("0000:09:00.0"));

        // Explicit persistent PCI id resolves to the current helper device
        // ("Vulkan1") rather than assuming a fixed enumeration index.
        let explicit = fake_helper_model_on(
            "vulkan_ok",
            &BackendSelection::Vulkan {
                device_id: Some("0000:0A:00.0".to_owned()),
            },
        )
        .unwrap();
        assert_eq!(explicit.info().device, "Vulkan1");
        assert_eq!(explicit.info().device_id.as_deref(), Some("0000:0a:00.0"));
        let mut engine = explicit.open_engine().unwrap();
        assert_eq!(engine.score_frame(&[0.6; 512]).unwrap(), 0.6);

        // A buggy helper claiming Vulkan but reporting CPU or another PCI id
        // is rejected rather than silently accepted.
        for script in ["vulkan_cpu_fallback", "vulkan_wrong_id"] {
            let result = fake_helper_model_on(
                script,
                &BackendSelection::Vulkan {
                    device_id: Some("0000:0a:00.0".to_owned()),
                },
            );
            assert!(matches!(result, Err(VadCppError::Protocol(_))), "{script}");
        }

        // Vulkan device enumeration works without a model path.
        let devices = enumerate_helper_devices_with_env(
            &fake_helper_exe(),
            &[("HEX_VRC_FAKE_VAD_SCRIPT".to_owned(), "vulkan_ok".to_owned())],
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[1].kind, "vulkan");
        assert_eq!(devices[1].device_id.as_deref(), Some("0000:09:00.0"));
        assert_eq!(devices[2].device_id.as_deref(), Some("0000:0a:00.0"));
    }

    #[test]
    fn fake_helper_missing_executable_and_cpu_degradation_without_vulkan() {
        let missing = VadCppModel::load_on(
            Path::new("absent.gguf"),
            &BackendSelection::Cpu,
            Path::new("Z:/definitely/missing/hex-vrc-vad-helper.exe"),
            &VadHelperConfig::default(),
            &AtomicBool::new(false),
        );
        assert!(matches!(missing, Err(VadCppError::Unavailable)));

        // With no Vulkan module present (vulkan_no_icd), CPU still loads and scores.
        let cpu = fake_helper_model_on("vulkan_no_icd", &BackendSelection::Cpu).unwrap();
        let mut engine = cpu.open_engine().unwrap();
        assert_eq!(engine.score_frame(&[0.3; 512]).unwrap(), 0.3);
    }

    #[test]
    fn fake_helper_times_out_on_hung_start_and_hung_push_without_leaking() {
        let started = Instant::now();
        let hung_start = VadCppModel::load_with_env(
            Path::new("fake.gguf"),
            &BackendSelection::Cpu,
            &fake_helper_exe(),
            &VadHelperConfig {
                startup_timeout: Duration::from_millis(150),
                shutdown_timeout: Duration::from_millis(100),
                ..VadHelperConfig::default()
            },
            &AtomicBool::new(false),
            &[(
                "HEX_VRC_FAKE_VAD_SCRIPT".to_owned(),
                "hang_start".to_owned(),
            )],
        );
        assert!(matches!(hung_start, Err(VadCppError::Timeout(_))));
        assert!(started.elapsed() < Duration::from_secs(5));

        let model = VadCppModel::load_with_env(
            Path::new("fake.gguf"),
            &BackendSelection::Cpu,
            &fake_helper_exe(),
            &VadHelperConfig {
                startup_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_millis(150),
                shutdown_timeout: Duration::from_millis(100),
                ..VadHelperConfig::default()
            },
            &AtomicBool::new(false),
            &[("HEX_VRC_FAKE_VAD_SCRIPT".to_owned(), "hang_push".to_owned())],
        )
        .unwrap();
        let mut engine = model.open_engine().unwrap();
        let error = engine.score_frame(&[0.1; 512]).unwrap_err();
        assert!(matches!(error, VadError::Engine(_)));
        assert!(model.open_engine().is_err(), "killed helper fails fast");
    }

    #[test]
    fn fake_helper_rejects_malformed_ready_and_early_exit() {
        for script in ["bad_ready", "early_exit", "bad_magic"] {
            let result = VadCppModel::load_with_env(
                Path::new("fake.gguf"),
                &BackendSelection::Cpu,
                &fake_helper_exe(),
                &VadHelperConfig {
                    startup_timeout: Duration::from_secs(2),
                    shutdown_timeout: Duration::from_millis(100),
                    ..VadHelperConfig::default()
                },
                &AtomicBool::new(false),
                &[("HEX_VRC_FAKE_VAD_SCRIPT".to_owned(), script.to_owned())],
            );
            assert!(result.is_err(), "{script} must fail startup");
        }
    }

    #[test]
    fn fake_helper_stderr_flood_does_not_block_or_leak_paths() {
        let model = VadCppModel::load_with_env(
            Path::new("fake.gguf"),
            &BackendSelection::Cpu,
            &fake_helper_exe(),
            &VadHelperConfig {
                startup_timeout: Duration::from_secs(2),
                shutdown_timeout: Duration::from_millis(200),
                ..VadHelperConfig::default()
            },
            &AtomicBool::new(false),
            &[(
                "HEX_VRC_FAKE_VAD_SCRIPT".to_owned(),
                "stderr_flood".to_owned(),
            )],
        )
        .unwrap();
        let mut engine = model.open_engine().unwrap();
        assert_eq!(engine.score_frame(&[0.5; 512]).unwrap(), 0.5);
    }

    #[test]
    fn fake_helper_frame_gap_resets_the_native_stream() {
        let model = fake_helper_model("frame_gap").unwrap();
        let mut engine = model.open_engine().unwrap();
        assert_eq!(engine.score_frame(&[0.2; 512]).unwrap(), 0.2);
        let error = engine.score_frame(&[0.2; 512]).unwrap_err();
        assert!(matches!(error, VadError::Engine(message) if message.contains("frame gap")));
        assert_eq!(engine.next_frame, 0);
    }

    #[test]
    fn fake_helper_warmup_hops_emit_silence_until_first_probability() {
        let model = fake_helper_model("warmup").unwrap();
        let mut engine = model.open_engine().unwrap();
        assert_eq!(engine.score_frame(&[0.2; 512]).unwrap(), 0.0);
        assert_eq!(engine.score_frame(&[0.3; 512]).unwrap(), 0.0);
        assert_eq!(engine.score_frame(&[0.4; 512]).unwrap(), 0.4);
        engine.reset();
        assert_eq!(engine.score_frame(&[0.6; 512]).unwrap(), 0.0);
    }

    #[test]
    fn fake_helper_drives_vad_gating_speech_events() {
        use crate::vad_runtime::VadEvent;
        let model = fake_helper_model("normal").unwrap();
        let mut gating = model
            .open_gating(VadGatingConfig::self_capture(500))
            .unwrap();
        assert!(gating.push_samples(&[0.1; 512]).unwrap().is_empty());
        let start = gating.push_samples(&[0.8; 512]).unwrap();
        assert!(matches!(start[0], VadEvent::SpeechStart { .. }));
        let mut ended = false;
        for _ in 0..16 {
            let events = gating.push_samples(&[0.0; 512]).unwrap();
            if events
                .iter()
                .any(|event| matches!(event, VadEvent::SpeechEnd { .. }))
            {
                ended = true;
            }
        }
        assert!(ended);
        assert!(!gating.in_speech());
        assert!(gating.flush().unwrap().is_empty());
    }

    /// Opt-in real C++ helper + verified FireRed Q8_0 proof. Requires
    /// `HEX_VRC_VAD_CPP_HELPER`, `HEX_VRC_VAD_CPP_GGUF`, and `HEX_VRC_VAD_WAV`
    /// (16 kHz mono PCM16); returns early when unset so core tests never
    /// depend on a model or native build.
    #[test]
    fn real_cpp_helper_firered_exact_hops_and_self_peer_isolation() {
        let (Some(helper), Some(model_path), Some(wav_path)) = (
            std::env::var_os("HEX_VRC_VAD_CPP_HELPER"),
            std::env::var_os("HEX_VRC_VAD_CPP_GGUF"),
            std::env::var_os("HEX_VRC_VAD_WAV"),
        ) else {
            return;
        };
        let helper = PathBuf::from(helper);
        let model_path = PathBuf::from(model_path);
        let pinned = crate::model_catalog::FIRERED_STREAM_VAD_Q8_0.spec();
        let model = VadCppModel::load_verified_on(
            &model_path,
            &pinned,
            &BackendSelection::Cpu,
            &helper,
            &VadHelperConfig::default(),
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|error| panic!("real vad.cpp helper failed to load FireRed: {error}"));
        assert_eq!(model.info().arch, "firered");
        assert_eq!(model.frame_samples(), 160);
        assert_eq!(model.info().warmup_samples, 240);

        let mut reader = hound::WavReader::open(PathBuf::from(wav_path)).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, TARGET_SAMPLE_RATE);
        assert_eq!(spec.bits_per_sample, 16);
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32768.0)
            .collect();
        let hop = model.frame_samples();
        let full_hops: Vec<&[f32]> = audio.chunks_exact(hop).take(65).collect();
        assert!(full_hops.len() >= 65);

        let isolated_self: Vec<f32> = {
            let mut engine = model.open_engine().unwrap();
            full_hops[..64]
                .iter()
                .map(|frame| engine.score_frame(frame).unwrap())
                .collect()
        };
        let isolated_peer: Vec<f32> = {
            let mut engine = model.open_engine().unwrap();
            full_hops
                .iter()
                .map(|frame| engine.score_frame(frame).unwrap())
                .collect()
        };

        // Interleaved streams in one helper process match isolated runs.
        let mut self_engine = model.open_engine().unwrap();
        let mut peer_engine = model.open_engine().unwrap();
        let mut interleaved_self = Vec::new();
        let mut interleaved_peer = Vec::new();
        for frame in full_hops.iter().take(64) {
            interleaved_self.push(self_engine.score_frame(frame).unwrap());
            interleaved_peer.push(peer_engine.score_frame(frame).unwrap());
        }
        assert_eq!(interleaved_self, isolated_self);

        // Reset restores frame numbering and recurrent state exactly.
        self_engine.reset();
        let reset_scores: Vec<f32> = full_hops[..16]
            .iter()
            .map(|frame| self_engine.score_frame(frame).unwrap())
            .collect();
        assert_eq!(reset_scores, isolated_self[..16]);
        self_engine.close();

        // Closing self leaves peer untouched at frame 64.
        assert_eq!(
            peer_engine.score_frame(full_hops[64]).unwrap(),
            isolated_peer[64]
        );

        // The 160-sample FireRed hop drives the shared VadGating state machine.
        let mut gating = model
            .open_gating(VadGatingConfig::self_capture(500))
            .unwrap();
        for chunk in audio.chunks(1000).take(8) {
            gating.push_samples(chunk).unwrap();
        }
        gating.flush().unwrap();
    }

    /// Opt-in real C++ helper proof for the newly added causal Silero VAD 6.2
    /// Q8_0 built-in (`HEX_VRC_VAD_CPP_SILERO_Q8_GGUF`, 512-sample hop, zero
    /// warmup).
    #[test]
    fn real_cpp_helper_silero_v6_2_q8_0_builtin_scores_and_isolates_streams() {
        let (Some(helper), Some(model_path), Some(wav_path)) = (
            std::env::var_os("HEX_VRC_VAD_CPP_HELPER"),
            std::env::var_os("HEX_VRC_VAD_CPP_SILERO_Q8_GGUF"),
            std::env::var_os("HEX_VRC_VAD_WAV"),
        ) else {
            return;
        };
        let model = VadCppModel::load_verified_on(
            Path::new(&model_path),
            &crate::model_catalog::SILERO_VAD_V6_2_Q8_0.spec(),
            &BackendSelection::Cpu,
            Path::new(&helper),
            &VadHelperConfig::default(),
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|error| {
            panic!("real vad.cpp helper failed to load Silero 6.2 Q8_0: {error}")
        });
        assert_eq!(model.info().arch, "silero");
        assert_eq!(model.frame_samples(), 512);
        assert_eq!(model.info().warmup_samples, 0);

        let mut reader = hound::WavReader::open(PathBuf::from(wav_path)).unwrap();
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32768.0)
            .collect();
        let hops: Vec<&[f32]> = audio
            .as_chunks::<512>()
            .0
            .iter()
            .take(32)
            .map(|chunk| chunk.as_slice())
            .collect();
        let isolated: Vec<f32> = {
            let mut engine = model.open_engine().unwrap();
            hops.iter()
                .map(|hop| engine.score_frame(hop).unwrap())
                .collect()
        };
        let mut self_engine = model.open_engine().unwrap();
        let mut peer_engine = model.open_engine().unwrap();
        let interleaved: Vec<f32> = hops[..31]
            .iter()
            .map(|hop| self_engine.score_frame(hop).unwrap())
            .collect();
        assert_eq!(interleaved, isolated[..31]);
        assert!(
            isolated.iter().any(|&p| p > 0.5),
            "speech WAV crosses VAD threshold"
        );
        peer_engine.reset();
        assert_eq!(peer_engine.score_frame(hops[0]).unwrap(), isolated[0]);
        assert_eq!(self_engine.score_frame(hops[31]).unwrap(), isolated[31]);
    }

    /// Opt-in real composite import validation against the C++ helper.
    ///
    /// When `HEX_VRC_VAD_CPP_HELPER` is unset, core tests skip this opt-in
    /// check. Once the helper is set, all composite fixtures are required so
    /// an incomplete runner configuration fails loudly instead of silently
    /// skipping coverage:
    /// - `HEX_VRC_VAD_CPP_GGUF`: verified FireRed Stream-VAD Q8_0 -> VadCpp
    /// - `HEX_VRC_VAD_CPP_SILERO_GGUF`: the exact pinned transcribe.cpp
    ///   `handy-computer/silero-vad-v6.2-F32.gguf` (1,241,056 bytes, verified
    ///   against `puripuly_artifact_spec()`) -> TranscribeCpp
    /// - `HEX_VRC_VAD_CPP_SCHEMA_SILERO_GGUF` (optional): the vad.cpp-schema
    ///   `silero-v6.2-f32.gguf` conversion (different bytes/architecture)
    ///   -> VadCpp
    /// - `HEX_VRC_VAD_CPP_NON_CAUSAL_GGUF` / `HEX_VRC_VAD_CPP_TURN_GGUF`
    ///   (plus optional `HEX_VRC_VAD_CPP_NEMOTRON_GGUF`) -> rejected
    #[test]
    fn real_cpp_helper_composite_import_validation_and_rejections() {
        let Some(helper) = std::env::var_os("HEX_VRC_VAD_CPP_HELPER") else {
            return;
        };
        let required = |name: &str| {
            std::env::var_os(name).unwrap_or_else(|| {
                panic!(
                    "{name} is required when HEX_VRC_VAD_CPP_HELPER enables composite validation"
                )
            })
        };
        let firered = required("HEX_VRC_VAD_CPP_GGUF");
        let silero = required("HEX_VRC_VAD_CPP_SILERO_GGUF");
        let non_causal = required("HEX_VRC_VAD_CPP_NON_CAUSAL_GGUF");
        let turn = required("HEX_VRC_VAD_CPP_TURN_GGUF");

        let validator = CompositeGgufRoleValidator::new(PathBuf::from(helper));
        let cancel = AtomicBool::new(false);
        assert_eq!(
            validator
                .validate_role(Path::new(&firered), ModelRole::Vad, &cancel)
                .unwrap(),
            InferenceProvider::VadCpp
        );

        let pinned_silero = Path::new(&silero);
        let verification = verify_file(
            pinned_silero,
            &crate::vad::puripuly_artifact_spec(),
            &cancel,
        )
        .unwrap_or_else(|error| {
            panic!("the transcribe.cpp Silero fixture must be the exact pinned 1,241,056-byte artifact: {error}")
        });
        assert_eq!(verification.bytes, 1_241_056);
        assert_eq!(
            validator
                .validate_role(pinned_silero, ModelRole::Vad, &cancel)
                .unwrap(),
            InferenceProvider::TranscribeCpp
        );

        if let Some(schema_silero) = std::env::var_os("HEX_VRC_VAD_CPP_SCHEMA_SILERO_GGUF") {
            let schema_path = PathBuf::from(schema_silero);
            assert!(
                std::fs::metadata(&schema_path).unwrap().len() != crate::vad::PURIPULY_VAD_BYTES,
                "the vad.cpp-schema Silero fixture is distinct from the transcribe.cpp artifact"
            );
            assert_eq!(
                validator
                    .validate_role(&schema_path, ModelRole::Vad, &cancel)
                    .unwrap(),
                InferenceProvider::VadCpp
            );
        }

        for bad in [&non_causal, &turn] {
            let error = validator
                .validate_role(Path::new(bad), ModelRole::Vad, &cancel)
                .unwrap_err();
            assert!(!error.contains(":\\") && !error.contains('/'), "{error}");
        }
        let non_causal_error = validator
            .validate_role(Path::new(&non_causal), ModelRole::Vad, &cancel)
            .unwrap_err();
        assert!(non_causal_error.contains("lookahead"), "{non_causal_error}");
        let turn_error = validator
            .validate_role(Path::new(&turn), ModelRole::Vad, &cancel)
            .unwrap_err();
        assert!(turn_error.contains("smart-turn"), "{turn_error}");
        if let Some(nemotron) = std::env::var_os("HEX_VRC_VAD_CPP_NEMOTRON_GGUF") {
            let error = validator
                .validate_role(Path::new(&nemotron), ModelRole::Vad, &cancel)
                .unwrap_err();
            assert!(error.contains("diarization"), "{error}");
        }
        let cancelled = AtomicBool::new(true);
        assert!(
            validator
                .validate_role(Path::new(&firered), ModelRole::Vad, &cancelled)
                .is_err()
        );
    }
}
