//! Optional external `hex-vrc-probe` invocation.
//!
//! The main program never links the probe's logic (the probe is an optional
//! component built with the `probe` Cargo feature). When the user explicitly
//! runs `hex-vrc probe ...`, this module locates `hex-vrc-probe.exe` beside
//! the main executable or under the portable `native/probe/` tree and runs it
//! as a bounded, supervised child with inherited stdout/stderr, passing the
//! probe's JSON report and exit-code contract through unchanged. Nothing here
//! duplicates the probe's business rules: typed options are forwarded and the
//! probe's own parser validates them.
//!
//! A missing probe is a clear optional-component-unavailable error. The probe
//! is never started automatically, and no other main functionality depends on
//! it.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::paths::AppPaths;

/// File name of the optional probe executable.
pub const PROBE_EXECUTABLE: &str = "hex-vrc-probe.exe";

/// Default bound for one supervised probe run: generous enough for a capture
/// smoke plus a catalog model download, still finite so a stuck child cannot
/// hang the main program forever.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Upper bound for `--timeout`.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Poll interval while waiting for the child.
const WAIT_POLL: Duration = Duration::from_millis(20);

/// Which probe command to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeMode {
    System,
    Capture,
}

/// A typed probe invocation. `None` fields are omitted from the child
/// arguments, so the probe's own defaults apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeRequest {
    pub mode: ProbeMode,
    pub language: Option<String>,
    pub duration: Option<u64>,
    pub output: Option<PathBuf>,
    /// Bound on the supervised child; the child is killed and reaped when it
    /// expires.
    pub timeout: Duration,
}

impl Default for ProbeRequest {
    fn default() -> Self {
        Self {
            mode: ProbeMode::System,
            language: None,
            duration: None,
            output: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Locate the optional probe: beside the main executable first, then under
/// the portable `native/probe/` tree (mirroring `native/peer_capture/`).
pub fn probe_executable(exe_dir: &Path, native_dir: &Path) -> Option<PathBuf> {
    let beside = exe_dir.join(PROBE_EXECUTABLE);
    if beside.is_file() {
        return Some(beside);
    }
    let under_native = native_dir.join("probe").join(PROBE_EXECUTABLE);
    if under_native.is_file() {
        return Some(under_native);
    }
    None
}

/// Build the probe argv from the typed request. Values are forwarded
/// verbatim; the probe's parser owns validation (for example the capture
/// duration bounds), so its usage errors pass through as exit code 2.
pub fn probe_args(request: &ProbeRequest) -> Vec<String> {
    let mut args = vec![
        match request.mode {
            ProbeMode::System => "system",
            ProbeMode::Capture => "capture",
        }
        .to_owned(),
    ];
    if let Some(language) = &request.language {
        args.push("--language".into());
        args.push(language.clone());
    }
    if let Some(duration) = request.duration {
        args.push("--duration".into());
        args.push(duration.to_string());
    }
    if let Some(output) = &request.output {
        args.push("--output".into());
        args.push(output.to_string_lossy().into_owned());
    }
    args
}

/// Locate and run the probe for the current process. The child's exit code
/// is returned unchanged; a missing probe, a spawn failure, or a timeout is
/// an `Err` with a clear message.
pub fn run(request: &ProbeRequest, paths: &AppPaths) -> Result<ExitCode, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(Path::to_path_buf))
        .ok_or("the executable path is unavailable")?;
    run_at(request, &exe_dir, &paths.native_dir)
}

/// [`run`] with explicit search directories, so tests need no real layout.
pub fn run_at(
    request: &ProbeRequest,
    exe_dir: &Path,
    native_dir: &Path,
) -> Result<ExitCode, String> {
    let Some(program) = probe_executable(exe_dir, native_dir) else {
        return Err(format!(
            "the optional probe component is unavailable: {PROBE_EXECUTABLE} was not found beside the executable or under native/probe/ (build with --features probe or install the probe component)"
        ));
    };
    supervise(&program, &probe_args(request), request.timeout)
}

/// Run one child to completion with inherited stdout/stderr (no pipes, so no
/// pipe deadlock) and a hard time bound: on expiry the child is killed and
/// reaped. The exit code passes through unchanged.
fn supervise(program: &Path, args: &[String], timeout: Duration) -> Result<ExitCode, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("the probe could not be started: {error}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(exit_code_of(status)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(WAIT_POLL),
            Ok(None) => {
                kill_and_reap(&mut child);
                return Err(format!(
                    "the probe did not finish within {} seconds and was stopped",
                    timeout.as_secs()
                ));
            }
            Err(error) => {
                kill_and_reap(&mut child);
                return Err(format!("the probe status could not be queried: {error}"));
            }
        }
    }
}

