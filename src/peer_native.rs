//! Concrete native peer-capture adapters: the [`ProcessSnapshotPort`] and
//! [`PeerCaptureHelperFactory`] implementations that own the
//! `hex-vrc-peer-capture` helper process.
//!
//! The helper is a separate executable (see `native/peer_capture`) because
//! WASAPI process loopback is an unsafe native boundary; this module is safe
//! Rust that talks to it over pipes. The main process owns launch, handshake
//! validation, health, cancellation, restart, and bounded shutdown, per
//! `docs/architecture.md` ("Owned helper processes"). The wire schema is a
//! deliberately duplicated decode-only copy of the helper's frozen HXPC
//! protocol (magic `HXPC`, version 1), pinned by golden fixtures produced by
//! the real encoder; the unsafe native crate is never linked.
//!
//! Design rules mirrored from the published adapter contract:
//!
//! - one reader thread owns the helper's stdout for the whole run. It
//!   performs the handshake (`hello` then `capture_started` with a timeout),
//!   then maps envelopes to [`PeerHelperEvent`]s: a frame header flagged
//!   `discontinuity` emits [`PeerHelperEvent::Discontinuity`] BEFORE the
//!   frame, a `first_sample` gap injects one before the next frame, and
//!   silent frames stay ordinary PCM frames;
//! - the event channel is bounded. A full channel drops whole frames, counts
//!   them, and flags the next delivered frame as a discontinuity — the
//!   adapter's own saturation semantics one level down. Delivered
//!   discontinuity events are counted too, and both counters are exposed
//!   through [`PeerCaptureHelper::metrics`]. Terminal events are never
//!   dropped. The reader never stops draining stdout because the
//!   channel is full: a stalled pipe would block the helper mid-flush and
//!   lose audio inside WASAPI;
//! - frame blocks are sanity-bounded by the adapter's
//!   [`MAX_FRAME_BLOCK_SAMPLES`] before they are copied or queued, using the
//!   negotiated encoding's bytes per sample; an oversized block is a terminal
//!   source failure, so a broken helper cannot fill the bounded channel with
//!   64 MiB envelopes;
//! - stderr is drained on its own thread (a full stderr pipe would block the
//!   child) and logged truncated at debug level. PCM and transcripts are
//!   never logged: stdout content is decoded, never logged, and stderr
//!   carries only the helper's own diagnostics;
//! - `stop` writes a `stop` line, closes stdin (the helper also treats stdin
//!   EOF as a stop request, which is what reaps the helper when the parent
//!   dies), waits briefly, then kills and reaps. While waiting it drains the
//!   event channel into a bounded pending queue, so queued audio and the
//!   terminal event survive the stop and stay pollable — and a full channel
//!   can never deadlock the reader's terminal send. A parent-requested stop
//!   ends the stream cleanly: the helper's `capture_stopped` acknowledgement
//!   produces no terminal event, so a deadline stop with the target still
//!   alive is never misreported as a target exit, while a genuine
//!   `target_exited` or `error` during the stop still propagates. `Drop`
//!   stops, so no helper outlives its owner;
//! - process identity is `pid:create_time` with exact u64 FILETIME ticks
//!   end to end — never a float. The factory refuses to spawn without a
//!   parseable identity, because capture without `--create-time` would
//!   silently drop PID-reuse protection.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::peer_capture::{
    DEFAULT_QUEUE_CHUNKS, MAX_FRAME_BLOCK_SAMPLES, PeerCaptureHelper, PeerCaptureHelperFactory,
    PeerCaptureStartError, PeerFrame, PeerHelperEvent, PeerHelperMetrics, PeerSampleEncoding,
    PeerStreamFormat, StartedPeerCapture,
};
use crate::peer_resolver::{
    PlatformSupport, ProcessSnapshot, ProcessSnapshotPort, ResolvedPeerIdentity, SnapshotError,
    evaluate_platform, instance_id,
};

/// File name of the helper executable inside the portable `native/` tree.
pub const PEER_HELPER_EXECUTABLE: &str = "hex-vrc-peer-capture.exe";

/// How long `list-processes` may take before it is killed and reported as a
/// snapshot failure.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the capture handshake (`hello` + `capture_started`) may take.
/// Matches the helper's own activation timeout.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a stopping helper may take to exit before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound of the reader-to-adapter event channel. Matches the adapter's own
/// chunk queue, so at most two queuefuls of audio are ever in flight.
const EVENT_CHANNEL_CAPACITY: usize = DEFAULT_QUEUE_CHUNKS;

/// Longest stderr line kept for diagnostics; the rest is discarded.
const MAX_STDERR_LINE: usize = 160;

/// Most stderr lines logged per helper run; further lines are counted but
/// not logged, so a flooding helper cannot drown the debug log.
const MAX_LOGGED_STDERR_LINES: u64 = 16;

/// Sanity bound on the process table; a larger list indicates a broken
/// helper, never a real system.
const MAX_PROCESS_ENTRIES: usize = 65_536;

/// Poll interval while waiting for a stopping child to exit.
const STOP_WAIT_POLL: Duration = Duration::from_millis(20);

/// The helper executable path for a portable installation:
/// `<native_dir>/peer_capture/hex-vrc-peer-capture.exe`, mirroring the
/// per-component layout of the `native/` tree.
pub fn peer_helper_path(native_dir: &Path) -> PathBuf {
    native_dir.join("peer_capture").join(PEER_HELPER_EXECUTABLE)
}

/// Whether process-specific loopback capture is supported on this machine,
/// evaluated from the real OS build number via the safe `windows-version`
/// crate (`RtlGetVersion`, not subject to manifest shims). The helper
/// re-checks the same gate authoritatively at capture time, so a stale
/// pre-check can never enable capture on an old build.
pub fn detect_platform_support() -> PlatformSupport {
    #[cfg(windows)]
    {
        evaluate_platform(
            std::env::consts::OS,
            Some(windows_version::OsVersion::current().build),
        )
    }
    #[cfg(not(windows))]
    {
        evaluate_platform(std::env::consts::OS, None)
    }
}

/// Decode-only copy of the helper's HXPC wire schema (envelope framing,
/// control messages, audio frame headers). The encoder half lives in the
/// native crate and is deliberately not duplicated: the parent only reads.
/// Golden fixtures produced by the real encoder pin this copy in the tests
/// below; a protocol bump changes `VERSION` and is rejected here loudly.
mod wire {
    use std::io::{self, Read};

    use serde::Deserialize;

    /// Stream marker at the start of every envelope: "HXPC".
    pub const MAGIC: [u8; 4] = *b"HXPC";
    /// Envelope format version this reader accepts.
    pub const VERSION: u16 = 1;
    /// Header size in bytes: magic(4) + version(2) + kind(2) + length(4).
    pub const HEADER_LEN: usize = 12;
    /// Upper bound for a single payload; guards against corrupt lengths.
    pub const MAX_PAYLOAD_LEN: usize = 64 * 1024 * 1024;
    /// Protocol version announced in the `hello` message.
    pub const PROTOCOL_VERSION: u32 = 1;
    /// Size of the fixed audio frame header in bytes.
    pub const FRAME_HEADER_LEN: usize = 28;

    const FLAG_DISCONTINUITY: u32 = 1 << 0;
    const FLAG_SILENT: u32 = 1 << 1;
    const SAMPLE_FORMAT_F32_LE: u16 = 1;
    const SAMPLE_FORMAT_S16_LE: u16 = 2;

    /// Payload interpretation of an envelope.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum EnvelopeKind {
        /// UTF-8 JSON control message ([`ControlMessage`]).
        Control = 1,
        /// One binary PCM frame ([`FrameHeader`] + sample bytes).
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

    /// Read one envelope from `input`. Returns `Ok(None)` only on a clean
    /// end of stream; a truncated header or payload is `UnexpectedEof`, and
    /// a bad magic/version/kind or an oversized length is `InvalidData`.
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

    /// One control message, tagged by `"type"`. Field names and tags mirror
    /// the helper's `messages.rs` exactly.
    #[derive(Clone, Debug, PartialEq, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ControlMessage {
        /// First message on stdout for every invocation.
        Hello {
            protocol: u32,
            name: String,
            version: String,
        },
        /// Response to `list-processes`.
        ProcessList { processes: Vec<ProcessEntry> },
        /// Capture handshake, emitted once the process-specific stream is
        /// running and before any audio envelope.
        CaptureStarted {
            pid: u32,
            create_time: Option<u64>,
            is_process_specific: bool,
            image_name: Option<String>,
            path: Option<String>,
            format: StreamFormat,
        },
        /// Terminal message: the target process exited.
        TargetExited { pid: u32 },
        /// Terminal message: the parent asked the helper to stop.
        CaptureStopped { pid: u32, reason: String },
        /// Terminal message: the invocation failed.
        Error { code: String, message: String },
    }

    /// One row of the process table, as reported by `list-processes`.
    /// `create_time` is raw FILETIME 100 ns ticks as an exact u64 — real
    /// values exceed 2^53, so no floating-point representation is used.
    #[derive(Clone, Debug, PartialEq, Deserialize)]
    pub struct ProcessEntry {
        pub pid: u32,
        pub parent: u32,
        pub image_name: String,
        pub path: Option<String>,
        pub create_time: Option<u64>,
        pub is_current_user: bool,
    }

    /// PCM sample encoding of a stream.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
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

        fn from_u16(value: u16) -> Option<Self> {
            match value {
                SAMPLE_FORMAT_F32_LE => Some(Self::F32Le),
                SAMPLE_FORMAT_S16_LE => Some(Self::S16Le),
                _ => None,
            }
        }
    }

    /// Format of the PCM stream carried by audio envelopes.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
    pub struct StreamFormat {
        pub sample_rate: u32,
        pub channels: u16,
        pub sample_format: SampleFormat,
    }

    /// Header of one audio frame; describes the `data` that follows it.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct FrameHeader {
        pub sample_rate: u32,
        pub channels: u16,
        pub sample_format: SampleFormat,
        /// Audio before this frame was lost or the stream glitched (or this
        /// is the first frame of the stream).
        pub discontinuity: bool,
        /// The source delivered explicit silence for this frame.
        pub silent: bool,
        /// Per-channel sample frames in `data`.
        pub frame_count: u32,
        /// Index of this frame's first sample in the capture stream.
        pub first_sample: u64,
    }

    impl FrameHeader {
        /// The stream format this frame carries, for drift checks against
        /// the handshake format.
        pub fn stream_format(&self) -> StreamFormat {
            StreamFormat {
                sample_rate: self.sample_rate,
                channels: self.channels,
                sample_format: self.sample_format,
            }
        }

        /// Parse a header and return it with the PCM data slice that
        /// follows.
        pub fn decode(payload: &[u8]) -> Result<(Self, &[u8]), FrameError> {
            if payload.len() < FRAME_HEADER_LEN {
                return Err(FrameError::Truncated);
            }
            let sample_rate = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
            let channels = u16::from_le_bytes([payload[4], payload[5]]);
            let sample_format =
                SampleFormat::from_u16(u16::from_le_bytes([payload[6], payload[7]]))
                    .ok_or(FrameError::UnknownSampleFormat)?;
            let flags = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
            let frame_count =
                u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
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
            let expected =
                frame_count as usize * channels as usize * sample_format.bytes_per_sample();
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
}

/// How to launch the helper: the program plus extra environment (used by
/// tests to run the fake-helper example binary as a scripted helper).
/// Production commands carry no extra environment and no shell.
#[derive(Clone, Debug)]
struct HelperCommand {
    program: PathBuf,
    env: Vec<(String, String)>,
}

impl HelperCommand {
    fn production(helper_path: PathBuf) -> Self {
        Self {
            program: helper_path,
            env: Vec::new(),
        }
    }

    fn spawn(
        &self,
        args: &[String],
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> io::Result<Child> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command.spawn()
    }
}

/// Kill a child that may already have exited, then reap it. Both calls are
/// best-effort: `kill` fails on a dead child and `wait` is idempotent.
fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Map one `list-processes` entry to the resolver's snapshot row. The
/// instance identity exists only when the executable path and creation time
/// were both readable, mirroring the resolver's completeness rule; the
/// `pid:create_time` format comes from [`instance_id`] so the two sides
/// agree by construction.
fn snapshot_from_entry(entry: wire::ProcessEntry) -> ProcessSnapshot {
    ProcessSnapshot {
        pid: entry.pid,
        parent_pid: (entry.parent != 0).then_some(entry.parent),
        is_current_user: entry.is_current_user,
        instance_id: match (&entry.path, entry.create_time) {
            (Some(_), Some(ticks)) => Some(instance_id(entry.pid, ticks)),
            _ => None,
        },
        executable_path: entry.path,
    }
}

/// Why reading a control envelope failed, before mapping to the
/// caller-specific error type.
enum StreamReadError {
    Eof,
    Io,
    NotControl,
    BadJson,
}

fn read_control_envelope<R: Read>(reader: &mut R) -> Result<wire::ControlMessage, StreamReadError> {
    match wire::read_envelope(reader) {
        Ok(Some(envelope)) if envelope.kind == wire::EnvelopeKind::Control => {
            serde_json::from_slice(&envelope.payload).map_err(|_| StreamReadError::BadJson)
        }
        Ok(Some(_)) => Err(StreamReadError::NotControl),
        Ok(None) => Err(StreamReadError::Eof),
        Err(_) => Err(StreamReadError::Io),
    }
}

fn snapshot_read_error(error: StreamReadError) -> SnapshotError {
    let message = match error {
        StreamReadError::Eof => "the peer capture helper exited before reporting a process list",
        StreamReadError::Io => "the peer capture helper stream could not be read",
        StreamReadError::NotControl => {
            "the peer capture helper sent audio instead of a process list"
        }
        StreamReadError::BadJson => "the peer capture helper sent invalid control JSON",
    };
    SnapshotError::new(message)
}

/// Run `list-processes` to completion with a deadline. Every failure mode —
/// spawn, timeout, protocol violation, the helper's own `error` message
/// (which is how Toolhelp failures inside the helper arrive), or a nonzero
/// exit without a list — is a [`SnapshotError`], never an empty table.
fn list_processes(
    command: &HelperCommand,
    timeout: Duration,
) -> Result<Vec<ProcessSnapshot>, SnapshotError> {
    let mut child = command
        .spawn(
            &["list-processes".to_owned()],
            Stdio::null(),
            Stdio::piped(),
            Stdio::null(),
        )
        .map_err(|error| {
            SnapshotError::new(format!(
                "the peer capture helper could not be started: {error}"
            ))
        })?;
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(SnapshotError::new("the peer capture helper has no stdout"));
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("peer-snapshot-reader".to_owned())
        .spawn(move || {
            let _ = tx.send(read_process_list(&mut BufReader::new(stdout)));
        })
        .map_err(|error| {
            kill_and_reap(&mut child);
            SnapshotError::new(format!(
                "the snapshot reader thread could not be started: {error}"
            ))
        })?;
    let result = match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(error) => {
            kill_and_reap(&mut child);
            let _ = reader.join();
            let message = match error {
                RecvTimeoutError::Timeout => "list-processes timed out",
                RecvTimeoutError::Disconnected => {
                    "the snapshot reader ended without reporting a process list"
                }
            };
            return Err(SnapshotError::new(message));
        }
    };
    // The helper exits after `process_list`; reap it either way. Killing a
    // process that is already exiting is harmless.
    kill_and_reap(&mut child);
    let _ = reader.join();
    result
}

