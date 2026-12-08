//! Scripted fake `hex-vrc-peer-capture` helper for the main crate's
//! `peer_native` tests. It speaks the HXPC wire protocol over stdout with
//! hand-rolled encoding (the decoder under test is never used to produce
//! test input) and behaves according to the `HEX_VRC_FAKE_PEER_HELPER`
//! script selected by the parent test:
//!
//! - `list-ok` / `list-error` / `list-garbage` / `list-hang`: process-list
//!   behaviors;
//! - `capture-error-<code>`: fail the capture with a stable error code;
//! - `capture-ok`, `capture-s16`, `capture-gap`, `capture-discontinuity`,
//!   `capture-format-drift`, `capture-eof`, `capture-burst`,
//!   `capture-stderr-flood`: streaming behaviors;
//! - `capture-no-handshake`, `capture-bad-protocol`, `capture-audio-first`,
//!   `capture-echo-mismatch`, `capture-system-wide`: handshake violations;
//! - `capture-stop-ok` (honors a `stop` stdin line), `capture-ignore-stop`
//!   (must be killed).
//!
//! Without the environment variable it refuses to run, so it can never be
//! mistaken for the real helper.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, Write};
use std::time::Duration;

const ENV_SCRIPT: &str = "HEX_VRC_FAKE_PEER_HELPER";

const F32_FORMAT: &str = r#"{"sample_rate":48000,"channels":2,"sample_format":"f32le"}"#;
const S16_FORMAT: &str = r#"{"sample_rate":44100,"channels":2,"sample_format":"s16le"}"#;

const PROCESS_LIST_JSON: &str = r#"{"type":"process_list","processes":[{"pid":4242,"parent":1000,"image_name":"VRChat.exe","path":"C:\\Games\\VRChat.exe","create_time":133856789123456789,"is_current_user":true},{"pid":4,"parent":0,"image_name":"System","path":null,"create_time":null,"is_current_user":false}]}"#;

fn main() {
    let Ok(script) = std::env::var(ENV_SCRIPT) else {
        eprintln!("fake peer helper: {ENV_SCRIPT} is not set; this binary is test tooling");
        std::process::exit(2);
    };
    std::process::exit(run(&script));
}

fn arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

fn capture_args() -> (u32, u64) {
    let pid = arg_value("--pid")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let create_time = arg_value("--create-time")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (pid, create_time)
}

fn envelope(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(b"HXPC");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn control(json: &str) -> Vec<u8> {
    envelope(1, json.as_bytes())
}

#[allow(clippy::too_many_arguments)]
fn audio(
    sample_rate: u32,
    channels: u16,
    sample_format: u16,
    flags: u32,
    frame_count: u32,
    first_sample: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(28 + data.len());
    payload.extend_from_slice(&sample_rate.to_le_bytes());
    payload.extend_from_slice(&channels.to_le_bytes());
    payload.extend_from_slice(&sample_format.to_le_bytes());
    payload.extend_from_slice(&flags.to_le_bytes());
    payload.extend_from_slice(&frame_count.to_le_bytes());
    payload.extend_from_slice(&first_sample.to_le_bytes());
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(data);
    envelope(2, &payload)
}

/// One 4-frame stereo f32 envelope (32 data bytes) filled with `fill`.
fn f32_frame(first_sample: u64, discontinuity: bool, fill: f32) -> Vec<u8> {
    let flags = if discontinuity { 1 } else { 0 };
    let mut data = Vec::with_capacity(32);
    for _ in 0..8 {
        data.extend_from_slice(&fill.to_le_bytes());
    }
    audio(48_000, 2, 1, flags, 4, first_sample, &data)
}

fn write_stdout(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes).unwrap();
    out.flush().unwrap();
}

