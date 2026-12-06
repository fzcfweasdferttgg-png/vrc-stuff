//! Length-prefixed envelope framing for the helper's stdout stream.
//!
//! Every message the helper writes to stdout is exactly one envelope: a fixed
//! 12-byte little-endian header followed by `length` payload bytes. Control
//! envelopes carry UTF-8 JSON; audio envelopes carry one binary PCM frame.
//! Because every message is length-prefixed and self-describing, JSON and PCM
//! share one pipe without ever being ambiguous or interleaved: a reader always
//! knows where a message ends before looking at its bytes.

use std::io::{self, Read, Write};

/// Stream marker at the start of every envelope: "HXPC" (Hex Peer Capture).
pub const MAGIC: [u8; 4] = *b"HXPC";
/// Envelope format version emitted by this helper.
pub const VERSION: u16 = 1;
/// Header size in bytes: magic(4) + version(2) + kind(2) + length(4).
pub const HEADER_LEN: usize = 12;
/// Upper bound for a single payload; guards readers against corrupt lengths.
pub const MAX_PAYLOAD_LEN: usize = 64 * 1024 * 1024;

/// Payload interpretation of an envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvelopeKind {
    /// UTF-8 JSON control message ([`crate::messages::ControlMessage`]).
    Control = 1,
    /// One binary PCM frame ([`crate::frame::FrameHeader`] + sample bytes).
    Audio = 2,
}

impl EnvelopeKind {
    fn from_u16(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::Control),
            2 => Some(Self::Audio),
            _ => None,
        }
    }
}

/// One decoded envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Envelope {
    pub kind: EnvelopeKind,
    pub payload: Vec<u8>,
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// Serialize one envelope (header + payload) to `out`.
pub fn write_envelope<W: Write>(out: &mut W, kind: EnvelopeKind, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(invalid_data("envelope payload exceeds maximum length"));
    }
    let mut header = [0u8; HEADER_LEN];
    header[0..4].copy_from_slice(&MAGIC);
    header[4..6].copy_from_slice(&VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&(kind as u16).to_le_bytes());
    header[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    out.write_all(&header)?;
    out.write_all(payload)?;
    Ok(())
}

/// Read one envelope from `input`.
///
/// Returns `Ok(None)` only on a clean end of stream (no bytes left before a
/// new header). A truncated header or payload is an `UnexpectedEof` error, and
/// a bad magic/version/kind or an oversized length is an `InvalidData` error.
pub fn read_envelope<R: Read>(input: &mut R) -> io::Result<Option<Envelope>> {
    let mut header = [0u8; HEADER_LEN];
    let mut read = 0usize;
    while read < HEADER_LEN {
        let count = input.read(&mut header[read..])?;
        if count == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stream ended inside an envelope header",
            ));
        }
        read += count;
    }
    if header[0..4] != MAGIC {
        return Err(invalid_data("bad envelope magic"));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err(invalid_data("unsupported envelope version"));
    }
    let kind = EnvelopeKind::from_u16(u16::from_le_bytes([header[6], header[7]]))
        .ok_or_else(|| invalid_data("unknown envelope kind"))?;
    let length = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if length > MAX_PAYLOAD_LEN {
        return Err(invalid_data("envelope payload exceeds maximum length"));
    }
    let mut payload = vec![0u8; length];
    input.read_exact(&mut payload)?;
    Ok(Some(Envelope { kind, payload }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn envelope_round_trips_control_and_audio() {
        let mut buffer = Vec::new();
        write_envelope(&mut buffer, EnvelopeKind::Control, br#"{"type":"hello"}"#).unwrap();
        write_envelope(&mut buffer, EnvelopeKind::Audio, &[1, 2, 3, 4, 5]).unwrap();

        let mut input = buffer.as_slice();
        let first = read_envelope(&mut input).unwrap().unwrap();
        assert_eq!(first.kind, EnvelopeKind::Control);
        assert_eq!(first.payload, br#"{"type":"hello"}"#);
        let second = read_envelope(&mut input).unwrap().unwrap();
        assert_eq!(second.kind, EnvelopeKind::Audio);
        assert_eq!(second.payload, vec![1, 2, 3, 4, 5]);
        assert_eq!(read_envelope(&mut input).unwrap(), None);
    }

    #[test]
    fn empty_stream_is_a_clean_end() {
        let mut input: &[u8] = &[];
        assert_eq!(read_envelope(&mut input).unwrap(), None);
    }

    #[test]
    fn truncated_header_is_an_error_not_a_clean_end() {
        let mut input: &[u8] = b"HXP";
        let error = read_envelope(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn truncated_payload_is_an_error() {
        let mut buffer = Vec::new();
        write_envelope(&mut buffer, EnvelopeKind::Audio, &[1, 2, 3, 4]).unwrap();
        buffer.truncate(buffer.len() - 2);
        let mut input = buffer.as_slice();
        let error = read_envelope(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut buffer = Vec::new();
        write_envelope(&mut buffer, EnvelopeKind::Control, b"{}").unwrap();
        buffer[0] = b'J';
        let mut input = buffer.as_slice();
        let error = read_envelope(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversized_length_is_rejected_before_allocation() {
        let mut buffer = Vec::new();
        write_envelope(&mut buffer, EnvelopeKind::Control, b"{}").unwrap();
        let huge = (MAX_PAYLOAD_LEN as u32 + 1).to_le_bytes();
        buffer[8..12].copy_from_slice(&huge);
        let mut input = buffer.as_slice();
        let error = read_envelope(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn payload_may_contain_magic_and_header_lookalikes() {
        // PCM bytes are arbitrary; a fake header inside a payload must not
        // desynchronize the reader because framing is purely length-prefixed.
        let mut payload = vec![0u8; 64];
        payload[3..7].copy_from_slice(&MAGIC);
        payload[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut buffer = Vec::new();
        write_envelope(&mut buffer, EnvelopeKind::Audio, &payload).unwrap();
        write_envelope(&mut buffer, EnvelopeKind::Control, b"{}").unwrap();

        let mut input = buffer.as_slice();
        let first = read_envelope(&mut input).unwrap().unwrap();
        assert_eq!(first.payload, payload);
        let second = read_envelope(&mut input).unwrap().unwrap();
        assert_eq!(second.kind, EnvelopeKind::Control);
        assert_eq!(read_envelope(&mut input).unwrap(), None);
    }
}