fn read_process_list<R: Read>(reader: &mut R) -> Result<Vec<ProcessSnapshot>, SnapshotError> {
    match read_control_envelope(reader) {
        Ok(wire::ControlMessage::Hello { protocol, .. }) if protocol == wire::PROTOCOL_VERSION => {}
        Ok(wire::ControlMessage::Hello { protocol, .. }) => {
            return Err(SnapshotError::new(format!(
                "the peer capture helper speaks protocol {protocol}, expected {}",
                wire::PROTOCOL_VERSION
            )));
        }
        Ok(_) => {
            return Err(SnapshotError::new(
                "the peer capture helper did not start with a hello message",
            ));
        }
        Err(error) => return Err(snapshot_read_error(error)),
    }
    match read_control_envelope(reader) {
        Ok(wire::ControlMessage::ProcessList { processes }) => {
            if processes.len() > MAX_PROCESS_ENTRIES {
                return Err(SnapshotError::new("the process table is implausibly large"));
            }
            Ok(processes.into_iter().map(snapshot_from_entry).collect())
        }
        Ok(wire::ControlMessage::Error { code, message }) => {
            Err(SnapshotError::new(format!("{code}: {message}")))
        }
        Ok(_) => Err(SnapshotError::new(
            "the peer capture helper did not report a process list",
        )),
        Err(error) => Err(snapshot_read_error(error)),
    }
}

/// [`ProcessSnapshotPort`] backed by the helper's `list-processes`. One
/// helper invocation per call; failures are [`SnapshotError`]s so resolution
/// reports [`crate::peer_resolver::PeerUnavailable::SnapshotFailed`] rather
/// than mistaking a broken helper for an empty system.
pub struct NativeProcessSnapshotPort {
    command: HelperCommand,
    timeout: Duration,
}

impl NativeProcessSnapshotPort {
    pub fn new(helper_path: PathBuf) -> Self {
        Self {
            command: HelperCommand::production(helper_path),
            timeout: LIST_TIMEOUT,
        }
    }

    /// The helper executable this port launches, for diagnostics and for
    /// verifying that capture and scene discovery share one resolved helper.
    pub fn helper_path(&self) -> &Path {
        &self.command.program
    }

    #[cfg(test)]
    fn with_command(command: HelperCommand, timeout: Duration) -> Self {
        Self { command, timeout }
    }
}

impl ProcessSnapshotPort for NativeProcessSnapshotPort {
    fn snapshots(&mut self) -> Result<Vec<ProcessSnapshot>, SnapshotError> {
        let result = list_processes(&self.command, self.timeout);
        if let Err(error) = &result {
            log::warn!("process snapshot failed: {error}");
        }
        result
    }
}

/// The identity the helper must prove in its `capture_started` handshake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpectedIdentity {
    pid: u32,
    create_time: u64,
}

/// What a successful handshake established.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HandshakeInfo {
    format: PeerStreamFormat,
    wire_format: wire::StreamFormat,
    process_specific: bool,
}

fn setup_failed(message: impl Into<String>) -> PeerCaptureStartError {
    PeerCaptureStartError::SetupFailed(message.into())
}

/// Extract the exact u64 FILETIME ticks from a resolved identity. The
/// factory never spawns without `--create-time`: capture without it would
/// silently drop PID-reuse protection.
fn parse_instance_id(identity: &ResolvedPeerIdentity) -> Result<u64, PeerCaptureStartError> {
    let invalid = || {
        setup_failed(format!(
            "the resolved identity '{}' is not a pid:create_time pair",
            identity.instance_id
        ))
    };
    let (pid_text, ticks_text) = identity.instance_id.split_once(':').ok_or_else(invalid)?;
    let pid: u32 = pid_text.parse().map_err(|_| invalid())?;
    if pid != identity.pid {
        return Err(setup_failed(format!(
            "the resolved identity '{}' does not match pid {}",
            identity.instance_id, identity.pid
        )));
    }
    ticks_text.parse().map_err(|_| invalid())
}

/// Map the helper's stable error codes to start errors. Codes that mean
/// "the resolved process is gone or changed" become `IdentityMismatch`;
/// `unsupported_os` is `Unavailable`; everything else is a setup failure
/// with the helper's message.
fn map_start_error(code: &str, message: &str) -> PeerCaptureStartError {
    match code {
        "unsupported_os" => PeerCaptureStartError::Unavailable,
        "target_not_found" | "identity_mismatch" => PeerCaptureStartError::IdentityMismatch,
        _ => setup_failed(format!("{code}: {message}")),
    }
}

fn map_stream_format(
    format: &wire::StreamFormat,
) -> Result<PeerStreamFormat, PeerCaptureStartError> {
    let encoding = match format.sample_format {
        wire::SampleFormat::F32Le => PeerSampleEncoding::F32,
        wire::SampleFormat::S16Le => PeerSampleEncoding::I16,
    };
    if format.channels == 0 || format.sample_rate == 0 {
        return Err(setup_failed(
            "the capture helper reported an invalid stream format",
        ));
    }
    Ok(PeerStreamFormat {
        sample_rate: format.sample_rate,
        channels: format.channels,
        encoding,
    })
}

/// Read and validate the handshake: `hello` with the expected protocol
/// version, then `capture_started` echoing the requested identity with
/// proven process-specific capture, or a terminal `error`.
fn read_handshake<R: Read>(
    reader: &mut R,
    expected: &ExpectedIdentity,
) -> Result<HandshakeInfo, PeerCaptureStartError> {
    let handshake_read_error = |error: StreamReadError| {
        setup_failed(match error {
            StreamReadError::Eof => "the capture helper exited before the handshake completed",
            StreamReadError::Io => "the capture helper stream could not be read",
            StreamReadError::NotControl => "the capture helper sent audio before the handshake",
            StreamReadError::BadJson => "the capture helper sent invalid control JSON",
        })
    };
    match read_control_envelope(reader).map_err(handshake_read_error)? {
        wire::ControlMessage::Hello { protocol, .. } if protocol == wire::PROTOCOL_VERSION => {}
        wire::ControlMessage::Hello { protocol, .. } => {
            return Err(setup_failed(format!(
                "the capture helper speaks protocol {protocol}, expected {}",
                wire::PROTOCOL_VERSION
            )));
        }
        _ => {
            return Err(setup_failed(
                "the capture helper did not start with a hello message",
            ));
        }
    }
    match read_control_envelope(reader).map_err(handshake_read_error)? {
        wire::ControlMessage::CaptureStarted {
            pid,
            create_time,
            is_process_specific,
            format,
            ..
        } => {
            if pid != expected.pid || create_time != Some(expected.create_time) {
                return Err(PeerCaptureStartError::IdentityMismatch);
            }
            if !is_process_specific {
                return Err(PeerCaptureStartError::NotProcessSpecific);
            }
            let mapped = map_stream_format(&format)?;
            Ok(HandshakeInfo {
                format: mapped,
                wire_format: format,
                process_specific: true,
            })
        }
        wire::ControlMessage::Error { code, message } => Err(map_start_error(&code, &message)),
        _ => Err(setup_failed(
            "the capture helper did not report capture_started",
        )),
    }
}

/// The reader thread's channel end, with the adapter's saturation semantics:
/// a full channel drops whole frames, counts them, and flags the next
/// delivered frame as a discontinuity. Terminal events are never dropped.
/// Delivered discontinuity markers are counted in the shared
/// `discontinuities` counter, which the stop-time [`PendingEvents`] queue
/// also holds so a marker is counted exactly once across the transfer.
struct EventSender {
    tx: SyncSender<PeerHelperEvent>,
    dropped: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
    discontinuity_pending: bool,
}

