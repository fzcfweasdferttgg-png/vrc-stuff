//! Capture session orchestration, independent of the Windows audio backend.
//!
//! The session owns the protocol contract: handshake first, then audio frames
//! with a continuous sample counter, then exactly one terminal message. The
//! backend only activates/starts/pumps/stops a capture stream, which keeps the
//! whole session testable with a scripted fake and no audio hardware.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::frame::{FrameHeader, StreamFormat};
use crate::messages::ControlMessage;
use crate::protocol::EnvelopeWriter;

/// How long one pump waits for new packets or target exit before returning.
pub const PUMP_INTERVAL: Duration = Duration::from_millis(10);

/// Why a capture could not start or continue. `code()` is the stable
/// machine-readable key used in the terminal `error` control message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureError {
    /// The OS is older than Windows 10 build 20438 (process loopback minimum).
    UnsupportedOs { build: u32 },
    /// Process-specific activation failed; there is no device-wide fallback.
    Activation(String),
    /// The audio client refused every supported stream format.
    FormatUnsupported(String),
    /// The actual mix format differs from the initialized format.
    FormatMismatch(String),
    /// The target process handle could not be opened or waited on.
    TargetWatch(String),
    /// The verified handle's creation time differs from the expected instance
    /// (the PID was reused between resolution and activation).
    IdentityMismatch { expected: u64, actual: Option<u64> },
    /// Reading capture packets failed.
    Read(String),
    /// Starting the stream failed.
    Start(String),
}

impl CaptureError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedOs { .. } => "unsupported_os",
            Self::Activation(_) => "activation_failed",
            Self::FormatUnsupported(_) => "format_unsupported",
            Self::FormatMismatch(_) => "format_mismatch",
            Self::TargetWatch(_) => "target_watch_failed",
            Self::IdentityMismatch { .. } => "identity_mismatch",
            Self::Read(_) => "capture_read_failed",
            Self::Start(_) => "capture_start_failed",
        }
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedOs { build } => write!(
                f,
                "Windows 10 build 20438 or later is required for process-specific capture (this system reports build {build})"
            ),
            Self::Activation(message) => write!(f, "process-specific activation failed: {message}"),
            Self::FormatUnsupported(message) => {
                write!(f, "no supported capture format: {message}")
            }
            Self::FormatMismatch(message) => write!(f, "capture format mismatch: {message}"),
            Self::TargetWatch(message) => write!(f, "cannot watch the target process: {message}"),
            Self::IdentityMismatch { expected, actual } => match actual {
                Some(actual) => write!(
                    f,
                    "PID was reused: expected creation time {expected}, live process has {actual}"
                ),
                None => write!(
                    f,
                    "the target process creation time could not be queried on the verified handle (expected {expected})"
                ),
            },
            Self::Read(message) => write!(f, "capture read failed: {message}"),
            Self::Start(message) => write!(f, "capture start failed: {message}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// One captured packet from the backend, before framing.
#[derive(Clone, Debug, PartialEq)]
pub struct Packet {
    /// Per-channel sample frames in `data`.
    pub frame_count: u32,
    /// The source flagged a discontinuity (data was lost before this packet).
    pub discontinuity: bool,
    /// The source delivered explicit silence.
    pub silent: bool,
    /// Interleaved PCM, `frame_count * block_align` bytes.
    pub data: Vec<u8>,
}

/// Result of one backend pump.
#[derive(Clone, Debug, PartialEq)]
pub enum PumpOutcome {
    /// The target is still running; these are the packets drained so far.
    Running(Vec<Packet>),
    /// The target exited; these are the final packets drained from the stream.
    TargetExited(Vec<Packet>),
}

/// Audio capture backend. The Windows implementation wraps WASAPI process
/// loopback; tests use a scripted fake. Implementations are policy-free.
pub trait CaptureBackend {
    /// Stream format fixed at activation time.
    fn format(&self) -> StreamFormat;
    /// Start streaming.
    fn start(&mut self) -> Result<(), CaptureError>;
    /// Wait up to `wait` for packets or target exit, then drain the stream.
    /// The session performs one final zero-wait pump after [`Self::stop`] to
    /// drain packets buffered at shutdown, so implementations must tolerate
    /// a pump after stop (WASAPI keeps buffered packets readable after
    /// `IAudioClient::Stop`).
    fn pump(&mut self, wait: Duration) -> Result<PumpOutcome, CaptureError>;
    /// Stop streaming. Called at most once, after the last regular pump.
    fn stop(&mut self);
}

/// Identity of the process being captured, for the handshake message.
#[derive(Clone, Debug, PartialEq)]
pub struct TargetIdentity {
    pub pid: u32,
    /// Raw FILETIME 100 ns ticks since 1601-01-01; exact integer identity.
    pub create_time: Option<u64>,
    pub image_name: Option<String>,
    pub path: Option<String>,
}

/// How a capture session ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEnd {
    /// The target process exited (`target_exited` was sent).
    TargetExited,
    /// The parent asked to stop (`capture_stopped` was sent).
    Stopped,
}

