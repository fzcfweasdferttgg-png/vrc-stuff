//! Bounded `HXVE` v1 wire framing for the voice-detect.cpp helper process.

use std::io::{self, Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::VoiceDetectError;

pub const MAGIC: [u8; 4] = *b"HXVE";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 12;
pub const MAX_CONTROL_LEN: usize = 256 * 1024;
pub const MAX_UTTERANCE_SAMPLES: usize = 16_000 * 60;
pub const MAX_THREADS: u32 = 64;
pub const MAX_PENDING_JOBS: usize = 32;
pub const MAX_EMBEDDING_DIM: u32 = 16_384;
pub const MIN_JOB_TIMEOUT_MS: u64 = 100;
pub const MAX_JOB_TIMEOUT_MS: u64 = 120_000;

const KIND_CONTROL: u16 = 1;
const KIND_AUDIO: u16 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub description: String,
    pub device_type: String,
    pub device_id: Option<String>,
    pub is_gpu: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadyInfo {
    pub protocol: u16,
    pub abi: u32,
    pub arch: String,
    pub encoder_name: String,
    pub encoder_family: String,
    pub dim: u32,
    pub sample_rate: u32,
    pub selected_device: String,
    pub active_device: String,
    pub device_id: Option<String>,
    pub threads: u32,
    pub max_pending_jobs: u32,
    pub max_utterance_samples: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HelperEvent {
    Devices(Vec<DeviceInfo>),
    Ready(ReadyInfo),
    Embedding {
        utterance_id: u64,
        encoder_family: String,
        vector: Vec<f32>,
    },
    Cancelled {
        utterance_id: u64,
    },
    Error {
        code: String,
        message: String,
        fatal: bool,
        utterance_id: Option<u64>,
    },
    Pong,
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct StartRequest<'a> {
    pub model_path: &'a str,
    pub device: &'a str,
    pub device_id: Option<String>,
    pub threads: u32,
    pub max_pending_jobs: usize,
    pub expected_encoder_family: &'a str,
    pub artifact_sha256: &'a str,
}

#[derive(Serialize)]
struct StartCommand<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    protocol: u16,
    model: &'a str,
    device: &'a str,
    device_id: Option<String>,
    threads: u32,
    max_pending_jobs: usize,
    expected_encoder_family: &'a str,
    artifact_sha256: &'a str,
}

#[derive(Serialize)]
struct EmbedCommand {
    #[serde(rename = "type")]
    kind: &'static str,
    utterance_id: u64,
    sample_count: usize,
    sample_rate: u32,
    timeout_ms: u64,
}

#[derive(Serialize)]
struct CancelCommand {
    #[serde(rename = "type")]
    kind: &'static str,
    utterance_id: u64,
}

#[derive(Serialize)]
struct TypeCommand {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Deserialize)]
struct IncomingMessage {
    #[serde(rename = "type")]
    kind: String,
    protocol: Option<u16>,
    devices: Option<Vec<DeviceInfo>>,
    abi: Option<u32>,
    arch: Option<String>,
    encoder_name: Option<String>,
    encoder_family: Option<String>,
    dim: Option<u32>,
    sample_rate: Option<u32>,
    selected_device: Option<String>,
    active_device: Option<String>,
    device_id: Option<String>,
    threads: Option<u32>,
    max_pending_jobs: Option<u32>,
    max_utterance_samples: Option<u32>,
    utterance_id: Option<u64>,
    vector: Option<Vec<f32>>,
    code: Option<String>,
    message: Option<String>,
    fatal: Option<bool>,
}

fn invalid(message: impl Into<String>) -> VoiceDetectError {
    VoiceDetectError::Protocol(message.into())
}

pub fn write_envelope(
    writer: &mut impl Write,
    kind: u16,
    payload: &[u8],
    max_len: usize,
) -> Result<(), VoiceDetectError> {
    if payload.len() > max_len || payload.len() > u32::MAX as usize {
        return Err(invalid("outbound payload exceeds the protocol bound"));
    }
    let len = u32::try_from(payload.len()).map_err(|_| invalid("payload length overflow"))?;
    let mut header = [0_u8; HEADER_LEN];
    header[..4].copy_from_slice(&MAGIC);
    header[4..6].copy_from_slice(&VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&kind.to_le_bytes());
    header[8..12].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&header)?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    writer.flush()?;
    Ok(())
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> Result<bool, VoiceDetectError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(invalid("helper closed stdout inside an envelope")),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(VoiceDetectError::Io(error.to_string())),
        }
    }
    Ok(true)
}

