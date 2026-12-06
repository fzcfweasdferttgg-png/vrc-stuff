//! Decode an envelope stream (stdin) into human-readable lines.
//!
//! Debug/integration aid, not part of the shipped protocol:
//!
//! ```sh
//! hex-vrc-peer-capture capture --pid 1234 | envelope_dump
//! ```

use std::io::BufReader;

use hex_vrc_peer_capture::envelope::EnvelopeKind;
use hex_vrc_peer_capture::frame::FrameHeader;
use hex_vrc_peer_capture::messages::ControlMessage;
use hex_vrc_peer_capture::protocol::EnvelopeReader;

fn main() {
    let stdin = std::io::stdin();
    let mut reader = EnvelopeReader::new(BufReader::new(stdin.lock()));
    let mut audio_frames = 0u64;
    let mut audio_bytes = 0u64;
    loop {
        match reader.read_envelope() {
            Ok(None) => break,
            Ok(Some(envelope)) => match envelope.kind {
                EnvelopeKind::Control => {
                    match serde_json::from_slice::<ControlMessage>(&envelope.payload) {
                        Ok(message) => println!(
                            "control {}",
                            serde_json::to_string(&message).unwrap_or_default()
                        ),
                        Err(error) => {
                            eprintln!("invalid control payload: {error}");
                            std::process::exit(1);
                        }
                    }
                }
                EnvelopeKind::Audio => match FrameHeader::decode(&envelope.payload) {
                    Ok((header, data)) => {
                        audio_frames += 1;
                        audio_bytes += data.len() as u64;
                        println!(
                            "audio frames={} first_sample={} rate={} ch={} format={:?} discontinuity={} silent={} bytes={}",
                            header.frame_count,
                            header.first_sample,
                            header.sample_rate,
                            header.channels,
                            header.sample_format,
                            header.discontinuity,
                            header.silent,
                            data.len()
                        );
                    }
                    Err(error) => {
                        eprintln!("invalid audio payload: {error}");
                        std::process::exit(1);
                    }
                },
            },
            Err(error) => {
                eprintln!("stream decode error: {error}");
                std::process::exit(1);
            }
        }
    }
    eprintln!("summary: {audio_frames} audio frames, {audio_bytes} PCM bytes");
}
