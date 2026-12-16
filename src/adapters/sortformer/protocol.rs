//! Bounded, safe Rust codec for the native Sortformer helper's `HXSD` v1
//! wire protocol over stdin/stdout.
//!
//! Framing: 12-byte little-endian envelope (`"HXSD"` | version u16 = 1 |
//! kind u16 | length u32). Kind 1 is UTF-8 JSON control (max 64 KiB); kind 2
//! is binary audio push (8-byte header + <= 65,536 f32 samples) or binary
//! diarization reply (32-byte header + frame-major f32 probabilities).

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::SortformerError;

pub const MAGIC: &[u8; 4] = b"HXSD";
pub const PROTOCOL_VERSION: u16 = 1;
pub const KIND_CONTROL: u16 = 1;
pub const KIND_AUDIO: u16 = 2;
pub const HEADER_LEN: usize = 12;
pub const MAX_CONTROL_BYTES: usize = 64 * 1024;
pub const MAX_PUSH_SAMPLES: usize = 65_536;
pub const PUSH_HEADER_LEN: usize = 8;
pub const MAX_PUSH_BYTES: usize = PUSH_HEADER_LEN + MAX_PUSH_SAMPLES * 4;
pub const AUDIO_REPLY_HEADER_LEN: usize = 32;
/// Maximum frames a single push or flush can legitimately produce.
pub const MAX_REPLY_FRAMES: usize = 4_096;
pub const MAX_REPLY_BYTES: usize =
    AUDIO_REPLY_HEADER_LEN + MAX_REPLY_FRAMES * MAX_SPEAKER_SLOTS * 4;