pub fn read_event(reader: &mut impl Read) -> Result<Option<HelperEvent>, VoiceDetectError> {
    let mut header = [0_u8; HEADER_LEN];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(None);
    }
    if header[..4] != MAGIC {
        return Err(invalid("helper envelope magic is not HXVE"));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err(invalid(format!("unsupported helper version {version}")));
    }
    let kind = u16::from_le_bytes([header[6], header[7]]);
    if kind != KIND_CONTROL {
        return Err(invalid(format!("unexpected helper envelope kind {kind}")));
    }
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if len > MAX_CONTROL_LEN {
        return Err(invalid(
            "helper control envelope exceeds the protocol bound",
        ));
    }
    let mut payload = vec![0_u8; len];
    read_exact_or_eof(reader, &mut payload)?;
    let msg: IncomingMessage = serde_json::from_slice(&payload)
        .map_err(|error| invalid(format!("invalid helper JSON: {error}")))?;
    match msg.kind.as_str() {
        "devices" => {
            let devices = msg
                .devices
                .ok_or_else(|| invalid("devices reply missing list"))?;
            Ok(Some(HelperEvent::Devices(devices)))
        }
        "ready" => Ok(Some(parse_ready(msg)?)),
        "embedding" => {
            let utterance_id = msg
                .utterance_id
                .ok_or_else(|| invalid("embedding missing utterance_id"))?;
            let vector = msg
                .vector
                .ok_or_else(|| invalid("embedding missing vector"))?;
            let encoder_family = msg
                .encoder_family
                .ok_or_else(|| invalid("embedding missing encoder_family"))?;
            Ok(Some(HelperEvent::Embedding {
                utterance_id,
                encoder_family,
                vector,
            }))
        }
        "cancelled" => {
            let utterance_id = msg
                .utterance_id
                .ok_or_else(|| invalid("cancelled missing utterance_id"))?;
            Ok(Some(HelperEvent::Cancelled { utterance_id }))
        }
        "error" => Ok(Some(HelperEvent::Error {
            code: msg.code.ok_or_else(|| invalid("error missing code"))?,
            message: msg
                .message
                .ok_or_else(|| invalid("error missing message"))?,
            fatal: msg.fatal.unwrap_or(false),
            utterance_id: msg.utterance_id,
        })),
        "pong" => Ok(Some(HelperEvent::Pong)),
        "shutdown" => Ok(Some(HelperEvent::Shutdown)),
        other => Err(invalid(format!("unknown helper message type '{other}'"))),
    }
}

fn parse_ready(msg: IncomingMessage) -> Result<HelperEvent, VoiceDetectError> {
    let protocol = msg
        .protocol
        .ok_or_else(|| invalid("ready missing protocol"))?;
    if protocol != VERSION {
        return Err(invalid("ready reported an unsupported protocol version"));
    }
    Ok(HelperEvent::Ready(ReadyInfo {
        protocol,
        abi: msg.abi.ok_or_else(|| invalid("ready missing abi"))?,
        arch: msg.arch.ok_or_else(|| invalid("ready missing arch"))?,
        encoder_name: msg
            .encoder_name
            .ok_or_else(|| invalid("ready missing encoder_name"))?,
        encoder_family: msg
            .encoder_family
            .ok_or_else(|| invalid("ready missing encoder_family"))?,
        dim: msg.dim.ok_or_else(|| invalid("ready missing dim"))?,
        sample_rate: msg
            .sample_rate
            .ok_or_else(|| invalid("ready missing sample_rate"))?,
        selected_device: msg
            .selected_device
            .ok_or_else(|| invalid("ready missing selected_device"))?,
        active_device: msg
            .active_device
            .ok_or_else(|| invalid("ready missing active_device"))?,
        device_id: msg.device_id,
        threads: msg
            .threads
            .ok_or_else(|| invalid("ready missing threads"))?,
        max_pending_jobs: msg
            .max_pending_jobs
            .ok_or_else(|| invalid("ready missing max_pending_jobs"))?,
        max_utterance_samples: msg
            .max_utterance_samples
            .ok_or_else(|| invalid("ready missing max_utterance_samples"))?,
    }))
}

pub fn send_list_devices(writer: &mut impl Write) -> Result<(), VoiceDetectError> {
    let body = serde_json::to_vec(&TypeCommand {
        kind: "list_devices",
    })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)
}

pub fn send_ping(writer: &mut impl Write) -> Result<(), VoiceDetectError> {
    let body = serde_json::to_vec(&TypeCommand { kind: "ping" })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)
}

pub fn send_shutdown(writer: &mut impl Write) -> Result<(), VoiceDetectError> {
    let body = serde_json::to_vec(&TypeCommand { kind: "shutdown" })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)
}

pub fn send_cancel(writer: &mut impl Write, utterance_id: u64) -> Result<(), VoiceDetectError> {
    let body = serde_json::to_vec(&CancelCommand {
        kind: "cancel",
        utterance_id,
    })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)
}

pub fn send_start(
    writer: &mut impl Write,
    start: &StartRequest<'_>,
) -> Result<(), VoiceDetectError> {
    let body = serde_json::to_vec(&StartCommand {
        kind: "start",
        protocol: VERSION,
        model: start.model_path,
        device: start.device,
        device_id: start.device_id.clone(),
        threads: start.threads,
        max_pending_jobs: start.max_pending_jobs,
        expected_encoder_family: start.expected_encoder_family,
        artifact_sha256: start.artifact_sha256,
    })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)
}

pub fn send_embed(
    writer: &mut impl Write,
    utterance_id: u64,
    pcm: &[f32],
    timeout: Duration,
) -> Result<(), VoiceDetectError> {
    if pcm.is_empty() || pcm.len() > MAX_UTTERANCE_SAMPLES {
        return Err(invalid("PCM sample count is outside the utterance bound"));
    }
    if pcm.iter().any(|value| !value.is_finite()) {
        return Err(VoiceDetectError::InvalidInput(
            "PCM samples must all be finite".to_owned(),
        ));
    }
    let timeout_ms = u64::try_from(timeout.as_millis().clamp(
        u128::from(MIN_JOB_TIMEOUT_MS),
        u128::from(MAX_JOB_TIMEOUT_MS),
    ))
    .map_err(|_| invalid("timeout_ms overflow"))?;
    let body = serde_json::to_vec(&EmbedCommand {
        kind: "embed",
        utterance_id,
        sample_count: pcm.len(),
        sample_rate: 16_000,
        timeout_ms,
    })?;
    write_envelope(writer, KIND_CONTROL, &body, MAX_CONTROL_LEN)?;
    let mut bytes = Vec::with_capacity(pcm.len() * 4);
    for sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    write_envelope(writer, KIND_AUDIO, &bytes, MAX_UTTERANCE_SAMPLES * 4)
}
