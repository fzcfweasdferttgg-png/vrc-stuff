//! Public CLI entry point for the helper's two commands.
//!
//! The standalone `hex-vrc-peer-capture` binary is a thin wrapper over
//! [`run_cli`]. The optional `hex-vrc-probe` single-file build dispatches its
//! own `list-processes`/`capture` child invocations here, so the child
//! process is the same executable as the parent. Behavior, wire format, and
//! exit codes are identical in both hosts.

use std::io::{BufRead, BufWriter};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::cli::{self, Command};
use crate::messages::{ControlMessage, ProcessEntry};
use crate::protocol::EnvelopeWriter;
use crate::session::{CaptureError, SessionEnd, SessionError, TargetIdentity, run_capture_session};
use crate::{capture, processes};

const EXIT_OK: u8 = 0;
const EXIT_INTERNAL: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_UNSUPPORTED_OS: u8 = 3;
const EXIT_TARGET_NOT_FOUND: u8 = 4;
const EXIT_IDENTITY_MISMATCH: u8 = 5;
const EXIT_CAPTURE_FAILED: u8 = 6;

/// Run one helper invocation (`list-processes` or `capture ...`) and return
/// its exit code. All protocol output goes to stdout as envelopes; human
/// diagnostics go to stderr.
pub fn run_cli(args: &[String]) -> ExitCode {
    let command = match cli::parse(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("error: {message}\n\n{}", cli::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match command {
        Command::ListProcesses => run_list_processes(),
        Command::Capture { pid, create_time } => run_capture(pid, create_time),
    }
}

fn stdout_writer() -> EnvelopeWriter<BufWriter<std::io::Stdout>> {
    EnvelopeWriter::new(BufWriter::new(std::io::stdout()))
}

/// Best-effort terminal error message; the exit code carries the same fact
/// when stdout is already broken.
fn fail(
    writer: &mut EnvelopeWriter<BufWriter<std::io::Stdout>>,
    code: &str,
    message: impl std::fmt::Display,
    exit: u8,
) -> ExitCode {
    eprintln!("error[{code}]: {message}");
    let _ = writer.write_control(&ControlMessage::error(code, message.to_string()));
    ExitCode::from(exit)
}

fn write_hello(writer: &mut EnvelopeWriter<BufWriter<std::io::Stdout>>) -> Result<(), ExitCode> {
    if let Err(error) = writer.write_control(&ControlMessage::hello()) {
        eprintln!("error[internal]: cannot write to stdout: {error}");
        return Err(ExitCode::from(EXIT_INTERNAL));
    }
    Ok(())
}

fn run_list_processes() -> ExitCode {
    let mut writer = stdout_writer();
    if let Err(exit) = write_hello(&mut writer) {
        return exit;
    }
    match processes::snapshot_processes() {
        Ok(records) => {
            let processes = records.iter().map(ProcessEntry::from).collect();
            match writer.write_control(&ControlMessage::ProcessList { processes }) {
                Ok(()) => ExitCode::from(EXIT_OK),
                Err(error) => fail(&mut writer, "internal", error, EXIT_INTERNAL),
            }
        }
        Err(error) => fail(&mut writer, "process_snapshot_failed", error, EXIT_INTERNAL),
    }
}

fn run_capture(pid: u32, create_time: u64) -> ExitCode {
    let mut writer = stdout_writer();
    if let Err(exit) = write_hello(&mut writer) {
        return exit;
    }

    if let Err(error) = capture::ensure_process_loopback_supported() {
        return fail(&mut writer, error.code(), error, EXIT_UNSUPPORTED_OS);
    }

    let record = match processes::snapshot_processes() {
        Ok(records) => match records.into_iter().find(|record| record.pid == pid) {
            Some(record) => record,
            None => {
                return fail(
                    &mut writer,
                    "target_not_found",
                    format!("no live process with pid {pid}"),
                    EXIT_TARGET_NOT_FOUND,
                );
            }
        },
        Err(error) => return fail(&mut writer, "process_snapshot_failed", error, EXIT_INTERNAL),
    };
    if let Err(error) = processes::verify_create_time(create_time, record.create_time) {
        return fail(
            &mut writer,
            "identity_mismatch",
            error,
            EXIT_IDENTITY_MISMATCH,
        );
    }
    let target = TargetIdentity {
        pid: record.pid,
        create_time: record.create_time,
        image_name: Some(record.image_name),
        path: record.executable_path,
    };

    let stop = Arc::new(AtomicBool::new(false));
    spawn_stdin_watcher(Arc::clone(&stop));

    let mut backend = match capture::WasapiProcessCapture::activate(pid, create_time) {
        Ok(backend) => backend,
        Err(error) => {
            let exit = match error {
                CaptureError::UnsupportedOs { .. } => EXIT_UNSUPPORTED_OS,
                CaptureError::TargetWatch(_) => EXIT_TARGET_NOT_FOUND,
                CaptureError::IdentityMismatch { .. } => EXIT_IDENTITY_MISMATCH,
                _ => EXIT_CAPTURE_FAILED,
            };
            return fail(&mut writer, error.code(), error, exit);
        }
    };

    match run_capture_session(&mut writer, &target, &mut backend, &stop) {
        Ok(SessionEnd::TargetExited | SessionEnd::Stopped) => ExitCode::from(EXIT_OK),
        Err(SessionError::Backend(error)) => {
            fail(&mut writer, error.code(), error, EXIT_CAPTURE_FAILED)
        }
        Err(SessionError::Io(error)) => fail(&mut writer, "internal", error, EXIT_INTERNAL),
    }
}

/// Watch stdin for a `stop` line or EOF (parent closed the pipe) and raise the
/// stop flag. Unknown lines are ignored so the protocol can grow.
fn spawn_stdin_watcher(stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut locked = stdin.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match locked.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if line.trim() == "stop" {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        stop.store(true, Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn usage_errors_exit_with_the_usage_code_before_any_native_work() {
        // Every one of these fails argument parsing, so no process snapshot,
        // activation, or stdout protocol write can happen.
        assert_eq!(run_cli(&args(&[])), ExitCode::from(EXIT_USAGE));
        assert_eq!(run_cli(&args(&["bogus"])), ExitCode::from(EXIT_USAGE));
        assert_eq!(
            run_cli(&args(&["list-processes", "extra"])),
            ExitCode::from(EXIT_USAGE)
        );
        assert_eq!(run_cli(&args(&["capture"])), ExitCode::from(EXIT_USAGE));
        assert_eq!(
            run_cli(&args(&["capture", "--pid", "1"])),
            ExitCode::from(EXIT_USAGE)
        );
    }
}
