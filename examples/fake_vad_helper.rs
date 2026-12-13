//! Scripted fake `hex-vrc-vad-helper` for the main crate's `vad_cpp` tests.
//! It speaks the HXVD v1 wire protocol over stdin/stdout with hand-rolled
//! framing (the production codec under test is never used to build test
//! traffic) and behaves according to `HEX_VRC_FAKE_VAD_SCRIPT`:
//!
//! - `normal`: causal Silero-style `ready` (512-sample hop); `create_stream`,
//!   `reset_stream`, `close_stream`, `flush_stream`, and `shutdown` acks;
//!   each push returns one probability equal to the push's first sample;
//! - `hang_start` / `hang_push`: stall before `ready` or on a push (must be
//!   killed and reaped by the parent's bounded deadline);
//! - `bad_ready`: `ready` claiming `max_lookahead_samples = 160`;
//! - `early_exit`: exit 1 immediately on `start`;
//! - `bad_magic`: emit a non-HXVD response header;
//! - `stderr_flood`: flood stderr with path-bearing diagnostics, then behave
//!   like `normal`;
//! - `frame_gap`: return a valid first frame, then jump `first_frame` to 5;
//! - `warmup`: return 0 probabilities for the first two pushes (like a
//!   240-sample warmup at a 160-sample hop), then one probability per push;
//! - `fatal_no_exit`: reply to a push with `fatal:true` and park without
//!   exiting;
//! - `reject_once`: reject the first push with a nonfatal error, then behave
//!   normally after the parent's synchronous reset;
//! - `reset_fail`: reject the first push, then stall on `reset_stream`;
//! - `close_hang`: stall on `close_stream`.
//!
//! Without the environment variable it refuses to run, so it can never be
//! mistaken for the real helper.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::thread;

const ENV_SCRIPT: &str = "HEX_VRC_FAKE_VAD_SCRIPT";

fn main() {
    let Ok(script) = std::env::var(ENV_SCRIPT) else {
        eprintln!("fake vad helper: {ENV_SCRIPT} is not set; this binary is test tooling");
        std::process::exit(2);
    };
    std::process::exit(run(&script));
}

fn envelope(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(b"HXVD");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn control(json: &str) -> Vec<u8> {
    envelope(1, json.as_bytes())
}

fn write_control(stdout: &mut impl Write, json: &str) {
    stdout.write_all(&control(json)).unwrap();
    stdout.flush().unwrap();
}

fn read_exact_or_eof(input: &mut impl Read, buf: &mut [u8]) -> bool {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return false,
            Ok(0) => std::process::exit(2),
            Ok(count) => filled += count,
            Err(_) => std::process::exit(2),
        }
    }
    true
}

fn read_message(input: &mut impl Read) -> Option<(u16, Vec<u8>)> {
    let mut header = [0_u8; 12];
    if !read_exact_or_eof(input, &mut header) {
        return None;
    }
    if &header[..4] != b"HXVD" {
        std::process::exit(2);
    }
    let kind = u16::from_le_bytes([header[6], header[7]]);
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let mut payload = vec![0_u8; len];
    read_exact_or_eof(input, &mut payload);
    Some((kind, payload))
}

