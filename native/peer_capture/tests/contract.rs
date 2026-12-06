//! Contract tests for the helper's stdout protocol, run entirely against
//! fakes: no VRChat, no audio hardware, no live process table.
//!
//! The load-bearing property is framing: JSON control messages and binary PCM
//! share one stream as length-prefixed envelopes, so they can never interleave
//! ambiguously. These tests pin the exact message sequence, field names, and
//! byte-level payload integrity.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hex_vrc_peer_capture::envelope::EnvelopeKind;
use hex_vrc_peer_capture::frame::{FrameHeader, SampleFormat, StreamFormat};
use hex_vrc_peer_capture::messages::{ControlMessage, ProcessEntry};
use hex_vrc_peer_capture::processes::ProcessRecord;
use hex_vrc_peer_capture::protocol::{EnvelopeReader, EnvelopeWriter};
use hex_vrc_peer_capture::session::{
    CaptureBackend, CaptureError, Packet, PumpOutcome, SessionEnd, SessionError, TargetIdentity,
    run_capture_session,
};

fn format() -> StreamFormat {
    StreamFormat {
        sample_rate: 48_000,
        channels: 2,
        sample_format: SampleFormat::F32Le,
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

fn packet(frames: u32, fill: u8) -> Packet {
    Packet {
        frame_count: frames,
        discontinuity: false,
        silent: false,
        data: vec![fill; frames as usize * format().block_align()],
    }
}

/// Scripted backend. Optionally raises the session stop flag after a given
/// number of pumps, mimicking a parent `stop` request mid-stream.
struct FakeBackend {
    script: VecDeque<Result<PumpOutcome, CaptureError>>,
    stop_after_pumps: Option<(usize, Arc<AtomicBool>)>,
    pumps: usize,
    stopped: bool,
}

impl FakeBackend {
    fn new(script: Vec<Result<PumpOutcome, CaptureError>>) -> Self {
        Self {
            script: script.into(),
            stop_after_pumps: None,
            pumps: 0,
            stopped: false,
        }
    }

    fn stopping_after(
        script: Vec<Result<PumpOutcome, CaptureError>>,
        pumps: usize,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            script: script.into(),
            stop_after_pumps: Some((pumps, stop)),
            pumps: 0,
            stopped: false,
        }
    }
}

impl CaptureBackend for FakeBackend {
    fn format(&self) -> StreamFormat {
        format()
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }

    fn pump(&mut self, _wait: Duration) -> Result<PumpOutcome, CaptureError> {
        self.pumps += 1;
        if let Some((at, flag)) = &self.stop_after_pumps
            && self.pumps >= *at
        {
            flag.store(true, Ordering::SeqCst);
        }
        self.script
            .pop_front()
            .unwrap_or(Ok(PumpOutcome::Running(Vec::new())))
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

fn decode_all(bytes: &[u8]) -> Vec<(EnvelopeKind, Vec<u8>)> {
    let mut reader = EnvelopeReader::new(bytes);
    let mut out = Vec::new();
    while let Some(envelope) = reader.read_envelope().unwrap() {
        out.push((envelope.kind, envelope.payload));
    }
    out
}

#[test]
fn capture_stream_is_handshake_then_frames_then_target_exited() {
    let script = vec![
        Ok(PumpOutcome::Running(vec![
            packet(480, 0x11),
            packet(480, 0x22),
        ])),
        Ok(PumpOutcome::Running(vec![Packet {
            discontinuity: true,
            ..packet(240, 0x33)
        }])),
        Ok(PumpOutcome::TargetExited(vec![Packet {
            silent: true,
            ..packet(120, 0x00)
        }])),
    ];
    let mut backend = FakeBackend::new(script);
    let mut writer = EnvelopeWriter::new(Vec::new());
    let end = run_capture_session(
        &mut writer,
        &target(),
        &mut backend,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(end, SessionEnd::TargetExited);
    assert!(backend.stopped);

    let envelopes = decode_all(&writer.into_inner());
    let kinds: Vec<EnvelopeKind> = envelopes.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(
        kinds,
        vec![
            EnvelopeKind::Control,
            EnvelopeKind::Audio,
            EnvelopeKind::Audio,
            EnvelopeKind::Audio,
            EnvelopeKind::Audio,
            EnvelopeKind::Control,
        ]
    );

    // Handshake: process-specific is declared and never negotiable.
    let handshake: ControlMessage = serde_json::from_slice(&envelopes[0].1).unwrap();
    match handshake {
        ControlMessage::CaptureStarted {
            pid,
            create_time,
            is_process_specific,
            image_name,
            path,
            format: stream_format,
        } => {
            assert_eq!(pid, 4242);
            assert_eq!(create_time, Some(133_856_789_123_456_789));
            assert!(is_process_specific);
            assert_eq!(image_name.as_deref(), Some("VRChat.exe"));
            assert_eq!(path.as_deref(), Some("C:\\Games\\VRChat.exe"));
            assert_eq!(stream_format, format());
        }
        other => panic!("expected capture_started, got {other:?}"),
    }

    // Frames: cumulative sample counter, flags, and byte-exact PCM.
    let expected = [
        (0u64, 480u32, 0x11u8, true, false),
        (480, 480, 0x22, false, false),
        (960, 240, 0x33, true, false),
        (1200, 120, 0x00, false, true),
    ];
    for (index, (first_sample, frames, fill, discontinuity, silent)) in expected.iter().enumerate()
    {
        let (header, data) = FrameHeader::decode(&envelopes[index + 1].1).unwrap();
        assert_eq!(header.sample_rate, 48_000);
        assert_eq!(header.channels, 2);
        assert_eq!(header.sample_format, SampleFormat::F32Le);
        assert_eq!(header.first_sample, *first_sample);
        assert_eq!(header.frame_count, *frames);
        assert_eq!(header.discontinuity, *discontinuity);
        assert_eq!(header.silent, *silent);
        assert_eq!(data, vec![*fill; *frames as usize * 8].as_slice());
    }

    // Terminal message.
    let terminal: ControlMessage = serde_json::from_slice(&envelopes[5].1).unwrap();
    assert_eq!(terminal, ControlMessage::TargetExited { pid: 4242 });
}

#[test]
fn stop_request_ends_with_capture_stopped_and_no_target_exited() {
    let stop = Arc::new(AtomicBool::new(false));
    let script = vec![Ok(PumpOutcome::Running(vec![packet(480, 0x44)]))];
    let mut backend = FakeBackend::stopping_after(script, 1, Arc::clone(&stop));
    let mut writer = EnvelopeWriter::new(Vec::new());
    let end = run_capture_session(&mut writer, &target(), &mut backend, &stop).unwrap();
    assert_eq!(end, SessionEnd::Stopped);
    assert!(backend.stopped);

    let envelopes = decode_all(&writer.into_inner());
    let terminal: ControlMessage = serde_json::from_slice(&envelopes.last().unwrap().1).unwrap();
    assert_eq!(
        terminal,
        ControlMessage::CaptureStopped {
            pid: 4242,
            reason: "stop_requested".to_string()
        }
    );
    // One audio frame was emitted before the stop took effect.
    assert_eq!(envelopes.len(), 3);
}

#[test]
fn backend_failure_aborts_without_a_terminal_message() {
    let script = vec![
        Ok(PumpOutcome::Running(vec![packet(480, 0x55)])),
        Err(CaptureError::Read("device lost".to_string())),
    ];
    let mut backend = FakeBackend::new(script);
    let mut writer = EnvelopeWriter::new(Vec::new());
    let result = run_capture_session(
        &mut writer,
        &target(),
        &mut backend,
        &AtomicBool::new(false),
    );
    match result {
        Err(SessionError::Backend(CaptureError::Read(message))) => {
            assert_eq!(message, "device lost");
        }
        other => panic!("expected a backend read error, got {other:?}"),
    }

    let envelopes = decode_all(&writer.into_inner());
    let kinds: Vec<EnvelopeKind> = envelopes.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, vec![EnvelopeKind::Control, EnvelopeKind::Audio]);
}

#[test]
fn json_and_pcm_never_interleave_even_with_hostile_bytes() {
    // PCM payloads deliberately contain the envelope magic and fake headers;
    // control JSON contains binary-looking escapes. Length-prefixed framing
    // must still decode the exact sequence.
    let mut hostile = packet(64, 0x00);
    hostile.data[0..4].copy_from_slice(b"HXPC");
    hostile.data[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    let script = vec![
        Ok(PumpOutcome::Running(vec![hostile.clone()])),
        Ok(PumpOutcome::TargetExited(vec![])),
    ];
    let mut backend = FakeBackend::new(script);
    let mut writer = EnvelopeWriter::new(Vec::new());
    run_capture_session(
        &mut writer,
        &target(),
        &mut backend,
        &AtomicBool::new(false),
    )
    .unwrap();

    let envelopes = decode_all(&writer.into_inner());
    assert_eq!(envelopes.len(), 3);
    for (kind, payload) in &envelopes {
        match kind {
            EnvelopeKind::Control => {
                let message: ControlMessage = serde_json::from_slice(payload).unwrap();
                assert!(matches!(
                    message,
                    ControlMessage::CaptureStarted { .. } | ControlMessage::TargetExited { .. }
                ));
            }
            EnvelopeKind::Audio => {
                let (header, data) = FrameHeader::decode(payload).unwrap();
                assert_eq!(header.frame_count, 64);
                assert_eq!(data, hostile.data.as_slice());
            }
        }
    }
}

#[test]
fn process_list_entries_carry_exactly_the_contract_fields() {
    let records = [
        ProcessRecord {
            pid: 100,
            parent_pid: 4,
            image_name: "VRChat.exe".to_string(),
            executable_path: Some("C:\\Games\\VRChat.exe".to_string()),
            is_current_user: true,
            create_time: Some(133_856_789_123_456_789),
        },
        ProcessRecord {
            pid: 4,
            parent_pid: 0,
            image_name: "System".to_string(),
            executable_path: None,
            is_current_user: false,
            create_time: None,
        },
    ];
    let message = ControlMessage::ProcessList {
        processes: records.iter().map(ProcessEntry::from).collect(),
    };
    let json = serde_json::to_value(&message).unwrap();
    assert_eq!(json["type"], "process_list");
    let processes = json["processes"].as_array().unwrap();
    assert_eq!(processes.len(), 2);
    for entry in processes {
        let object = entry.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "create_time",
                "image_name",
                "is_current_user",
                "parent",
                "path",
                "pid"
            ]
        );
    }
    assert_eq!(processes[0]["pid"], 100);
    assert_eq!(processes[0]["parent"], 4);
    assert_eq!(processes[0]["path"], "C:\\Games\\VRChat.exe");
    assert_eq!(processes[0]["create_time"], 133_856_789_123_456_789u64);
    assert_eq!(processes[0]["is_current_user"], true);
    assert_eq!(processes[1]["path"], serde_json::Value::Null);
    assert_eq!(processes[1]["create_time"], serde_json::Value::Null);
    // The exact decimal digits survive serialization above 2^53.
    let text = serde_json::to_string(&message).unwrap();
    assert!(text.contains("\"create_time\":133856789123456789"));
}

#[test]
fn hello_announces_the_protocol_version() {
    let json = serde_json::to_value(ControlMessage::hello()).unwrap();
    assert_eq!(json["type"], "hello");
    assert_eq!(json["protocol"], 1);
    assert_eq!(json["name"], "hex-vrc-peer-capture");
    assert!(json["version"].is_string());
}

#[test]
fn error_codes_are_stable_keys() {
    assert_eq!(
        CaptureError::UnsupportedOs { build: 19_000 }.code(),
        "unsupported_os"
    );
    assert_eq!(
        CaptureError::Activation("x".to_string()).code(),
        "activation_failed"
    );
    assert_eq!(
        CaptureError::FormatUnsupported("x".to_string()).code(),
        "format_unsupported"
    );
    assert_eq!(
        CaptureError::FormatMismatch("x".to_string()).code(),
        "format_mismatch"
    );
    assert_eq!(
        CaptureError::TargetWatch("x".to_string()).code(),
        "target_watch_failed"
    );
    assert_eq!(
        CaptureError::IdentityMismatch {
            expected: 1,
            actual: Some(2)
        }
        .code(),
        "identity_mismatch"
    );
    assert_eq!(
        CaptureError::Read("x".to_string()).code(),
        "capture_read_failed"
    );
    assert_eq!(
        CaptureError::Start("x".to_string()).code(),
        "capture_start_failed"
    );
}