/// Kill a child that may already have exited, then reap it; both calls are
/// best-effort.
fn kill_and_reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The probe's exit contract uses small codes (0-3); anything outside the
/// `u8` range (including signal-style negative codes) becomes a generic
/// failure.
fn exit_code_of(status: ExitStatus) -> ExitCode {
    match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::fs;

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-probe-client-{label}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    #[test]
    fn the_probe_is_found_beside_the_executable_or_under_native_probe() {
        let root = TestRoot::new("locate");
        let exe_dir = root.path().join("app");
        let native_dir = root.path().join("app").join("native");
        // Missing everywhere: no probe.
        assert_eq!(probe_executable(&exe_dir, &native_dir), None);
        // Under native/probe/ only.
        let under_native = native_dir.join("probe").join(PROBE_EXECUTABLE);
        touch(&under_native);
        assert_eq!(
            probe_executable(&exe_dir, &native_dir),
            Some(under_native.clone())
        );
        // Beside the executable wins over native/probe/.
        let beside = exe_dir.join(PROBE_EXECUTABLE);
        touch(&beside);
        assert_eq!(probe_executable(&exe_dir, &native_dir), Some(beside));
    }

    #[test]
    fn typed_options_become_probe_arguments_with_probe_defaults_omitted() {
        assert_eq!(probe_args(&ProbeRequest::default()), vec!["system"]);
        let request = ProbeRequest {
            mode: ProbeMode::Capture,
            language: Some("ko".into()),
            duration: Some(45),
            output: Some(PathBuf::from("out/report.json")),
            timeout: Duration::from_secs(60),
        };
        assert_eq!(
            probe_args(&request),
            vec![
                "capture",
                "--language",
                "ko",
                "--duration",
                "45",
                "--output",
                "out/report.json"
            ]
        );
        let system = ProbeRequest {
            output: Some(PathBuf::from("r.json")),
            ..ProbeRequest::default()
        };
        assert_eq!(probe_args(&system), vec!["system", "--output", "r.json"]);
    }

    #[test]
    fn a_missing_probe_is_a_clear_optional_component_error() {
        let root = TestRoot::new("missing");
        let error = run_at(
            &ProbeRequest::default(),
            &root.path().join("app"),
            &root.path().join("app").join("native"),
        )
        .unwrap_err();
        assert!(
            error.contains("optional probe component is unavailable"),
            "unexpected: {error}"
        );
        assert!(error.contains(PROBE_EXECUTABLE));
    }

    #[test]
    fn the_child_exit_code_passes_through() {
        // cmd.exe is always present on Windows; `exit N` sets the code.
        let code = supervise(
            Path::new("cmd.exe"),
            &["/c".into(), "exit".into(), "3".into()],
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(code, ExitCode::from(3));
        let code = supervise(
            Path::new("cmd.exe"),
            &["/c".into(), "exit".into(), "0".into()],
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn a_stuck_child_is_killed_and_reaped_within_the_bound() {
        // ping -n 30 runs for ~29 seconds; the one-second bound must stop it
        // long before that.
        let started = Instant::now();
        let error = supervise(
            Path::new("ping"),
            &["-n".into(), "30".into(), "127.0.0.1".into()],
            Duration::from_secs(1),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.contains("did not finish"), "unexpected: {error}");
        assert!(elapsed >= Duration::from_secs(1));
        assert!(elapsed < Duration::from_secs(20));
    }

    #[test]
    fn a_spawn_failure_is_a_clear_error() {
        let root = TestRoot::new("spawn");
        let missing = root.path().join("no-such-program.exe");
        let error = supervise(&missing, &[], Duration::from_secs(5)).unwrap_err();
        assert!(
            error.contains("could not be started"),
            "unexpected: {error}"
        );
    }
}