fn audio_reply(stream_id: u32, first_frame: u64, probs: &[f32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(16 + probs.len() * 4);
    payload.extend_from_slice(&stream_id.to_le_bytes());
    payload.extend_from_slice(&first_frame.to_le_bytes());
    payload.extend_from_slice(&(probs.len() as u32).to_le_bytes());
    for &prob in probs {
        payload.extend_from_slice(&prob.to_le_bytes());
    }
    envelope(2, &payload)
}

struct StreamState {
    next_frame: u64,
    last_sample: f32,
    pushes: u32,
    rejected_once: bool,
}

impl StreamState {
    fn new() -> Self {
        Self {
            next_frame: 0,
            last_sample: 0.0,
            pushes: 0,
            rejected_once: false,
        }
    }
}

fn run(script: &str) -> i32 {
    if script == "stderr_flood" {
        let mut stderr = std::io::stderr().lock();
        for index in 0..2000 {
            writeln!(
                stderr,
                "ggml fake diagnostic {index}: C:\\Users\\canary\\model.gguf"
            )
            .unwrap();
        }
        stderr.flush().unwrap();
    }

    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let Some((kind, payload)) = read_message(&mut stdin) else {
        return 0;
    };
    if kind != 1 {
        return 2;
    }
    if script == "bad_magic" {
        stdout
            .write_all(b"XXXX\x01\x00\x01\x00\x00\x00\x00\x00")
            .unwrap();
        return 0;
    }
    if script == "early_exit" {
        return 1;
    }
    if script == "hang_start" {
        thread::park();
        return 0;
    }
    let text = String::from_utf8_lossy(&payload);
    if text.contains("\"list_devices\"") {
        write_control(&mut stdout, devices_reply(script));
    } else if text.contains("\"start\"") {
        let ready = ready_reply(script, &text);
        if ready.is_empty() {
            thread::park();
            return 0;
        }
        write_control(&mut stdout, ready);
    } else {
        return 2;
    }

    let mut streams = BTreeMap::new();
    while let Some((kind, payload)) = read_message(&mut stdin) {
        if kind == 1 {
            let text = String::from_utf8_lossy(&payload);
            if text.contains("\"shutdown\"") {
                write_control(&mut stdout, r#"{"type":"shutdown"}"#);
                return 0;
            }
            if text.contains("\"list_devices\"") {
                write_control(&mut stdout, devices_reply(script));
                continue;
            }
            let id = extract_stream_id(&text);
            if text.contains("\"create_stream\"") {
                streams.insert(id, StreamState::new());
                write_control(
                    &mut stdout,
                    &format!(r#"{{"type":"stream_created","stream_id":{id}}}"#),
                );
            } else if text.contains("\"reset_stream\"") {
                if script == "reset_fail" {
                    thread::park();
                    return 0;
                }
                if let Some(state) = streams.get_mut(&id) {
                    state.next_frame = 0;
                    state.pushes = 0;
                }
                write_control(
                    &mut stdout,
                    &format!(r#"{{"type":"stream_reset","stream_id":{id}}}"#),
                );
            } else if text.contains("\"close_stream\"") {
                if script == "close_hang" {
                    thread::park();
                    return 0;
                }
                streams.remove(&id);
                write_control(
                    &mut stdout,
                    &format!(r#"{{"type":"stream_closed","stream_id":{id}}}"#),
                );
            } else if text.contains("\"flush_stream\"") {
                let (first_frame, prob) = streams
                    .get_mut(&id)
                    .map(|state| {
                        let first = state.next_frame;
                        state.next_frame += 1;
                        (first, state.last_sample)
                    })
                    .unwrap_or((0, 0.0));
                stdout
                    .write_all(&audio_reply(id, first_frame, &[prob]))
                    .unwrap();
                stdout.flush().unwrap();
            }
            continue;
        }
        if kind != 2 || payload.len() < 8 {
            return 2;
        }
        let stream_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let count = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
        if payload.len() != 8 + count * 4 {
            return 2;
        }
        if script == "hang_push" {
            thread::park();
            return 0;
        }
        let first_sample = f32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        if script == "fatal_no_exit" {
            write_control(
                &mut stdout,
                &format!(
                    r#"{{"type":"error","code":"inference_failed","message":"fatal test failure","fatal":true,"stream_id":{stream_id}}}"#
                ),
            );
            thread::park();
            return 0;
        }
        let state = streams.entry(stream_id).or_insert_with(StreamState::new);
        if (script == "reject_once" || script == "reset_fail") && !state.rejected_once {
            state.rejected_once = true;
            write_control(
                &mut stdout,
                &format!(
                    r#"{{"type":"error","code":"inference_failed","message":"transient inference rejection","fatal":false,"stream_id":{stream_id}}}"#
                ),
            );
            continue;
        }
        state.pushes += 1;
        let first_frame = if script == "frame_gap" && state.pushes >= 2 {
            5
        } else {
            state.next_frame
        };
        state.last_sample = first_sample;
        if script == "warmup" && state.pushes <= 2 {
            stdout
                .write_all(&audio_reply(stream_id, first_frame, &[]))
                .unwrap();
            stdout.flush().unwrap();
            continue;
        }
        state.next_frame += 1;
        stdout
            .write_all(&audio_reply(stream_id, first_frame, &[first_sample]))
            .unwrap();
        stdout.flush().unwrap();
    }
    0
}

fn devices_reply(script: &str) -> &'static str {
    if script.starts_with("vulkan_") && script != "vulkan_no_icd" {
        r#"{"type":"devices","protocol":1,"devices":[{"name":"CPU","description":"Fake CPU","backend":"CPU","device_type":"cpu","device_id":null,"memory_total":8000000000,"memory_free":6000000000},{"name":"Vulkan0","description":"Fake RTX 4090","backend":"Vulkan","device_type":"gpu","device_id":"0000:09:00.0","memory_total":24000000000,"memory_free":22000000000},{"name":"Vulkan1","description":"Fake RTX 4080","backend":"Vulkan","device_type":"gpu","device_id":"0000:0a:00.0","memory_total":16000000000,"memory_free":15000000000}]}"#
    } else {
        r#"{"type":"devices","protocol":1,"devices":[{"name":"CPU","description":"Fake CPU","backend":"CPU","device_type":"cpu","device_id":null,"memory_total":8000000000,"memory_free":6000000000}]}"#
    }
}

fn extract_json_string<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("\"{key}\":\"");
    let start = text.find(&marker)? + marker.len();
    let end = text[start..].find('"')?;
    Some(&text[start..start + end])
}

fn ready_reply(script: &str, request: &str) -> &'static str {
    if script == "bad_ready" {
        return r#"{"type":"ready","protocol":1,"arch":"silero","device":"cpu","sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":160}"#;
    }
    if script == "vulkan_no_icd" && request.contains("\"vulkan\"") {
        return r#"{"type":"error","code":"vulkan_unavailable","message":"no Vulkan device is available in the helper","fatal":true}"#;
    }
    if script == "vulkan_ok" && request.contains("\"vulkan\"") {
        return match extract_json_string(request, "device_id") {
            None => {
                r#"{"type":"ready","protocol":1,"arch":"silero","device":"Vulkan0","device_description":"Fake RTX 4090","device_id":"0000:09:00.0","sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":0}"#
            }
            Some(id) if id.eq_ignore_ascii_case("0000:0a:00.0") => {
                r#"{"type":"ready","protocol":1,"arch":"silero","device":"Vulkan1","device_description":"Fake RTX 4080","device_id":"0000:0a:00.0","sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":0}"#
            }
            Some(_) => {
                return r#"{"type":"error","code":"unknown_device","message":"the selected Vulkan device id is not available in the helper","fatal":true}"#;
            }
        };
    }
    if script == "vulkan_cpu_fallback" && request.contains("\"vulkan\"") {
        return r#"{"type":"ready","protocol":1,"arch":"silero","device":"cpu","device_description":"Fake CPU","device_id":null,"sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":0}"#;
    }
    if script == "vulkan_wrong_id" && request.contains("\"vulkan\"") {
        return r#"{"type":"ready","protocol":1,"arch":"silero","device":"Vulkan0","device_description":"Fake RTX 4090","device_id":"0000:09:00.0","sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":0}"#;
    }
    r#"{"type":"ready","protocol":1,"arch":"silero","device":"cpu","device_description":"Fake CPU","device_id":null,"sample_rate":16000,"hop_samples":512,"frame_samples":512,"warmup_samples":0,"output_kind":"speech","output_count":1,"max_lookahead_samples":0}"#
}

fn extract_stream_id(json: &str) -> u32 {
    let marker = "\"stream_id\":";
    let start = json.find(marker).unwrap() + marker.len();
    let digits: String = json[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().unwrap()
}
