//! Scripted fake Sortformer helper for deterministic HXSD v1 protocol and
//! process-lifecycle tests. Speaks hand-rolled framing (the production codec
//! under test is never used to build test traffic) and is driven by
//! `PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT`. Without that variable it exits 2 so
//! it can never be mistaken for the real helper.

#![allow(clippy::unwrap_used, clippy::pedantic, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::thread;

const ENV_SCRIPT: &str = "PROTOTYPE_1_FAKE_SORTFORMER_SCRIPT";

#[derive(Default)]
struct StreamState {
    next_frame: u64,
    frames: Vec<[f32; 8]>,
    flushed: bool,
    reject_next_push: bool,
    rejected_once: bool,
}

fn main() {
    let Ok(script) = std::env::var(ENV_SCRIPT) else {
        eprintln!("fake sortformer helper: {ENV_SCRIPT} is not set");
        std::process::exit(2);
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    if script == "early_exit" {
        let _ = read_message(&mut input);
        eprintln!("gguf_load: failed to open U:\\private\\model.gguf");
        std::process::exit(1);
    }
    if script == "bad_magic" {
        let _ = read_message(&mut input);
        let mut bytes = envelope(b"HXVD", 1, br#"{"type":"ready"}"#);
        bytes[0] = b'H';
        output.write_all(&bytes).unwrap();
        output.flush().unwrap();
        std::process::exit(2);
    }
    if script == "stderr_flood" {
        for i in 0..512 {
            eprintln!("ggml_debug line {i}: loading U:\\sensitive\\weights\\model.gguf");
        }
    }

    let mut streams: BTreeMap<u32, StreamState> = BTreeMap::new();
    let mut vulkan_requested: bool;
    loop {
        let Some((kind, payload)) = read_message(&mut input) else {
            return;
        };
        if kind == 1 {
            let text = String::from_utf8(payload).unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            match value["type"].as_str().unwrap() {
                "list_devices" => write_control(
                    &mut output,
                    r#"{"type":"devices","protocol":1,"devices":[{"name":"CPU","description":"Fake CPU","backend":"cpu","device_type":"cpu","device_id":null,"memory_total":0,"memory_free":0},{"name":"Vulkan0","description":"Fake GPU","backend":"Vulkan","device_type":"gpu","device_id":"0000:03:00.0","memory_total":0,"memory_free":0}]}"#,
                ),
                "start" => {
                    if script == "hang_start" {
                        thread::park();
                    }
                    let slice = if value["slice_samples"].as_u64().unwrap_or(0) == 0 {
                        11_520
                    } else {
                        value["slice_samples"].as_u64().unwrap()
                    };
                    let lookahead = match value["lookahead_samples"].as_i64().unwrap_or(-1) {
                        -1 => 5_120,
                        other => other as u64,
                    };
                    vulkan_requested = value["device"].as_str() == Some("vulkan");
                    let (device, description, device_id) =
                        if script == "cpu_fallback" || !vulkan_requested {
                            ("cpu", "CPU (fake)", "null")
                        } else {
                            ("Vulkan0", "Fake GPU", "\"0000:03:00.0\"")
                        };
                    write_control(
                        &mut output,
                        &format!(
                            r#"{{"type":"ready","protocol":1,"arch":"sortformer","device":"{device}","device_description":"{description}","device_id":{device_id},"sample_rate":16000,"hop_samples":160,"frame_samples":160,"warmup_samples":0,"output_kind":"speakers","output_count":8,"max_speakers":8,"max_lookahead_samples":51200,"slice_samples":{slice},"lookahead_samples":{lookahead},"input_buffer_latency_samples":{}}}"#,
                            slice + lookahead
                        ),
                    );
                }
                "create_stream" => {
                    let id = value["stream_id"].as_u64().unwrap() as u32;
                    streams.insert(id, StreamState::default());
                    write_control(
                        &mut output,
                        &format!(r#"{{"type":"stream_created","stream_id":{id}}}"#),
                    );
                }
                "reset_stream" => {
                    if script == "hang_reset" {
                        thread::park();
                    }
                    let id = value["stream_id"].as_u64().unwrap() as u32;
                    let rejected_once = streams.get(&id).is_some_and(|s| s.rejected_once);
                    streams.insert(
                        id,
                        StreamState {
                            rejected_once,
                            ..StreamState::default()
                        },
                    );
                    write_control(
                        &mut output,
                        &format!(r#"{{"type":"stream_reset","stream_id":{id}}}"#),
                    );
                }
                "close_stream" => {
                    if script == "close_hang" {
                        thread::park();
                    }
                    let id = value["stream_id"].as_u64().unwrap() as u32;
                    streams.remove(&id);
                    write_control(
                        &mut output,
                        &format!(r#"{{"type":"stream_closed","stream_id":{id}}}"#),
                    );
                }
                "flush_stream" => {
                    let id = value["stream_id"].as_u64().unwrap() as u32;
                    let state = streams.get_mut(&id).unwrap();
                    state.flushed = true;
                    write_audio(&mut output, id, state.next_frame, &[]);
                }
                "get_segments" => {
                    let id = value["stream_id"].as_u64().unwrap() as u32;
                    let state = streams.get(&id).unwrap();
                    write_control(&mut output, &segments_json(id, state));
                }
                "shutdown" => {
                    if script == "hang_shutdown" {
                        thread::park();
                    }
                    write_control(&mut output, r#"{"type":"shutdown"}"#);
                    return;
                }
                other => panic!("unexpected command {other}"),
            }
        } else if kind == 2 {
            let id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let count = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
            let state = streams.get_mut(&id).unwrap();
            if script == "hang_push" {
                thread::park();
            }
            if script == "fatal_no_exit" {
                write_control(
                    &mut output,
                    &format!(
                        r#"{{"type":"error","code":"inference_failed","message":"simulated fatal inference error","fatal":true,"stream_id":{id}}}"#
                    ),
                );
                thread::park();
            }
            if state.reject_next_push || (script == "reject_once" && !state.rejected_once) {
                state.reject_next_push = false;
                state.rejected_once = true;
                write_control(
                    &mut output,
                    &format!(
                        r#"{{"type":"error","code":"invalid_frame","message":"simulated nonfatal push rejection","fatal":false,"stream_id":{id}}}"#
                    ),
                );
                continue;
            }
            let first_frame = if script == "frame_gap" && state.next_frame > 0 {
                5
            } else {
                state.next_frame
            };
            let frame_count = count / 160;
            let mut produced = Vec::with_capacity(frame_count);
            for _ in 0..frame_count {
                let mut row = [0.01_f32; 8];
                let idx = state.next_frame;
                if idx < 20 {
                    row[0] = 0.9;
                }
                if (10..15).contains(&idx) {
                    row[1] = 0.8;
                }
                state.frames.push(row);
                produced.push(row);
                state.next_frame += 1;
            }
            write_audio(&mut output, id, first_frame, &produced);
        }
    }
}

fn segments_json(id: u32, state: &StreamState) -> String {
    if state.frames.is_empty() {
        return format!(
            r#"{{"type":"segments","stream_id":{id},"history_start_frame":0,"history_end_frame":0,"history_end_sample":0,"truncated":false,"segments_truncated":false,"overlaps_truncated":false,"flushed":{},"segments":[],"overlaps":[]}}"#,
            state.flushed
        );
    }
    let end_frame = state.frames.len() as u64;
    let history_end = end_frame * 160;
    let mut segments = Vec::new();
    for ch in 0..2_usize {
        let mut start: Option<u64> = None;
        for i in 0..=state.frames.len() {
            let active = i < state.frames.len() && state.frames[i][ch] >= 0.5;
            if active && start.is_none() {
                start = Some(i as u64);
            } else if !active && let Some(s) = start.take() {
                let end = i as u64;
                segments.push((s, end, ch));
            }
        }
    }
    segments.retain(|(s, e, _)| e > s);
    segments.sort_by_key(|(s, _, ch)| (*s, *ch));
    let mut seg_json = Vec::new();
    for &(s, e, ch) in &segments {
        let ov = if ch == 1 || (ch == 0 && s < 15 && e > 10) {
            5 * 160
        } else {
            0
        };
        let is_final = state.flushed || e < end_frame;
        let mean = if ch == 0 { 0.9 } else { 0.8 };
        seg_json.push(format!(
            r#"{{"speaker":{ch},"speaker_mask":{},"start_sample":{},"end_sample":{},"start_ms":{},"end_ms":{},"mean_probability":{mean},"peak_probability":0.99,"overlap":{},"overlap_samples":{ov},"final":{is_final}}}"#,
            1_u32 << ch,
            s * 160,
            e * 160,
            s * 10,
            e * 10,
            ov > 0
        ));
    }
    let overlaps_json = if end_frame >= 15 {
        r#"[{"start_sample":1600,"end_sample":2400,"start_ms":100,"end_ms":150,"speakers":[0,1],"speaker_mask":3,"speaker_count":2}]"#
    } else {
        "[]"
    };
    format!(
        r#"{{"type":"segments","stream_id":{id},"history_start_frame":0,"history_end_frame":{end_frame},"history_end_sample":{history_end},"truncated":false,"segments_truncated":false,"overlaps_truncated":false,"flushed":{},"segments":[{}],"overlaps":{overlaps_json}}}"#,
        state.flushed,
        seg_json.join(",")
    )
}

fn envelope(magic: &[u8; 4], kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn write_control(out: &mut impl Write, json: &str) {
    out.write_all(&envelope(b"HXSD", 1, json.as_bytes()))
        .unwrap();
    out.flush().unwrap();
}

fn write_audio(out: &mut impl Write, stream_id: u32, first_frame: u64, frames: &[[f32; 8]]) {
    let mut payload = Vec::with_capacity(32 + frames.len() * 32);
    payload.extend_from_slice(&stream_id.to_le_bytes());
    payload.extend_from_slice(&first_frame.to_le_bytes());
    payload.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    payload.extend_from_slice(&8_u32.to_le_bytes());
    payload.extend_from_slice(&((first_frame + 1) * 160).to_le_bytes());
    payload.extend_from_slice(&0_u32.to_le_bytes());
    for frame in frames {
        for &value in frame {
            payload.extend_from_slice(&value.to_le_bytes());
        }
    }
    out.write_all(&envelope(b"HXSD", 2, &payload)).unwrap();
    out.flush().unwrap();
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
    assert_eq!(&header[..4], b"HXSD");
    let kind = u16::from_le_bytes([header[6], header[7]]);
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let mut payload = vec![0_u8; len];
    read_exact_or_eof(input, &mut payload);
    Some((kind, payload))
}
