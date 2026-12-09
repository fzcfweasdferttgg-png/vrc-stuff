//! Scripted fake PuriPuly OpenVR overlay child for the main crate's
//! `overlay_process` tests. It reads the launch manifest from `--config`,
//! authenticates to the parent bridge over the loopback WebSocket exactly
//! like the real child (`OverlayManifest::auth_message`), and emits the
//! child's `EVENT {json}` pipe lines (readiness on stdout, startup failures
//! on stderr). Behavior is selected by the `HEX_VRC_FAKE_OVERLAY_CHILD`
//! script the parent test sets:
//!
//! - `ready`: ready, then answer health challenges; on the bridge `shutdown`
//!   control emit `shutdown_complete` and exit 0;
//! - `startup-error-<reason>`: report the reason on stderr and exit with the
//!   reason's contract exit code (no bridge connection);
//! - `exit-<code>`: exit with the code and no output;
//! - `hang`: never connect, never exit (startup-timeout kill);
//! - `ready-no-shutdown`: ready, then ignore `shutdown` (forced-kill path);
//! - `ready-crash`: ready, then exit 1 (connected `runtime_crashed` path);
//! - `flood`: oversized lines, diagnostic events, and declared log lines past
//!   the logging cap, then ready; ignore `shutdown` (bounded-intake path);
//! - `late-events`: ready; on `shutdown` emit `shutdown_complete`, then late
//!   non-terminal lines, and exit 0 (post-terminal drain path).
//!
//! Without the environment variable it refuses to run, so it can never be
//! mistaken for the real child.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

use hex_vrc::overlay_protocol::{OverlayFailureReason, OverlayManifest};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, client};

const ENV_SCRIPT: &str = "HEX_VRC_FAKE_OVERLAY_CHILD";

fn main() {
    let Ok(script) = std::env::var(ENV_SCRIPT) else {
        eprintln!("fake overlay child: {ENV_SCRIPT} is not set; this binary is test tooling");
        std::process::exit(2);
    };
    let Some(config_path) = arg_value("--config") else {
        eprintln!("fake overlay child: --config <manifest> is required");
        std::process::exit(2);
    };
    std::process::exit(run(&script, &config_path));
}

fn arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

/// One child pipe line, flushed immediately like the real child's reliable
/// writer.
fn emit(stream: &str, line: &str) {
    match stream {
        "stderr" => {
            let mut handle = std::io::stderr().lock();
            writeln!(handle, "{line}").unwrap();
            handle.flush().unwrap();
        }
        _ => {
            let mut handle = std::io::stdout().lock();
            writeln!(handle, "{line}").unwrap();
            handle.flush().unwrap();
        }
    }
}

fn emit_event(stream: &str, payload: &Value) {
    emit(stream, &format!("EVENT {payload}"));
}

fn ready_event(manifest: &OverlayManifest) -> Value {
    json!({
        "type": "overlay_ready",
        "overlay_instance_id": manifest.overlay_instance_id,
        "runtime_generation": 1,
        "capabilities": {
            "execution_contract": {"version": 1, "revision": "r2"},
            "native_presentation_retry": {"version": 2, "ownership": "exclusive"},
            "speaker_identity_presentation": {
                "version": 2,
                "policy": "immutable_first_readable_style"
            }
        }
    })
}

fn shutdown_complete_event(manifest: &OverlayManifest) -> Value {
    json!({
        "type": "shutdown_complete",
        "overlay_instance_id": manifest.overlay_instance_id,
        "runtime_generation": 1
    })
}

fn run(script: &str, config_path: &str) -> i32 {
    if script == "hang" {
        sleep_forever();
        return 0;
    }
    if let Some(code) = script.strip_prefix("exit-") {
        return code.parse().unwrap_or(1);
    }
    let manifest_json = match std::fs::read_to_string(config_path) {
        Ok(json) => json,
        Err(error) => {
            emit(
                "stderr",
                &format!("[overlay][ERROR] startup_failure reason=manifest_invalid {error}"),
            );
            emit_event(
                "stderr",
                &json!({"type": "startup_error", "failure_reason": "manifest_invalid"}),
            );
            return 1;
        }
    };
    let manifest = match OverlayManifest::from_json(&manifest_json) {
        Ok(manifest) => manifest,
        Err(error) => {
            emit(
                "stderr",
                &format!("[overlay][ERROR] startup_failure reason=manifest_invalid {error}"),
            );
            emit_event(
                "stderr",
                &json!({"type": "startup_error", "failure_reason": "manifest_invalid"}),
            );
            return 1;
        }
    };
    if let Some(reason) = script.strip_prefix("startup-error-") {
        emit(
            "stderr",
            &format!("[overlay][ERROR] startup_failure reason={reason}"),
        );
        emit_event(
            "stderr",
            &json!({"type": "startup_error", "failure_reason": reason}),
        );
        return OverlayFailureReason::from_reason_str(reason)
            .map(OverlayFailureReason::exit_code)
            .unwrap_or(1);
    }
    if script == "flood" {
        // One oversized line (discarded whole), diagnostic events (counted,
        // never queued), and declared log lines past the per-run cap.
        emit("stdout", &"x".repeat(5 * 1024));
        for index in 0..8 {
            emit_event(
                "stdout",
                &json!({"type": "overlay_trace", "event": "flood", "index": index}),
            );
        }
        for index in 0..24 {
            emit("stdout", &format!("[overlay][INFO] flood line {index}"));
        }
    }
    run_connected(script, &manifest)
}