fn hello() -> Vec<u8> {
    control(r#"{"type":"hello","protocol":1,"name":"hex-vrc-peer-capture","version":"0.1.0"}"#)
}

fn capture_started(pid: u32, create_time: u64, process_specific: bool, format: &str) -> Vec<u8> {
    control(&format!(
        r#"{{"type":"capture_started","pid":{pid},"create_time":{create_time},"is_process_specific":{process_specific},"image_name":"VRChat.exe","path":null,"format":{format}}}"#
    ))
}

fn target_exited(pid: u32) -> Vec<u8> {
    control(&format!(r#"{{"type":"target_exited","pid":{pid}}}"#))
}

fn error_message(code: &str, message: &str) -> Vec<u8> {
    control(&format!(
        r#"{{"type":"error","code":"{code}","message":"{message}"}}"#
    ))
}

fn sleep_forever() {
    std::thread::sleep(Duration::from_secs(3600));
}

fn run(script: &str) -> i32 {
    match script {
        "list-ok" => {
            write_stdout(&hello());
            write_stdout(&control(PROCESS_LIST_JSON));
            0
        }
        "list-error" => {
            write_stdout(&hello());
            write_stdout(&error_message(
                "process_snapshot_failed",
                "toolhelp snapshot failed",
            ));
            1
        }
        "list-garbage" => {
            write_stdout(b"this is not an envelope stream");
            0
        }
        "list-hang" => {
            sleep_forever();
            0
        }
        _ => run_capture(script),
    }
}

fn run_capture(script: &str) -> i32 {
    let (pid, create_time) = capture_args();
    if let Some(code) = script.strip_prefix("capture-error-") {
        write_stdout(&hello());
        write_stdout(&error_message(code, &format!("scripted {code}")));
        return match code {
            "unsupported_os" => 3,
            "target_not_found" => 4,
            "identity_mismatch" => 5,
            _ => 6,
        };
    }
    match script {
        "capture-no-handshake" => {
            sleep_forever();
            0
        }
        "capture-bad-protocol" => {
            write_stdout(&control(
                r#"{"type":"hello","protocol":99,"name":"hex-vrc-peer-capture","version":"0.1.0"}"#,
            ));
            0
        }
        "capture-audio-first" => {
            write_stdout(&hello());
            write_stdout(&f32_frame(0, false, 0.25));
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            0
        }
        "capture-echo-mismatch" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid + 1, create_time, true, F32_FORMAT));
            0
        }
        "capture-system-wide" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, false, F32_FORMAT));
            0
        }
        "capture-ok" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, true, 0.25));
            write_stdout(&f32_frame(4, false, 0.5));
            write_stdout(&f32_frame(8, false, 0.75));
            write_stdout(&target_exited(pid));
            0
        }
        "capture-s16" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, S16_FORMAT));
            let samples: [i16; 4] = [i16::MIN, i16::MAX, 16384, -16384];
            let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            write_stdout(&audio(44_100, 2, 2, 1, 2, 0, &data));
            write_stdout(&target_exited(pid));
            0
        }
        "capture-gap" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, false, 0.25));
            write_stdout(&f32_frame(8, false, 0.5));
            write_stdout(&f32_frame(12, false, 0.75));
            write_stdout(&target_exited(pid));
            0
        }
        "capture-discontinuity" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, false, 0.25));
            write_stdout(&f32_frame(4, true, 0.5));
            write_stdout(&target_exited(pid));
            0
        }
        "capture-format-drift" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, false, 0.25));
            let data = [0u8; 8];
            write_stdout(&audio(44_100, 2, 2, 0, 2, 4, &data));
            0
        }
        "capture-eof" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, false, 0.25));
            0
        }
        "capture-burst" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            for index in 0..200u64 {
                write_stdout(&f32_frame(index * 4, false, 0.25));
            }
            write_stdout(&target_exited(pid));
            0
        }
        "capture-stderr-flood" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            for index in 0..5000 {
                eprintln!("diagnostic line {index}");
            }
            write_stdout(&f32_frame(0, false, 0.25));
            write_stdout(&target_exited(pid));
            0
        }
        "capture-stop-ok" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            write_stdout(&f32_frame(0, false, 0.25));
            let stdin = std::io::stdin();
            let mut locked = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match locked.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line.trim() == "stop" {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            write_stdout(&control(&format!(
                r#"{{"type":"capture_stopped","pid":{pid},"reason":"stop_requested"}}"#
            )));
            0
        }
        "capture-ignore-stop" => {
            write_stdout(&hello());
            write_stdout(&capture_started(pid, create_time, true, F32_FORMAT));
            sleep_forever();
            0
        }
        _ => {
            eprintln!("unknown fake helper script: {script}");
            2
        }
    }
}
