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

#[test]
fn speakers_help_is_available_without_creating_var() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .args(["speakers", "--help"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("speakers enroll")
    );
    assert!(!dir.path().join("var").exists());
}

#[test]
fn invalid_speaker_options_fail_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
        .args(["speakers", "evaluate", "--manifest"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!dir.path().join("var").exists());
}

#[test]
fn speaker_option_like_values_and_wrong_modes_are_rejected() {
    let cases: Vec<Vec<&str>> = vec![
        vec![
            "speakers",
            "enroll",
            "--name",
            "--cpu",
            "--audio",
            "missing.wav",
        ],
        vec![
            "speakers",
            "enroll",
            "--manifest",
            "x",
            "--name",
            "A",
            "--audio",
            "x",
        ],
        vec![
            "speakers",
            "enroll",
            "--use-saved-registry",
            "--name",
            "A",
            "--audio",
            "x",
        ],
        vec!["speakers", "evaluate", "--name", "A", "--manifest", "x"],
    ];
    for args in cases {
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_prototype-1"))
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "accepted invalid arguments: {args:?}"
        );
        assert!(!dir.path().join("var").exists());
    }
}
