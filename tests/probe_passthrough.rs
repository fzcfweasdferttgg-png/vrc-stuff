//! End-to-end smoke of the main program's optional probe passthrough:
//! `hex-vrc probe system` locates the probe binary beside the main executable
//! (both are built with the `probe` feature) and passes through its report
//! and exit contract. Runs only with the `probe` feature.
#![cfg(feature = "probe")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn main_binary() -> &'static str {
    env!("CARGO_BIN_EXE_hex-vrc")
}

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hex-vrc-probe-passthrough-{label}-{}",
            std::process::id()
        ));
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
fn probe_system_passthrough_runs_the_probe_beside_the_main_executable() {
    let root = TestRoot::new("system");
    let report_path = root.path().join("report.json");
    let output = Command::new(main_binary())
        .args(["probe", "system", "--output"])
        .arg(&report_path)
        .env("HEX_VRC_DATA_DIR", root.path().join("var"))
        .output()
        .unwrap();
    // Hardware-dependent stages degrade to data, so 0 is expected and 1 is
    // acceptable; anything else means the passthrough itself broke.
    assert!(
        output.status.success() || output.status.code() == Some(1),
        "unexpected exit: {:?} stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    // The probe's stdout passes through the inherited handle unchanged.
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("hex-vrc-probe: "),
        "the probe status line must pass through: {stdout}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(report["schema"], "hex-vrc-probe-report-v1");
    assert_eq!(report["command"], "system");
    assert!(!report["stages"].as_array().unwrap().is_empty());
}

#[test]
fn a_probe_usage_error_passes_through_as_exit_code_2() {
    // The main parser accepts the shape; the probe's own parser rejects
    // --language for system mode, and its exit code passes through.
    let output = Command::new(main_binary())
        .args(["probe", "system", "--language", "en"])
        .env(
            "HEX_VRC_DATA_DIR",
            std::env::temp_dir().join("hex-vrc-probe-passthrough-usage"),
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown option for system"));
}

#[test]
fn an_unknown_probe_option_is_rejected_by_the_main_parser() {
    let output = Command::new(main_binary())
        .args(["probe", "--bogus"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown probe option"));
}
