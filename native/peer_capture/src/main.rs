//! CLI entry point. Thin wrapper over the library's [`run_cli`] so the same
//! entry point can also be dispatched by the optional single-file
//! `hex-vrc-probe` build. All protocol output goes to stdout as envelopes;
//! human diagnostics go to stderr.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    hex_vrc_peer_capture::run_cli(&args)
}