impl EventSender {
    /// Queue a frame, dropping it whole when the channel is full. Returns
    /// false when the receiver is gone and the reader should exit.
    fn frame(&mut self, data: Vec<u8>) -> bool {
        if !self.flush_discontinuity() {
            return false;
        }
        match self.tx.try_send(PeerHelperEvent::Frame(PeerFrame { data })) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.discontinuity_pending = true;
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Flag the next delivered frame as a discontinuity, delivering the flag
    /// now when there is room.
    fn discontinuity(&mut self) -> bool {
        self.discontinuity_pending = true;
        self.flush_discontinuity()
    }

    fn flush_discontinuity(&mut self) -> bool {
        if !self.discontinuity_pending {
            return true;
        }
        match self.tx.try_send(PeerHelperEvent::Discontinuity) {
            Ok(()) => {
                self.discontinuity_pending = false;
                self.discontinuities.fetch_add(1, Ordering::Relaxed);
                true
            }
            // No room right now: the flag stays pending and is retried
            // before the next frame.
            Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Terminal events block until the adapter drains or the receiver is
    /// dropped (stop/drop replaces it), so they are never lost and the
    /// channel bound is exceeded by at most this one event.
    fn terminal(&mut self, event: PeerHelperEvent) {
        let _ = self.tx.send(event);
    }
}

/// Map envelopes to helper events after a successful handshake. Returns when
/// the stream ends: after a terminal message, on EOF, or on a fatal stream
/// error. `first_sample` gaps and the header's own `discontinuity` flag both
/// become a [`PeerHelperEvent::Discontinuity`] before the affected frame;
/// the wire counter itself is never forwarded — the adapter stamps its own.
/// A `capture_stopped` message (only ever sent in response to a parent stop
/// request) ends the stream cleanly with no terminal event: a
/// parent-requested stop is never reported as a target exit, while a genuine
/// `target_exited` or `error` tail still propagates, even mid-stop.
/// Frame blocks are bounded by the adapter's [`MAX_FRAME_BLOCK_SAMPLES`]
/// before they are copied or queued; an oversized block is terminal, so a
/// broken helper cannot fill the bounded channel with 64 MiB envelopes.
fn run_event_pump<R: Read>(
    reader: &mut R,
    wire_format: wire::StreamFormat,
    sender: &mut EventSender,
    stopping: &AtomicBool,
) {
    let mut expected_first_sample: Option<u64> = None;
    let bytes_per_sample = wire_format.sample_format.bytes_per_sample();
    loop {
        let envelope = match wire::read_envelope(reader) {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                if !stopping.load(Ordering::SeqCst) {
                    sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper closed its stream without a terminal message"
                            .to_owned(),
                    ));
                }
                return;
            }
            Err(_) => {
                if !stopping.load(Ordering::SeqCst) {
                    sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper stream could not be read".to_owned(),
                    ));
                }
                return;
            }
        };
        match envelope.kind {
            wire::EnvelopeKind::Audio => {
                let (header, data) = match wire::FrameHeader::decode(&envelope.payload) {
                    Ok(decoded) => decoded,
                    Err(_) => {
                        sender.terminal(PeerHelperEvent::SourceFailure(
                            "the capture helper sent an invalid audio frame".to_owned(),
                        ));
                        return;
                    }
                };
                if header.stream_format() != wire_format {
                    sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture stream format changed mid-run".to_owned(),
                    ));
                    return;
                }
                if data.len() / bytes_per_sample > MAX_FRAME_BLOCK_SAMPLES {
                    sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper sent an oversized audio frame".to_owned(),
                    ));
                    return;
                }
                let Some(next_first_sample) = header
                    .first_sample
                    .checked_add(u64::from(header.frame_count))
                else {
                    sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper's sample counter overflowed".to_owned(),
                    ));
                    return;
                };
                let gap =
                    expected_first_sample.is_some_and(|expected| expected != header.first_sample);
                expected_first_sample = Some(next_first_sample);
                if (gap || header.discontinuity) && !sender.discontinuity() {
                    return;
                }
                if !sender.frame(data.to_vec()) {
                    return;
                }
            }
            wire::EnvelopeKind::Control => {
                match serde_json::from_slice::<wire::ControlMessage>(&envelope.payload) {
                    Ok(wire::ControlMessage::TargetExited { .. }) => {
                        sender.terminal(PeerHelperEvent::TargetExited);
                    }
                    // Only a parent stop request produces `capture_stopped`:
                    // the stream ends because the parent asked, not because
                    // the target exited, so the clean end carries no terminal
                    // event — a parent-requested stop is never a target exit.
                    Ok(wire::ControlMessage::CaptureStopped { .. }) => {}
                    Ok(wire::ControlMessage::Error { code, message }) => {
                        sender
                            .terminal(PeerHelperEvent::SourceFailure(format!("{code}: {message}")));
                    }
                    Ok(_) => sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper sent an unexpected control message".to_owned(),
                    )),
                    Err(_) => sender.terminal(PeerHelperEvent::SourceFailure(
                        "the capture helper sent invalid control JSON".to_owned(),
                    )),
                }
                return;
            }
        }
    }
}

/// Reader thread body: handshake, then the event pump. The handshake result
/// goes to `start()` over a one-slot channel; a receiver that gave up
/// (timeout) makes the send fail and the thread exits.
fn reader_main(
    stdout: ChildStdout,
    expected: ExpectedIdentity,
    handshake_tx: SyncSender<Result<HandshakeInfo, PeerCaptureStartError>>,
    event_tx: SyncSender<PeerHelperEvent>,
    stopping: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
) {
    let mut reader = BufReader::new(stdout);
    match read_handshake(&mut reader, &expected) {
        Ok(info) => {
            if handshake_tx.send(Ok(info)).is_err() {
                return;
            }
            let mut sender = EventSender {
                tx: event_tx,
                dropped: dropped_frames,
                discontinuities,
                discontinuity_pending: false,
            };
            run_event_pump(&mut reader, info.wire_format, &mut sender, &stopping);
        }
        Err(error) => {
            let _ = handshake_tx.send(Err(error));
        }
    }
}

/// Drain the helper's stderr so a full pipe never blocks the child. Lines
/// are truncated and logged at debug level (capped per run); stderr carries
/// only the helper's own diagnostics, never PCM. Returns line statistics
/// for tests and diagnostics.
fn drain_stderr<R: Read>(mut stderr: R) -> StderrStats {
    let mut stats = StderrStats::default();
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => {
                if !pending.is_empty() {
                    stats.log_line(&pending);
                }
                return stats;
            }
            Ok(count) => {
                for &byte in &chunk[..count] {
                    if byte == b'\n' {
                        stats.log_line(&pending);
                        pending.clear();
                    } else if pending.len() < MAX_STDERR_LINE {
                        pending.push(byte);
                    } else {
                        stats.truncated_bytes += 1;
                    }
                }
            }
            Err(_) => return stats,
        }
    }
}

/// Counters from one stderr drain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StderrStats {
    lines: u64,
    truncated_bytes: u64,
    /// Lines counted but not logged because the per-run cap was reached.
    suppressed_lines: u64,
}

impl StderrStats {
    fn log_line(&mut self, line: &[u8]) {
        self.lines += 1;
        if self.lines > MAX_LOGGED_STDERR_LINES {
            self.suppressed_lines += 1;
            return;
        }
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end();
        if !line.is_empty() {
            log::debug!(target: "peer_helper", "helper stderr: {line}");
        }
    }
}

/// The stop-time drain queue: events moved out of the bounded channel while
/// a stopping helper exits, so queued audio and the terminal event survive
/// [`NativePeerHelper::stop`] and stay pollable through
/// [`PeerCaptureHelper::poll_event`]. Bounded like the channel: a full queue
/// drops whole frames, counts them in the shared `dropped` counter, and
/// flags the next queued frame as a discontinuity. Terminal events are never
/// dropped; the bound is exceeded by at most the terminal event and its owed
/// discontinuity marker, mirroring the channel's own rule.
///
/// Delivered discontinuity markers are counted exactly once in the shared
/// `discontinuities` counter: a marker that arrived as a channel event was
/// already counted by the [`EventSender`] before the transfer and is never
/// recounted here, while a marker this queue itself owed (a dropped frame
/// with no marker yet owed) is counted when it is materialized.
struct PendingEvents {
    queue: VecDeque<PeerHelperEvent>,
    capacity: usize,
    /// A discontinuity is owed before the next queued frame: a
    /// [`PeerHelperEvent::Discontinuity`] arrived, or a frame was dropped,
    /// while the queue had no room for the marker itself.
    discontinuity_pending: bool,
    /// The owed marker already reached the event stream — and the shared
    /// counter — through the [`EventSender`] before the transfer into this
    /// queue. Only a marker this queue owed itself is counted when it is
    /// materialized.
    discontinuity_counted: bool,
    dropped: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
}

impl PendingEvents {
    fn new(capacity: usize, dropped: Arc<AtomicU64>, discontinuities: Arc<AtomicU64>) -> Self {
        Self {
            queue: VecDeque::new(),
            capacity,
            discontinuity_pending: false,
            discontinuity_counted: false,
            dropped,
            discontinuities,
        }
    }

    fn push(&mut self, event: PeerHelperEvent) {
        match event {
            // A bare marker is folded into the owed flag and materialized
            // right before the next queued frame, so it can never occupy the
            // last slot a frame needs. It was counted by the EventSender
            // when it entered the channel: never count it again here.
            PeerHelperEvent::Discontinuity => {
                self.discontinuity_pending = true;
                self.discontinuity_counted = true;
            }
            PeerHelperEvent::Frame(frame) => {
                let needed = if self.discontinuity_pending { 2 } else { 1 };
                if self.queue.len() + needed <= self.capacity {
                    self.materialize_discontinuity();
                    self.queue.push_back(PeerHelperEvent::Frame(frame));
                } else {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    // The lost frame is flagged by the owed marker; a marker
                    // already owed (counted or not) covers this loss too.
                    if !self.discontinuity_pending {
                        self.discontinuity_pending = true;
                        self.discontinuity_counted = false;
                    }
                }
            }
            terminal @ (PeerHelperEvent::TargetExited | PeerHelperEvent::SourceFailure(_)) => {
                self.materialize_discontinuity();
                self.queue.push_back(terminal);
            }
        }
    }

    /// Deliver the owed marker, if any, counting it exactly once: a marker
    /// this queue owed itself (a dropped frame) is new to the event stream
    /// and joins the shared counter; a marker transferred from the channel
    /// was already counted by the [`EventSender`].
    fn materialize_discontinuity(&mut self) {
        if !self.discontinuity_pending {
            return;
        }
        if !self.discontinuity_counted {
            self.discontinuities.fetch_add(1, Ordering::Relaxed);
        }
        self.queue.push_back(PeerHelperEvent::Discontinuity);
        self.discontinuity_pending = false;
        self.discontinuity_counted = false;
    }

    fn pop_front(&mut self) -> Option<PeerHelperEvent> {
        self.queue.pop_front()
    }
}

/// The capture side of one running helper: owns the child, the reader and
/// stderr threads, and the bounded event channel. Pull-based and
/// non-blocking; `stop` is idempotent and `Drop` stops, so a helper never
/// outlives its owner.
pub struct NativePeerHelper {
    child: Child,
    events: Receiver<PeerHelperEvent>,
    /// Events drained from the channel during `stop`, pollable afterwards.
    pending: PendingEvents,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<StderrStats>>,
    stopping: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
    stop_timeout: Duration,
    stopped: bool,
}

impl NativePeerHelper {
    /// Frames dropped under backpressure (channel or stop-time queue full),
    /// for diagnostics. Each also flagged the next delivered frame as a
    /// discontinuity.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Move every event currently in the channel into the pending queue.
    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.pending.push(event);
        }
    }
}

impl PeerCaptureHelper for NativePeerHelper {
    fn poll_event(&mut self) -> Option<PeerHelperEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        self.events.try_recv().ok()
    }

    fn metrics(&self) -> PeerHelperMetrics {
        PeerHelperMetrics {
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            discontinuities: self.discontinuities.load(Ordering::Relaxed),
        }
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stopping.store(true, Ordering::SeqCst);
        // Ask the helper to stop: a `stop` line, then close stdin. The
        // helper's stdin watcher also treats EOF as a stop request, which is
        // what reaps the helper when the parent process dies.
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"stop\n");
        }
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            // Drain while waiting: queued audio moves to the pending queue,
            // and a full channel can never block the reader's terminal send.
            self.drain_events();
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(STOP_WAIT_POLL),
                _ => {
                    kill_and_reap(&mut self.child);
                    break;
                }
            }
        }
        // The child is gone, so the reader sees the terminal message or EOF
        // and exits. Keep draining until it does — the same bounded
        // deadline — so its terminal send cannot deadlock on a full channel.
        // As a last resort drop the receiver to fail the send, then join;
        // events already drained stay in the pending queue.
        if let Some(reader) = self.reader.take() {
            let deadline = Instant::now() + self.stop_timeout;
            loop {
                self.drain_events();
                if reader.is_finished() {
                    break;
                }
                if Instant::now() >= deadline {
                    let (_dummy_tx, dummy_rx) = mpsc::sync_channel(1);
                    let events = std::mem::replace(&mut self.events, dummy_rx);
                    drop(events);
                    break;
                }
                thread::sleep(STOP_WAIT_POLL);
            }
            let _ = reader.join();
        }
        self.drain_events();
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
        let dropped = self.dropped_frames();
        if dropped > 0 {
            log::debug!(target: "peer_helper", "dropped {dropped} audio frames under backpressure");
        }
    }
}

impl Drop for NativePeerHelper {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Failure cleanup for a start that never handed the helper to a caller:
/// kill and reap the child, then join the threads. The event receiver is
/// dropped before the reader is joined: a reader that finished its handshake
/// after the caller's deadline may be blocked sending a terminal event into
/// the full, unconsumed channel, and joining first would wait on that send
/// forever.
fn abort_failed_start(
    child: &mut Child,
    event_rx: Receiver<PeerHelperEvent>,
    reader: JoinHandle<()>,
    stderr: JoinHandle<StderrStats>,
) {
    kill_and_reap(child);
    drop(event_rx);
    let _ = reader.join();
    let _ = stderr.join();
}

/// [`PeerCaptureHelperFactory`] backed by the helper's `capture` command.
/// Spawns the owned helper, validates the handshake against the resolved
/// identity, and hands the adapter a pull-based [`NativePeerHelper`].
pub struct NativePeerFactory {
    command: HelperCommand,
    handshake_timeout: Duration,
    stop_timeout: Duration,
    event_capacity: usize,
}

impl NativePeerFactory {
    pub fn new(helper_path: PathBuf) -> Self {
        Self {
            command: HelperCommand::production(helper_path),
            handshake_timeout: HANDSHAKE_TIMEOUT,
            stop_timeout: STOP_TIMEOUT,
            event_capacity: EVENT_CHANNEL_CAPACITY,
        }
    }

