//! Binary layout of one audio envelope payload.
//!
//! An audio payload is a fixed 28-byte little-endian header followed by
//! `frame_count * channels * bytes_per_sample` bytes of interleaved PCM. The
//! header repeats the stream format so every frame is self-describing and a
//! consumer never has to correlate with the handshake to interpret samples.

use serde::{Deserialize, Serialize};

/// Size of the fixed audio frame header in bytes.
pub const FRAME_HEADER_LEN: usize = 28;

const FLAG_DISCONTINUITY: u32 = 1 << 0;
const FLAG_SILENT: u32 = 1 << 1;

const SAMPLE_FORMAT_F32_LE: u16 = 1;
const SAMPLE_FORMAT_S16_LE: u16 = 2;

/// PCM sample encoding of a stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SampleFormat {
    #[serde(rename = "f32le")]
    F32Le,
    #[serde(rename = "s16le")]
    S16Le,
}

impl SampleFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32Le => 4,
            Self::S16Le => 2,
        }
    }

    fn to_u16(self) -> u16 {
        match self {
            Self::F32Le => SAMPLE_FORMAT_F32_LE,
            Self::S16Le => SAMPLE_FORMAT_S16_LE,
        }
    }

    fn from_u16(value: u16) -> Option<Self> {
        match value {
            SAMPLE_FORMAT_F32_LE => Some(Self::F32Le),
            SAMPLE_FORMAT_S16_LE => Some(Self::S16Le),
            _ => None,
        }
    }
}

/// Format of the PCM stream carried by audio envelopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: SampleFormat,
}

impl StreamFormat {
    /// Bytes in one per-channel sample frame (all channels).
    pub fn block_align(self) -> usize {
        usize::from(self.channels) * self.sample_format.bytes_per_sample()
    }
}

/// Header of one audio frame; describes the `data` that follows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: SampleFormat,
    /// Audio before this frame was lost or the stream glitched (or this is the
    /// first frame of the stream); stateful consumers must reset.
    pub discontinuity: bool,
    /// The source delivered explicit silence for this frame.
    pub silent: bool,
    /// Per-channel sample frames in `data`.
    pub frame_count: u32,
    /// Index of this frame's first sample in the capture stream; advances by
    /// `frame_count` for every emitted frame, including silent ones.
    pub first_sample: u64,
}

impl FrameHeader {
    pub fn new(format: StreamFormat, frame_count: u32, first_sample: u64) -> Self {
        Self {
            sample_rate: format.sample_rate,
            channels: format.channels,
            sample_format: format.sample_format,
            discontinuity: false,
            silent: false,
            frame_count,
            first_sample,
        }
    }

    pub fn encode(self) -> [u8; FRAME_HEADER_LEN] {
        let mut flags = 0u32;
        if self.discontinuity {
            flags |= FLAG_DISCONTINUITY;
        }
        if self.silent {
            flags |= FLAG_SILENT;
        }
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&self.sample_rate.to_le_bytes());
        out[4..6].copy_from_slice(&self.channels.to_le_bytes());
        out[6..8].copy_from_slice(&self.sample_format.to_u16().to_le_bytes());
        out[8..12].copy_from_slice(&flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.frame_count.to_le_bytes());
        out[16..24].copy_from_slice(&self.first_sample.to_le_bytes());
        // bytes 24..28 are reserved and stay zero.
        out
    }

    /// Parse a header and return it with the PCM data slice that follows.
    pub fn decode(payload: &[u8]) -> Result<(Self, &[u8]), FrameError> {
        if payload.len() < FRAME_HEADER_LEN {
            return Err(FrameError::Truncated);
        }
        let sample_rate = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let channels = u16::from_le_bytes([payload[4], payload[5]]);
        let sample_format = SampleFormat::from_u16(u16::from_le_bytes([payload[6], payload[7]]))
            .ok_or(FrameError::UnknownSampleFormat)?;
        let flags = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        let frame_count = u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let first_sample = u64::from_le_bytes([
            payload[16],
            payload[17],
            payload[18],
            payload[19],
            payload[20],
            payload[21],
            payload[22],
            payload[23],
        ]);
        let header = Self {
            sample_rate,
            channels,
            sample_format,
            discontinuity: flags & FLAG_DISCONTINUITY != 0,
            silent: flags & FLAG_SILENT != 0,
            frame_count,
            first_sample,
        };
        let data = &payload[FRAME_HEADER_LEN..];
        let expected = frame_count as usize * channels as usize * sample_format.bytes_per_sample();
        if data.len() != expected {
            return Err(FrameError::LengthMismatch {
                expected,
                actual: data.len(),
            });
        }
        Ok((header, data))
    }
}

/// Why an audio payload could not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameError {
    Truncated,
    UnknownSampleFormat,
    LengthMismatch { expected: usize, actual: usize },
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => write!(f, "audio payload shorter than the frame header"),
            Self::UnknownSampleFormat => write!(f, "unknown sample format tag"),
            Self::LengthMismatch { expected, actual } => write!(
                f,
                "audio payload length mismatch: expected {expected} data bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for FrameError {}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn format() -> StreamFormat {
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: SampleFormat::F32Le,
        }
    }

    #[test]
    fn frame_header_round_trips_flags_and_counters() {
        let mut header = FrameHeader::new(format(), 480, 960);
        header.discontinuity = true;
        header.silent = true;
        let data = vec![0xABu8; 480 * 2 * 4];
        let mut payload = header.encode().to_vec();
        payload.extend_from_slice(&data);

        let (decoded, decoded_data) = FrameHeader::decode(&payload).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(decoded_data, data.as_slice());
    }

    #[test]
    fn decode_rejects_truncated_and_mismatched_payloads() {
        assert_eq!(FrameHeader::decode(&[0u8; 10]), Err(FrameError::Truncated));
        let header = FrameHeader::new(format(), 480, 0).encode();
        let error = FrameHeader::decode(&header).unwrap_err();
        assert_eq!(
            error,
            FrameError::LengthMismatch {
                expected: 480 * 2 * 4,
                actual: 0
            }
        );
    }

    #[test]
    fn decode_rejects_unknown_sample_format() {
        let mut header = FrameHeader::new(format(), 0, 0).encode();
        header[6..8].copy_from_slice(&99u16.to_le_bytes());
        assert_eq!(
            FrameHeader::decode(&header),
            Err(FrameError::UnknownSampleFormat)
        );
    }

    #[test]
    fn block_align_matches_sample_format() {
        assert_eq!(format().block_align(), 8);
        let s16 = StreamFormat {
            sample_format: SampleFormat::S16Le,
            ..format()
        };
        assert_eq!(s16.block_align(), 4);
    }
}
