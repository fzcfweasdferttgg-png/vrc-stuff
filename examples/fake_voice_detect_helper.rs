//! Scripted fake voice-detect.cpp helper for deterministic HXVE v1 startup
//! and concurrent-admission tests. Sleeps briefly on `start` so concurrent
//! `embed` submissions arrive while the handshake is still in progress.
//! Exits 2 unless `PROTOTYPE_1_FAKE_VOICE_SCRIPT=normal` is set.

#![allow(clippy::unwrap_used, clippy::pedantic, clippy::panic)]

use std::io::{Read, Write};
use std::thread;
use std::time::Duration;

const FAMILY: &str = "fake:ecapa_tdnn:test:192";

fn main() {
    if std::env::var("PROTOTYPE_1_FAKE_VOICE_SCRIPT").as_deref() != Ok("normal") {
        eprintln!("fake voice-detect helper requires PROTOTYPE_1_FAKE_VOICE_SCRIPT=normal");
        std::process::exit(2);
    }
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    loop {
        let Some((kind, payload)) = read_message(&mut input) else {
            return;
        };
        assert_eq!(kind, 1, "expected control envelope");
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        match value["type"].as_str().unwrap() {
            "start" => {
                thread::sleep(Duration::from_millis(150));
                write_json(
                    &mut output,
                    &serde_json::json!({
                        "type": "ready",
                        "protocol": 1,
                        "abi": 1,
                        "arch": "ecapa_tdnn",
                        "encoder_name": "fake-ecapa",
                        "encoder_family": FAMILY,
                        "dim": 3,
                        "sample_rate": 16000,
                        "selected_device": "cpu",
                        "active_device": "cpu",
                        "device_id": null,
                        "threads": 1,
                        "max_pending_jobs": 8,
                        "max_utterance_samples": 960000
                    }),
                );
            }
            "embed" => {
                let id = value["utterance_id"].as_u64().unwrap();
                let (audio_kind, _audio) = read_message(&mut input).unwrap();
                assert_eq!(audio_kind, 2);
                write_json(
                    &mut output,
                    &serde_json::json!({
                        "type": "embedding",
                        "utterance_id": id,
                        "encoder_family": FAMILY,
                        "vector": [0.25, 0.5, 0.75],
                        "dim": 3,
                        "active_device": "cpu"
                    }),
                );
            }
            "cancel" => {
                let id = value["utterance_id"].as_u64().unwrap();
                write_json(
                    &mut output,
                    &serde_json::json!({ "type": "cancelled", "utterance_id": id }),
                );
            }
            "shutdown" => {
                write_json(&mut output, &serde_json::json!({ "type": "shutdown" }));
                return;
            }
            other => panic!("unexpected fake voice command {other}"),
        }
    }
}

fn write_json(out: &mut impl Write, value: &serde_json::Value) {
    let body = serde_json::to_vec(value).unwrap();
    let mut header = [0_u8; 12];
    header[..4].copy_from_slice(b"HXVE");
    header[4..6].copy_from_slice(&1_u16.to_le_bytes());
    header[6..8].copy_from_slice(&1_u16.to_le_bytes());
    header[8..12].copy_from_slice(&(body.len() as u32).to_le_bytes());
    out.write_all(&header).unwrap();
    out.write_all(&body).unwrap();
    out.flush().unwrap();
}

fn read_message(input: &mut impl Read) -> Option<(u16, Vec<u8>)> {
    let mut header = [0_u8; 12];
    let mut filled = 0;
    while filled < header.len() {
        match input.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return None,
            Ok(0) => std::process::exit(2),
            Ok(n) => filled += n,
            Err(_) => std::process::exit(2),
        }
    }
    assert_eq!(&header[..4], b"HXVE");
    let kind = u16::from_le_bytes([header[6], header[7]]);
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let mut payload = vec![0_u8; len];
    input.read_exact(&mut payload).unwrap();
    Some((kind, payload))
}