pub const MAX_STREAM_ID: u32 = 65_535;
pub const MAX_STREAMS: usize = 16;
pub const MAX_THREADS: u32 = 64;
pub const MAX_SPEAKER_SLOTS: usize = 8;
pub const MAX_SPEAKER_SLOTS_U32: u32 = 8;
const MAX_SPEAKER_SLOTS_U8: u8 = 8;
pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub const HOP_SAMPLES: u64 = 160;
pub const HOP_SAMPLES_U32: u32 = 160;
pub const ENCODER_FRAME_SAMPLES: u32 = 1_280;
pub const MAX_SLICE_SAMPLES: u32 = 340 * ENCODER_FRAME_SAMPLES;
pub const MAX_LOOKAHEAD_SAMPLES: u32 = 40 * ENCODER_FRAME_SAMPLES;
pub const MAX_LOOKAHEAD_SAMPLES_I32: i32 = 51_200;
pub const MAX_SEGMENT_HISTORY_SECONDS: u32 = 3_600;
pub const MAX_SEGMENTS_PER_REPLY: usize = 256;
const MAX_REPLY_FRAMES_U32: u32 = 4_096;
const MAX_HELPER_CODE_CHARS: usize = 64;
const MAX_HELPER_MESSAGE_CHARS: usize = 256;
const PROBABILITY_EPSILON: f32 = 1e-6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvelopeKind {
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

    const fn max_payload(self) -> usize {
        match self {
            Self::Control => MAX_CONTROL_BYTES,
            Self::Audio => {
                if MAX_REPLY_BYTES > MAX_PUSH_BYTES {
                    MAX_REPLY_BYTES
                } else {
                    MAX_PUSH_BYTES
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct Envelope {
    pub kind: EnvelopeKind,
    pub payload: Vec<u8>,
}

pub fn read_envelope<R: Read>(reader: &mut R) -> Result<Option<Envelope>, String> {
    let mut header = [0_u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err("truncated envelope header".to_owned()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err("could not read the helper response header".to_owned()),
        }
    }
    if &header[..4] != MAGIC {
        return Err("response magic is not HXSD".to_owned());
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != PROTOCOL_VERSION {
        return Err(format!("unsupported helper envelope version {version}"));
    }
    let kind = EnvelopeKind::from_raw(u16::from_le_bytes([header[6], header[7]]))?;
    let length = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if length > kind.max_payload() {
        return Err("helper response payload exceeds the protocol limit".to_owned());
    }
    let mut payload = vec![0_u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|_| "truncated helper response payload".to_owned())?;
    Ok(Some(Envelope { kind, payload }))
}

pub fn write_envelope<W: Write>(
    writer: &mut W,
    kind: EnvelopeKind,
    payload: &[u8],
) -> Result<(), SortformerError> {
    if payload.len() > kind.max_payload() {
        return Err(SortformerError::Protocol(
            "outgoing helper payload exceeds the protocol limit".to_owned(),
        ));
    }
    let length = u32::try_from(payload.len()).map_err(|_| {
        SortformerError::Protocol("outgoing helper payload is too large".to_owned())
    })?;
    let mut header = [0_u8; HEADER_LEN];
    header[..4].copy_from_slice(MAGIC);
    header[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&kind.raw().to_le_bytes());
    header[8..12].copy_from_slice(&length.to_le_bytes());
    writer
        .write_all(&header)
        .and_then(|()| writer.write_all(payload))
        .and_then(|()| writer.flush())
        .map_err(|_| SortformerError::Protocol("could not write to the helper stdin".to_owned()))
}

pub fn encode_push(stream_id: u32, samples: &[f32]) -> Result<Vec<u8>, SortformerError> {
    validate_stream_id(stream_id)?;
    if samples.is_empty() || samples.len() > MAX_PUSH_SAMPLES {
        return Err(SortformerError::Protocol(
            "push sample count is outside 1..=65536".to_owned(),
        ));
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(SortformerError::Protocol(
            "push samples must be finite".to_owned(),
        ));
    }
    let mut payload = Vec::with_capacity(PUSH_HEADER_LEN + samples.len() * 4);
    payload.extend_from_slice(&stream_id.to_le_bytes());
    let count = u32::try_from(samples.len())
        .map_err(|_| SortformerError::Protocol("push sample count overflow".to_owned()))?;
    payload.extend_from_slice(&count.to_le_bytes());
    for &sample in samples {
        payload.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(payload)
}

pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, SortformerError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| SortformerError::Protocol("could not encode a control message".to_owned()))?;
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(SortformerError::Protocol(
            "control message exceeds 64 KiB".to_owned(),
        ));
    }
    Ok(bytes)
}

pub fn validate_stream_id(stream_id: u32) -> Result<(), SortformerError> {
    if !(1..=MAX_STREAM_ID).contains(&stream_id) {
        return Err(SortformerError::Protocol(
            "stream_id must be within 1..=65535".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct StartMessage<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub protocol: u16,
    pub model: &'a str,
    pub device: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub threads: u32,
    pub slice_samples: u32,
    pub lookahead_samples: i32,
    pub segment_history_seconds: u32,
}

#[derive(Debug, Serialize)]
pub struct StreamCommand<'a> {
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub stream_id: u32,
}

#[derive(Debug, Serialize)]
pub struct ShutdownMessage {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
pub struct GetSegmentsCommand {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub stream_id: u32,
    pub threshold: f32,
    pub neg_threshold: f32,
    pub min_speech_ms: u32,
    pub min_silence_ms: u32,
    pub speech_pad_ms: u32,
    pub max_segments: u32,
    pub clear: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
struct SegmentsWire {
    #[serde(rename = "type")]
    kind: String,
    stream_id: u32,
    history_start_frame: u64,
    history_end_frame: u64,
    history_end_sample: u64,
    truncated: bool,
    segments_truncated: bool,
    overlaps_truncated: bool,
    flushed: bool,
    segments: Vec<NativeSegmentWire>,
    overlaps: Vec<NativeOverlapWire>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeSegmentWire {
    speaker: u8,
    speaker_mask: u32,
    start_sample: u64,
    end_sample: u64,
    start_ms: u64,
    end_ms: u64,
    mean_probability: f32,
    peak_probability: f32,
    overlap: bool,
    overlap_samples: u64,
    #[serde(rename = "final")]
    final_segment: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeOverlapWire {
    start_sample: u64,
    end_sample: u64,
    start_ms: u64,
    end_ms: u64,
    speakers: Vec<u8>,
    speaker_mask: u32,
    speaker_count: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortformerModelInfo {
    pub arch: String,
    pub device: String,
    pub device_description: String,
    pub device_id: Option<String>,
    pub sample_rate: u32,
    pub hop_samples: u32,
    pub warmup_samples: u32,
    pub output_count: u32,
    pub max_lookahead_samples: u32,
    pub slice_samples: u32,
    pub lookahead_samples: u32,
    pub input_buffer_latency_samples: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortformerDevice {
    pub name: String,
    pub description: String,
    pub backend: String,
    pub device_type: String,
    pub device_id: Option<String>,
    pub memory_total: u64,
    pub memory_free: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeSegment {
    pub speaker: u8,
    pub start_sample: u64,
    pub end_sample: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub mean_probability: f32,
    pub peak_probability: f32,
    pub overlap: bool,
    pub overlap_samples: u64,
    pub final_segment: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeOverlap {
    pub start_sample: u64,
    pub end_sample: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub speakers: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SegmentsReply {
    pub stream_id: u32,
    pub history_start_frame: u64,
    pub history_end_frame: u64,
    pub history_end_sample: u64,
    pub truncated: bool,
    pub segments_truncated: bool,
    pub overlaps_truncated: bool,
    pub flushed: bool,
    pub segments: Vec<NativeSegment>,
    pub overlaps: Vec<NativeOverlap>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioReply {
    pub stream_id: u32,
    pub first_frame: u64,
    pub frame_count: u32,
    pub output_count: u32,
    pub first_frame_end_sample: u64,
    pub buffered_samples: u32,
    pub probabilities: Vec<f32>,
}

impl AudioReply {
    pub fn frame_probabilities(&self, index: usize) -> &[f32] {
        let start = index * self.output_count as usize;
        &self.probabilities[start..start + self.output_count as usize]
    }
}

#[derive(Debug)]
pub enum ControlReply {
    Ready(SortformerModelInfo),
    Devices(Vec<SortformerDevice>),
    StreamCreated(u32),
    StreamReset(u32),
    StreamClosed(u32),
    Segments(SegmentsReply),
    Shutdown,
    Error {
        code: String,
        message: String,
        fatal: bool,
    },
}

fn control_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, SortformerError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| SortformerError::Protocol(format!("control reply is missing '{field}'")))
}

fn control_u32(value: &Value, field: &str) -> Result<u32, SortformerError> {
    let number = value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| SortformerError::Protocol(format!("control reply is missing '{field}'")))?;
    u32::try_from(number)
        .map_err(|_| SortformerError::Protocol(format!("control reply '{field}' is out of range")))
}

fn control_stream_id(value: &Value) -> Result<u32, SortformerError> {
    let id = control_u32(value, "stream_id")?;
    validate_stream_id(id)?;
    Ok(id)
}

fn optional_device_id(value: &Value) -> Result<Option<String>, SortformerError> {
    match value.get("device_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.trim().is_empty() && !id.chars().any(char::is_control) => {
            Ok(Some(id.clone()))
        }
        Some(_) => Err(SortformerError::Protocol(
            "helper reported an invalid device_id".to_owned(),
        )),
    }
}

pub fn decode_control_reply(payload: &[u8]) -> Result<ControlReply, SortformerError> {
    if payload.len() > MAX_CONTROL_BYTES {
        return Err(SortformerError::Protocol(
            "control reply is too large".to_owned(),
        ));
    }
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| SortformerError::Protocol("control reply is not valid JSON".to_owned()))?;
    if !value.is_object() {
        return Err(SortformerError::Protocol(
            "control reply must be a JSON object".to_owned(),
        ));
    }
    match control_str(&value, "type")? {
        "ready" => decode_ready(&value),
        "devices" => decode_devices(&value),
        "stream_created" => Ok(ControlReply::StreamCreated(control_stream_id(&value)?)),
        "stream_reset" => Ok(ControlReply::StreamReset(control_stream_id(&value)?)),
        "stream_closed" => Ok(ControlReply::StreamClosed(control_stream_id(&value)?)),
        "segments" => decode_segments(&value).map(ControlReply::Segments),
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
        _ => Err(SortformerError::Protocol(
            "helper sent an unknown control reply type".to_owned(),
        )),
    }
}

fn decode_ready(value: &Value) -> Result<ControlReply, SortformerError> {
    if control_u32(value, "protocol")? != u32::from(PROTOCOL_VERSION) {
        return Err(SortformerError::Protocol(
            "helper reported an unsupported protocol version".to_owned(),
        ));
    }
    let arch = control_str(value, "arch")?.to_owned();
    if arch != "sortformer" {
        return Err(SortformerError::Protocol(
            "helper reported a non-Sortformer architecture".to_owned(),
        ));
    }
    let output_count = control_u32(value, "output_count")?;
    let max_speakers = control_u32(value, "max_speakers")?;
    if control_str(value, "output_kind")? != "speakers"
        || output_count == 0
        || output_count > MAX_SPEAKER_SLOTS_U32
        || max_speakers != output_count
    {
        return Err(SortformerError::Protocol(
            "helper reported a non-diarization or out-of-range speaker output".to_owned(),
        ));
    }
    let sample_rate = control_u32(value, "sample_rate")?;
    let hop_samples = control_u32(value, "hop_samples")?;
    let frame_samples = control_u32(value, "frame_samples")?;
    if sample_rate != SAMPLE_RATE_HZ
        || hop_samples != HOP_SAMPLES_U32
        || frame_samples != HOP_SAMPLES_U32
    {
        return Err(SortformerError::Protocol(
            "helper reported an unsupported sample rate or frame hop".to_owned(),
        ));
    }
    let slice_samples = control_u32(value, "slice_samples")?;
    let lookahead_samples = control_u32(value, "lookahead_samples")?;
    let max_lookahead_samples = control_u32(value, "max_lookahead_samples")?;
    let input_buffer_latency_samples = control_u32(value, "input_buffer_latency_samples")?;
    if slice_samples == 0
        || slice_samples > MAX_SLICE_SAMPLES
        || !slice_samples.is_multiple_of(ENCODER_FRAME_SAMPLES)
        || lookahead_samples > MAX_LOOKAHEAD_SAMPLES
        || !lookahead_samples.is_multiple_of(ENCODER_FRAME_SAMPLES)
        || max_lookahead_samples != MAX_LOOKAHEAD_SAMPLES
        || input_buffer_latency_samples != slice_samples.saturating_add(lookahead_samples)
    {
        return Err(SortformerError::Protocol(
            "helper reported inconsistent slice or lookahead metadata".to_owned(),
        ));
    }
    let warmup_samples = match value.get("warmup_samples") {
        None => 0,
        Some(_) => control_u32(value, "warmup_samples")?,
    };
    Ok(ControlReply::Ready(SortformerModelInfo {
        arch,
        device: control_str(value, "device")?.to_owned(),
        device_description: value
            .get("device_description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        device_id: optional_device_id(value)?,
        sample_rate,
        hop_samples,
        warmup_samples,
        output_count,
        max_lookahead_samples,
        slice_samples,
        lookahead_samples,
        input_buffer_latency_samples,
    }))
}

fn decode_devices(value: &Value) -> Result<ControlReply, SortformerError> {
    if control_u32(value, "protocol")? != u32::from(PROTOCOL_VERSION) {
        return Err(SortformerError::Protocol(
            "helper reported an unsupported protocol version".to_owned(),
        ));
    }
    let raw_devices = value
        .get("devices")
        .and_then(Value::as_array)
        .ok_or_else(|| SortformerError::Protocol("devices reply is missing its list".to_owned()))?;
    let mut devices = Vec::with_capacity(raw_devices.len().min(64));
    for entry in raw_devices.iter().take(64) {
        devices.push(SortformerDevice {
            name: control_str(entry, "name")?.to_owned(),
            description: entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            backend: control_str(entry, "backend")?.to_owned(),
            device_type: control_str(entry, "device_type")?.to_owned(),
            device_id: optional_device_id(entry)?,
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

fn decode_segments(value: &Value) -> Result<SegmentsReply, SortformerError> {
    let wire: SegmentsWire = serde_json::from_value(value.clone())
        .map_err(|_| SortformerError::Protocol("segments reply has invalid fields".to_owned()))?;
    let stream_id = validate_segments_header(&wire)?;
    let mut segments = Vec::with_capacity(wire.segments.len());
    for segment in &wire.segments {
        segments.push(validate_segment(segment)?);
    }
    let mut overlaps = Vec::with_capacity(wire.overlaps.len());
    for overlap in wire.overlaps {
        overlaps.push(validate_overlap(overlap)?);
    }
    Ok(SegmentsReply {
        stream_id,
        history_start_frame: wire.history_start_frame,
        history_end_frame: wire.history_end_frame,
        history_end_sample: wire.history_end_sample,
        truncated: wire.truncated,
        segments_truncated: wire.segments_truncated,
        overlaps_truncated: wire.overlaps_truncated,
        flushed: wire.flushed,
        segments,
        overlaps,
    })
}

fn validate_segments_header(wire: &SegmentsWire) -> Result<u32, SortformerError> {
    validate_stream_id(wire.stream_id)?;
    if wire.kind != "segments"
        || wire.segments.len() > MAX_SEGMENTS_PER_REPLY
        || wire.overlaps.len() > MAX_SEGMENTS_PER_REPLY
        || wire.history_end_frame < wire.history_start_frame
        || wire.history_end_sample != wire.history_end_frame.saturating_mul(HOP_SAMPLES)
    {
        return Err(SortformerError::Protocol(
            "segments reply header is inconsistent".to_owned(),
        ));
    }
    Ok(wire.stream_id)
}

fn validate_segment(segment: &NativeSegmentWire) -> Result<NativeSegment, SortformerError> {
    let valid_mask = segment.speaker < MAX_SPEAKER_SLOTS_U8
        && segment.speaker_mask == (1_u32 << segment.speaker);
    let valid_span = segment.end_sample > segment.start_sample
        && segment.start_ms == segment.start_sample / (HOP_SAMPLES / 10)
        && segment.end_ms == segment.end_sample / (HOP_SAMPLES / 10)
        && segment.overlap_samples <= segment.end_sample - segment.start_sample;
    let mean = segment.mean_probability;
    let peak = segment.peak_probability;
    let valid_probs = mean.is_finite()
        && peak.is_finite()
        && (0.0..=1.0).contains(&mean)
        && (0.0..=1.0).contains(&peak)
        && mean <= peak + PROBABILITY_EPSILON;
    if !valid_mask || !valid_span || !valid_probs {
        return Err(SortformerError::Protocol(
            "segments reply contained an invalid speaker segment".to_owned(),
        ));
    }
    Ok(NativeSegment {
        speaker: segment.speaker,
        start_sample: segment.start_sample,
        end_sample: segment.end_sample,
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        mean_probability: mean.clamp(0.0, 1.0),
        peak_probability: peak.clamp(0.0, 1.0),
        overlap: segment.overlap,
        overlap_samples: segment.overlap_samples,
        final_segment: segment.final_segment,
    })
}

fn validate_overlap(overlap: NativeOverlapWire) -> Result<NativeOverlap, SortformerError> {
    let mut mask = 0_u32;
    let mut sorted = overlap.speakers.clone();
    sorted.sort_unstable();
    sorted.dedup();
    for &speaker in &overlap.speakers {
        if speaker >= MAX_SPEAKER_SLOTS_U8 {
            return Err(SortformerError::Protocol(
                "overlap reply named an out-of-range speaker slot".to_owned(),
            ));
        }
        mask |= 1_u32 << speaker;
    }
    let valid_span = overlap.end_sample > overlap.start_sample
        && overlap.start_ms == overlap.start_sample / (HOP_SAMPLES / 10)
        && overlap.end_ms == overlap.end_sample / (HOP_SAMPLES / 10);
    if !valid_span
        || overlap.speakers.len() < 2
        || sorted != overlap.speakers
        || overlap.speaker_count as usize != overlap.speakers.len()
        || overlap.speaker_mask != mask
    {
        return Err(SortformerError::Protocol(
            "overlap reply contained inconsistent speaker metadata".to_owned(),
        ));
    }
    Ok(NativeOverlap {
        start_sample: overlap.start_sample,
        end_sample: overlap.end_sample,
        start_ms: overlap.start_ms,
        end_ms: overlap.end_ms,
        speakers: overlap.speakers,
    })
}

pub fn decode_audio_reply(payload: &[u8]) -> Result<AudioReply, SortformerError> {
    if payload.len() < AUDIO_REPLY_HEADER_LEN {
        return Err(SortformerError::Protocol(
            "audio reply is shorter than 32 bytes".to_owned(),
        ));
    }
    let stream_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    validate_stream_id(stream_id)?;
    let first_frame = u64::from_le_bytes([
        payload[4],
        payload[5],
        payload[6],
        payload[7],
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]);
    let frame_count = u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
    let output_count = u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
    let first_frame_end_sample = u64::from_le_bytes([
        payload[20],
        payload[21],
        payload[22],
        payload[23],
        payload[24],
        payload[25],
        payload[26],
        payload[27],
    ]);
    let buffered_samples = u32::from_le_bytes([payload[28], payload[29], payload[30], payload[31]]);
    let expected_end = first_frame
        .checked_add(1)
        .and_then(|frame| frame.checked_mul(HOP_SAMPLES))
        .ok_or_else(|| SortformerError::Protocol("audio reply frame index overflow".to_owned()))?;
    if output_count == 0
        || output_count > MAX_SPEAKER_SLOTS_U32
        || frame_count > MAX_REPLY_FRAMES_U32
        || first_frame_end_sample != expected_end
    {
        return Err(SortformerError::Protocol(
            "audio reply header metadata is out of range".to_owned(),
        ));
    }
    let value_count = (frame_count as usize)
        .checked_mul(output_count as usize)
        .ok_or_else(|| SortformerError::Protocol("audio reply value count overflow".to_owned()))?;
    let expected_len = AUDIO_REPLY_HEADER_LEN + value_count * 4;
    if payload.len() != expected_len {
        return Err(SortformerError::Protocol(
            "audio reply byte length does not match frame_count * output_count".to_owned(),
        ));
    }
    let mut probabilities = Vec::with_capacity(value_count);
    for chunk in payload[AUDIO_REPLY_HEADER_LEN..].as_chunks::<4>().0 {
        let prob = f32::from_bits(u32::from_le_bytes(*chunk));
        if !prob.is_finite() || !(-PROBABILITY_EPSILON..=1.0 + PROBABILITY_EPSILON).contains(&prob)
        {
            return Err(SortformerError::Protocol(
                "audio reply contained an invalid probability".to_owned(),
            ));
        }
        probabilities.push(prob.clamp(0.0, 1.0));
    }
    Ok(AudioReply {
        stream_id,
        first_frame,
        frame_count,
        output_count,
        first_frame_end_sample,
        buffered_samples,
        probabilities,
    })
}

/// Keep helper error codes/messages bounded and strip anything that looks
/// like a filesystem path or internal source location before surfacing it.
pub fn sanitize_helper_error(raw_code: &str, raw_message: &str) -> (String, String) {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::io::Cursor;

    #[test]
    fn envelope_round_trips_and_rejects_oversized_payloads() {
        let payload = br#"{"type":"shutdown"}"#;
        let mut bytes = Vec::new();
        write_envelope(&mut bytes, EnvelopeKind::Control, payload).unwrap();
        let decoded = read_envelope(&mut Cursor::new(&bytes)).unwrap().unwrap();
        assert_eq!(decoded.kind, EnvelopeKind::Control);
        assert_eq!(decoded.payload, payload);
        assert!(read_envelope(&mut Cursor::new(&bytes[1..])).is_err());
        let mut huge = vec![0_u8; HEADER_LEN];
        huge[..4].copy_from_slice(MAGIC);
        huge[4..6].copy_from_slice(&1_u16.to_le_bytes());
        huge[6..8].copy_from_slice(&KIND_CONTROL.to_le_bytes());
        huge[8..12].copy_from_slice(&u32::try_from(MAX_CONTROL_BYTES + 1).unwrap().to_le_bytes());
        assert!(read_envelope(&mut Cursor::new(huge)).is_err());
    }

    #[test]
    fn audio_reply_enforces_exact_frame_metadata_and_probability_bounds() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&4_u64.to_le_bytes());
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&2_u32.to_le_bytes());
        payload.extend_from_slice(&(5_u64 * HOP_SAMPLES).to_le_bytes());
        payload.extend_from_slice(&160_u32.to_le_bytes());
        payload.extend_from_slice(&0.75_f32.to_le_bytes());
        payload.extend_from_slice(&0.25_f32.to_le_bytes());
        let reply = decode_audio_reply(&payload).unwrap();
        assert_eq!(reply.first_frame, 4);
        assert_eq!(reply.first_frame_end_sample, 800);
        assert_eq!(reply.frame_probabilities(0), &[0.75, 0.25]);

        let mut wrong_end = payload.clone();
        wrong_end[20..28].copy_from_slice(&(999_u64).to_le_bytes());
        assert!(decode_audio_reply(&wrong_end).is_err());
        let mut nan_prob = payload.clone();
        nan_prob[32..36].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_audio_reply(&nan_prob).is_err());
        let mut trailing = payload.clone();
        trailing.push(0);
        assert!(decode_audio_reply(&trailing).is_err());
    }

    #[test]
    fn sanitizer_redacts_paths_and_bounds_messages() {
        let (code, message) = sanitize_helper_error(
            "model_load_failed",
            "failed to open U:\\secret\\path\\model.gguf at line 42\n",
        );
        assert_eq!(code, "model_load_failed");
        assert!(!message.contains("secret"));
        assert!(!message.contains(".gguf"));
        let (long_code, _) = sanitize_helper_error(&"x".repeat(200), "ok");
        assert_eq!(long_code.len(), MAX_HELPER_CODE_CHARS);
    }
}
