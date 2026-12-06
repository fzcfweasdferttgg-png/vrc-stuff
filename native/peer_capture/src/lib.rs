//! hex-vrc-peer-capture: standalone native helper for hex-vrc.
//!
//! Two jobs, nothing else:
//!
//! - `list-processes`: snapshot the process table with identity fields
//!   (`pid`, `parent`, `image_name`, `path`, `create_time`, `is_current_user`).
//! - `capture --pid <pid>`: capture one process tree through WASAPI
//!   process-specific loopback (Windows 10 build 20438+,
//!   `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`) and stream the PCM.
//!
//! The helper is dumb by design: no routing, no device fallback, no product
//! policy. It reports a process-specific handshake (`is_process_specific` is
//! always true or capture fails), self-describing audio frames, and one
//! terminal message (`target_exited`, `capture_stopped`, or `error`).
//!
//! All stdout output is length-prefixed envelopes ([`envelope`]) so JSON
//! control messages and binary PCM never interleave ambiguously. Human
//! diagnostics go to stderr only.
//!
//! Unlike the main hex-vrc crate, this crate permits `unsafe`: it is the
//! native boundary. Unsafe code is confined to [`capture`] and the Win32 part
//! of [`processes`]; the protocol, session, and identity logic are safe and
//! unit-tested without audio hardware.

pub mod cli;
pub mod envelope;
pub mod frame;
pub mod messages;
pub mod processes;
pub mod protocol;
pub mod session;

#[cfg(windows)]
pub mod capture;