    /// The helper executable this factory launches, for diagnostics and for
    /// verifying that capture and scene discovery share one resolved helper.
    pub fn helper_path(&self) -> &Path {
        &self.command.program
    }

    #[cfg(test)]
    fn with_command(command: HelperCommand) -> Self {
        Self {
            command,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            stop_timeout: STOP_TIMEOUT,
            event_capacity: EVENT_CHANNEL_CAPACITY,
        }
    }

    #[cfg(test)]
    fn with_command_tuned(
        command: HelperCommand,
        handshake_timeout: Duration,
        stop_timeout: Duration,
        event_capacity: usize,
    ) -> Self {
        Self {
            command,
            handshake_timeout,
            stop_timeout,
            event_capacity,
        }
    }
}

impl PeerCaptureHelperFactory for NativePeerFactory {
    fn start(
        &mut self,
        identity: &ResolvedPeerIdentity,
    ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
        let create_time = parse_instance_id(identity)?;
        let args = vec![
            "capture".to_owned(),
            "--pid".to_owned(),
            identity.pid.to_string(),
            "--create-time".to_owned(),
            create_time.to_string(),
        ];
        let mut child = self
            .command
            .spawn(&args, Stdio::piped(), Stdio::piped(), Stdio::piped())
            .map_err(|error| {
                setup_failed(format!(
                    "the peer capture helper could not be started: {error}"
                ))
            })?;
        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(setup_failed("the peer capture helper has no stdout"));
        };
        let Some(stderr) = child.stderr.take() else {
            kill_and_reap(&mut child);
            return Err(setup_failed("the peer capture helper has no stderr"));
        };

        let stopping = Arc::new(AtomicBool::new(false));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let discontinuities = Arc::new(AtomicU64::new(0));
        let (handshake_tx, handshake_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::sync_channel(self.event_capacity);

        let stderr_thread = thread::Builder::new()
            .name("peer-capture-stderr".to_owned())
            .spawn(move || drain_stderr(stderr))
            .map_err(|error| {
                kill_and_reap(&mut child);
                setup_failed(format!(
                    "the stderr drain thread could not be started: {error}"
                ))
            })?;

        let expected = ExpectedIdentity {
            pid: identity.pid,
            create_time,
        };
        let reader_stopping = Arc::clone(&stopping);
        let reader_dropped = Arc::clone(&dropped_frames);
        let reader_discontinuities = Arc::clone(&discontinuities);
        let reader = match thread::Builder::new()
            .name("peer-capture-reader".to_owned())
            .spawn(move || {
                reader_main(
                    stdout,
                    expected,
                    handshake_tx,
                    event_tx,
                    reader_stopping,
                    reader_dropped,
                    reader_discontinuities,
                );
            }) {
            Ok(reader) => reader,
            Err(error) => {
                kill_and_reap(&mut child);
                let _ = stderr_thread.join();
                return Err(setup_failed(format!(
                    "the stdout reader thread could not be started: {error}"
                )));
            }
        };

        match handshake_rx.recv_timeout(self.handshake_timeout) {
            Ok(Ok(info)) => Ok(StartedPeerCapture {
                helper: Box::new(NativePeerHelper {
                    child,
                    events: event_rx,
                    pending: PendingEvents::new(
                        self.event_capacity,
                        Arc::clone(&dropped_frames),
                        Arc::clone(&discontinuities),
                    ),
                    reader: Some(reader),
                    stderr: Some(stderr_thread),
                    stopping,
                    dropped_frames,
                    discontinuities,
                    stop_timeout: self.stop_timeout,
                    stopped: false,
                }),
                format: info.format,
                process_specific: info.process_specific,
            }),
            Ok(Err(error)) => {
                abort_failed_start(&mut child, event_rx, reader, stderr_thread);
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                abort_failed_start(&mut child, event_rx, reader, stderr_thread);
                Err(setup_failed(
                    "the capture helper did not complete the handshake in time",
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                abort_failed_start(&mut child, event_rx, reader, stderr_thread);
                Err(setup_failed(
                    "the capture helper reader failed during the handshake",
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::io::Cursor;
    use std::sync::mpsc;

    use super::*;
    use crate::peer_capture::{
        PeerCaptureAdapter, PeerCapturePhase, PeerCaptureTarget, PeerRefresh, PeerRunEnd,
        PeerStartError,
    };
    use crate::peer_resolver::{PeerResolver, PeerUnavailable};

    /// Golden fixtures produced by the real helper encoder
    /// (`native/peer_capture` envelope/frame/messages/protocol sources,
    /// unmodified). They pin this crate's decode-only wire copy to the
    /// published protocol.
    mod golden {
        pub const HELLO: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0x4d, 0x00, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x22, 0x2c,
            0x22, 0x70, 0x72, 0x6f, 0x74, 0x6f, 0x63, 0x6f, 0x6c, 0x22, 0x3a, 0x31, 0x2c, 0x22,
            0x6e, 0x61, 0x6d, 0x65, 0x22, 0x3a, 0x22, 0x68, 0x65, 0x78, 0x2d, 0x76, 0x72, 0x63,
            0x2d, 0x70, 0x65, 0x65, 0x72, 0x2d, 0x63, 0x61, 0x70, 0x74, 0x75, 0x72, 0x65, 0x22,
            0x2c, 0x22, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6f, 0x6e, 0x22, 0x3a, 0x22, 0x30, 0x2e,
            0x31, 0x2e, 0x30, 0x22, 0x7d,
        ];
        pub const CAPTURE_STARTED: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0xde, 0x00, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x63, 0x61, 0x70, 0x74, 0x75, 0x72, 0x65,
            0x5f, 0x73, 0x74, 0x61, 0x72, 0x74, 0x65, 0x64, 0x22, 0x2c, 0x22, 0x70, 0x69, 0x64,
            0x22, 0x3a, 0x34, 0x32, 0x34, 0x32, 0x2c, 0x22, 0x63, 0x72, 0x65, 0x61, 0x74, 0x65,
            0x5f, 0x74, 0x69, 0x6d, 0x65, 0x22, 0x3a, 0x31, 0x33, 0x33, 0x38, 0x35, 0x36, 0x37,
            0x38, 0x39, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x2c, 0x22, 0x69,
            0x73, 0x5f, 0x70, 0x72, 0x6f, 0x63, 0x65, 0x73, 0x73, 0x5f, 0x73, 0x70, 0x65, 0x63,
            0x69, 0x66, 0x69, 0x63, 0x22, 0x3a, 0x74, 0x72, 0x75, 0x65, 0x2c, 0x22, 0x69, 0x6d,
            0x61, 0x67, 0x65, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x22, 0x3a, 0x22, 0x56, 0x52, 0x43,
            0x68, 0x61, 0x74, 0x2e, 0x65, 0x78, 0x65, 0x22, 0x2c, 0x22, 0x70, 0x61, 0x74, 0x68,
            0x22, 0x3a, 0x22, 0x43, 0x3a, 0x5c, 0x5c, 0x47, 0x61, 0x6d, 0x65, 0x73, 0x5c, 0x5c,
            0x56, 0x52, 0x43, 0x68, 0x61, 0x74, 0x2e, 0x65, 0x78, 0x65, 0x22, 0x2c, 0x22, 0x66,
            0x6f, 0x72, 0x6d, 0x61, 0x74, 0x22, 0x3a, 0x7b, 0x22, 0x73, 0x61, 0x6d, 0x70, 0x6c,
            0x65, 0x5f, 0x72, 0x61, 0x74, 0x65, 0x22, 0x3a, 0x34, 0x38, 0x30, 0x30, 0x30, 0x2c,
            0x22, 0x63, 0x68, 0x61, 0x6e, 0x6e, 0x65, 0x6c, 0x73, 0x22, 0x3a, 0x32, 0x2c, 0x22,
            0x73, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x5f, 0x66, 0x6f, 0x72, 0x6d, 0x61, 0x74, 0x22,
            0x3a, 0x22, 0x66, 0x33, 0x32, 0x6c, 0x65, 0x22, 0x7d, 0x7d,
        ];
        pub const PROCESS_LIST: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0x13, 0x01, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x70, 0x72, 0x6f, 0x63, 0x65, 0x73, 0x73,
            0x5f, 0x6c, 0x69, 0x73, 0x74, 0x22, 0x2c, 0x22, 0x70, 0x72, 0x6f, 0x63, 0x65, 0x73,
            0x73, 0x65, 0x73, 0x22, 0x3a, 0x5b, 0x7b, 0x22, 0x70, 0x69, 0x64, 0x22, 0x3a, 0x34,
            0x32, 0x34, 0x32, 0x2c, 0x22, 0x70, 0x61, 0x72, 0x65, 0x6e, 0x74, 0x22, 0x3a, 0x31,
            0x30, 0x30, 0x30, 0x2c, 0x22, 0x69, 0x6d, 0x61, 0x67, 0x65, 0x5f, 0x6e, 0x61, 0x6d,
            0x65, 0x22, 0x3a, 0x22, 0x56, 0x52, 0x43, 0x68, 0x61, 0x74, 0x2e, 0x65, 0x78, 0x65,
            0x22, 0x2c, 0x22, 0x70, 0x61, 0x74, 0x68, 0x22, 0x3a, 0x22, 0x43, 0x3a, 0x5c, 0x5c,
            0x47, 0x61, 0x6d, 0x65, 0x73, 0x5c, 0x5c, 0x56, 0x52, 0x43, 0x68, 0x61, 0x74, 0x2e,
            0x65, 0x78, 0x65, 0x22, 0x2c, 0x22, 0x63, 0x72, 0x65, 0x61, 0x74, 0x65, 0x5f, 0x74,
            0x69, 0x6d, 0x65, 0x22, 0x3a, 0x31, 0x33, 0x33, 0x38, 0x35, 0x36, 0x37, 0x38, 0x39,
            0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x2c, 0x22, 0x69, 0x73, 0x5f,
            0x63, 0x75, 0x72, 0x72, 0x65, 0x6e, 0x74, 0x5f, 0x75, 0x73, 0x65, 0x72, 0x22, 0x3a,
            0x74, 0x72, 0x75, 0x65, 0x7d, 0x2c, 0x7b, 0x22, 0x70, 0x69, 0x64, 0x22, 0x3a, 0x34,
            0x2c, 0x22, 0x70, 0x61, 0x72, 0x65, 0x6e, 0x74, 0x22, 0x3a, 0x30, 0x2c, 0x22, 0x69,
            0x6d, 0x61, 0x67, 0x65, 0x5f, 0x6e, 0x61, 0x6d, 0x65, 0x22, 0x3a, 0x22, 0x53, 0x79,
            0x73, 0x74, 0x65, 0x6d, 0x22, 0x2c, 0x22, 0x70, 0x61, 0x74, 0x68, 0x22, 0x3a, 0x6e,
            0x75, 0x6c, 0x6c, 0x2c, 0x22, 0x63, 0x72, 0x65, 0x61, 0x74, 0x65, 0x5f, 0x74, 0x69,
            0x6d, 0x65, 0x22, 0x3a, 0x6e, 0x75, 0x6c, 0x6c, 0x2c, 0x22, 0x69, 0x73, 0x5f, 0x63,
            0x75, 0x72, 0x72, 0x65, 0x6e, 0x74, 0x5f, 0x75, 0x73, 0x65, 0x72, 0x22, 0x3a, 0x66,
            0x61, 0x6c, 0x73, 0x65, 0x7d, 0x5d, 0x7d,
        ];
        pub const TARGET_EXITED: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0x23, 0x00, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x74, 0x61, 0x72, 0x67, 0x65, 0x74, 0x5f,
            0x65, 0x78, 0x69, 0x74, 0x65, 0x64, 0x22, 0x2c, 0x22, 0x70, 0x69, 0x64, 0x22, 0x3a,
            0x34, 0x32, 0x34, 0x32, 0x7d,
        ];
        pub const CAPTURE_STOPPED: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x63, 0x61, 0x70, 0x74, 0x75, 0x72, 0x65,
            0x5f, 0x73, 0x74, 0x6f, 0x70, 0x70, 0x65, 0x64, 0x22, 0x2c, 0x22, 0x70, 0x69, 0x64,
            0x22, 0x3a, 0x34, 0x32, 0x34, 0x32, 0x2c, 0x22, 0x72, 0x65, 0x61, 0x73, 0x6f, 0x6e,
            0x22, 0x3a, 0x22, 0x73, 0x74, 0x6f, 0x70, 0x5f, 0x72, 0x65, 0x71, 0x75, 0x65, 0x73,
            0x74, 0x65, 0x64, 0x22, 0x7d,
        ];
        pub const ERROR_ACTIVATION: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x01, 0x00, 0x53, 0x00, 0x00, 0x00, 0x7b, 0x22,
            0x74, 0x79, 0x70, 0x65, 0x22, 0x3a, 0x22, 0x65, 0x72, 0x72, 0x6f, 0x72, 0x22, 0x2c,
            0x22, 0x63, 0x6f, 0x64, 0x65, 0x22, 0x3a, 0x22, 0x61, 0x63, 0x74, 0x69, 0x76, 0x61,
            0x74, 0x69, 0x6f, 0x6e, 0x5f, 0x66, 0x61, 0x69, 0x6c, 0x65, 0x64, 0x22, 0x2c, 0x22,
            0x6d, 0x65, 0x73, 0x73, 0x61, 0x67, 0x65, 0x22, 0x3a, 0x22, 0x73, 0x63, 0x72, 0x69,
            0x70, 0x74, 0x65, 0x64, 0x20, 0x61, 0x63, 0x74, 0x69, 0x76, 0x61, 0x74, 0x69, 0x6f,
            0x6e, 0x20, 0x66, 0x61, 0x69, 0x6c, 0x75, 0x72, 0x65, 0x22, 0x7d,
        ];
        pub const AUDIO_F32: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x02, 0x00, 0x3c, 0x00, 0x00, 0x00, 0x80, 0xbb,
            0x00, 0x00, 0x02, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x3f, 0x00, 0x00, 0x00, 0xbf, 0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x80, 0xbf,
            0x00, 0x00, 0x80, 0x3e, 0x00, 0x00, 0x40, 0x3f, 0x00, 0x00, 0x80, 0xbe, 0x00, 0x00,
            0x00, 0x00,
        ];
        pub const AUDIO_S16: &[u8] = &[
            0x48, 0x58, 0x50, 0x43, 0x01, 0x00, 0x02, 0x00, 0x24, 0x00, 0x00, 0x00, 0x44, 0xac,
            0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
            0xff, 0x7f, 0x00, 0x40, 0x00, 0xc0,
        ];
    }

