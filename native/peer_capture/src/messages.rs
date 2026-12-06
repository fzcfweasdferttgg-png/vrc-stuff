//! Control-plane JSON messages carried by control envelopes.
//!
//! Every message is a JSON object with a `"type"` tag. The set is deliberately
//! small and policy-free: the helper reports what it sees and what it did; the
//! parent process decides what it means.

use serde::{Deserialize, Serialize};

use crate::frame::StreamFormat;

/// Protocol version announced in the `hello` message.
pub const PROTOCOL_VERSION: u32 = 1;
/// Helper name announced in the `hello` message.
pub const HELPER_NAME: &str = "hex-vrc-peer-capture";

/// One row of the process table, as reported by `list-processes`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: u32,
    /// Parent process id from the snapshot (0 when the snapshot has none).
    pub parent: u32,
    /// Executable file name only (no directory), from the process snapshot.
    pub image_name: String,
    /// Full executable path, or null when it could not be queried.
    pub path: Option<String>,
    /// Process creation time as raw Windows FILETIME 100 ns ticks since
    /// 1601-01-01, or null when unknown. Together with `pid` it identifies one
    /// process instance (`pid` alone is reused by the OS); the pair forms the
    /// `instance_id = pid:create_time` contract. Always an exact integer —
    /// real values exceed 2^53, so no floating-point representation is used.
    pub create_time: Option<u64>,
    /// True when the process token's user SID equals the helper's own.
    pub is_current_user: bool,
}

/// One control message. Serialized with a `"type"` tag, e.g.
/// `{"type":"capture_started", ...}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Capture handshake, emitted once the process-specific stream is running
    /// and before any audio envelope. `is_process_specific` is always true:
    /// this helper never falls back to device-wide capture.
    CaptureStarted {
        pid: u32,
        /// Raw FILETIME 100 ns ticks, exactly as reported by `list-processes`.
        create_time: Option<u64>,
        is_process_specific: bool,
        image_name: Option<String>,
        path: Option<String>,
        format: StreamFormat,
    },
    /// Terminal message: the target process exited. Any final audio frames
    /// precede it. The helper exits successfully afterwards.
    TargetExited { pid: u32 },
    /// Terminal message: the parent asked the helper to stop (a `stop` line on
    /// stdin, or stdin closing). The helper exits successfully afterwards.
    CaptureStopped { pid: u32, reason: String },
    /// Terminal message: the invocation failed. The helper exits with a
    /// non-zero status afterwards. `code` is a stable machine-readable key.
    Error { code: String, message: String },
}

impl ControlMessage {
    pub fn hello() -> Self {
        Self::Hello {
            protocol: PROTOCOL_VERSION,
            name: HELPER_NAME.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::frame::SampleFormat;

    #[test]
    fn process_entry_uses_the_contract_field_names() {
        let entry = ProcessEntry {
            pid: 1234,
            parent: 1000,
            image_name: "VRChat.exe".to_string(),
            path: Some("C:\\Games\\VRChat.exe".to_string()),
            create_time: Some(133_856_789_123_456_789),
            is_current_user: true,
        };
        let json = serde_json::to_value(&entry).unwrap();
        let object = json.as_object().unwrap();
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
        assert_eq!(json["parent"], 1000);
        assert_eq!(json["is_current_user"], true);
    }

    #[test]
    fn create_time_above_2_pow_53_round_trips_exactly() {
        // Real FILETIME values are ~1.3e17, above 2^53 = 9_007_199_254_740_992.
        // The JSON text must carry the exact decimal digits and parse back to
        // the identical u64.
        let ticks = 133_856_789_123_456_789u64;
        assert!(ticks > (1u64 << 53));
        let entry = ProcessEntry {
            pid: 1234,
            parent: 1000,
            image_name: "VRChat.exe".to_string(),
            path: None,
            create_time: Some(ticks),
            is_current_user: true,
        };
        let text = serde_json::to_string(&entry).unwrap();
        assert!(
            text.contains("\"create_time\":133856789123456789"),
            "exact decimal digits in JSON: {text}"
        );
        let parsed: ProcessEntry = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.create_time, Some(ticks));
        // And through the handshake message as well.
        let message = ControlMessage::CaptureStarted {
            pid: 1234,
            create_time: Some(ticks),
            is_process_specific: true,
            image_name: None,
            path: None,
            format: StreamFormat {
                sample_rate: 48_000,
                channels: 2,
                sample_format: SampleFormat::F32Le,
            },
        };
        let text = serde_json::to_string(&message).unwrap();
        assert!(text.contains("\"create_time\":133856789123456789"));
        let parsed: ControlMessage = serde_json::from_str(&text).unwrap();
        assert!(matches!(
            parsed,
            ControlMessage::CaptureStarted {
                create_time: Some(t),
                ..
            } if t == ticks
        ));
    }

    #[test]
    fn unknown_path_and_create_time_serialize_as_null() {
        let entry = ProcessEntry {
            pid: 4,
            parent: 0,
            image_name: "System".to_string(),
            path: None,
            create_time: None,
            is_current_user: false,
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["path"], serde_json::Value::Null);
        assert_eq!(json["create_time"], serde_json::Value::Null);
    }

    #[test]
    fn capture_started_declares_process_specific_capture() {
        let message = ControlMessage::CaptureStarted {
            pid: 42,
            create_time: Some(133_856_789_123_456_789),
            is_process_specific: true,
            image_name: Some("VRChat.exe".to_string()),
            path: None,
            format: StreamFormat {
                sample_rate: 48_000,
                channels: 2,
                sample_format: SampleFormat::F32Le,
            },
        };
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["type"], "capture_started");
        assert_eq!(json["is_process_specific"], true);
        assert_eq!(json["create_time"], 133_856_789_123_456_789u64);
        assert_eq!(json["format"]["sample_rate"], 48_000);
        assert_eq!(json["format"]["channels"], 2);
        assert_eq!(json["format"]["sample_format"], "f32le");
    }

    #[test]
    fn message_type_tags_are_snake_case() {
        let cases = [
            (ControlMessage::hello(), "hello"),
            (
                ControlMessage::ProcessList {
                    processes: Vec::new(),
                },
                "process_list",
            ),
            (ControlMessage::TargetExited { pid: 1 }, "target_exited"),
            (
                ControlMessage::CaptureStopped {
                    pid: 1,
                    reason: "stop_requested".to_string(),
                },
                "capture_stopped",
            ),
            (ControlMessage::error("x", "y"), "error"),
        ];
        for (message, expected) in cases {
            let json = serde_json::to_value(&message).unwrap();
            assert_eq!(json["type"], expected);
        }
    }
}
