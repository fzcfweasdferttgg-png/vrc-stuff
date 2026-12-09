//! End-to-end smoke of the real `hex-vrc-probe` binary: command dispatch,
//! the single-file helper entry point, and report writing. Runs only with
//! the `probe` feature. Assertions stay hardware-agnostic: Vulkan absence,
//! a missing SteamVR, and a missing VRChat are all non-error data.
#![cfg(feature = "probe")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hex_vrc_peer_capture::messages::{ControlMessage, HELPER_NAME};
use hex_vrc_peer_capture::protocol::EnvelopeReader;

fn probe() -> &'static str {
    env!("CARGO_BIN_EXE_hex-vrc-probe")
}

fn run(arguments: &[&str]) -> Output {
    Command::new(probe()).args(arguments).output().unwrap()
}

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hex-vrc-probe-cli-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn version_prints_the_package_version() {
    let output = run(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        env!("CARGO_PKG_VERSION")
    );
}

#[test]
fn an_unknown_command_is_a_usage_error() {
    let output = run(&["statsu"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unknown command")
    );
}

#[test]
fn list_processes_dispatches_to_the_native_helper_in_the_same_executable() {
    let output = run(&["list-processes"]);
    assert!(
        output.status.success(),
        "list-processes failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The first envelope on stdout is the helper's hello, decoded with the
    // native crate's own protocol reader: the child was this same binary
    // running the native CLI entry point.
    let mut reader = EnvelopeReader::new(BufReader::new(output.stdout.as_slice()));
    match reader.read_control().unwrap() {
        Some(ControlMessage::Hello { protocol, name, .. }) => {
            assert_eq!(protocol, 1);
            assert_eq!(name, HELPER_NAME);
        }
        other => panic!("expected a hello control message, got {other:?}"),
    }
}

#[test]
fn capture_with_pid_dispatches_to_the_native_helper() {
    // A pid that cannot exist fails in the helper's own target lookup, which
    // proves dispatch reached the native capture path (exit 4), not the
    // probe's capture command (which would reject --pid as a usage error).
    let output = run(&["capture", "--pid", "4294967295", "--create-time", "1"]);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("target_not_found"));
}

#[test]
fn system_writes_an_atomic_schema_report_without_absolute_paths() {
    let root = TestRoot::new("system");
    let report_path = root.path().join("report.json");
    let output = Command::new(probe())
        .args(["system", "--output"])
        .arg(&report_path)
        .env("HEX_VRC_DATA_DIR", root.path().join("var"))
        .output()
        .unwrap();
    // Hardware-dependent stages (Vulkan, SteamVR, VRChat) degrade to data,
    // so the run succeeds on any Windows machine; a genuinely broken stage
    // still writes the report and exits 1.
    assert!(
        output.status.success() || output.status.code() == Some(1),
        "unexpected exit: {:?} stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    // stdout is one concise status/path line.
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("hex-vrc-probe: "), "stdout: {stdout}");
    assert!(stdout.contains("report:"), "stdout: {stdout}");

    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(report["schema"], "hex-vrc-probe-report-v1");
    assert_eq!(report["command"], "system");
    assert!(matches!(report["status"].as_str().unwrap(), "ok" | "error"));
    let stages = report["stages"].as_array().unwrap();
    assert!(!stages.is_empty());
    for stage in stages {
        assert!(stage["name"].as_str().is_some());
        assert!(matches!(
            stage["status"].as_str().unwrap(),
            "ok" | "error" | "skipped"
        ));
        assert!(stage["durationMs"].as_u64().is_some());
    }
    assert_eq!(report["logs"]["process"], "logs/process.log");
    // No absolute path or user directory segment leaks into the report.
    let text = serde_json::to_string(&report).unwrap();
    assert!(
        !text.contains(&root.path().to_string_lossy().replace('/', "\\")),
        "absolute root leaked: {text}"
    );
    assert!(!text.contains(":\\\\"), "absolute path leaked: {text}");
}