/// Connect, authenticate, report ready (except for scripts that fail before
/// readiness), and serve the bridge controls until the script's terminal
/// behavior.
fn run_connected(script: &str, manifest: &OverlayManifest) -> i32 {
    let stream = match TcpStream::connect(bridge_address(&manifest.bridge_url)) {
        Ok(stream) => stream,
        Err(error) => {
            emit_event(
                "stderr",
                &json!({"type": "startup_error", "failure_reason": "bridge_failed"}),
            );
            eprintln!("fake overlay child: bridge connect failed: {error}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let (mut ws, _response) = match client(manifest.bridge_url.clone(), stream) {
        Ok(connected) => connected,
        Err(error) => {
            emit_event(
                "stderr",
                &json!({"type": "startup_error", "failure_reason": "bridge_failed"}),
            );
            eprintln!("fake overlay child: bridge handshake failed: {error}");
            return 1;
        }
    };
    send_json(
        &mut ws,
        &serde_json::to_value(manifest.auth_message()).unwrap(),
    );
    emit("stdout", &format!("EVENT {}", ready_event(manifest)));
    if script == "ready-crash" {
        std::thread::sleep(Duration::from_millis(50));
        return 1;
    }
    // `ready`, `ready-no-shutdown`, `flood`, and `late-events` all serve
    // controls; they differ only in the shutdown response.
    let answers_shutdown = matches!(script, "ready" | "late-events");
    loop {
        match read_json(&mut ws) {
            ReadOutcome::Message(message) => {
                match message.get("type").and_then(Value::as_str) {
                    Some("health_challenge") => {
                        let challenge_id = message.get("challenge_id").and_then(Value::as_u64);
                        send_json(
                            &mut ws,
                            &json!({
                                "type": "owner_status",
                                "overlay_instance_id": manifest.overlay_instance_id,
                                "runtime_generation": 1,
                                "health_challenge_id": challenge_id,
                                "latest_applied_revision": 0
                            }),
                        );
                    }
                    Some("shutdown") if answers_shutdown => {
                        emit(
                            "stdout",
                            &format!("EVENT {}", shutdown_complete_event(manifest)),
                        );
                        if script == "late-events" {
                            // Non-terminal lines after the terminal status:
                            // drained, never allowed to displace it.
                            emit_event(
                                "stdout",
                                &json!({
                                    "type": "owner_status",
                                    "overlay_instance_id": manifest.overlay_instance_id,
                                    "runtime_generation": 1
                                }),
                            );
                            emit_event(
                                "stdout",
                                &json!({"type": "overlay_trace", "event": "late"}),
                            );
                            emit("stdout", "[overlay][INFO] late shutdown diagnostics");
                        }
                        return 0;
                    }
                    _ => {}
                }
            }
            ReadOutcome::Idle => {}
            ReadOutcome::Closed => {
                // The bridge went away. Scripts that must be killed keep
                // running; the others exit like a child that lost its parent.
                if answers_shutdown {
                    return 0;
                }
                sleep_forever();
                return 0;
            }
        }
    }
}

/// The `ws://host:port` authority as a `SocketAddr`-parseable string.
fn bridge_address(bridge_url: &str) -> String {
    bridge_url
        .strip_prefix("ws://")
        .unwrap_or(bridge_url)
        .trim_end_matches('/')
        .to_string()
}

enum ReadOutcome {
    Message(Value),
    Idle,
    Closed,
}

fn read_json(ws: &mut WebSocket<TcpStream>) -> ReadOutcome {
    match ws.read() {
        Ok(Message::Text(text)) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => ReadOutcome::Message(value),
            Err(_) => ReadOutcome::Idle,
        },
        Ok(Message::Close(_)) => ReadOutcome::Closed,
        Ok(_) => ReadOutcome::Idle,
        Err(tungstenite::Error::Io(error))
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.kind() == std::io::ErrorKind::TimedOut =>
        {
            ReadOutcome::Idle
        }
        Err(_) => ReadOutcome::Closed,
    }
}

fn send_json(ws: &mut WebSocket<TcpStream>, value: &Value) {
    let _ = ws.send(Message::text(value.to_string()));
}

fn sleep_forever() {
    std::thread::sleep(Duration::from_secs(3600));
}
