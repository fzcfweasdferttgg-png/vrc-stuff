//! Noninteractive CLI identity checks for the packaged desktop binary.

#![allow(clippy::unwrap_used)]

use std::process::Command;

#[test]
fn version_prints_package_version_without_creating_var() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .arg("--version")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("prototype-1 {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(!dir.path().join("var").exists());
}

#[test]
fn unknown_flag_fails_cleanly_without_creating_var() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .arg("--definitely-unknown")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!dir.path().join("var").exists());
}