    const EXPECTED: ExpectedIdentity = ExpectedIdentity {
        pid: 4242,
        create_time: 133_856_789_123_456_789,
    };

    /// Environment variable that turns the fake-helper example binary into a
    /// scripted helper (see `examples/fake_peer_helper.rs`).
    const ENV_SCRIPT: &str = "HEX_VRC_FAKE_PEER_HELPER";

    fn expected_identity() -> ResolvedPeerIdentity {
        ResolvedPeerIdentity::new(
            EXPECTED.pid,
            instance_id(EXPECTED.pid, EXPECTED.create_time),
            r"c:\games\vrchat\vrchat.exe",
        )
        .unwrap()
    }

    /// The fake-helper example binary, built by `cargo test` alongside the
    /// test binaries. The test binary's own location varies (this project
    /// links a native build script, so unit tests land under
    /// `target/<profile>/build/.../out/`), so walk ancestors until the
    /// profile dir with `examples/` is found.
    fn fake_helper_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("fake_peer_helper{}", std::env::consts::EXE_SUFFIX);
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("examples").join(&name);
            if candidate.exists() {
                return candidate;
            }
        }
        panic!(
            "the fake helper example is not built; run the full `cargo test` (not --lib) so examples are built (test binary: {})",
            exe.display()
        );
    }

    /// Run the fake-helper example binary with a scripted behavior.
    fn fake_command(script: &str) -> HelperCommand {
        HelperCommand {
            program: fake_helper_exe(),
            env: vec![(ENV_SCRIPT.to_owned(), script.to_owned())],
        }
    }

    fn read_one(stream: &[u8]) -> wire::Envelope {
        let mut input = stream;
        wire::read_envelope(&mut input).unwrap().unwrap()
    }

    fn decode_control(stream: &[u8]) -> wire::ControlMessage {
        let envelope = read_one(stream);
        assert_eq!(envelope.kind, wire::EnvelopeKind::Control);
        serde_json::from_slice(&envelope.payload).unwrap()
    }

    /// Hand-rolled control-envelope encoder for negative tests (the decoder
    /// under test is never used to produce test input).
    fn control_envelope(json: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + json.len());
        out.extend_from_slice(b"HXPC");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(json.as_bytes());
        out
    }

    /// One 4-frame stereo f32 audio envelope (32 data bytes) filled with
    /// `fill`, hand-rolled like [`control_envelope`].
    fn f32_frame(first_sample: u64, discontinuity: bool, fill: f32) -> Vec<u8> {
        let flags: u32 = if discontinuity { 1 } else { 0 };
        let mut payload = Vec::with_capacity(28 + 32);
        payload.extend_from_slice(&48_000u32.to_le_bytes());
        payload.extend_from_slice(&2u16.to_le_bytes());
        payload.extend_from_slice(&1u16.to_le_bytes());
        payload.extend_from_slice(&flags.to_le_bytes());
        payload.extend_from_slice(&4u32.to_le_bytes());
        payload.extend_from_slice(&first_sample.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..8 {
            payload.extend_from_slice(&fill.to_le_bytes());
        }
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(b"HXPC");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// One stereo f32 audio envelope of `frame_count` silent frames, for
    /// size-bound tests.
    fn f32_silence_frame(frame_count: u32) -> Vec<u8> {
        let mut payload = Vec::with_capacity(28 + frame_count as usize * 8);
        payload.extend_from_slice(&48_000u32.to_le_bytes());
        payload.extend_from_slice(&2u16.to_le_bytes());
        payload.extend_from_slice(&1u16.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&frame_count.to_le_bytes());
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.resize(28 + frame_count as usize * 8, 0);
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(b"HXPC");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    // --- wire: golden fixtures ---

    #[test]
    fn golden_hello_decodes() {
        match decode_control(golden::HELLO) {
            wire::ControlMessage::Hello {
                protocol,
                name,
                version,
            } => {
                assert_eq!(protocol, 1);
                assert_eq!(name, "hex-vrc-peer-capture");
                assert_eq!(version, "0.1.0");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn golden_capture_started_carries_exact_create_time() {
        // 133_856_789_123_456_789 > 2^53: the exact decimal digits must
        // survive JSON parsing into u64.
        let envelope = read_one(golden::CAPTURE_STARTED);
        let text = std::str::from_utf8(&envelope.payload).unwrap();
        assert!(text.contains("\"create_time\":133856789123456789"));
        match serde_json::from_slice(&envelope.payload).unwrap() {
            wire::ControlMessage::CaptureStarted {
                pid,
                create_time,
                is_process_specific,
                format,
                ..
            } => {
                assert_eq!(pid, 4242);
                assert_eq!(create_time, Some(133_856_789_123_456_789));
                assert!(is_process_specific);
                assert_eq!(
                    format,
                    wire::StreamFormat {
                        sample_rate: 48_000,
                        channels: 2,
                        sample_format: wire::SampleFormat::F32Le,
                    }
                );
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn golden_process_list_decodes() {
        match decode_control(golden::PROCESS_LIST) {
            wire::ControlMessage::ProcessList { processes } => {
                assert_eq!(processes.len(), 2);
                assert_eq!(processes[0].pid, 4242);
                assert_eq!(processes[0].parent, 1000);
                assert_eq!(processes[0].create_time, Some(133_856_789_123_456_789));
                assert!(processes[0].is_current_user);
                assert_eq!(processes[1].pid, 4);
                assert_eq!(processes[1].path, None);
                assert_eq!(processes[1].create_time, None);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn golden_terminal_and_error_messages_decode() {
        assert_eq!(
            decode_control(golden::TARGET_EXITED),
            wire::ControlMessage::TargetExited { pid: 4242 }
        );
        assert_eq!(
            decode_control(golden::CAPTURE_STOPPED),
            wire::ControlMessage::CaptureStopped {
                pid: 4242,
                reason: "stop_requested".to_owned(),
            }
        );
        match decode_control(golden::ERROR_ACTIVATION) {
            wire::ControlMessage::Error { code, message } => {
                assert_eq!(code, "activation_failed");
                assert_eq!(message, "scripted activation failure");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn golden_audio_frames_decode() {
        let envelope = read_one(golden::AUDIO_F32);
        assert_eq!(envelope.kind, wire::EnvelopeKind::Audio);
        let (header, data) = wire::FrameHeader::decode(&envelope.payload).unwrap();
        assert_eq!(header.sample_rate, 48_000);
        assert_eq!(header.channels, 2);
        assert_eq!(header.sample_format, wire::SampleFormat::F32Le);
        assert!(header.discontinuity);
        assert!(!header.silent);
        assert_eq!(header.frame_count, 4);
        assert_eq!(header.first_sample, 0);
        let samples: Vec<f32> = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        assert_eq!(samples, vec![0.5, -0.5, 1.0, -1.0, 0.25, 0.75, -0.25, 0.0]);

        let envelope = read_one(golden::AUDIO_S16);
        let (header, data) = wire::FrameHeader::decode(&envelope.payload).unwrap();
        assert_eq!(header.sample_rate, 44_100);
        assert_eq!(header.sample_format, wire::SampleFormat::S16Le);
        assert_eq!(header.frame_count, 2);
        assert_eq!(header.first_sample, 8);
        let samples: Vec<i16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes))
            .collect();
        assert_eq!(samples, vec![i16::MIN, i16::MAX, 16384, -16384]);
    }

    #[test]
    fn corrupted_envelopes_are_rejected() {
        // Bad magic.
        let mut bad = golden::HELLO.to_vec();
        bad[0] = b'J';
        assert!(wire::read_envelope(&mut bad.as_slice()).is_err());
        // Unsupported version.
        let mut bad = golden::HELLO.to_vec();
        bad[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert!(wire::read_envelope(&mut bad.as_slice()).is_err());
        // Unknown kind.
        let mut bad = golden::HELLO.to_vec();
        bad[6..8].copy_from_slice(&7u16.to_le_bytes());
        assert!(wire::read_envelope(&mut bad.as_slice()).is_err());
        // Oversized length is rejected before allocation.
        let mut bad = golden::HELLO.to_vec();
        let huge = (wire::MAX_PAYLOAD_LEN as u32 + 1).to_le_bytes();
        bad[8..12].copy_from_slice(&huge);
        assert!(wire::read_envelope(&mut bad.as_slice()).is_err());
        // Truncated header and truncated payload.
        assert!(wire::read_envelope(&mut &golden::HELLO[..5]).is_err());
        assert!(wire::read_envelope(&mut &golden::HELLO[..golden::HELLO.len() - 2]).is_err());
        // Unknown sample format tag in an audio header.
        let mut bad = golden::AUDIO_F32.to_vec();
        bad[12 + 6..12 + 8].copy_from_slice(&99u16.to_le_bytes());
        let envelope = read_one(&bad);
        assert_eq!(
            wire::FrameHeader::decode(&envelope.payload),
            Err(wire::FrameError::UnknownSampleFormat)
        );
    }

    // --- pure mapping ---

    #[test]
    fn snapshot_entries_map_to_resolver_rows() {
        let full = wire::ProcessEntry {
            pid: 4242,
            parent: 1000,
            image_name: "VRChat.exe".to_owned(),
            path: Some(r"C:\Games\VRChat.exe".to_owned()),
            create_time: Some(133_856_789_123_456_789),
            is_current_user: true,
        };
        let snapshot = snapshot_from_entry(full);
        assert_eq!(snapshot.pid, 4242);
        assert_eq!(snapshot.parent_pid, Some(1000));
        assert!(snapshot.is_current_user);
        assert_eq!(
            snapshot.executable_path.as_deref(),
            Some(r"C:\Games\VRChat.exe")
        );
        assert_eq!(
            snapshot.instance_id.as_deref(),
            Some("4242:133856789123456789")
        );

        // Parent 0 means "no parent"; a missing path or creation time means
        // an incomplete identity.
        let minimal = wire::ProcessEntry {
            pid: 4,
            parent: 0,
            image_name: "System".to_owned(),
            path: None,
            create_time: None,
            is_current_user: false,
        };
        let snapshot = snapshot_from_entry(minimal);
        assert_eq!(snapshot.parent_pid, None);
        assert_eq!(snapshot.instance_id, None);
        let no_time = wire::ProcessEntry {
            pid: 7,
            parent: 0,
            image_name: "x.exe".to_owned(),
            path: Some(r"C:\x.exe".to_owned()),
            create_time: None,
            is_current_user: true,
        };
        assert_eq!(snapshot_from_entry(no_time).instance_id, None);
    }

    #[test]
    fn instance_id_parsing_requires_pid_and_exact_ticks() {
        let identity = expected_identity();
        assert_eq!(
            parse_instance_id(&identity).unwrap(),
            133_856_789_123_456_789
        );
        let bad = |instance_id: &str, pid: u32| {
            ResolvedPeerIdentity::new(pid, instance_id, r"c:\x").unwrap()
        };
        assert!(parse_instance_id(&bad("no-colon", 4242)).is_err());
        assert!(parse_instance_id(&bad("4242:not-a-number", 4242)).is_err());
        // The embedded pid must match the resolved pid.
        assert!(parse_instance_id(&bad("4243:133856789123456789", 4242)).is_err());
        // A non-numeric pid component is rejected.
        assert!(parse_instance_id(&bad("vrchat:133856789123456789", 4242)).is_err());
    }

    #[test]
    fn start_error_codes_map_to_adapter_errors() {
        assert_eq!(
            map_start_error("unsupported_os", "old"),
            PeerCaptureStartError::Unavailable
        );
        assert_eq!(
            map_start_error("target_not_found", "gone"),
            PeerCaptureStartError::IdentityMismatch
        );
        assert_eq!(
            map_start_error("identity_mismatch", "reused"),
            PeerCaptureStartError::IdentityMismatch
        );
        assert_eq!(
            map_start_error("activation_failed", "denied"),
            PeerCaptureStartError::SetupFailed("activation_failed: denied".to_owned())
        );
        assert_eq!(
            map_start_error("some_future_code", "detail"),
            PeerCaptureStartError::SetupFailed("some_future_code: detail".to_owned())
        );
    }

    #[test]
    fn wire_formats_map_to_adapter_formats() {
        let f32 = map_stream_format(&wire::StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: wire::SampleFormat::F32Le,
        })
        .unwrap();
        assert_eq!(f32, PeerStreamFormat::PREFERRED);
        let s16 = map_stream_format(&wire::StreamFormat {
            sample_rate: 44_100,
            channels: 2,
            sample_format: wire::SampleFormat::S16Le,
        })
        .unwrap();
        assert_eq!(s16, PeerStreamFormat::PCM_FALLBACK);
        assert!(
            map_stream_format(&wire::StreamFormat {
                sample_rate: 48_000,
                channels: 0,
                sample_format: wire::SampleFormat::F32Le,
            })
            .is_err()
        );
        assert!(
            map_stream_format(&wire::StreamFormat {
                sample_rate: 0,
                channels: 2,
                sample_format: wire::SampleFormat::F32Le,
            })
            .is_err()
        );
    }

    // --- handshake over in-memory streams ---

    fn handshake(stream: &[u8]) -> Result<HandshakeInfo, PeerCaptureStartError> {
        read_handshake(&mut Cursor::new(stream), &EXPECTED)
    }

    fn stream_of(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn handshake_happy_path_validates_the_echo() {
        let info = handshake(&stream_of(&[golden::HELLO, golden::CAPTURE_STARTED])).unwrap();
        assert_eq!(info.format, PeerStreamFormat::PREFERRED);
        assert!(info.process_specific);
        assert_eq!(
            info.wire_format,
            wire::StreamFormat {
                sample_rate: 48_000,
                channels: 2,
                sample_format: wire::SampleFormat::F32Le,
            }
        );
    }

    #[test]
    fn handshake_maps_error_codes() {
        for (code, expected) in [
            ("unsupported_os", PeerCaptureStartError::Unavailable),
            ("target_not_found", PeerCaptureStartError::IdentityMismatch),
            ("identity_mismatch", PeerCaptureStartError::IdentityMismatch),
            (
                "activation_failed",
                PeerCaptureStartError::SetupFailed("activation_failed: scripted".to_owned()),
            ),
        ] {
            let error = control_envelope(&format!(
                r#"{{"type":"error","code":"{code}","message":"scripted"}}"#
            ));
            let stream = stream_of(&[golden::HELLO, &error]);
            assert_eq!(handshake(&stream), Err(expected), "code {code}");
        }
    }

    #[test]
    fn handshake_rejects_protocol_violations() {
        // Audio before capture_started.
        let stream = stream_of(&[golden::HELLO, golden::AUDIO_F32]);
        assert!(matches!(
            handshake(&stream),
            Err(PeerCaptureStartError::SetupFailed(_))
        ));
        // capture_started without hello.
        let stream = stream_of(&[golden::CAPTURE_STARTED]);
        assert!(matches!(
            handshake(&stream),
            Err(PeerCaptureStartError::SetupFailed(_))
        ));
        // EOF before capture_started.
        let stream = stream_of(&[golden::HELLO]);
        assert!(matches!(
            handshake(&stream),
            Err(PeerCaptureStartError::SetupFailed(_))
        ));
        // Garbage instead of an envelope.
        assert!(matches!(
            handshake(b"not an envelope"),
            Err(PeerCaptureStartError::SetupFailed(_))
        ));
        // Wrong protocol version.
        let bad_hello = control_envelope(
            r#"{"type":"hello","protocol":99,"name":"hex-vrc-peer-capture","version":"0.1.0"}"#,
        );
        let stream = stream_of(&[&bad_hello, golden::CAPTURE_STARTED]);
        assert!(matches!(
            handshake(&stream),
            Err(PeerCaptureStartError::SetupFailed(_))
        ));
    }

    #[test]
    fn handshake_rejects_identity_echo_mismatches() {
        // The golden capture_started echoes pid 4242 / ticks ...789; a
        // different expectation must fail as IdentityMismatch.
        let other = ExpectedIdentity {
            pid: 4242,
            create_time: 1,
        };
        let stream = stream_of(&[golden::HELLO, golden::CAPTURE_STARTED]);
        assert_eq!(
            read_handshake(&mut Cursor::new(&stream), &other),
            Err(PeerCaptureStartError::IdentityMismatch)
        );
    }

    #[test]
    fn handshake_rejects_unproven_process_specific_capture() {
        let started = control_envelope(
            r#"{"type":"capture_started","pid":4242,"create_time":133856789123456789,"is_process_specific":false,"image_name":null,"path":null,"format":{"sample_rate":48000,"channels":2,"sample_format":"f32le"}}"#,
        );
        let stream = stream_of(&[golden::HELLO, &started]);
        assert_eq!(
            handshake(&stream),
            Err(PeerCaptureStartError::NotProcessSpecific)
        );
    }

    // --- event pump over in-memory streams ---

    fn pump(
        stream: &[u8],
        capacity: usize,
        stopping: bool,
    ) -> (Vec<PeerHelperEvent>, Arc<AtomicU64>) {
        let (tx, rx) = mpsc::sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let stopping_flag = AtomicBool::new(stopping);
        let mut sender = EventSender {
            tx,
            dropped: Arc::clone(&dropped),
            discontinuities: Arc::new(AtomicU64::new(0)),
            discontinuity_pending: false,
        };
        run_event_pump(
            &mut Cursor::new(stream),
            wire::StreamFormat {
                sample_rate: 48_000,
                channels: 2,
                sample_format: wire::SampleFormat::F32Le,
            },
            &mut sender,
            &stopping_flag,
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (events, dropped)
    }

    fn frame_event(fill: f32) -> PeerHelperEvent {
        let mut data = Vec::with_capacity(32);
        for _ in 0..8 {
            data.extend_from_slice(&fill.to_le_bytes());
        }
        PeerHelperEvent::Frame(PeerFrame { data })
    }

    #[test]
    fn pump_forwards_frames_and_the_discontinuity_flag() {
        let stream = stream_of(&[
            &f32_frame(0, false, 0.25),
            &f32_frame(4, true, 0.5),
            golden::TARGET_EXITED,
        ]);
        let (events, dropped) = pump(&stream, 16, false);
        assert_eq!(
            events,
            vec![
                frame_event(0.25),
                PeerHelperEvent::Discontinuity,
                frame_event(0.5),
                PeerHelperEvent::TargetExited,
            ]
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pump_synthesizes_a_discontinuity_on_a_first_sample_gap() {
        let stream = stream_of(&[
            &f32_frame(0, false, 0.25),
            &f32_frame(8, false, 0.5),
            &f32_frame(12, false, 0.75),
            golden::TARGET_EXITED,
        ]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(
            events,
            vec![
                frame_event(0.25),
                PeerHelperEvent::Discontinuity,
                frame_event(0.5),
                frame_event(0.75),
                PeerHelperEvent::TargetExited,
            ]
        );
    }

    #[test]
    fn pump_fails_on_format_drift() {
        let drifted = {
            let mut bytes = f32_frame(4, false, 0.5);
            // Rewrite the frame header's sample rate to 44.1 kHz.
            bytes[12..16].copy_from_slice(&44_100u32.to_le_bytes());
            bytes
        };
        let stream = stream_of(&[&f32_frame(0, false, 0.25), &drifted]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], frame_event(0.25));
        match &events[1] {
            PeerHelperEvent::SourceFailure(reason) => assert!(reason.contains("format")),
            other => panic!("expected a source failure, got {other:?}"),
        }
    }

    #[test]
    fn pump_fails_on_a_sample_counter_overflow() {
        // A broken helper that reports first_sample near u64::MAX must not
        // panic the reader thread on counter arithmetic.
        let stream = stream_of(&[&f32_frame(u64::MAX - 1, false, 0.25)]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(events.len(), 1);
        match &events[0] {
            PeerHelperEvent::SourceFailure(reason) => assert!(reason.contains("overflow")),
            other => panic!("expected a source failure, got {other:?}"),
        }
    }

    #[test]
    fn pump_fails_on_an_oversized_frame() {
        // Exactly the adapter's sanity bound is accepted; one sample beyond
        // it is terminal before the block is copied or queued, and nothing
        // after it is delivered.
        let at_bound = f32_silence_frame((MAX_FRAME_BLOCK_SAMPLES / 2) as u32);
        let over_bound = f32_silence_frame((MAX_FRAME_BLOCK_SAMPLES / 2 + 1) as u32);
        let stream = stream_of(&[
            &at_bound,
            &over_bound,
            &f32_frame(0, false, 0.5),
            golden::TARGET_EXITED,
        ]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(events.len(), 2);
        match &events[0] {
            PeerHelperEvent::Frame(frame) => {
                assert_eq!(frame.data.len(), MAX_FRAME_BLOCK_SAMPLES * 4);
            }
            other => panic!("expected a frame, got {other:?}"),
        }
        match &events[1] {
            PeerHelperEvent::SourceFailure(reason) => assert!(reason.contains("oversized")),
            other => panic!("expected a source failure, got {other:?}"),
        }
    }

    #[test]
    fn pump_reports_eof_without_a_terminal_message_unless_stopping() {
        let stream = stream_of(&[&f32_frame(0, false, 0.25)]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(events.len(), 2);
        assert!(matches!(events[1], PeerHelperEvent::SourceFailure(_)));
        // A parent-initiated stop makes the same EOF a clean exit.
        let (events, _) = pump(&stream, 16, true);
        assert_eq!(events, vec![frame_event(0.25)]);
    }

    #[test]
    fn pump_maps_terminal_messages() {
        let stream = stream_of(&[golden::TARGET_EXITED]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(events, vec![PeerHelperEvent::TargetExited]);

        let stream = stream_of(&[golden::ERROR_ACTIVATION]);
        let (events, _) = pump(&stream, 16, false);
        assert_eq!(
            events,
            vec![PeerHelperEvent::SourceFailure(
                "activation_failed: scripted activation failure".to_owned()
            )]
        );

        // An invalid audio payload is terminal.
        let mut bad = f32_frame(0, false, 0.25);
        bad.truncate(bad.len() - 4);
        let (events, _) = pump(&bad, 16, false);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], PeerHelperEvent::SourceFailure(_)));
    }

    #[test]
    fn a_parent_requested_stop_is_a_clean_end_never_a_target_exit() {
        // `capture_stopped` acknowledges the parent's own stop request: the
        // stream ends with no terminal event, whether or not the stop flag
        // is set yet, and audio sent before it is still delivered.
        let stream = stream_of(&[&f32_frame(0, false, 0.25), golden::CAPTURE_STOPPED]);
        for stopping in [false, true] {
            let (events, _) = pump(&stream, 16, stopping);
            assert_eq!(events, vec![frame_event(0.25)], "stopping={stopping}");
        }
        // A genuine target exit in the same position still propagates, even
        // when the parent is already stopping (the target exited right at
        // the deadline).
        let stream = stream_of(&[&f32_frame(0, false, 0.25), golden::TARGET_EXITED]);
        let (events, _) = pump(&stream, 16, true);
        assert_eq!(
            events,
            vec![frame_event(0.25), PeerHelperEvent::TargetExited]
        );
    }

    #[test]
    fn a_full_channel_drops_frames_and_flags_the_next_delivered_one() {
        let (tx, rx) = mpsc::sync_channel(2);
        let dropped = Arc::new(AtomicU64::new(0));
        let mut sender = EventSender {
            tx,
            dropped: Arc::clone(&dropped),
            discontinuities: Arc::new(AtomicU64::new(0)),
            discontinuity_pending: false,
        };
        let frame = |fill: u8| PeerHelperEvent::Frame(PeerFrame { data: vec![fill] });
        assert!(sender.frame(vec![1]));
        assert!(sender.frame(vec![2]));
        // Full: dropped, counted, flagged.
        assert!(sender.frame(vec![3]));
        assert_eq!(rx.try_recv(), Ok(frame(1)));
        assert_eq!(rx.try_recv(), Ok(frame(2)));
        // The discontinuity takes the first freed slot, then the frame.
        assert!(sender.frame(vec![4]));
        assert_eq!(rx.try_recv(), Ok(PeerHelperEvent::Discontinuity));
        assert_eq!(rx.try_recv(), Ok(frame(4)));
        // Fill the channel again: the next drop flags the next delivery.
        assert!(sender.frame(vec![5]));
        assert!(sender.frame(vec![6]));
        assert!(sender.frame(vec![7]));
        assert_eq!(rx.try_recv(), Ok(frame(5)));
        assert_eq!(rx.try_recv(), Ok(frame(6)));
        assert!(sender.frame(vec![8]));
        assert_eq!(rx.try_recv(), Ok(PeerHelperEvent::Discontinuity));
        assert_eq!(rx.try_recv(), Ok(frame(8)));
        assert!(rx.try_recv().is_err());
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    // --- stop-time pending queue ---

    fn pending_events(capacity: usize) -> (PendingEvents, Arc<AtomicU64>, Arc<AtomicU64>) {
        let dropped = Arc::new(AtomicU64::new(0));
        let discontinuities = Arc::new(AtomicU64::new(0));
        (
            PendingEvents::new(capacity, Arc::clone(&dropped), Arc::clone(&discontinuities)),
            dropped,
            discontinuities,
        )
    }

    fn pending_frame(fill: u8) -> PeerHelperEvent {
        PeerHelperEvent::Frame(PeerFrame { data: vec![fill] })
    }

    #[test]
    fn pending_preserves_order_and_materializes_markers_before_frames() {
        let (mut pending, dropped, discontinuities) = pending_events(8);
        pending.push(pending_frame(1));
        pending.push(PeerHelperEvent::Discontinuity);
        pending.push(pending_frame(2));
        pending.push(PeerHelperEvent::TargetExited);
        assert_eq!(pending.pop_front(), Some(pending_frame(1)));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::Discontinuity));
        assert_eq!(pending.pop_front(), Some(pending_frame(2)));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::TargetExited));
        assert_eq!(pending.pop_front(), None);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        // The transferred marker was already counted by the EventSender
        // before it reached the queue: materializing it adds no count.
        assert_eq!(discontinuities.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_full_pending_queue_drops_frames_counts_them_and_flags_the_next_one() {
        let (mut pending, dropped, discontinuities) = pending_events(2);
        pending.push(pending_frame(1));
        pending.push(pending_frame(2));
        // Full: the frame is dropped and counted, the loss flagged.
        pending.push(pending_frame(3));
        // A bare marker folds into the same owed flag: the source's marker
        // subsumes the one the queue owed, so the collapse stays counted
        // exactly once (by the EventSender, before the transfer).
        pending.push(PeerHelperEvent::Discontinuity);
        // The terminal event is never dropped; it materializes the owed
        // marker first, exceeding the bound by exactly those two.
        pending.push(PeerHelperEvent::TargetExited);
        assert_eq!(pending.pop_front(), Some(pending_frame(1)));
        assert_eq!(pending.pop_front(), Some(pending_frame(2)));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::Discontinuity));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::TargetExited));
        assert_eq!(pending.pop_front(), None);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(discontinuities.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_terminal_event_in_a_full_pending_queue_is_never_dropped() {
        let (mut pending, dropped, _discontinuities) = pending_events(1);
        pending.push(pending_frame(1));
        pending.push(PeerHelperEvent::SourceFailure("glitch".to_owned()));
        assert_eq!(pending.pop_front(), Some(pending_frame(1)));
        assert_eq!(
            pending.pop_front(),
            Some(PeerHelperEvent::SourceFailure("glitch".to_owned()))
        );
        assert_eq!(pending.pop_front(), None);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_marker_the_queue_owed_is_counted_once_when_materialized() {
        let (mut pending, dropped, discontinuities) = pending_events(1);
        pending.push(pending_frame(1));
        // Full: the frame is dropped and the queue owes a marker that is new
        // to the event stream, so the queue itself must count it — but only
        // once it is actually delivered.
        pending.push(pending_frame(2));
        assert_eq!(discontinuities.load(Ordering::Relaxed), 0);
        pending.push(PeerHelperEvent::TargetExited);
        assert_eq!(pending.pop_front(), Some(pending_frame(1)));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::Discontinuity));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::TargetExited));
        assert_eq!(pending.pop_front(), None);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(discontinuities.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_marker_counted_by_the_sender_is_not_recounted_after_the_transfer() {
        // The real stop-time path: the EventSender counts the marker it
        // delivers into the channel; the transfer into the pending queue
        // must deliver that same marker without a second count.
        let (tx, rx) = mpsc::sync_channel(2);
        let dropped = Arc::new(AtomicU64::new(0));
        let discontinuities = Arc::new(AtomicU64::new(0));
        let mut sender = EventSender {
            tx,
            dropped: Arc::clone(&dropped),
            discontinuities: Arc::clone(&discontinuities),
            discontinuity_pending: false,
        };
        assert!(sender.frame(vec![1]));
        assert!(sender.frame(vec![2]));
        // Full: dropped and owed by the sender.
        assert!(sender.frame(vec![3]));
        assert_eq!(rx.try_recv(), Ok(pending_frame(1)));
        // The sender delivers (and counts) its owed marker; the frame
        // itself is dropped on the still-full channel.
        assert!(sender.frame(vec![4]));
        assert_eq!(discontinuities.load(Ordering::Relaxed), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);

        // The stop-time transfer moves what the channel holds into the
        // pending queue, then the terminal event arrives behind it.
        let mut pending = PendingEvents::new(4, Arc::clone(&dropped), Arc::clone(&discontinuities));
        while let Ok(event) = rx.try_recv() {
            pending.push(event);
        }
        sender.terminal(PeerHelperEvent::TargetExited);
        while let Ok(event) = rx.try_recv() {
            pending.push(event);
        }
        assert_eq!(pending.pop_front(), Some(pending_frame(2)));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::Discontinuity));
        assert_eq!(pending.pop_front(), Some(PeerHelperEvent::TargetExited));
        assert_eq!(pending.pop_front(), None);
        // One marker was delivered and it was counted exactly once — by the
        // sender, before the transfer.
        assert_eq!(discontinuities.load(Ordering::Relaxed), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    // --- stderr drain ---

    #[test]
    fn stderr_drain_counts_and_truncates_lines() {
        let mut input = Vec::new();
        input.extend_from_slice(b"first line\n");
        input.extend_from_slice(&vec![b'x'; MAX_STDERR_LINE * 4]);
        input.push(b'\n');
        input.extend_from_slice(b"trailing without newline");
        let stats = drain_stderr(input.as_slice());
        assert_eq!(stats.lines, 3);
        assert!(stats.truncated_bytes > 0);
        assert_eq!(stats.suppressed_lines, 0);
        // Binary garbage is survived, not decoded.
        let stats = drain_stderr([0xff, 0xfe, b'\n', 0x00].as_slice());
        assert_eq!(stats.lines, 2);
        // A flooding helper is counted but only the cap is logged.
        let flood = "line\n".repeat((MAX_LOGGED_STDERR_LINES + 10) as usize);
        let stats = drain_stderr(flood.as_bytes());
        assert_eq!(stats.lines, MAX_LOGGED_STDERR_LINES + 10);
        assert_eq!(stats.suppressed_lines, 10);
    }

    // --- real process supervision through the fake-helper example ---

    fn next_event(helper: &mut Box<dyn PeerCaptureHelper>, deadline: Instant) -> PeerHelperEvent {
        loop {
            if let Some(event) = helper.poll_event() {
                return event;
            }
            assert!(Instant::now() < deadline, "timed out waiting for an event");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_snapshot_port_lists_processes_through_a_real_spawn() {
        let mut port =
            NativeProcessSnapshotPort::with_command(fake_command("list-ok"), LIST_TIMEOUT);
        let snapshots = port.snapshots().unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].pid, 4242);
        assert_eq!(
            snapshots[0].instance_id.as_deref(),
            Some("4242:133856789123456789")
        );
        assert_eq!(snapshots[0].parent_pid, Some(1000));
        assert_eq!(snapshots[1].instance_id, None);
    }

    #[test]
    fn the_snapshot_port_surfaces_helper_failures() {
        let mut port =
            NativeProcessSnapshotPort::with_command(fake_command("list-error"), LIST_TIMEOUT);
        let error = port.snapshots().unwrap_err();
        assert!(error.detail().contains("toolhelp"), "{}", error.detail());

        let mut port =
            NativeProcessSnapshotPort::with_command(fake_command("list-garbage"), LIST_TIMEOUT);
        assert!(port.snapshots().is_err());

        let mut port = NativeProcessSnapshotPort::with_command(
            fake_command("list-hang"),
            Duration::from_millis(300),
        );
        let started = Instant::now();
        let error = port.snapshots().unwrap_err();
        assert!(error.detail().contains("timed out"), "{}", error.detail());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_factory_starts_and_streams_events() {
        let mut factory = NativePeerFactory::with_command(fake_command("capture-ok"));
        let started = factory.start(&expected_identity()).unwrap();
        assert_eq!(started.format, PeerStreamFormat::PREFERRED);
        assert!(started.process_specific);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut helper = started.helper;
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::Discontinuity
        );
        assert_eq!(next_event(&mut helper, deadline), frame_event(0.25));
        assert_eq!(next_event(&mut helper, deadline), frame_event(0.5));
        assert_eq!(next_event(&mut helper, deadline), frame_event(0.75));
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::TargetExited
        );
        // The helper's loss counters are exposed through the safe trait:
        // the first frame's discontinuity flag was delivered, nothing was
        // dropped.
        assert_eq!(
            helper.metrics(),
            PeerHelperMetrics {
                dropped_frames: 0,
                discontinuities: 1,
            }
        );
        helper.stop();
        helper.stop();
        assert!(helper.poll_event().is_none());
    }

    #[test]
    fn the_factory_streams_the_pcm_fallback_format() {
        let mut factory = NativePeerFactory::with_command(fake_command("capture-s16"));
        let started = factory.start(&expected_identity()).unwrap();
        assert_eq!(started.format, PeerStreamFormat::PCM_FALLBACK);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut helper = started.helper;
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::Discontinuity
        );
        let samples: [i16; 4] = [i16::MIN, i16::MAX, 16384, -16384];
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::Frame(PeerFrame { data })
        );
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::TargetExited
        );
        helper.stop();
    }

    #[test]
    fn the_factory_maps_helper_start_failures() {
        for (script, expected) in [
            (
                "capture-error-unsupported_os",
                PeerCaptureStartError::Unavailable,
            ),
            (
                "capture-error-target_not_found",
                PeerCaptureStartError::IdentityMismatch,
            ),
            (
                "capture-error-identity_mismatch",
                PeerCaptureStartError::IdentityMismatch,
            ),
            (
                "capture-error-activation_failed",
                PeerCaptureStartError::SetupFailed(
                    "activation_failed: scripted activation_failed".to_owned(),
                ),
            ),
        ] {
            let mut factory = NativePeerFactory::with_command(fake_command(script));
            match factory.start(&expected_identity()) {
                Err(error) => assert_eq!(error, expected, "{script}"),
                Ok(_) => panic!("{script}: expected a start failure"),
            }
        }
    }

    #[test]
    fn the_factory_rejects_bad_handshakes() {
        for (script, expect) in [
            ("capture-echo-mismatch", "identity"),
            ("capture-system-wide", "process-specific"),
            ("capture-audio-first", "setup"),
            ("capture-bad-protocol", "setup"),
        ] {
            let mut factory = NativePeerFactory::with_command(fake_command(script));
            let result = factory.start(&expected_identity());
            match (expect, result) {
                ("identity", Err(PeerCaptureStartError::IdentityMismatch))
                | ("process-specific", Err(PeerCaptureStartError::NotProcessSpecific))
                | ("setup", Err(PeerCaptureStartError::SetupFailed(_))) => {}
                (expect, Err(other)) => {
                    panic!("{script}: expected {expect} failure, got {other:?}")
                }
                (expect, Ok(_)) => panic!("{script}: expected {expect} failure, got a start"),
            }
        }
    }

    #[test]
    fn the_factory_times_out_a_hung_handshake() {
        let mut factory = NativePeerFactory::with_command_tuned(
            fake_command("capture-no-handshake"),
            Duration::from_millis(300),
            STOP_TIMEOUT,
            EVENT_CHANNEL_CAPACITY,
        );
        let started = Instant::now();
        let result = factory.start(&expected_identity());
        assert!(matches!(result, Err(PeerCaptureStartError::SetupFailed(_))));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_failed_start_releases_a_reader_blocked_on_a_terminal_send() {
        // Deterministic stand-in for the handshake-timeout path: the caller
        // has given up, the event channel is full and unconsumed, and the
        // reader is parked sending a terminal event. Cleanup must drop the
        // receiver before joining the reader; joining first would wait on
        // the send forever.
        let mut child = fake_command("list-hang")
            .spawn(&[], Stdio::null(), Stdio::null(), Stdio::null())
            .unwrap();
        let (event_tx, event_rx) = mpsc::sync_channel(1);
        event_tx.send(PeerHelperEvent::Discontinuity).unwrap();
        let (parked_tx, parked_rx) = mpsc::sync_channel(0);
        let reader = thread::Builder::new()
            .name("peer-abort-reader".to_owned())
            .spawn(move || {
                let _ = parked_tx.send(());
                let _ = event_tx.send(PeerHelperEvent::TargetExited);
            })
            .unwrap();
        parked_rx.recv().unwrap();
        let stderr = thread::spawn(StderrStats::default);
        let (done_tx, done_rx) = mpsc::channel();
        thread::Builder::new()
            .name("peer-abort".to_owned())
            .spawn(move || {
                abort_failed_start(&mut child, event_rx, reader, stderr);
                let _ = done_tx.send(());
            })
            .unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("aborting a start must not wait on a send into a full channel");
    }

    #[test]
    fn the_stderr_drain_keeps_a_flooding_helper_unblocked() {
        // 5000 diagnostic lines exceed any pipe buffer: without the stderr
        // drain thread the child would block mid-flood and never deliver its
        // frame or terminal message.
        let mut factory = NativePeerFactory::with_command(fake_command("capture-stderr-flood"));
        let started = factory.start(&expected_identity()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut helper = started.helper;
        assert_eq!(next_event(&mut helper, deadline), frame_event(0.25));
        assert_eq!(
            next_event(&mut helper, deadline),
            PeerHelperEvent::TargetExited
        );
        helper.stop();
    }

    #[test]
    fn stop_lets_a_cooperative_child_exit_cleanly() {
        let mut factory = NativePeerFactory::with_command(fake_command("capture-stop-ok"));
        let started = factory.start(&expected_identity()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut helper = started.helper;
        assert_eq!(next_event(&mut helper, deadline), frame_event(0.25));
        let before = Instant::now();
        helper.stop();
        assert!(before.elapsed() < Duration::from_secs(5));
        // stop() joined the reader and stderr threads, which only exit once
        // the child's pipes close: the child is gone. The helper's
        // `capture_stopped` acknowledgement produced no terminal event — a
        // parent-requested stop with the target still alive is never a
        // target exit — so nothing is left to poll.
        assert!(helper.poll_event().is_none());
    }

    #[test]
    fn stop_drains_a_full_channel_so_the_tail_survives() {
        // A one-event channel and no polling before the stop: the channel is
        // full when the helper flushes its final audio and its
        // `capture_stopped` acknowledgement, so without the stop-time drain
        // the reader would block and the tail would be discarded with the
        // receiver.
        let mut factory = NativePeerFactory::with_command_tuned(
            fake_command("capture-stop-tail"),
            HANDSHAKE_TIMEOUT,
            STOP_TIMEOUT,
            1,
        );
        let started = factory.start(&expected_identity()).unwrap();
        let mut helper = started.helper;
        helper.stop();
        let mut frames = 0u64;
        while let Some(event) = helper.poll_event() {
            match event {
                PeerHelperEvent::Frame(_) => frames += 1,
                PeerHelperEvent::Discontinuity => {}
                PeerHelperEvent::TargetExited | PeerHelperEvent::SourceFailure(_) => {
                    panic!("a parent-requested stop with the target alive has no terminal event")
                }
            }
        }
        // The first frame was queued before the stop and must survive; every
        // other frame is either delivered or counted as dropped — the loss
        // is never hidden.
        assert!(frames >= 1);
        let metrics = helper.metrics();
        assert_eq!(frames + metrics.dropped_frames, 3);
        assert!(metrics.discontinuities <= 1);
        // stop() stays idempotent and the drained tail is not replayed.
        helper.stop();
        assert!(helper.poll_event().is_none());
    }

    #[test]
    fn stop_kills_an_uncooperative_child() {
        let mut factory = NativePeerFactory::with_command_tuned(
            fake_command("capture-ignore-stop"),
            HANDSHAKE_TIMEOUT,
            Duration::from_millis(300),
            EVENT_CHANNEL_CAPACITY,
        );
        let started = factory.start(&expected_identity()).unwrap();
        let mut helper = started.helper;
        let before = Instant::now();
        helper.stop();
        // The bounded stop killed the child; stop() returned only after the
        // reader/stderr threads joined, which requires the child's pipes to
        // be closed (the child is dead).
        assert!(before.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn dropping_the_helper_kills_the_child() {
        let mut factory = NativePeerFactory::with_command(fake_command("capture-ignore-stop"));
        let started = factory.start(&expected_identity()).unwrap();
        let helper = started.helper;
        let before = Instant::now();
        drop(helper);
        assert!(before.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_frame_burst_stays_bounded_and_the_terminal_event_arrives() {
        let mut factory = NativePeerFactory::with_command_tuned(
            fake_command("capture-burst"),
            HANDSHAKE_TIMEOUT,
            STOP_TIMEOUT,
            4,
        );
        let started = factory.start(&expected_identity()).unwrap();
        let mut helper = started.helper;
        // Let the tiny channel fill so the reader drops frames, then drain.
        thread::sleep(Duration::from_millis(300));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut chunks = 0usize;
        loop {
            match next_event(&mut helper, deadline) {
                PeerHelperEvent::Frame(_) => chunks += 1,
                PeerHelperEvent::TargetExited => break,
                PeerHelperEvent::Discontinuity => {}
                PeerHelperEvent::SourceFailure(reason) => {
                    panic!("unexpected source failure: {reason}")
                }
            }
        }
        assert!(chunks < 200, "the bounded channel must drop frames");
        // Every frame is either delivered or counted as dropped, and the
        // counter is exposed through the safe trait — loss is never hidden
        // behind a zero counter.
        assert!(helper.metrics().dropped_frames > 0);
        assert_eq!(chunks as u64 + helper.metrics().dropped_frames, 200);
        helper.stop();
    }

    #[test]
    fn the_adapter_captures_through_the_native_stack_end_to_end() {
        let resolver = PeerResolver::new(
            NativeProcessSnapshotPort::with_command(fake_command("list-ok"), LIST_TIMEOUT),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(
            resolver,
            NativePeerFactory::with_command(fake_command("capture-ok")),
        );
        let started = adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        assert_eq!(started.identity.instance_id, "4242:133856789123456789");
        assert_eq!(started.format, PeerStreamFormat::PREFERRED);

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut chunks = Vec::new();
        let run_end = loop {
            let poll = adapter.poll();
            chunks.extend(poll.chunks);
            if poll.run_end.is_some() {
                break poll.run_end;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the run");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].discontinuity);
        assert_eq!(chunks[0].first_sample, 0);
        assert_eq!(chunks[0].samples, vec![0.25; 4]);
        assert!(!chunks[1].discontinuity);
        assert_eq!(chunks[1].first_sample, 4);
        assert_eq!(chunks[1].samples, vec![0.5; 4]);
        assert_eq!(chunks[2].first_sample, 8);
        assert_eq!(chunks[2].samples, vec![0.75; 4]);
        assert_eq!(
            run_end,
            Some(PeerRunEnd::TargetExited {
                instance_id: "4242:133856789123456789".to_owned(),
            })
        );
        assert_eq!(
            adapter.phase(),
            PeerCapturePhase::Ended(PeerRunEnd::TargetExited {
                instance_id: "4242:133856789123456789".to_owned(),
            })
        );
    }

    #[test]
    fn the_adapter_drains_the_native_stop_tail_before_the_run_ends() {
        let resolver = PeerResolver::new(
            NativeProcessSnapshotPort::with_command(fake_command("list-ok"), LIST_TIMEOUT),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(
            resolver,
            NativePeerFactory::with_command(fake_command("capture-stop-tail")),
        );
        adapter.start(PeerCaptureTarget::VrchatProcess).unwrap();
        // Stop without polling first: audio is still buffered inside the
        // helper. The stop-time drain must deliver it before the adapter
        // idles, exactly like the smoke command's final take before the
        // pipeline flush. This is the deadline-stop regression: VRChat is
        // still alive, so the helper's `capture_stopped` acknowledgement is
        // a clean end — the explicit stop reports no run end and never a
        // target exit.
        let end = adapter.stop();
        assert_eq!(end, None);
        let chunks = adapter.take();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].samples, vec![0.25; 4]);
        assert_eq!(chunks[0].first_sample, 0);
        assert_eq!(chunks[1].samples, vec![0.5; 4]);
        assert_eq!(chunks[1].first_sample, 4);
        assert_eq!(chunks[2].samples, vec![0.75; 4]);
        assert_eq!(chunks[2].first_sample, 8);
        // No loss on this run, and the zero is the helper's own report.
        assert_eq!(
            adapter.helper_metrics(),
            PeerHelperMetrics {
                dropped_frames: 0,
                discontinuities: 0,
            }
        );
        assert_eq!(adapter.phase(), PeerCapturePhase::Idle);
    }

    #[test]
    fn the_adapter_surfaces_snapshot_failures_through_the_native_port() {
        let resolver = PeerResolver::new(
            NativeProcessSnapshotPort::with_command(fake_command("list-error"), LIST_TIMEOUT),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(
            resolver,
            NativePeerFactory::with_command(fake_command("capture-ok")),
        );
        assert_eq!(
            adapter.start(PeerCaptureTarget::VrchatProcess),
            Err(PeerStartError::Unavailable(PeerUnavailable::SnapshotFailed))
        );
        // A later refresh reports the failure without disturbing the state.
        let refresh = adapter.refresh().unwrap();
        assert_eq!(
            refresh,
            PeerRefresh::ResolutionUnavailable(PeerUnavailable::SnapshotFailed)
        );
    }

    #[test]
    fn helper_paths_and_platform_detection_are_wired() {
        assert_eq!(
            peer_helper_path(std::path::Path::new("P:/app/native")),
            std::path::Path::new("P:/app/native")
                .join("peer_capture")
                .join(PEER_HELPER_EXECUTABLE)
        );
        // The wiring (real build number, this OS) agrees with the pure
        // evaluation; on the Windows 11 dev host this is Supported.
        #[cfg(windows)]
        assert_eq!(
            detect_platform_support(),
            evaluate_platform(
                std::env::consts::OS,
                Some(windows_version::OsVersion::current().build)
            )
        );
    }

    #[test]
    fn the_fake_helper_env_var_is_not_set_in_the_test_process() {
        // Guards the fake-helper pattern: the script selection is passed to
        // the child explicitly, never set process-wide.
        assert!(std::env::var(ENV_SCRIPT).is_err());
    }

    /// Optional smoke test against the real helper binary: set
    /// `HEX_VRC_PEER_HELPER` to a built `hex-vrc-peer-capture.exe` and run
    /// `cargo test -- --ignored`. Never runs by default.
    #[test]
    #[ignore = "requires a built native helper; set HEX_VRC_PEER_HELPER"]
    fn the_real_helper_lists_processes() {
        let path = std::env::var("HEX_VRC_PEER_HELPER")
            .expect("set HEX_VRC_PEER_HELPER to the built helper executable");
        let mut port = NativeProcessSnapshotPort::new(PathBuf::from(path));
        let snapshots = port.snapshots().unwrap();
        assert!(!snapshots.is_empty());
        // The current process must appear with a complete identity.
        let me = std::process::id();
        let row = snapshots
            .iter()
            .find(|snapshot| snapshot.pid == me)
            .expect("the current process must appear in the snapshot");
        assert!(row.is_current_user);
        assert!(row.instance_id.is_some());
    }
}
