//! Typed envelope stream I/O over any `Read`/`Write`.
//!
//! The helper writes control JSON and audio PCM through one
//! [`EnvelopeWriter`], so the two message classes share a pipe while staying
//! cleanly framed. Tests drive the same code over in-memory buffers.

use std::io::{self, Read, Write};

use crate::envelope::{self, Envelope, EnvelopeKind};
use crate::frame::FrameHeader;
use crate::messages::ControlMessage;

/// Writes control and audio envelopes, flushing after each one so the parent
/// sees messages as they happen.
pub struct EnvelopeWriter<W: Write> {
    inner: W,
}

impl<W: Write> EnvelopeWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    pub fn write_control(&mut self, message: &ControlMessage) -> io::Result<()> {
        let payload = serde_json::to_vec(message)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        envelope::write_envelope(&mut self.inner, EnvelopeKind::Control, &payload)?;
        self.inner.flush()
    }

    /// Write one audio frame: the encoded header followed by `data`, which
    /// must be exactly `frame_count * block_align` bytes of interleaved PCM.
    pub fn write_audio(&mut self, header: &FrameHeader, data: &[u8]) -> io::Result<()> {
        let mut payload = Vec::with_capacity(crate::frame::FRAME_HEADER_LEN + data.len());
        payload.extend_from_slice(&header.encode());
        payload.extend_from_slice(data);
        envelope::write_envelope(&mut self.inner, EnvelopeKind::Audio, &payload)?;
        self.inner.flush()
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

/// Reads envelopes from a stream.
pub struct EnvelopeReader<R: Read> {
    inner: R,
}

impl<R: Read> EnvelopeReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Next envelope, or `None` on a clean end of stream.
    pub fn read_envelope(&mut self) -> io::Result<Option<Envelope>> {
        envelope::read_envelope(&mut self.inner)
    }

    /// Next envelope, requiring it to be a control message and parsing its
    /// JSON. Useful for tests and tooling.
    pub fn read_control(&mut self) -> io::Result<Option<ControlMessage>> {
        match self.read_envelope()? {
            None => Ok(None),
            Some(envelope) if envelope.kind == EnvelopeKind::Control => {
                let message = serde_json::from_slice(&envelope.payload)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                Ok(Some(message))
            }
            Some(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a control envelope",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::frame::{SampleFormat, StreamFormat};

    fn format() -> StreamFormat {
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: SampleFormat::F32Le,
        }
    }

    #[test]
    fn writer_and_reader_round_trip_mixed_envelopes() {
        let mut writer = EnvelopeWriter::new(Vec::new());
        writer.write_control(&ControlMessage::hello()).unwrap();
        let header = FrameHeader::new(format(), 2, 0);
        writer.write_audio(&header, &[0u8; 16]).unwrap();
        writer
            .write_control(&ControlMessage::TargetExited { pid: 7 })
            .unwrap();
        let bytes = writer.into_inner();

        let mut reader = EnvelopeReader::new(bytes.as_slice());
        let hello = reader.read_control().unwrap().unwrap();
        assert!(matches!(hello, ControlMessage::Hello { protocol: 1, .. }));
        let envelope = reader.read_envelope().unwrap().unwrap();
        assert_eq!(envelope.kind, EnvelopeKind::Audio);
        let (decoded, data) = FrameHeader::decode(&envelope.payload).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(data, &[0u8; 16]);
        let terminal = reader.read_control().unwrap().unwrap();
        assert_eq!(terminal, ControlMessage::TargetExited { pid: 7 });
        assert!(reader.read_envelope().unwrap().is_none());
    }

    #[test]
    fn read_control_rejects_an_audio_envelope() {
        let mut writer = EnvelopeWriter::new(Vec::new());
        writer
            .write_audio(&FrameHeader::new(format(), 0, 0), &[])
            .unwrap();
        let bytes = writer.into_inner();
        let mut reader = EnvelopeReader::new(bytes.as_slice());
        let error = reader.read_control().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