/// Why a session aborted without a terminal message.
#[derive(Debug)]
pub enum SessionError {
    /// The backend failed; the parent should report `error.code()`.
    Backend(CaptureError),
    /// Writing to the output stream failed (e.g. the parent went away).
    Io(io::Error),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Backend(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "output stream failed: {error}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<io::Error> for SessionError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Run one capture session to completion.
///
/// Message order on `writer` is always: `capture_started` (with
/// `is_process_specific: true`), zero or more audio envelopes, then exactly one
/// of `target_exited` or `capture_stopped`. The first audio frame of the
/// stream is always flagged `discontinuity` so stateful consumers start from
/// a clean slate.
pub fn run_capture_session<W: Write, B: CaptureBackend>(
    writer: &mut EnvelopeWriter<W>,
    target: &TargetIdentity,
    backend: &mut B,
    stop: &AtomicBool,
) -> Result<SessionEnd, SessionError> {
    backend.start().map_err(SessionError::Backend)?;
    writer.write_control(&ControlMessage::CaptureStarted {
        pid: target.pid,
        create_time: target.create_time,
        is_process_specific: true,
        image_name: target.image_name.clone(),
        path: target.path.clone(),
        format: backend.format(),
    })?;

    let format = backend.format();
    let mut first_sample = 0u64;
    let mut stream_start = true;
    loop {
        if stop.load(Ordering::SeqCst) {
            backend.stop();
            // Final drain: packets still buffered in the stream at the stop
            // request are emitted before `capture_stopped`, so a
            // parent-requested stop loses no captured audio. Stopping the
            // backend first freezes the stream; the zero-wait pump then
            // collects what was already captured.
            let packets = match backend
                .pump(Duration::ZERO)
                .map_err(SessionError::Backend)?
            {
                PumpOutcome::Running(packets) | PumpOutcome::TargetExited(packets) => packets,
            };
            emit_packets(
                writer,
                format,
                packets,
                &mut first_sample,
                &mut stream_start,
            )?;
            writer.write_control(&ControlMessage::CaptureStopped {
                pid: target.pid,
                reason: "stop_requested".to_string(),
            })?;
            return Ok(SessionEnd::Stopped);
        }
        match backend.pump(PUMP_INTERVAL).map_err(SessionError::Backend)? {
            PumpOutcome::Running(packets) => {
                emit_packets(
                    writer,
                    format,
                    packets,
                    &mut first_sample,
                    &mut stream_start,
                )?;
            }
            PumpOutcome::TargetExited(packets) => {
                emit_packets(
                    writer,
                    format,
                    packets,
                    &mut first_sample,
                    &mut stream_start,
                )?;
                backend.stop();
                writer.write_control(&ControlMessage::TargetExited { pid: target.pid })?;
                return Ok(SessionEnd::TargetExited);
            }
        }
    }
}

fn emit_packets<W: Write>(
    writer: &mut EnvelopeWriter<W>,
    format: StreamFormat,
    packets: Vec<Packet>,
    first_sample: &mut u64,
    stream_start: &mut bool,
) -> io::Result<()> {
    for packet in packets {
        debug_assert_eq!(
            packet.data.len(),
            packet.frame_count as usize * format.block_align(),
            "backend packet length must match its frame count"
        );
        let mut header = FrameHeader::new(format, packet.frame_count, *first_sample);
        header.discontinuity = packet.discontinuity || *stream_start;
        header.silent = packet.silent;
        *stream_start = false;
        *first_sample += u64::from(packet.frame_count);
        writer.write_audio(&header, &packet.data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::frame::SampleFormat;
    use std::collections::VecDeque;

    fn format() -> StreamFormat {
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: SampleFormat::F32Le,
        }
    }

    fn packet(frames: u32, fill: u8) -> Packet {
        Packet {
            frame_count: frames,
            discontinuity: false,
            silent: false,
            data: vec![fill; frames as usize * format().block_align()],
        }
    }

    struct FakeBackend {
        script: VecDeque<Result<PumpOutcome, CaptureError>>,
        started: bool,
        stopped: bool,
    }

    impl FakeBackend {
        fn new(script: Vec<Result<PumpOutcome, CaptureError>>) -> Self {
            Self {
                script: script.into(),
                started: false,
                stopped: false,
            }
        }
    }

    impl CaptureBackend for FakeBackend {
        fn format(&self) -> StreamFormat {
            format()
        }

        fn start(&mut self) -> Result<(), CaptureError> {
            self.started = true;
            Ok(())
        }

        fn pump(&mut self, _wait: Duration) -> Result<PumpOutcome, CaptureError> {
            self.script
                .pop_front()
                .unwrap_or(Ok(PumpOutcome::Running(Vec::new())))
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    fn target() -> TargetIdentity {
        TargetIdentity {
            pid: 4242,
            create_time: Some(133_856_789_123_456_789),
            image_name: Some("VRChat.exe".to_string()),
            path: Some("C:\\Games\\VRChat.exe".to_string()),
        }
    }

    #[test]
    fn start_failure_emits_nothing() {
        struct FailingBackend;
        impl CaptureBackend for FailingBackend {
            fn format(&self) -> StreamFormat {
                format()
            }
            fn start(&mut self) -> Result<(), CaptureError> {
                Err(CaptureError::Start("scripted".to_string()))
            }
            fn pump(&mut self, _wait: Duration) -> Result<PumpOutcome, CaptureError> {
                Ok(PumpOutcome::Running(Vec::new()))
            }
            fn stop(&mut self) {}
        }

        let mut writer = EnvelopeWriter::new(Vec::new());
        let result = run_capture_session(
            &mut writer,
            &target(),
            &mut FailingBackend,
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result,
            Err(SessionError::Backend(CaptureError::Start(_)))
        ));
        assert!(writer.into_inner().is_empty());
    }

    #[test]
    fn target_exit_sends_final_packets_then_target_exited() {
        let mut backend = FakeBackend::new(vec![
            Ok(PumpOutcome::Running(vec![packet(480, 1)])),
            Ok(PumpOutcome::TargetExited(vec![packet(240, 2)])),
        ]);
        let mut writer = EnvelopeWriter::new(Vec::new());
        let end = run_capture_session(
            &mut writer,
            &target(),
            &mut backend,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(end, SessionEnd::TargetExited);
        assert!(backend.started);
        assert!(backend.stopped);

        let bytes = writer.into_inner();
        let mut reader = crate::protocol::EnvelopeReader::new(bytes.as_slice());
        let started = reader.read_control().unwrap().unwrap();
        assert!(matches!(
            started,
            ControlMessage::CaptureStarted {
                is_process_specific: true,
                ..
            }
        ));
        let mut first_samples = Vec::new();
        loop {
            match reader.read_envelope().unwrap() {
                Some(envelope) if envelope.kind == crate::envelope::EnvelopeKind::Audio => {
                    let (header, _) = FrameHeader::decode(&envelope.payload).unwrap();
                    first_samples.push(header.first_sample);
                }
                Some(_) => panic!("expected audio before the terminal message"),
                None => panic!("missing terminal message"),
            }
            if first_samples.len() == 2 {
                break;
            }
        }
        assert_eq!(first_samples, vec![0, 480]);
        let terminal = reader.read_control().unwrap().unwrap();
        assert_eq!(terminal, ControlMessage::TargetExited { pid: 4242 });
        assert!(reader.read_envelope().unwrap().is_none());
    }

    #[test]
    fn stop_request_sends_capture_stopped() {
        let stop = AtomicBool::new(true);
        let mut backend = FakeBackend::new(vec![]);
        let mut writer = EnvelopeWriter::new(Vec::new());
        let end = run_capture_session(&mut writer, &target(), &mut backend, &stop).unwrap();
        assert_eq!(end, SessionEnd::Stopped);
        assert!(backend.stopped);

        let bytes = writer.into_inner();
        let mut reader = crate::protocol::EnvelopeReader::new(bytes.as_slice());
        assert!(matches!(
            reader.read_control().unwrap().unwrap(),
            ControlMessage::CaptureStarted { .. }
        ));
        assert_eq!(
            reader.read_control().unwrap().unwrap(),
            ControlMessage::CaptureStopped {
                pid: 4242,
                reason: "stop_requested".to_string()
            }
        );
    }

    #[test]
    fn stop_request_drains_buffered_packets_before_capture_stopped() {
        // Packets still buffered when the stop request arrives are emitted
        // (in order, with a continuous sample counter) before the terminal
        // message: a parent-requested stop loses no captured audio.
        let stop = AtomicBool::new(true);
        let mut backend = FakeBackend::new(vec![Ok(PumpOutcome::Running(vec![
            packet(480, 1),
            packet(240, 2),
        ]))]);
        let mut writer = EnvelopeWriter::new(Vec::new());
        let end = run_capture_session(&mut writer, &target(), &mut backend, &stop).unwrap();
        assert_eq!(end, SessionEnd::Stopped);
        assert!(backend.stopped);

        let bytes = writer.into_inner();
        let mut reader = crate::protocol::EnvelopeReader::new(bytes.as_slice());
        assert!(matches!(
            reader.read_control().unwrap().unwrap(),
            ControlMessage::CaptureStarted { .. }
        ));
        let mut first_samples = Vec::new();
        loop {
            match reader.read_envelope().unwrap() {
                Some(envelope) if envelope.kind == crate::envelope::EnvelopeKind::Audio => {
                    let (header, _) = FrameHeader::decode(&envelope.payload).unwrap();
                    first_samples.push(header.first_sample);
                }
                Some(_) => panic!("expected audio before the terminal message"),
                None => panic!("missing terminal message"),
            }
            if first_samples.len() == 2 {
                break;
            }
        }
        assert_eq!(first_samples, vec![0, 480]);
        assert_eq!(
            reader.read_control().unwrap().unwrap(),
            ControlMessage::CaptureStopped {
                pid: 4242,
                reason: "stop_requested".to_string()
            }
        );
        assert!(reader.read_envelope().unwrap().is_none());
    }

    #[test]
    fn backend_error_aborts_without_a_terminal_message() {
        let mut backend = FakeBackend::new(vec![
            Ok(PumpOutcome::Running(vec![packet(480, 1)])),
            Err(CaptureError::Read("scripted".to_string())),
        ]);
        let mut writer = EnvelopeWriter::new(Vec::new());
        let result = run_capture_session(
            &mut writer,
            &target(),
            &mut backend,
            &AtomicBool::new(false),
        );
        assert!(matches!(
            result,
            Err(SessionError::Backend(CaptureError::Read(_)))
        ));
    }
}
