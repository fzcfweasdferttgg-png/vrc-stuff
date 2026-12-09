//! Optional single-file diagnostics probe. Built only with the `probe`
//! Cargo feature (`required-features`); the normal `hex-vrc` build neither
//! builds this binary nor links the native helper crate. All logic lives in
//! [`hex_vrc::probe`]; helper subcommands (`list-processes`, `capture --pid
//! ...`) are dispatched to the native helper's public CLI entry point so the
//! child process is this same executable.

use std::process::ExitCode;

fn main() -> ExitCode {
    hex_vrc::probe::main_entry()
}
