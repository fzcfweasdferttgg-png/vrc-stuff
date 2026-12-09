//! Optional single-file diagnostics probe (`hex-vrc-probe`), built only with
//! the `probe` Cargo feature. It produces one atomic machine-readable JSON
//! report on arbitrary Windows machines so a user can share structured
//! metrics without a debugger.
//!
//! Two commands:
//!
//! - `system` (the default) is lightweight local diagnostics: executable
//!   provenance, OS/compute information, Vulkan/device availability through
//!   the safe transcribe.cpp API, a process-table snapshot (which also
//!   exercises the single-file helper dispatch), SteamVR runtime component
//!   versions, and installed-model presence. No model downloads and no
//!   VRChat are required.
//! - `capture` is the explicit full peer smoke: exact catalog model
//!   verification/download (unless `--offline` or `--model`), then a bounded
//!   VRChat process capture through the peer pipeline, reporting capture
//!   format/counts/drops/discontinuities and ASR RTF with the intended
//!   transcript results.
//! - `capture --full` is the backend-matrix smoke: one bounded capture whose
//!   VAD-sealed utterance audio is reused (never re-captured) for one loaded
//!   ASR model per available inference backend — CPU plus every enumerated
//!   Vulkan GPU, selected by its exact persistent PCI device id when one
//!   exists. The single structured report carries per-backend utterance
//!   results, RTF, load/decode timings, and errors; a missing Vulkan driver
//!   degrades to a CPU-only matrix as data, never a failure by itself.
//!   `--translate` (full mode only) adds the explicit opt-in peer
//!   translation of the reference backend's results with the shared
//!   primary/backup provider policy; with no provider configured the
//!   translation stage is `skipped` and nothing touches the network. The
//!   overlay stays the same explicit `--overlay` opt-in as without `--full`.
//!
//! Single-file design: the probe links the native helper crate and answers
//! the helper's `list-processes` and `capture --pid ... --create-time ...`
//! subcommands itself by dispatching to [`hex_vrc_peer_capture::run_cli`], so
//! the child process the capture adapters spawn is the same `current_exe`.
//! The unsafe native boundary stays inside the native crate; this module is
//! safe Rust.
//!
//! Privacy contract: the report never contains usernames, account IDs,
//! serial numbers, secrets, registry data, or absolute paths (portable
//! references are relative to the `var` root), nothing is uploaded, and
//! transcripts are never written to diagnostic logs — the capture report is
//! the only place intended transcript results appear. Probe stdout carries
//! one concise status/path line; diagnostics go to the portable JSON log.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use transcribe_cpp::CancelToken;

use crate::artifact::verify_file;
use crate::durable;
use crate::locale::UiLanguage;
use crate::logging::Logging;
use crate::model_catalog::{
    ModelDefinition, ModelId, PreparationAction, SILERO_VAD_62, WHISPER_LARGE_V3_TURBO, prepare,
};
use crate::model_download::ModelProvider;
use crate::overlay::{OverlaySink, OverlaySinkConfig, OverlaySinkError};
use crate::overlay_process::{OverlayChildFactory, RealOverlayChildFactory};
use crate::paths::AppPaths;
use crate::peer_capture::{
    PeerCaptureAdapter, PeerCaptureHelperFactory, PeerCaptureStarted, PeerRunEnd,
    PeerSampleEncoding,
};
use crate::peer_native::{NativePeerFactory, NativeProcessSnapshotPort, detect_platform_support};
use crate::peer_pipeline::{PeerPipeline, PeerTranscript};
use crate::peer_resolver::{
    PeerResolver, ProcessSnapshot, ProcessSnapshotPort, executable_basename, is_vrchat_executable,
};
use crate::prompt::InputChannel;
use crate::resample::TARGET_SAMPLE_RATE;
use crate::self_pipeline::{SpeechTranscriber, UtteranceTranslation, default_vad_path};
use crate::settings::SettingsStore;
use crate::transcribe::{
    BackendSelection, DeviceSummary, GgufModel, TranscriptionReport, enumerate_devices,
};
use crate::translate::TranslationError;
use crate::translation_providers::{
    OptionalProviders, build_translation_stage, load_optional_translation_providers,
};
use crate::vad_runtime::{FrameEngine, VadGatingConfig, VadModel};

/// Schema identifier of the probe report.
pub const REPORT_SCHEMA: &str = "hex-vrc-probe-report-v1";

/// Default report file name inside the portable `var` root.
const DEFAULT_REPORT_NAME: &str = "probe-report.json";

/// Default ASR language for the capture smoke; overridable with `--language`.
const DEFAULT_LANGUAGE: &str = "en";

/// Default and maximum bounded capture duration for `capture`.
const DEFAULT_DURATION_SECONDS: u64 = 10;
const MAX_DURATION_SECONDS: u64 = 300;

/// Pause between nonblocking capture polls.
const PEER_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Longest diagnostic string placed in the report; truncation is marked.
const MAX_ERROR_CHARS: usize = 300;

/// Most pipeline error strings kept in the capture stage; further failures
/// are counted so a persistently failing stage cannot grow the JSON.
const MAX_PIPELINE_ERRORS: usize = 8;

/// SteamVR runtime components discovered by image name in the process table.
const STEAMVR_IMAGES: [&str; 3] = ["vrserver.exe", "vrcompositor.exe", "vrmonitor.exe"];

/// Most SteamVR component rows kept in the report.
const MAX_STEAMVR_COMPONENTS: usize = 8;

/// Overall report status.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportStatus {
    Ok,
    Error,
}

/// Per-stage status. `skipped` marks an optional stage that was not run
/// because a prerequisite failed; absence (for example SteamVR not running)
/// is data inside an `ok` stage, never an error.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StageStatus {
    Ok,
    Error,
    Skipped,
}

/// One timed stage of the report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stage {
    pub name: &'static str,
    pub status: StageStatus,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl Stage {
    fn ok(name: &'static str, duration: Duration, data: Value) -> Self {
        Self {
            name,
            status: StageStatus::Ok,
            duration_ms: millis(duration),
            error: None,
            data: Some(data),
        }
    }

    fn failed(name: &'static str, duration: Duration, error: &str, data: Option<Value>) -> Self {
        Self {
            name,
            status: StageStatus::Error,
            duration_ms: millis(duration),
            error: Some(sanitize_error(error)),
            data,
        }
    }

    fn skipped(name: &'static str, reason: &str) -> Self {
        Self {
            name,
            status: StageStatus::Skipped,
            duration_ms: 0,
            error: Some(sanitize_error(reason)),
            data: None,
        }
    }
}

/// The atomic machine-readable probe report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReport {
    pub schema: &'static str,
    pub status: ReportStatus,
    pub command: &'static str,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub stages: Vec<Stage>,
    /// Portable log references relative to the `var` root.
    pub logs: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Accumulates timed stages and computes the overall status.
pub struct ReportBuilder {
    command: &'static str,
    started_at: jiff::Timestamp,
    started: Instant,
    stages: Vec<Stage>,
}

impl ReportBuilder {
    pub fn new(command: &'static str) -> Self {
        Self {
            command,
            started_at: jiff::Timestamp::now(),
            started: Instant::now(),
            stages: Vec::new(),
        }
    }

    pub fn push(&mut self, stage: Stage) {
        self.stages.push(stage);
    }

    pub fn build(self, logs: Value) -> ProbeReport {
        let failures: Vec<&str> = self
            .stages
            .iter()
            .filter(|stage| stage.status == StageStatus::Error)
            .filter_map(|stage| stage.error.as_deref())
            .collect();
        let status = if failures.is_empty() {
            ReportStatus::Ok
        } else {
            ReportStatus::Error
        };
        let error = if failures.is_empty() {
            None
        } else {
            Some(sanitize_error(&failures.join("; ")))
        };
        ProbeReport {
            schema: REPORT_SCHEMA,
            status,
            command: self.command,
            started_at: self.started_at.to_string(),
            finished_at: jiff::Timestamp::now().to_string(),
            duration_ms: millis(self.started.elapsed()),
            stages: self.stages,
            logs,
            error,
        }
    }
}

/// A parsed probe invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeCommand {
    Help,
    Version,
    System { output: Option<PathBuf> },
    Capture(CaptureOptions),
}

/// Options of the explicit peer capture smoke.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureOptions {
    pub language: String,
    pub duration: Duration,
    pub output: Option<PathBuf>,
    pub backend: BackendSelection,
    /// Verify installed models only; never download.
    pub offline: bool,
    /// Custom ASR GGUF path; skips ASR catalog preparation.
    pub model: Option<PathBuf>,
    /// Run the backend matrix (CPU plus every available Vulkan GPU) over one
    /// shared capture instead of the single `--backend` pipeline.
    pub full: bool,
    /// Opt into peer translation of the full mode's reference backend
    /// results; valid only with `--full`.
    pub translate: bool,
    /// Start the packaged OpenVR overlay child and show the captured peer
    /// transcripts; off by default and never spawned without the flag.
    pub overlay: bool,
}

/// What one probe invocation dispatches to.
#[derive(Clone, Debug, PartialEq)]
pub enum Dispatch {
    /// A probe command (`system`/`capture`/help/version).
    Probe(ProbeCommand),
    /// A native helper subcommand (`list-processes`, or `capture` with
    /// `--pid`): forward the original arguments to the native CLI entry
    /// point so the child process is this same executable.
    Helper,
}

/// Route one invocation. The helper's `capture` is distinguished from the
/// probe's `capture` command by its mandatory `--pid`; the two argument
/// shapes never overlap.
pub fn dispatch(args: &[String]) -> Result<Dispatch, String> {
    match args.first().map(String::as_str) {
        Some("list-processes") => Ok(Dispatch::Helper),
        Some("capture") if args.iter().any(|argument| argument == "--pid") => Ok(Dispatch::Helper),
        _ => parse_command(args).map(Dispatch::Probe),
    }
}

/// Parse a probe command (never a helper subcommand).
pub fn parse_command(args: &[String]) -> Result<ProbeCommand, String> {
    match args.first().map(String::as_str) {
        None => Ok(ProbeCommand::System { output: None }),
        Some("--help" | "-h") if args.len() == 1 => Ok(ProbeCommand::Help),
        Some("--version") if args.len() == 1 => Ok(ProbeCommand::Version),
        Some("system") => parse_system(&args[1..]),
        Some("capture") => parse_capture(&args[1..]),
        Some(other) => Err(format!("unknown command: {other}")),
    }
}

fn parse_system(args: &[String]) -> Result<ProbeCommand, String> {
    let mut output = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--output" => {
                output = Some(PathBuf::from(required_value(args, index, "--output")?));
                index += 2;
            }
            value => return Err(format!("unknown option for system: {value}")),
        }
    }
    Ok(ProbeCommand::System { output })
}

fn parse_capture(args: &[String]) -> Result<ProbeCommand, String> {
    let mut options = CaptureOptions {
        language: DEFAULT_LANGUAGE.into(),
        duration: Duration::from_secs(DEFAULT_DURATION_SECONDS),
        output: None,
        backend: BackendSelection::Cpu,
        offline: false,
        model: None,
        full: false,
        translate: false,
        overlay: false,
    };
    let mut backend = "cpu";
    let mut device = None;
    let mut backend_selected = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--language" => {
                options.language = required_value(args, index, "--language")?.to_owned();
                index += 2;
            }
            "--duration" => {
                options.duration = parse_duration(required_value(args, index, "--duration")?)?;
                index += 2;
            }
            "--output" => {
                options.output = Some(PathBuf::from(required_value(args, index, "--output")?));
                index += 2;
            }
            "--backend" => {
                backend = required_value(args, index, "--backend")?;
                backend_selected = true;
                index += 2;
            }
            "--device" => {
                device = Some(required_value(args, index, "--device")?.to_owned());
                backend_selected = true;
                index += 2;
            }
            "--model" => {
                options.model = Some(PathBuf::from(required_value(args, index, "--model")?));
                index += 2;
            }
            "--offline" => {
                options.offline = true;
                index += 1;
            }
            "--full" => {
                options.full = true;
                index += 1;
            }
            "--translate" => {
                options.translate = true;
                index += 1;
            }
            "--overlay" => {
                options.overlay = true;
                index += 1;
            }
            value => return Err(format!("unknown option for capture: {value}")),
        }
    }
    // The full matrix always covers CPU and every available Vulkan device,
    // so a single-backend selection contradicts it; translation is the full
    // report's opt-in and never attaches to the default capture.
    if options.full && backend_selected {
        return Err(
            "--full covers every available backend; --backend/--device cannot be combined with it"
                .into(),
        );
    }
    if options.translate && !options.full {
        return Err("--translate requires --full".into());
    }
    options.backend = parse_backend(backend, device)?;
    Ok(ProbeCommand::Capture(options))
}

fn required_value<'a>(args: &'a [String], index: usize, option: &str) -> Result<&'a str, String> {
    args.get(index + 1)
        .map(String::as_str)
        .ok_or_else(|| format!("{option} requires a value"))
}

/// The bounded capture duration: whole seconds within
/// `1..=MAX_DURATION_SECONDS`, mirroring `peer-transcribe`.
fn parse_duration(value: &str) -> Result<Duration, String> {
    let seconds: u64 = value
        .parse()
        .map_err(|_| format!("--duration is not a whole number of seconds: {value}"))?;
    if !(1..=MAX_DURATION_SECONDS).contains(&seconds) {
        return Err(format!(
            "--duration must be between 1 and {MAX_DURATION_SECONDS} seconds"
        ));
    }
    Ok(Duration::from_secs(seconds))
}

/// The shared `--backend`/`--device` contract: CPU is the baseline, Vulkan
/// takes an optional persistent PCI device id, and a device without Vulkan
/// is a usage error rather than a silent CPU fallback.
fn parse_backend(backend: &str, device: Option<String>) -> Result<BackendSelection, String> {
    match backend {
        "cpu" if device.is_none() => Ok(BackendSelection::Cpu),
        "cpu" => Err("--device requires --backend vulkan".into()),
        "vulkan" => Ok(BackendSelection::Vulkan { device_id: device }),
        _ => Err("backend must be cpu or vulkan".into()),
    }
}

/// Binary entry point: dispatch helper subcommands to the native CLI and
/// probe commands to [`run`].
pub fn main_entry() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(Dispatch::Helper) => run_helper(&args),
        Ok(Dispatch::Probe(command)) => run(command),
        Err(message) => {
            eprintln!("{message}\n");
            print_usage();
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
fn run_helper(args: &[String]) -> ExitCode {
    hex_vrc_peer_capture::run_cli(args)
}

#[cfg(not(windows))]
fn run_helper(_args: &[String]) -> ExitCode {
    eprintln!("hex-vrc-probe: the native capture helper requires Windows");
    ExitCode::from(3)
}

fn run(command: ProbeCommand) -> ExitCode {
    match command {
        ProbeCommand::Help => {
            print_usage();
            ExitCode::SUCCESS
        }
        ProbeCommand::Version => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ProbeCommand::System { output } => run_report("system", output, |paths, builder| {
            collect_common_stages(builder);
            builder.push(models_presence_stage(paths));
        }),
        ProbeCommand::Capture(options) => {
            let output = options.output.clone();
            run_report("capture", output, move |paths, builder| {
                collect_common_stages(builder);
                run_capture_command(paths, &options, builder);
            })
        }
    }
}

/// Shared report lifecycle: portable paths, best-effort portable logging,
/// stage collection, atomic write, and the concise stdout status line.
/// Early failures still produce a report whenever a path to write it exists.
fn run_report(
    command: &'static str,
    output: Option<PathBuf>,
    collect: impl FnOnce(&AppPaths, &mut ReportBuilder),
) -> ExitCode {
    let (paths, paths_error) = match AppPaths::discover() {
        Ok(paths) => (paths, None),
        Err(error) => {
            let fallback = std::env::var_os("HEX_VRC_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("var"));
            (
                AppPaths::under_root(fallback),
                Some(format!(
                    "the portable paths could not be discovered: {error}"
                )),
            )
        }
    };
    let _logging = ProbeLogging::start(&paths);
    let output = match output {
        Some(output) => match validate_output_path(&output, &paths) {
            Ok(output) => output,
            Err(error) => {
                eprintln!("hex-vrc-probe: {error}");
                return ExitCode::from(2);
            }
        },
        None => paths.portable_root.join(DEFAULT_REPORT_NAME),
    };
    let mut builder = ReportBuilder::new(command);
    if let Some(error) = paths_error {
        builder.push(Stage::failed("paths", Duration::ZERO, &error, None));
    }
    collect(&paths, &mut builder);
    let report = builder.build(log_refs(&paths));
    let succeeded = report.status == ReportStatus::Ok;
    match write_report(&output, &report) {
        Ok(()) => {
            println!(
                "hex-vrc-probe: {}; report: {}",
                if succeeded { "ok" } else { "error" },
                display_path(&output)
            );
            if succeeded {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!(
                "hex-vrc-probe: the report could not be written to {}: {error}",
                display_path(&output)
            );
            ExitCode::FAILURE
        }
    }
}

/// Serialize and atomically replace the report file (staging sibling plus
/// rename, so a crash never leaves a partial report).
pub fn write_report(path: &Path, report: &ProbeReport) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(report).map_err(std::io::Error::other)?;
    durable::atomic_write(path, &bytes)
}

/// Validate a user-supplied `--output` path and return the canonical path the
/// report is actually written to. The report is JSON, so the path must name a
/// `.json` file that is not a directory, not a symlink, and not one of the
/// portable files the probe must never clobber (settings, secrets, or the
/// running executable).
///
/// The overwrite comparison is done on canonical filesystem identities: the
/// output parent is created as needed and canonicalized (resolving `..`,
/// symlinks, and junctions), the final file name is joined onto it, and that
/// identity is compared with the equally canonicalized protected files. A
/// lexical comparison alone could be bypassed by `--output
/// var/logs/../data_user/settings.json` or by a junction parent, while the
/// write would still land on the protected file. Returning the canonical path
/// guarantees the identity that was checked is the identity that is written,
/// so a parent trick cannot reappear between validation and the write.
pub fn validate_output_path(path: &Path, paths: &AppPaths) -> Result<PathBuf, String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if !extension.eq_ignore_ascii_case("json") {
        return Err(format!(
            "the report path must name a .json file: {}",
            path.display()
        ));
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "the report path must not be a symlink: {}",
                path.display()
            ));
        }
        if metadata.is_dir() {
            return Err(format!(
                "the report path is a directory: {}",
                path.display()
            ));
        }
    }
    let absolute = absolutize(path)?;
    let canonical = canonical_output(&absolute)?;
    for (label, forbidden) in [
        ("the settings file", &paths.settings_file),
        ("the secrets file", &paths.secrets_file),
    ] {
        if same_path(&canonical, &canonical_identity(forbidden)) {
            return Err(format!(
                "the report path must not overwrite {label}: {}",
                path.display()
            ));
        }
    }
    if let Ok(executable) = std::env::current_exe()
        && same_path(&canonical, &canonical_identity(&executable))
    {
        return Err(format!(
            "the report path must not overwrite the running executable: {}",
            path.display()
        ));
    }
    Ok(canonical)
}

/// The canonical write path for the report: create the parent directory as
/// needed, canonicalize it through the filesystem (which resolves `..`,
/// symlinks, and junctions and yields the Windows verbatim form), and join the
/// final file name. The final component itself is never canonicalized, so a
/// not-yet-existing report file is fine and the symlink refusal above keeps
/// its meaning.
fn canonical_output(absolute: &Path) -> Result<PathBuf, String> {
    let file_name = absolute
        .file_name()
        .ok_or_else(|| format!("the report path must name a file: {}", absolute.display()))?;
    let parent = absolute
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "the report directory {} could not be created: {error}",
            parent.display()
        )
    })?;
    let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
        format!(
            "the report directory {} could not be resolved: {error}",
            parent.display()
        )
    })?;
    Ok(canonical_parent.join(file_name))
}

/// The canonical identity of a path that may not exist yet: canonicalize the
/// deepest existing ancestor through the filesystem and join the remaining
/// components onto it. Protected files may be absent on a fresh installation,
/// but their identity must still compare equal to a canonical output path
/// that names them. If any step fails the absolute form is returned, which
/// degrades to the previous lexical comparison instead of failing validation.
fn canonical_identity(path: &Path) -> PathBuf {
    let Ok(absolute) = absolutize(path) else {
        return path.to_path_buf();
    };
    let mut ancestor = absolute.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut canonical) => {
                for component in tail.iter().rev() {
                    canonical.push(component);
                }
                return canonical;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // `file_name` is `None` for a root or a `..` component; the
                // protected paths never contain one, so compare the absolute
                // form rather than guessing.
                let Some(name) = ancestor.file_name().map(|name| name.to_os_string()) else {
                    return absolute;
                };
                tail.push(name);
                if !ancestor.pop() {
                    return absolute;
                }
            }
            Err(_) => return absolute,
        }
    }
}

/// Human-facing rendering of a path that may be canonical: strip the Windows
/// verbatim prefix that `fs::canonicalize` adds, purely for display. The
/// filesystem always sees the canonical form.
fn display_path(path: &Path) -> String {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    if let Some(Component::Prefix(prefix)) = components.next() {
        let rest = components.as_path();
        match prefix.kind() {
            Prefix::VerbatimDisk(letter) => {
                return format!("{}:{}", char::from(letter), rest.display());
            }
            Prefix::VerbatimUNC(server, share) => {
                return format!(
                    "\\\\{}\\{}{}",
                    server.to_string_lossy(),
                    share.to_string_lossy(),
                    rest.display()
                );
            }
            Prefix::Verbatim(_) => return rest.display().to_string(),
            _ => {}
        }
    }
    path.display().to_string()
}

fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("the current directory is unavailable: {error}"))?;
    Ok(cwd.join(path))
}

/// Case-insensitive path comparison on Windows, exact elsewhere; separators
/// are normalized so `a/b` and `a\b` compare equal on Windows.
fn same_path(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        // Canonicalize may yield a Windows verbatim path while a fallback
        // retains its plain absolute form. Compare both in one normalized
        // representation so the fallback cannot silently disable the guard.
        let text = display_path(path).replace('/', "\\");
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normalize(left) == normalize(right)
}

/// A portable path reference relative to the `var` root, with forward
/// slashes. Paths outside the root degrade to their file name so the report
/// never leaks an absolute path.
pub fn relative_ref(path: &Path, root: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => {
            relative.to_string_lossy().replace('\\', "/")
        }
        _ => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into()),
    }
}

fn log_refs(paths: &AppPaths) -> Value {
    json!({
        "directory": relative_ref(&paths.logs_dir, &paths.portable_root),
        "process": relative_ref(&paths.logs_dir.join("process.log"), &paths.portable_root),
    })
}

/// Bound one diagnostic string; truncation is marked so a shortened message
/// is never mistaken for the complete one.
fn sanitize_error(message: &str) -> String {
    let mut chars = message.chars();
    let bounded: String = chars.by_ref().take(MAX_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{bounded}…")
    } else {
        bounded
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Best-effort portable logging for the probe: the existing bounded JSON
/// logger writing under `var/logs` at the persisted `logging.mode`. A
/// failure is a stderr warning and never prevents a run. The guard flushes
/// and shuts the logger down on drop.
struct ProbeLogging {
    logging: Option<Logging>,
}

impl ProbeLogging {
    fn start(paths: &AppPaths) -> Self {
        let mode = SettingsStore::load(&paths.settings_file)
            .settings()
            .logging
            .mode;
        match Logging::init(&paths.logs_dir, mode) {
            Ok(logging) => Self {
                logging: Some(logging),
            },
            Err(error) => {
                eprintln!("hex-vrc-probe: logging could not be initialized: {error}");
                Self { logging: None }
            }
        }
    }
}

impl Drop for ProbeLogging {
    fn drop(&mut self) {
        if let Some(logging) = &self.logging {
            logging.flush();
            logging.shutdown();
        }
    }
}

/// The stages shared by both commands: provenance, OS/compute, Vulkan, the
/// process table (via the single-file helper dispatch), and SteamVR runtime
/// components.
fn collect_common_stages(builder: &mut ReportBuilder) {
    builder.push(provenance_stage());
    builder.push(os_stage());
    builder.push(vulkan_stage());
    match std::env::current_exe() {
        Ok(helper) => {
            let (snapshot, stage) = collect_snapshot(&helper);
            builder.push(stage);
            builder.push(steamvr_stage(&snapshot));
        }
        Err(error) => {
            builder.push(Stage::failed(
                "processes",
                Duration::ZERO,
                &format!("the executable path is unavailable: {error}"),
                None,
            ));
            builder.push(Stage::skipped(
                "steamvr",
                "the process table was unavailable",
            ));
        }
    }
}

/// Executable provenance: version, file name, and the SHA-256 of the running
/// binary. Only the file name is reported, never the absolute path.
fn provenance_stage() -> Stage {
    let started = Instant::now();
    let result = (|| -> Result<Value, String> {
        let executable = std::env::current_exe()
            .map_err(|error| format!("the executable path is unavailable: {error}"))?;
        let hash = hash_file(&executable)
            .map_err(|error| format!("the executable could not be hashed: {error}"))?;
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "exeName": executable
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            "exeSha256": hash,
            "arch": std::env::consts::ARCH,
            "os": std::env::consts::OS,
        }))
    })();
    match result {
        Ok(data) => Stage::ok("provenance", started.elapsed(), data),
        Err(error) => Stage::failed("provenance", started.elapsed(), &error, None),
    }
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// OS, architecture, and basic compute information: Windows build, logical
/// cores, physical memory, and whether this build supports process loopback.
fn os_stage() -> Stage {
    let started = Instant::now();
    let mut data = json!({
        "name": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "logicalCores": std::thread::available_parallelism()
            .map(|cores| cores.get())
            .unwrap_or(0),
    });
    #[cfg(windows)]
    {
        let version = windows_version::OsVersion::current();
        data["version"] = json!(format!(
            "{}.{}.{}",
            version.major, version.minor, version.build
        ));
        data["build"] = json!(version.build);
        data["processLoopbackSupported"] = json!(
            crate::peer_resolver::evaluate_platform("windows", Some(version.build)).is_supported()
        );
    }
    if let Some(memory) = hex_vrc_peer_capture::host::physical_memory() {
        data["memoryTotalBytes"] = json!(memory.total_bytes);
        data["memoryAvailableBytes"] = json!(memory.available_bytes);
    }
    Stage::ok("os", started.elapsed(), data)
}

/// Vulkan/device availability through the safe transcribe.cpp enumeration.
/// A machine without a Vulkan driver is `available: false`, not an error.
fn vulkan_stage() -> Stage {
    let started = Instant::now();
    match enumerate_devices() {
        Ok(devices) => {
            let vulkan_devices = devices
                .iter()
                .filter(|device| device.kind.eq_ignore_ascii_case("vulkan"))
                .count();
            Stage::ok(
                "vulkan",
                started.elapsed(),
                json!({
                    "available": vulkan_devices > 0,
                    "vulkanDevices": vulkan_devices,
                    "devices": devices,
                }),
            )
        }
        Err(error) => Stage::failed("vulkan", started.elapsed(), &error, None),
    }
}

/// One process-table snapshot through the single-file helper dispatch
/// (`current_exe list-processes`), shared by the processes and SteamVR
/// stages.
fn collect_snapshot(helper: &Path) -> (Result<Vec<ProcessSnapshot>, String>, Stage) {
    let started = Instant::now();
    let mut port = NativeProcessSnapshotPort::new(helper.to_path_buf());
    let result = port.snapshots().map_err(|error| error.to_string());
    let stage = match &result {
        Ok(rows) => {
            let vrchat = vrchat_process_count(rows);
            Stage::ok(
                "processes",
                started.elapsed(),
                json!({
                    "total": rows.len(),
                    "vrchat": {"running": vrchat > 0, "processes": vrchat},
                }),
            )
        }
        Err(error) => Stage::failed("processes", started.elapsed(), error, None),
    };
    (result, stage)
}

/// Count current-user VRChat processes in one snapshot table.
fn vrchat_process_count(rows: &[ProcessSnapshot]) -> usize {
    rows.iter()
        .filter(|row| {
            row.is_current_user
                && row
                    .executable_path
                    .as_deref()
                    .is_some_and(is_vrchat_executable)
        })
        .count()
}

/// SteamVR runtime component versions, discovered from running
/// vrserver-related process paths in the snapshot and queried through the
/// safe native file-version API. Not running or not queryable is a non-error
/// absence; no registry is read and no install path is reported.
fn steamvr_stage(snapshot: &Result<Vec<ProcessSnapshot>, String>) -> Stage {
    let started = Instant::now();
    let Ok(rows) = snapshot else {
        return Stage::skipped("steamvr", "the process table was unavailable");
    };
    let components = steamvr_components(rows);
    Stage::ok(
        "steamvr",
        started.elapsed(),
        json!({
            "running": !components.is_empty(),
            "components": components,
        }),
    )
}

/// The vrserver-related rows of one snapshot, bounded and with best-effort
/// file versions. Paths are used only for the version query and never
/// reported.
fn steamvr_components(rows: &[ProcessSnapshot]) -> Vec<Value> {
    rows.iter()
        .filter_map(|row| {
            let path = row.executable_path.as_deref()?;
            let image = executable_basename(path)?;
            if !STEAMVR_IMAGES
                .iter()
                .any(|candidate| image.eq_ignore_ascii_case(candidate))
            {
                return None;
            }
            Some((image, path, row.pid))
        })
        .take(MAX_STEAMVR_COMPONENTS)
        .map(|(image, path, pid)| {
            json!({
                "image": image,
                "pid": pid,
                "version": hex_vrc_peer_capture::host::file_version(Path::new(path)),
            })
        })
        .collect()
}

/// Installed-model presence for `system`: existence and exact catalog byte
/// count only, never a download and never a full hash (the capture command's
/// preparation stage does the exact verification).
fn models_presence_stage(paths: &AppPaths) -> Stage {
    let started = Instant::now();
    let models: Vec<Value> = [&WHISPER_LARGE_V3_TURBO, &SILERO_VAD_62]
        .into_iter()
        .map(|definition| {
            let path = definition.installed_path(&paths.models_dir);
            let metadata = std::fs::metadata(&path).ok();
            json!({
                "id": model_id_str(definition.id),
                "role": definition.role_directory,
                "installed": metadata.is_some(),
                "sizeMatches": metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.len() == definition.bytes),
                "path": relative_ref(&path, &paths.portable_root),
            })
        })
        .collect();
    Stage::ok("models", started.elapsed(), json!({"models": models}))
}

fn model_id_str(id: ModelId) -> &'static str {
    match id {
        ModelId::WhisperLargeV3Turbo => "whisper-large-v3-turbo",
        ModelId::SileroVad62 => "silero-vad-v6.2",
    }
}

/// The `capture` command: exact catalog model preparation (verify, or
/// download unless `--offline`; a `--model` path skips ASR preparation),
/// then the bounded peer capture smoke. A preparation failure skips capture
/// rather than capturing audio that cannot be transcribed.
///
/// `--overlay` is the explicit opt-in that starts the packaged OpenVR overlay
/// child from the portable `overlay/` directory after capture, publishes each
/// final peer transcript, and stops the child before the report is written.
/// Overlay failures are a sanitized stage error beside the capture metrics,
/// never a crash and never a lost report.
fn run_capture_command(paths: &AppPaths, options: &CaptureOptions, builder: &mut ReportBuilder) {
    let (models_stage, vad_path, asr_path) = prepare_models(paths, options);
    let models_ok = models_stage.status == StageStatus::Ok;
    builder.push(models_stage);
    let Some(asr_path) = asr_path else {
        builder.push(Stage::skipped("capture", "model preparation failed"));
        push_full_skips(builder, options, "model preparation failed");
        push_overlay_skip(builder, options, "model preparation failed");
        return;
    };
    if !models_ok {
        builder.push(Stage::skipped("capture", "model preparation failed"));
        push_full_skips(builder, options, "model preparation failed");
        push_overlay_skip(builder, options, "model preparation failed");
        return;
    }
    if options.full {
        run_full_capture(paths, options, &vad_path, &asr_path, builder);
        return;
    }
    let started = Instant::now();
    let outcome = (|| -> Result<CaptureOutcome, String> {
        // Load the pipeline before capture starts: audio is never captured
        // for a model that cannot transcribe it. The probe never attaches a
        // translation stage, so no recognized text leaves the machine.
        let mut pipeline = crate::peer_pipeline::load(
            &vad_path,
            &asr_path,
            options.backend.clone(),
            options.language.clone(),
            None,
        )?;
        let helper = std::env::current_exe()
            .map_err(|error| format!("the executable path is unavailable: {error}"))?;
        let resolver = PeerResolver::new(
            NativeProcessSnapshotPort::new(helper.clone()),
            detect_platform_support(),
        );
        let mut adapter = PeerCaptureAdapter::new(resolver, NativePeerFactory::new(helper));
        Ok(run_capture_stage(
            &mut adapter,
            &mut pipeline,
            options.duration,
        ))
    })();
    match outcome {
        Ok(outcome) => {
            // Capture timing ends when capture itself ends; overlay startup,
            // publication, and shutdown are reported by their own stage.
            let capture_elapsed = started.elapsed();
            // The overlay maps the completed transcripts after the final
            // ASR, then stops before the report is written. It runs whenever
            // the capture stage ran, so a missing packaged child or a
            // no-SteamVR host surfaces as a sanitized stage error.
            let overlay_stage = if options.overlay {
                Some(run_overlay_stage(
                    RealOverlayChildFactory::packaged(&paths.overlay_dir),
                    overlay_config(paths),
                    &outcome.transcripts,
                    &options.language,
                ))
            } else {
                None
            };
            builder.push(capture_stage(outcome, options.duration, capture_elapsed));
            if let Some(stage) = overlay_stage {
                builder.push(stage);
            }
        }
        Err(error) => {
            let error = scrub_model_paths(&error, &vad_path, &asr_path, &paths.portable_root);
            builder.push(Stage::failed("capture", started.elapsed(), &error, None));
            push_overlay_skip(builder, options, "the capture pipeline could not be loaded");
        }
    }
}

/// In full mode the structured report always carries the backends and
/// translation stages, so a failed prerequisite skips them rather than
/// dropping them from the report. Outside full mode nothing is added.
fn push_full_skips(builder: &mut ReportBuilder, options: &CaptureOptions, reason: &str) {
    if options.full {
        builder.push(Stage::skipped("backends", reason));
        builder.push(Stage::skipped("translation", reason));
    }
}

/// The `capture --full` backend matrix: one bounded capture whose VAD-sealed
/// utterance audio is collected once (never re-captured and never
/// duplicated), then one loaded model per available inference backend
/// transcribing the identical utterances, then the optional peer translation
/// of the reference backend's results. The report gains a `backends` stage
/// (per-backend results, RTF, load/decode timings, errors) and a
/// `translation` stage beside the usual capture metrics; a missing Vulkan
/// driver simply yields a CPU-only matrix as data.
fn run_full_capture(
    paths: &AppPaths,
    options: &CaptureOptions,
    vad_path: &Path,
    asr_path: &Path,
    builder: &mut ReportBuilder,
) {
    let started = Instant::now();
    let collected = Rc::new(RefCell::new(Vec::new()));
    let outcome = (|| -> Result<CaptureOutcome, String> {
        // Load the collecting pipeline before capture starts, exactly like
        // the default path loads its ASR pipeline first. The collector
        // performs no ASR: the shared VAD gating seals the utterances whose
        // audio every backend then transcribes, so capture happens once.
        let vad = VadModel::load_verified(vad_path)?;
        let gating = vad.open_gating(VadGatingConfig::peer_capture())?;
        let mut pipeline = PeerPipeline::new(
            gating,
            CollectingTranscriber::new(Rc::clone(&collected)),
            options.language.clone(),
        );
        let helper = std::env::current_exe()
            .map_err(|error| format!("the executable path is unavailable: {error}"))?;
        let resolver = PeerResolver::new(
            NativeProcessSnapshotPort::new(helper.clone()),
            detect_platform_support(),
        );
        let mut adapter = PeerCaptureAdapter::new(resolver, NativePeerFactory::new(helper));
        Ok(run_capture_stage(
            &mut adapter,
            &mut pipeline,
            options.duration,
        ))
    })();
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let error = scrub_model_paths(&error, vad_path, asr_path, &paths.portable_root);
            builder.push(Stage::failed("capture", started.elapsed(), &error, None));
            push_full_skips(builder, options, "the capture pipeline could not be loaded");
            push_overlay_skip(builder, options, "the capture pipeline could not be loaded");
            return;
        }
    };
    // Capture timing ends when capture itself ends; the matrix, translation,
    // and overlay are reported by their own stages.
    let capture_elapsed = started.elapsed();
    let utterances = collect_utterances(&outcome, &collected);
    // The matrix runs even when capture itself reported errors: whatever
    // audio was sealed is still comparable across backends, and the capture
    // stage carries the failure.
    let matrix_started = Instant::now();
    let (matrix, vulkan_diagnostics) = backend_matrix(enumerate_devices());
    let results = run_backend_matrix(&matrix, &utterances, &options.language, |selection| {
        GgufModel::load(asr_path, selection.clone())
            .map_err(|error| scrub_model_paths(&error, vad_path, asr_path, &paths.portable_root))
    });
    // The reference for translation and the overlay is the first usable
    // backend — the CPU baseline whenever it produced results.
    let reference = results
        .iter()
        .position(|run| run.status != BackendRunStatus::Error)
        .map(|index| &results[index]);
    let (translation_stage, translations) = full_translation_stage(paths, options, reference);
    let overlay_transcripts = options
        .overlay
        .then(|| reference_transcripts(reference, &translations));
    builder.push(full_capture_stage(
        &outcome,
        options.duration,
        capture_elapsed,
        &utterances,
    ));
    builder.push(backends_stage(
        results,
        vulkan_diagnostics,
        matrix_started.elapsed(),
    ));
    builder.push(translation_stage);
    if let Some(transcripts) = overlay_transcripts {
        builder.push(run_overlay_stage(
            RealOverlayChildFactory::packaged(&paths.overlay_dir),
            overlay_config(paths),
            &transcripts,
            &options.language,
        ));
    }
}

/// One VAD-sealed utterance's audio, reused by every backend in the matrix.
struct CollectedUtterance {
    id: u64,
    epoch: u64,
    samples: Vec<f32>,
}

/// Zip the sealed stub transcripts (ids and capture epochs) with the
/// collected utterance audio. The collecting transcriber never fails, so
/// every sealed utterance has exactly one audio entry in the same order; the
/// audio is taken out of the shared cell, not copied.
fn collect_utterances(
    outcome: &CaptureOutcome,
    collected: &Rc<RefCell<Vec<Vec<f32>>>>,
) -> Vec<CollectedUtterance> {
    let audio = std::mem::take(&mut *collected.borrow_mut());
    debug_assert_eq!(outcome.transcripts.len(), audio.len());
    outcome
        .transcripts
        .iter()
        .zip(audio)
        .map(|(transcript, samples)| CollectedUtterance {
            id: transcript.utterance_id,
            epoch: transcript.capture_epoch,
            samples,
        })
        .collect()
}

/// A transcriber that performs no ASR: it records each sealed utterance's
/// audio so the full-mode matrix can transcribe the identical utterances
/// once per backend. The stub report keeps the pipeline's assembly and
/// epoch rules intact; its empty text is never reported.
struct CollectingTranscriber {
    sink: Rc<RefCell<Vec<Vec<f32>>>>,
}

impl CollectingTranscriber {
    fn new(sink: Rc<RefCell<Vec<Vec<f32>>>>) -> Self {
        Self { sink }
    }
}

impl SpeechTranscriber for CollectingTranscriber {
    fn transcribe(
        &mut self,
        samples: &[f32],
        _language: &str,
        _cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String> {
        self.sink.borrow_mut().push(samples.to_vec());
        Ok(TranscriptionReport {
            text: String::new(),
            detected_language: None,
            audio_seconds: samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE),
            decode_seconds: 0.0,
            real_time_factor: 0.0,
        })
    }
}

/// One backend the full matrix attempts: CPU first, then every enumerated
/// Vulkan device with its exact persistent PCI device id when one exists.
#[derive(Clone, Debug, PartialEq)]
struct MatrixEntry {
    id: String,
    selection: BackendSelection,
    device_name: Option<String>,
}

fn cpu_entry(device_name: Option<String>) -> MatrixEntry {
    MatrixEntry {
        id: "cpu".into(),
        selection: BackendSelection::Cpu,
        device_name,
    }
}

/// Build the backend matrix from one device enumeration. CPU is always
/// present; each Vulkan device follows with an exact `device_id` selection
/// when the enumeration provides one. Duplicate ids collapse to their first
/// entry and id-less devices collapse to one default-Vulkan entry, so the
/// same device is never loaded twice. The returned diagnostics record the
/// enumeration itself: a missing Vulkan driver degrades to a CPU-only
/// matrix as data, and a failed enumeration yields the CPU-only matrix plus
/// the sanitized enumeration error.
fn backend_matrix(devices: Result<Vec<DeviceSummary>, String>) -> (Vec<MatrixEntry>, Value) {
    let devices = match devices {
        Ok(devices) => devices,
        Err(error) => {
            return (
                vec![cpu_entry(None)],
                json!({"enumerationError": sanitize_error(&error)}),
            );
        }
    };
    let vulkan: Vec<&DeviceSummary> = devices
        .iter()
        .filter(|device| device.kind.eq_ignore_ascii_case("vulkan"))
        .collect();
    let cpu_name = devices
        .iter()
        .find(|device| device.kind.eq_ignore_ascii_case("cpu"))
        .map(|device| device.name.clone());
    let mut matrix = vec![cpu_entry(cpu_name)];
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut default_used = false;
    for device in &vulkan {
        let selection = match &device.device_id {
            Some(device_id) => {
                if !seen_ids.insert(device_id.clone()) {
                    continue;
                }
                BackendSelection::Vulkan {
                    device_id: Some(device_id.clone()),
                }
            }
            None => {
                if default_used {
                    continue;
                }
                default_used = true;
                BackendSelection::Vulkan { device_id: None }
            }
        };
        matrix.push(MatrixEntry {
            id: match &device.device_id {
                Some(device_id) => format!("vulkan:{device_id}"),
                None => "vulkan".into(),
            },
            selection,
            device_name: Some(device.name.clone()),
        });
    }
    let diagnostics = json!({"vulkanDevices": vulkan.len()});
    (matrix, diagnostics)
}

/// Per-backend matrix status. `partial` means the model loaded but some
/// utterances failed while others succeeded; `error` means the model could
/// not be loaded or every attempted utterance failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum BackendRunStatus {
    Ok,
    Partial,
    Error,
}

/// One transcribed utterance of one backend.
#[derive(Clone, Debug, PartialEq)]
struct UtteranceRun {
    id: u64,
    epoch: u64,
    report: TranscriptionReport,
}

/// Everything one backend produced in the matrix.
#[derive(Debug)]
struct BackendRun {
    id: String,
    backend: &'static str,
    device_id: Option<String>,
    device_name: Option<String>,
    status: BackendRunStatus,
    load: Duration,
    device: Option<String>,
    utterances: Vec<UtteranceRun>,
    errors: Vec<String>,
    suppressed_errors: u64,
    load_error: Option<String>,
}

impl BackendRun {
    fn new(entry: &MatrixEntry, load: Duration) -> Self {
        let (backend, device_id) = match &entry.selection {
            BackendSelection::Cpu => ("cpu", None),
            BackendSelection::Vulkan { device_id } => ("vulkan", device_id.clone()),
        };
        Self {
            id: entry.id.clone(),
            backend,
            device_id,
            device_name: entry.device_name.clone(),
            status: BackendRunStatus::Ok,
            load,
            device: None,
            utterances: Vec::new(),
            errors: Vec::new(),
            suppressed_errors: 0,
            load_error: None,
        }
    }

    fn load_failed(entry: &MatrixEntry, load: Duration, error: String) -> Self {
        let mut run = Self::new(entry, load);
        run.status = BackendRunStatus::Error;
        run.load_error = Some(error);
        run
    }

    fn record_error(&mut self, error: String) {
        if self.errors.len() < MAX_PIPELINE_ERRORS {
            self.errors.push(error);
        } else {
            self.suppressed_errors += 1;
        }
    }

    /// Resolve the final status once every utterance was attempted.
    fn resolve_status(&mut self, attempted: usize) {
        let failed = self.errors.len() as u64 + self.suppressed_errors;
        self.status = if attempted > 0 && self.utterances.is_empty() {
            BackendRunStatus::Error
        } else if failed > 0 {
            BackendRunStatus::Partial
        } else {
            BackendRunStatus::Ok
        };
    }
}

/// A matrix model: ASR plus the loaded device description for the report.
trait BackendModel: SpeechTranscriber {
    fn device_description(&self) -> String;
}

impl BackendModel for GgufModel {
    fn device_description(&self) -> String {
        self.model_description()
    }
}

/// Run one loaded model per matrix entry over the same collected utterances.
/// Each entry's model is dropped before the next backend loads, so two
/// models are never resident at once. Generic over the loader so tests drive
/// the matrix with scripted fakes; production loads one [`GgufModel`] per
/// entry with the entry's exact selection.
fn run_backend_matrix<M, L>(
    matrix: &[MatrixEntry],
    utterances: &[CollectedUtterance],
    language: &str,
    mut load: L,
) -> Vec<BackendRun>
where
    M: BackendModel,
    L: FnMut(&BackendSelection) -> Result<M, String>,
{
    matrix
        .iter()
        .map(|entry| {
            let started = Instant::now();
            let mut model = match load(&entry.selection) {
                Ok(model) => model,
                Err(error) => return BackendRun::load_failed(entry, started.elapsed(), error),
            };
            let mut run = BackendRun::new(entry, started.elapsed());
            run.device = Some(model.device_description());
            for utterance in utterances {
                match model.transcribe(&utterance.samples, language, &CancelToken::new()) {
                    Ok(report) => run.utterances.push(UtteranceRun {
                        id: utterance.id,
                        epoch: utterance.epoch,
                        report,
                    }),
                    Err(error) => run.record_error(format!(
                        "ASR failed for utterance {}: {error}",
                        utterance.id
                    )),
                }
            }
            run.resolve_status(utterances.len());
            run
        })
        .collect()
}

/// Render the backend matrix stage: enumeration diagnostics plus one entry
/// per attempted backend with its utterance results, RTF, timings, and
/// errors. The stage fails only when every backend failed; partial
/// degradation (for example one Vulkan device that would not load) is data.
fn backends_stage(
    results: Vec<BackendRun>,
    vulkan_diagnostics: Value,
    duration: Duration,
) -> Stage {
    let entries: Vec<Value> = results.iter().map(backend_run_json).collect();
    let failures: Vec<String> = results
        .iter()
        .filter(|run| run.status == BackendRunStatus::Error)
        .map(|run| {
            let reason = run
                .load_error
                .clone()
                .unwrap_or_else(|| "every utterance failed".into());
            format!("{}: {}", run.id, sanitize_error(&reason))
        })
        .collect();
    let mut data = vulkan_diagnostics;
    if let Some(object) = data.as_object_mut() {
        object.insert("results".into(), json!(entries));
    }
    if !results.is_empty() && failures.len() == results.len() {
        let summary = format!("every backend failed: {}", failures.join("; "));
        return Stage::failed("backends", duration, &summary, Some(data));
    }
    Stage::ok("backends", duration, data)
}

fn backend_run_json(run: &BackendRun) -> Value {
    // fold with a positive-zero identity: f64::sum over an empty iterator
    // yields -0.0, which would serialize as "-0.0" in the report.
    let total_audio_seconds = run.utterances.iter().fold(0.0, |total, utterance| {
        total + utterance.report.audio_seconds
    });
    let total_decode_seconds = run.utterances.iter().fold(0.0, |total, utterance| {
        total + utterance.report.decode_seconds
    });
    let mean_real_time_factor = if total_audio_seconds > 0.0 {
        total_decode_seconds / total_audio_seconds
    } else {
        0.0
    };
    let results: Vec<Value> = run
        .utterances
        .iter()
        .map(|utterance| {
            let report = &utterance.report;
            json!({
                "id": utterance.id,
                "captureEpoch": utterance.epoch,
                "text": report.text,
                "detectedLanguage": report.detected_language,
                "audioSeconds": report.audio_seconds,
                "decodeSeconds": report.decode_seconds,
                "realTimeFactor": report.real_time_factor,
            })
        })
        .collect();
    let mut value = json!({
        "id": run.id,
        "backend": run.backend,
        "deviceId": run.device_id,
        "deviceName": run.device_name,
        "status": run.status,
        "loadMs": millis(run.load),
        "device": run.device,
        "utterances": results,
        "totalAudioSeconds": total_audio_seconds,
        "totalDecodeSeconds": total_decode_seconds,
        "meanRealTimeFactor": mean_real_time_factor,
    });
    if let Some(object) = value.as_object_mut() {
        if let Some(error) = &run.load_error {
            object.insert("error".into(), json!(sanitize_error(error)));
        }
        if !run.errors.is_empty() {
            let mut joined = run.errors.join("; ");
            if run.suppressed_errors > 0 {
                joined.push_str(&format!("; {} further error(s)", run.suppressed_errors));
            }
            object.insert("errors".into(), json!(sanitize_error(&joined)));
        }
    }
    value
}

/// Translations of the reference backend's utterances, keyed by utterance
/// id; empty when translation did not run.
type FullTranslations =
    std::collections::BTreeMap<u64, Result<UtteranceTranslation, TranslationError>>;

/// The full report's translation stage. Peer translation stays the explicit
/// `--translate` opt-in: without it, or with no provider configured, the
/// stage is `skipped` and nothing is built that could touch the network.
/// With a usable provider the reference backend's non-blank utterances are
/// translated through the shared primary/backup policy; a total provider
/// failure is a sanitized per-utterance error beside the preserved source
/// text, never a substituted fallback and never a stage failure.
fn full_translation_stage(
    paths: &AppPaths,
    options: &CaptureOptions,
    reference: Option<&BackendRun>,
) -> (Stage, FullTranslations) {
    let started = Instant::now();
    let translations = FullTranslations::new();
    if !options.translate {
        return (
            Stage::skipped(
                "translation",
                "peer translation was not requested (pass --translate with --full)",
            ),
            translations,
        );
    }
    let Some(reference) = reference else {
        return (
            Stage::skipped("translation", "no backend produced reference results"),
            translations,
        );
    };
    let loaded = match load_optional_translation_providers(paths) {
        Ok(OptionalProviders::NotConfigured) => {
            return (
                Stage::skipped("translation", "no translation provider is configured"),
                translations,
            );
        }
        Ok(OptionalProviders::Unusable(problems)) => {
            return (
                Stage::failed(
                    "translation",
                    started.elapsed(),
                    &format!(
                        "translation providers are configured but none is usable: {}",
                        problems.join("; ")
                    ),
                    None,
                ),
                translations,
            );
        }
        Err(error) => {
            return (
                Stage::failed("translation", started.elapsed(), &error, None),
                translations,
            );
        }
        Ok(OptionalProviders::Ready(loaded)) => loaded,
    };
    let problems = loaded.problems.clone();
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.peer_target_language.clone();
    let stage = build_translation_stage(
        *loaded,
        &options.language,
        &target_language,
        InputChannel::Peer,
    );
    let mut records = Vec::new();
    let mut translated = 0_u64;
    let mut failed = 0_u64;
    let mut translations = translations;
    for utterance in &reference.utterances {
        if utterance.report.text.trim().is_empty() {
            // Blank ASR output never reaches a provider (it could fabricate
            // an answer) and keeps its source-only result.
            continue;
        }
        let result = stage.translate(&utterance.report.text);
        let record = match &result {
            Ok(translation) => {
                translated += 1;
                json!({
                    "id": utterance.id,
                    "translation": {
                        "text": translation.text,
                        "provider": translation.provider.to_string(),
                        "targetLanguage": translation.target_language,
                    },
                })
            }
            Err(error) => {
                failed += 1;
                json!({
                    "id": utterance.id,
                    "translation": null,
                    "translationError": sanitize_error(&error.to_string()),
                })
            }
        };
        records.push(record);
        translations.insert(utterance.id, result);
    }
    let mut data = json!({
        "requested": true,
        "referenceBackend": reference.id,
        "translated": translated,
        "failed": failed,
        "utterances": records,
    });
    if !problems.is_empty()
        && let Some(object) = data.as_object_mut()
    {
        object.insert("problems".into(), json!(problems));
    }
    (
        Stage::ok("translation", started.elapsed(), data),
        translations,
    )
}

/// The reference backend's transcripts with their translations attached, in
/// the shape the overlay stage publishes. Empty when no backend produced
/// usable results.
fn reference_transcripts(
    reference: Option<&BackendRun>,
    translations: &FullTranslations,
) -> Vec<PeerTranscript> {
    let Some(reference) = reference else {
        return Vec::new();
    };
    reference
        .utterances
        .iter()
        .map(|utterance| PeerTranscript {
            utterance_id: utterance.id,
            capture_epoch: utterance.epoch,
            report: utterance.report.clone(),
            translation: translations.get(&utterance.id).cloned(),
        })
        .collect()
}

/// Record a requested overlay stage that could not run because a
/// prerequisite failed; without `--overlay` nothing is added.
fn push_overlay_skip(builder: &mut ReportBuilder, options: &CaptureOptions, reason: &str) {
    if options.overlay {
        builder.push(Stage::skipped("overlay", reason));
    }
}

/// The overlay owner configuration for the probe: portable manifest/log
/// directories and the system locale, production timeouts.
fn overlay_config(paths: &AppPaths) -> OverlaySinkConfig {
    let mut config = OverlaySinkConfig::new(
        paths.portable_root.join("data_user"),
        paths.logs_dir.clone(),
    );
    config.locale = UiLanguage::system().code().to_string();
    config
}

/// Sanitized overlay error for the report: the process failure vocabulary
/// (`as_str`) never carries paths, unlike the `Display` form, so a missing
/// packaged child cannot leak an absolute path into the report.
fn overlay_error_summary(error: &OverlaySinkError) -> String {
    match error {
        OverlaySinkError::Process(failure) => failure.as_str().to_string(),
        other => other.to_string(),
    }
}

/// Start the overlay owner, publish every final peer transcript, and stop it
/// before the report is written. Generic over the child factory so tests
/// drive it with scripted fakes and the fake-overlay-child example. Every
/// failure is a sanitized stage error; the capture metrics are untouched.
fn run_overlay_stage<F: OverlayChildFactory>(
    factory: F,
    config: OverlaySinkConfig,
    transcripts: &[PeerTranscript],
    language: &str,
) -> Stage {
    let started = Instant::now();
    let offered = transcripts.len() as u64;
    let mut published = 0_u64;
    let mut restart_used = false;
    let mut shutdown_clean = false;
    let mut errors = Vec::new();
    match OverlaySink::start(factory, config) {
        Ok(mut sink) => {
            for transcript in transcripts {
                match sink.publish_peer_transcript(transcript, language) {
                    Ok(_) => published += 1,
                    Err(error) => {
                        errors.push(overlay_error_summary(&error));
                        break;
                    }
                }
            }
            if let Err(error) = sink.poll() {
                errors.push(overlay_error_summary(&error));
            }
            restart_used = sink.status().restart_used;
            let outcome = sink.shutdown();
            shutdown_clean = outcome.is_clean();
            errors.extend(outcome.errors());
        }
        Err(error) => errors.push(overlay_error_summary(&error)),
    }
    let data = json!({
        "enabled": true,
        "offered": offered,
        "published": published,
        "restartUsed": restart_used,
        "shutdownClean": shutdown_clean,
    });
    if errors.is_empty() {
        Stage::ok("overlay", started.elapsed(), data)
    } else {
        Stage::failed("overlay", started.elapsed(), &errors.join("; "), Some(data))
    }
}

/// Replace absolute model paths inside a preparation or pipeline-load error
/// with their portable relative references, so a failure report never leaks
/// an absolute path (which could contain a user directory). Preparation
/// errors such as `InvalidDestination` embed the absolute installed path.
fn scrub_model_paths(
    message: &str,
    vad_path: &Path,
    asr_path: &Path,
    portable_root: &Path,
) -> String {
    let mut scrubbed = message.to_owned();
    for path in [vad_path, asr_path] {
        let absolute = path.to_string_lossy();
        if absolute.len() > 3 && scrubbed.contains(absolute.as_ref()) {
            scrubbed = scrubbed.replace(absolute.as_ref(), &relative_ref(path, portable_root));
        }
    }
    scrubbed
}

/// Prepare the VAD and ASR models through the exact catalog verification
/// (and pinned download, unless offline), returning the stage, the VAD path,
/// and the ASR path when usable. Preparation errors go through the same
/// model-path scrub as pipeline-load errors: download and verification
/// failures (for example `InvalidDestination`) embed the absolute installed
/// path, which could contain a user directory.
fn prepare_models(paths: &AppPaths, options: &CaptureOptions) -> (Stage, PathBuf, Option<PathBuf>) {
    let started = Instant::now();
    let vad_path = default_vad_path(&paths.models_dir);
    let whisper_path = WHISPER_LARGE_V3_TURBO.installed_path(&paths.models_dir);
    let mut records = Vec::new();
    let mut failed = false;
    match prepare_one(&SILERO_VAD_62, paths, options.offline) {
        Ok(record) => records.push(record),
        Err(error) => {
            failed = true;
            let error = scrub_model_paths(&error, &vad_path, &whisper_path, &paths.portable_root);
            records.push(json!({
                "id": model_id_str(SILERO_VAD_62.id),
                "error": sanitize_error(&error),
            }));
        }
    }
    let asr_path = match &options.model {
        Some(model) => {
            records.push(json!({
                "id": "custom",
                "action": "provided",
                "path": model
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
            }));
            Some(model.clone())
        }
        None => match prepare_one(&WHISPER_LARGE_V3_TURBO, paths, options.offline) {
            Ok(record) => {
                records.push(record);
                Some(whisper_path)
            }
            Err(error) => {
                failed = true;
                let error =
                    scrub_model_paths(&error, &vad_path, &whisper_path, &paths.portable_root);
                records.push(json!({
                    "id": model_id_str(WHISPER_LARGE_V3_TURBO.id),
                    "error": sanitize_error(&error),
                }));
                None
            }
        },
    };
    let status = if failed {
        StageStatus::Error
    } else {
        StageStatus::Ok
    };
    let stage = Stage {
        name: "models",
        status,
        duration_ms: millis(started.elapsed()),
        error: failed.then(|| "one or more models could not be prepared".to_owned()),
        data: Some(json!({"models": records})),
    };
    (stage, vad_path, asr_path)
}

/// Verify (offline) or verify-or-download (default) one catalog model,
/// returning its report record.
fn prepare_one(
    definition: &ModelDefinition,
    paths: &AppPaths,
    offline: bool,
) -> Result<Value, String> {
    let path = definition.installed_path(&paths.models_dir);
    let (action, verification) = if offline {
        let verification = verify_file(&path, &definition.spec(), &AtomicBool::new(false))
            .map_err(|error| {
                format!(
                    "{} is not installed or not verified: {error}",
                    model_id_str(definition.id)
                )
            })?;
        ("verified-offline", verification)
    } else {
        let preparation = prepare(
            definition,
            ModelProvider::HuggingFace,
            &paths.models_dir,
            &AtomicBool::new(false),
        )?;
        let action = match preparation.action {
            PreparationAction::AlreadyVerified => "already-verified",
            PreparationAction::Downloaded => "downloaded",
        };
        (action, preparation.verification)
    };
    Ok(json!({
        "id": model_id_str(definition.id),
        "role": definition.role_directory,
        "action": action,
        "path": relative_ref(&path, &paths.portable_root),
        "bytes": verification.bytes,
        "sha256": verification.sha256,
    }))
}

/// Everything one bounded capture smoke produced, with the metrics the
/// report needs. Completed transcripts are immutable: capture and pipeline
/// failures are recorded beside them and never discard them.
#[derive(Default)]
pub struct CaptureOutcome {
    pub started: Option<PeerCaptureStarted>,
    pub run_end: Option<PeerRunEnd>,
    pub capture_error: Option<String>,
    pub pipeline_errors: Vec<String>,
    pub suppressed_pipeline_errors: u64,
    pub chunks: u64,
    pub discontinuities: u64,
    pub samples: u64,
    pub dropped_chunks: u64,
    pub transcripts: Vec<PeerTranscript>,
}

impl CaptureOutcome {
    fn record_pipeline_error(&mut self, error: String) {
        if self.pipeline_errors.len() < MAX_PIPELINE_ERRORS {
            self.pipeline_errors.push(error);
        } else {
            self.suppressed_pipeline_errors += 1;
        }
    }

    /// A source failure is an error; a target exit is a normal end of
    /// capture and stays a successful run.
    fn has_errors(&self) -> bool {
        self.capture_error.is_some()
            || !self.pipeline_errors.is_empty()
            || matches!(self.run_end, Some(PeerRunEnd::SourceFailure { .. }))
    }
}

/// One bounded capture -> VAD -> ASR smoke run over the existing adapters:
/// start capture, poll nonblocking until the run ends or the duration
/// elapses, stop and reap the helper, flush the pipeline, and collect every
/// completed transcript plus the capture metrics. Pure orchestration; chunk
/// assembly, epoch rules, gating, and transcription stay in the application
/// modules. Generic over the ports so tests drive it with scripted fakes.
fn run_capture_stage<P, F, E, T>(
    adapter: &mut PeerCaptureAdapter<P, F>,
    pipeline: &mut PeerPipeline<E, T>,
    duration: Duration,
) -> CaptureOutcome
where
    P: ProcessSnapshotPort,
    F: PeerCaptureHelperFactory,
    E: FrameEngine,
    T: SpeechTranscriber,
{
    let mut outcome = CaptureOutcome::default();
    match adapter.start(crate::peer_capture::PeerCaptureTarget::VrchatProcess) {
        Ok(started) => outcome.started = Some(started),
        Err(error) => {
            outcome.capture_error = Some(error.to_string());
            return outcome;
        }
    }
    let deadline = Instant::now() + duration;
    loop {
        let poll = adapter.poll();
        for chunk in poll.chunks {
            push_chunk(pipeline, chunk, &mut outcome);
        }
        if poll.run_end.is_some() {
            outcome.run_end = poll.run_end;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(PEER_POLL_INTERVAL);
    }
    // Drain what arrived between the last poll and the stop, then stop and
    // reap the helper. The stop itself drains the helper's stop-time tail
    // (final audio plus any terminal event) into the queue, so the take
    // below still yields it; queued chunks are never discarded silently.
    let poll = adapter.poll();
    for chunk in poll.chunks {
        push_chunk(pipeline, chunk, &mut outcome);
    }
    if poll.run_end.is_some() {
        outcome.run_end = poll.run_end;
    }
    let stop_end = adapter.stop();
    for chunk in adapter.take() {
        push_chunk(pipeline, chunk, &mut outcome);
    }
    // A run end carried by the stop-time tail (for example the target
    // exited right at the deadline) is reported when the run had not
    // already ended on its own.
    if outcome.run_end.is_none() {
        outcome.run_end = stop_end;
    }
    outcome.dropped_chunks = adapter.dropped_chunks();
    match pipeline.flush() {
        Ok(mut transcripts) => outcome.transcripts.append(&mut transcripts),
        Err(mut error) => {
            outcome.transcripts.append(&mut error.completed);
            outcome.record_pipeline_error(error.error);
        }
    }
    outcome
}

fn push_chunk<E: FrameEngine, T: SpeechTranscriber>(
    pipeline: &mut PeerPipeline<E, T>,
    chunk: crate::domain::AudioChunk,
    outcome: &mut CaptureOutcome,
) {
    outcome.chunks += 1;
    if chunk.discontinuity {
        outcome.discontinuities += 1;
    }
    outcome.samples += chunk.samples.len() as u64;
    match pipeline.push_chunk(chunk) {
        Ok(mut transcripts) => outcome.transcripts.append(&mut transcripts),
        Err(mut error) => {
            // Completed utterances survive the failure and are emitted
            // before the error is reported.
            outcome.transcripts.append(&mut error.completed);
            outcome.record_pipeline_error(error.error);
        }
    }
}

/// The capture metrics shared by the default and full capture stages:
/// identity, negotiated format, counts, drops, and run end.
fn capture_metrics(outcome: &CaptureOutcome, requested: Duration) -> Value {
    let target = outcome.started.as_ref().map(|started| {
        json!({
            "pid": started.identity.pid,
            "instanceId": started.identity.instance_id,
            // Only the basename is reported: the identity is the
            // pid:create_time pair, and a full path could contain a user
            // directory.
            "executable": executable_basename(&started.identity.executable_identity),
            "epoch": started.epoch,
        })
    });
    let format = outcome.started.as_ref().map(|started| {
        json!({
            "sampleRate": started.format.sample_rate,
            "channels": started.format.channels,
            "sampleFormat": sample_encoding_name(started.format.encoding),
        })
    });
    let captured_seconds = outcome
        .started
        .as_ref()
        .map(|started| outcome.samples as f64 / f64::from(started.format.sample_rate))
        .unwrap_or(0.0);
    let run_end = outcome.run_end.as_ref().map(|end| match end {
        PeerRunEnd::TargetExited { instance_id } => json!({
            "kind": "target-exited",
            "instanceId": instance_id,
        }),
        PeerRunEnd::SourceFailure {
            instance_id,
            reason,
        } => json!({
            "kind": "source-failure",
            "instanceId": instance_id,
            "reason": sanitize_error(reason),
        }),
    });
    json!({
        "requestedDurationSeconds": requested.as_secs(),
        "target": target,
        "format": format,
        "capturedSeconds": captured_seconds,
        "chunks": outcome.chunks,
        "discontinuities": outcome.discontinuities,
        "droppedChunks": outcome.dropped_chunks,
        "runEnd": run_end,
    })
}

/// Bounded pipeline-error summary shared by the capture-family stages.
fn pipeline_errors_summary(outcome: &CaptureOutcome) -> String {
    let mut pipeline_errors = outcome.pipeline_errors.join("; ");
    if outcome.suppressed_pipeline_errors > 0 {
        pipeline_errors.push_str(&format!(
            "; {} further pipeline error(s)",
            outcome.suppressed_pipeline_errors
        ));
    }
    pipeline_errors
}

/// Insert the sanitized capture/pipeline errors into the stage data and
/// build the stage error summary, if any. A source failure is an error; a
/// target exit is a normal end of capture and stays a successful run.
fn capture_stage_failure(
    outcome: &CaptureOutcome,
    data: &mut Value,
    pipeline_errors: &str,
) -> Option<String> {
    if let Some(object) = data.as_object_mut() {
        if let Some(error) = &outcome.capture_error {
            object.insert("captureError".into(), json!(sanitize_error(error)));
        }
        if !pipeline_errors.is_empty() {
            object.insert(
                "pipelineErrors".into(),
                json!(sanitize_error(pipeline_errors)),
            );
        }
    }
    if !outcome.has_errors() {
        return None;
    }
    let mut summary = Vec::new();
    if let Some(error) = &outcome.capture_error {
        summary.push(format!("capture failed: {error}"));
    }
    if let Some(PeerRunEnd::SourceFailure { reason, .. }) = &outcome.run_end {
        summary.push(format!("capture source failed: {reason}"));
    }
    if !pipeline_errors.is_empty() {
        summary.push(format!("pipeline failed: {pipeline_errors}"));
    }
    Some(summary.join("; "))
}

/// Render the capture stage: identity, negotiated format, counts, drops,
/// discontinuities, run end, and the ASR summary with the intended
/// transcript results. Diagnostics are sanitized and bounded; a source
/// failure or capture error makes the stage (and report) an error.
fn capture_stage(outcome: CaptureOutcome, requested: Duration, duration: Duration) -> Stage {
    let mut data = capture_metrics(&outcome, requested);
    // fold with a positive-zero identity: f64::sum over an empty iterator
    // yields -0.0, which would serialize as "-0.0" in the report.
    let total_audio_seconds = outcome.transcripts.iter().fold(0.0, |total, transcript| {
        total + transcript.report.audio_seconds
    });
    let total_decode_seconds = outcome.transcripts.iter().fold(0.0, |total, transcript| {
        total + transcript.report.decode_seconds
    });
    let mean_real_time_factor = if total_audio_seconds > 0.0 {
        total_decode_seconds / total_audio_seconds
    } else {
        0.0
    };
    let results: Vec<Value> = outcome
        .transcripts
        .iter()
        .map(|transcript| {
            let report = &transcript.report;
            json!({
                "id": transcript.utterance_id,
                "captureEpoch": transcript.capture_epoch,
                "text": report.text,
                "detectedLanguage": report.detected_language,
                "audioSeconds": report.audio_seconds,
                "decodeSeconds": report.decode_seconds,
                "realTimeFactor": report.real_time_factor,
            })
        })
        .collect();
    if let Some(object) = data.as_object_mut() {
        object.insert(
            "asr".into(),
            json!({
                "utterances": outcome.transcripts.len(),
                "totalAudioSeconds": total_audio_seconds,
                "totalDecodeSeconds": total_decode_seconds,
                "meanRealTimeFactor": mean_real_time_factor,
                "results": results,
            }),
        );
    }
    let pipeline_errors = pipeline_errors_summary(&outcome);
    match capture_stage_failure(&outcome, &mut data, &pipeline_errors) {
        Some(error) => Stage::failed("capture", duration, &error, Some(data)),
        None => Stage::ok("capture", duration, data),
    }
}

/// The full mode's capture stage: the same capture metrics as the default
/// stage plus the collected-utterance totals the matrix consumed. ASR
/// results live in the backends stage, so this stage carries no transcripts
/// and the collecting transcriber's stub reports are never serialized.
fn full_capture_stage(
    outcome: &CaptureOutcome,
    requested: Duration,
    duration: Duration,
    utterances: &[CollectedUtterance],
) -> Stage {
    let mut data = capture_metrics(outcome, requested);
    let collected_seconds = utterances.iter().fold(0.0, |total, utterance| {
        total + utterance.samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE)
    });
    if let Some(object) = data.as_object_mut() {
        object.insert("full".into(), json!(true));
        object.insert("collectedUtterances".into(), json!(utterances.len()));
        object.insert("collectedAudioSeconds".into(), json!(collected_seconds));
    }
    let pipeline_errors = pipeline_errors_summary(outcome);
    match capture_stage_failure(outcome, &mut data, &pipeline_errors) {
        Some(error) => Stage::failed("capture", duration, &error, Some(data)),
        None => Stage::ok("capture", duration, data),
    }
}

fn sample_encoding_name(encoding: PeerSampleEncoding) -> &'static str {
    match encoding {
        PeerSampleEncoding::F32 => "f32le",
        PeerSampleEncoding::I16 => "s16le",
    }
}

fn print_usage() {
    println!(
        "Hex VRC probe {version}\n\nUsage:\n  hex-vrc-probe [system] [--output <report.json>]\n  hex-vrc-probe capture [--language <code>] [--duration <seconds>] [--backend cpu|vulkan] [--device <pci-id>] [--model <gguf>] [--offline] [--full [--translate]] [--overlay] [--output <report.json>]\n  hex-vrc-probe --version\n\nsystem (the default) writes lightweight local diagnostics: no model downloads\nand no VRChat required. capture is the explicit full peer smoke: exact catalog\nmodel verification (download unless --offline, or use --model) and a bounded\nVRChat process capture (default {default_duration} s, max {max_duration} s) with ASR metrics.\n--full replaces the single --backend pipeline with the backend matrix: one\ncapture whose utterance audio is reused for one loaded model per available\ninference backend (CPU plus every enumerated Vulkan GPU, selected by its\nexact PCI device id when one exists), with per-backend results, RTF, timings,\nand errors in one structured report; --backend/--device cannot be combined\nwith it. --translate (full mode only) opts into peer translation of the\nreference backend's results through translation.providers in the portable\nsettings.json and keys from secrets.json; with no provider configured the\ntranslation stage is skipped and nothing touches the network.\n--overlay starts the packaged OpenVR overlay child from overlay/, shows the\ncaptured peer transcripts, and stops it before the report is written; without\nit no overlay process is spawned, and an overlay failure is a sanitized stage\nerror beside the capture metrics, never a lost report.\nBoth write one atomic JSON report (default var/probe-report.json) and print\nonly a concise status line; exit codes are 0 (ok), 1 (a stage failed, the\nreport is still written), and 2 (usage). The report contains no usernames,\naccount IDs, serial numbers, secrets, registry data, or absolute paths, and\nnothing is uploaded.\n\nThe subcommands `list-processes` and `capture --pid <pid> --create-time\n<ticks>` are the native peer-capture protocol entry points: the probe spawns\nitself with them, so the child process is the same executable.",
        version = env!("CARGO_PKG_VERSION"),
        default_duration = DEFAULT_DURATION_SECONDS,
        max_duration = MAX_DURATION_SECONDS,
    );
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::peer_capture::{
        PeerCaptureHelper, PeerCaptureStartError, PeerFrame, PeerHelperEvent, PeerStreamFormat,
        ScriptedHelper, ScriptedHelperFactory, ScriptedStart, StartedPeerCapture,
    };
    use crate::peer_resolver::{PlatformSupport, ResolvedPeerIdentity, ScriptedSnapshots};
    use crate::transcribe::TranscriptionReport;
    use crate::vad_runtime::{VadError, VadGating, VadGatingConfig};
    use std::collections::VecDeque;
    use std::fs;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    // --- dispatch ---

    #[test]
    fn dispatch_routes_helper_subcommands_to_the_native_entry_point() {
        assert_eq!(dispatch(&args(&["list-processes"])), Ok(Dispatch::Helper));
        assert_eq!(
            dispatch(&args(&["list-processes", "extra"])),
            Ok(Dispatch::Helper)
        );
        assert_eq!(
            dispatch(&args(&[
                "capture",
                "--pid",
                "42",
                "--create-time",
                "133856789123456789"
            ])),
            Ok(Dispatch::Helper)
        );
        // A malformed helper capture still belongs to the helper, which
        // reports the usage error itself.
        assert_eq!(dispatch(&args(&["capture", "--pid"])), Ok(Dispatch::Helper));
    }

    #[test]
    fn dispatch_routes_probe_commands_to_the_probe() {
        assert_eq!(
            dispatch(&args(&[])),
            Ok(Dispatch::Probe(ProbeCommand::System { output: None }))
        );
        assert_eq!(
            dispatch(&args(&["system"])),
            Ok(Dispatch::Probe(ProbeCommand::System { output: None }))
        );
        assert_eq!(
            dispatch(&args(&["capture", "--language", "en"])),
            Ok(Dispatch::Probe(ProbeCommand::Capture(CaptureOptions {
                language: "en".into(),
                duration: Duration::from_secs(10),
                output: None,
                backend: BackendSelection::Cpu,
                offline: false,
                model: None,
                full: false,
                translate: false,
                overlay: false,
            })))
        );
        assert!(matches!(
            dispatch(&args(&["--help"])),
            Ok(Dispatch::Probe(ProbeCommand::Help))
        ));
        assert!(matches!(
            dispatch(&args(&["--version"])),
            Ok(Dispatch::Probe(ProbeCommand::Version))
        ));
        assert!(dispatch(&args(&["statsu"])).is_err());
    }

    #[test]
    fn capture_parsing_covers_defaults_bounds_and_full_options() {
        let parsed = parse_command(&args(&["capture"])).unwrap();
        assert_eq!(
            parsed,
            ProbeCommand::Capture(CaptureOptions {
                language: "en".into(),
                duration: Duration::from_secs(10),
                output: None,
                backend: BackendSelection::Cpu,
                offline: false,
                model: None,
                full: false,
                translate: false,
                overlay: false,
            })
        );
        let parsed = parse_command(&args(&[
            "capture",
            "--language",
            "ko",
            "--duration",
            "45",
            "--backend",
            "vulkan",
            "--device",
            "0000:01:00.0",
            "--model",
            "custom.gguf",
            "--offline",
            "--overlay",
            "--output",
            "out/report.json",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            ProbeCommand::Capture(CaptureOptions {
                language: "ko".into(),
                duration: Duration::from_secs(45),
                output: Some(PathBuf::from("out/report.json")),
                backend: BackendSelection::Vulkan {
                    device_id: Some("0000:01:00.0".into()),
                },
                offline: true,
                model: Some(PathBuf::from("custom.gguf")),
                full: false,
                translate: false,
                overlay: true,
            })
        );
        // The bounded duration accepts 1..=300 whole seconds only.
        assert!(parse_command(&args(&["capture", "--duration", "1"])).is_ok());
        assert!(parse_command(&args(&["capture", "--duration", "300"])).is_ok());
        for bad in ["0", "301", "ten", "1.5", "-3"] {
            assert!(
                parse_command(&args(&["capture", "--duration", bad])).is_err(),
                "duration {bad} must be rejected"
            );
        }
        // --device requires Vulkan, unknown options are rejected, and the
        // helper's --pid never parses as a probe option.
        assert!(parse_command(&args(&["capture", "--device", "0000:01:00.0"])).is_err());
        assert!(parse_command(&args(&["capture", "--osc"])).is_err());
        assert!(parse_command(&args(&["system", "--language", "en"])).is_err());
        assert!(parse_command(&args(&["system", "extra"])).is_err());
    }

    // --- report schema ---

    #[test]
    fn report_schema_marks_failed_stages_and_bounds_errors() {
        let mut builder = ReportBuilder::new("system");
        builder.push(Stage::ok(
            "os",
            Duration::from_millis(3),
            json!({"build": 1}),
        ));
        let long = "x".repeat(MAX_ERROR_CHARS * 2);
        builder.push(Stage::failed(
            "vulkan",
            Duration::from_millis(5),
            &long,
            None,
        ));
        builder.push(Stage::skipped(
            "steamvr",
            "the process table was unavailable",
        ));
        let report = builder.build(json!({"directory": "logs", "process": "logs/process.log"}));
        assert_eq!(report.status, ReportStatus::Error);
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["schema"], REPORT_SCHEMA);
        assert_eq!(value["status"], "error");
        assert_eq!(value["command"], "system");
        assert!(value["startedAt"].as_str().unwrap().contains('T'));
        assert!(value["finishedAt"].as_str().unwrap().contains('T'));
        assert_eq!(value["stages"][0]["name"], "os");
        assert_eq!(value["stages"][0]["status"], "ok");
        assert_eq!(value["stages"][0]["durationMs"], 3);
        assert_eq!(value["stages"][1]["status"], "error");
        let error = value["stages"][1]["error"].as_str().unwrap();
        assert_eq!(error.chars().count(), MAX_ERROR_CHARS + 1);
        assert!(error.ends_with('…'));
        assert_eq!(value["stages"][2]["status"], "skipped");
        assert_eq!(value["logs"]["process"], "logs/process.log");
        assert!(value["error"].as_str().unwrap().contains('…'));
    }

    #[test]
    fn an_all_ok_report_has_no_top_level_error() {
        let mut builder = ReportBuilder::new("capture");
        builder.push(Stage::ok("os", Duration::ZERO, json!({})));
        let report = builder.build(json!({}));
        assert_eq!(report.status, ReportStatus::Ok);
        let value = serde_json::to_value(&report).unwrap();
        assert!(value.get("error").is_none());
    }

    // --- output path safety ---

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hex-vrc-probe-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn path_comparison_matches_plain_and_windows_verbatim_forms() {
        let plain = r"U:\probe\var\data_user\settings.json";
        let verbatim = format!(r"\\?\{plain}");
        assert!(same_path(Path::new(plain), Path::new(&verbatim)));
    }

    #[test]
    fn output_paths_must_be_safe_json_files() {
        let root = TestRoot::new("output");
        let paths = AppPaths::under_root(root.0.join("var"));
        // A fresh nested .json path is accepted, and the returned write path
        // is its canonical identity (the parent is created as needed).
        let good = root.0.join("nested").join("report.json");
        let canonical = validate_output_path(&good, &paths).unwrap();
        assert_eq!(
            canonical,
            fs::canonicalize(root.0.join("nested"))
                .unwrap()
                .join("report.json")
        );
        // Non-JSON, directories, and portable files are refused.
        assert!(validate_output_path(&root.0.join("report.txt"), &paths).is_err());
        assert!(validate_output_path(&root.0, &paths).is_err());
        assert!(validate_output_path(&paths.settings_file, &paths).is_err());
        assert!(validate_output_path(&paths.secrets_file, &paths).is_err());
        // A symlink is refused where symlinks can be created (Windows may
        // require developer mode; skip the assertion when it cannot).
        let target = root.0.join("target.json");
        fs::write(&target, b"{}").unwrap();
        let link = root.0.join("link.json");
        if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
            assert!(validate_output_path(&link, &paths).is_err());
        }
    }

    #[test]
    fn output_paths_cannot_reach_protected_files_through_dotdot_parents() {
        let root = TestRoot::new("output-dotdot");
        let paths = AppPaths::under_root(root.0.join("var"));
        let data_user = paths.settings_file.parent().unwrap().to_path_buf();
        fs::create_dir_all(&data_user).unwrap();
        fs::write(&paths.settings_file, b"settings").unwrap();
        fs::write(&paths.secrets_file, b"secrets").unwrap();
        fs::create_dir_all(&paths.logs_dir).unwrap();
        // A `..` through an existing sibling directory reaches data_user; the
        // literal string differs from the protected path but the canonical
        // identity is the same file.
        for name in ["settings.json", "secrets.json"] {
            let sneaky = paths.logs_dir.join("..").join("data_user").join(name);
            assert!(
                validate_output_path(&sneaky, &paths).is_err(),
                "{name} must be protected through a .. parent"
            );
        }
        // A `..` through a not-yet-existing directory is refused as well.
        let sneaky = paths
            .portable_root
            .join("fresh")
            .join("..")
            .join("data_user")
            .join("settings.json");
        assert!(validate_output_path(&sneaky, &paths).is_err());
        // The protected files are untouched.
        assert_eq!(fs::read(&paths.settings_file).unwrap(), b"settings");
        assert_eq!(fs::read(&paths.secrets_file).unwrap(), b"secrets");
        // A non-protected name through the same `..` parent is accepted, and
        // the canonical write path lands in the real directory.
        let accepted = paths
            .logs_dir
            .join("..")
            .join("data_user")
            .join("report.json");
        let canonical = validate_output_path(&accepted, &paths).unwrap();
        assert!(same_path(
            &canonical,
            &canonical_identity(&data_user.join("report.json"))
        ));
        let mut builder = ReportBuilder::new("system");
        builder.push(Stage::ok("os", Duration::ZERO, json!({})));
        let report = builder.build(json!({}));
        write_report(&canonical, &report).unwrap();
        assert!(data_user.join("report.json").exists());
        assert_eq!(fs::read(&paths.settings_file).unwrap(), b"settings");
    }

    /// Junctions need no special privilege on Windows, but creation can still
    /// fail on locked-down machines; the test then skips (the `..` test above
    /// covers the same canonical-identity comparison).
    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) -> bool {
        use std::os::windows::process::CommandExt;

        std::process::Command::new("cmd")
            .arg("/c")
            .raw_arg(format!(
                "mklink /J \"{}\" \"{}\"",
                link.display(),
                target.display()
            ))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            && fs::symlink_metadata(link).is_ok_and(|metadata| metadata.file_type().is_symlink())
    }

    #[cfg(windows)]
    #[test]
    fn output_paths_cannot_reach_protected_files_through_a_junction_parent() {
        let root = TestRoot::new("output-junction");
        let paths = AppPaths::under_root(root.0.join("var"));
        let data_user = paths.settings_file.parent().unwrap().to_path_buf();
        fs::create_dir_all(&data_user).unwrap();
        fs::write(&paths.settings_file, b"settings").unwrap();
        fs::write(&paths.secrets_file, b"secrets").unwrap();
        let junction = root.0.join("junction");
        if !create_junction(&junction, &data_user) {
            return;
        }
        // The final file through a junction is not itself a symlink, so only
        // the canonical identity comparison catches the overwrite attempt.
        for name in ["settings.json", "secrets.json"] {
            assert!(
                validate_output_path(&junction.join(name), &paths).is_err(),
                "{name} must be protected through a junction parent"
            );
        }
        assert_eq!(fs::read(&paths.settings_file).unwrap(), b"settings");
        assert_eq!(fs::read(&paths.secrets_file).unwrap(), b"secrets");
        // A non-protected report through the junction is accepted and resolves
        // to the real directory.
        let accepted = validate_output_path(&junction.join("report.json"), &paths).unwrap();
        assert!(same_path(
            &accepted,
            &canonical_identity(&data_user.join("report.json"))
        ));
    }

    #[test]
    fn an_early_failure_still_writes_a_parseable_error_report() {
        let root = TestRoot::new("early-error");
        let output = root.0.join("probe-report.json");
        let mut builder = ReportBuilder::new("system");
        builder.push(Stage::failed(
            "paths",
            Duration::ZERO,
            "the portable paths could not be discovered: scripted",
            None,
        ));
        let report = builder.build(json!({"directory": "logs", "process": "logs/process.log"}));
        write_report(&output, &report).unwrap();
        let written: Value = serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
        assert_eq!(written["schema"], REPORT_SCHEMA);
        assert_eq!(written["status"], "error");
        assert_eq!(written["stages"][0]["name"], "paths");
        assert!(
            written["stages"][0]["error"]
                .as_str()
                .unwrap()
                .contains("could not be discovered")
        );
        // The atomic write left no staging file behind.
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn portable_references_are_relative_and_never_absolute() {
        let root = Path::new("P:/app/var");
        assert_eq!(
            relative_ref(&root.join("logs").join("process.log"), root),
            "logs/process.log"
        );
        assert_eq!(relative_ref(root, root), "var");
        // A path outside the root degrades to its file name.
        assert_eq!(
            relative_ref(Path::new("Q:/elsewhere/model.gguf"), root),
            "model.gguf"
        );
    }

    // --- steamvr / vrchat process discovery ---

    fn snapshot_row(pid: u32, path: &str) -> ProcessSnapshot {
        ProcessSnapshot::current_user(pid, None, path, 5)
    }

    #[test]
    fn steamvr_components_come_from_running_vrserver_processes() {
        let rows = vec![
            snapshot_row(
                10,
                r"C:\Steam\steamapps\common\SteamVR\bin\win64\vrserver.exe",
            ),
            snapshot_row(
                11,
                r"C:\Steam\steamapps\common\SteamVR\bin\win64\vrcompositor.exe",
            ),
            snapshot_row(12, r"C:\Windows\explorer.exe"),
            snapshot_row(13, r"C:\Games\VRChat\VRChat.exe"),
        ];
        let components = steamvr_components(&rows);
        assert_eq!(components.len(), 2);
        assert_eq!(components[0]["image"], "vrserver.exe");
        assert_eq!(components[0]["pid"], 10);
        // The fake paths do not exist, so the version is a non-error null.
        assert_eq!(components[0]["version"], Value::Null);
        assert_eq!(components[1]["image"], "vrcompositor.exe");
        // No install path is ever reported.
        let text = serde_json::to_string(&components).unwrap();
        assert!(!text.contains("Steam"));
    }

    #[test]
    fn steamvr_absence_is_a_non_error_empty_result() {
        let rows = vec![snapshot_row(12, r"C:\Windows\explorer.exe")];
        assert!(steamvr_components(&rows).is_empty());
        let stage = steamvr_stage(&Ok(rows));
        assert_eq!(stage.status, StageStatus::Ok);
        let data = stage.data.unwrap();
        assert_eq!(data["running"], false);
        // A failed snapshot skips the stage instead of erroring it.
        let stage = steamvr_stage(&Err("helper exploded".into()));
        assert_eq!(stage.status, StageStatus::Skipped);
    }

    #[test]
    fn vrchat_presence_counts_only_current_user_vrchat_processes() {
        let mut foreign = snapshot_row(20, r"C:\Games\VRChat\VRChat.exe");
        foreign.is_current_user = false;
        let rows = vec![
            snapshot_row(10, r"C:\Games\VRChat\VRChat.exe"),
            snapshot_row(11, r"D:/games/vrchat/vrchat.EXE"),
            foreign,
            snapshot_row(12, r"C:\Windows\explorer.exe"),
        ];
        assert_eq!(vrchat_process_count(&rows), 2);
        assert_eq!(vrchat_process_count(&[]), 0);
    }

    // --- fake capture ---

    const TEST_FRAME: usize = 512;

    type TestAdapter = PeerCaptureAdapter<ScriptedSnapshots, ScriptedHelperFactory>;
    type TestPipeline<T> = PeerPipeline<FakeEngine, T>;

    /// VAD frame engine driven by a per-frame probability script.
    struct FakeEngine {
        script: VecDeque<Result<f32, VadError>>,
    }

    impl FakeEngine {
        fn scripted(probabilities: &[f32]) -> Self {
            Self {
                script: probabilities.iter().map(|&p| Ok(p)).collect(),
            }
        }
    }

    impl FrameEngine for FakeEngine {
        fn frame_samples(&self) -> usize {
            TEST_FRAME
        }

        fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
            assert_eq!(frame.len(), TEST_FRAME, "engines see exact frames");
            self.script.pop_front().unwrap_or(Ok(0.0))
        }

        fn reset(&mut self) {}
    }

    /// ASR stub that encodes the sample count in the text.
    struct StubTranscriber;

    impl SpeechTranscriber for StubTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &transcribe_cpp::CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / 16_000.0,
                decode_seconds: 0.5,
                real_time_factor: 0.5 / (samples.len() as f64 / 16_000.0),
            })
        }
    }

    fn vrchat_snapshot(pid: u32, ticks: u64) -> ProcessSnapshot {
        ProcessSnapshot::current_user(pid, None, r"C:\Games\VRChat\VRChat.exe", ticks)
    }

    /// 16 kHz mono f32, so scripted helper audio passes the resampler
    /// unchanged and the VAD frame accounting stays exact.
    fn mono_16khz() -> PeerStreamFormat {
        PeerStreamFormat {
            sample_rate: 16_000,
            channels: 1,
            encoding: PeerSampleEncoding::F32,
        }
    }

    fn mono_frame(samples: &[f32]) -> PeerHelperEvent {
        PeerHelperEvent::Frame(PeerFrame {
            data: samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect(),
        })
    }

    fn ok_start(events: Vec<PeerHelperEvent>) -> Result<ScriptedStart, PeerCaptureStartError> {
        Ok(ScriptedStart::new(ScriptedHelper::new(events)).with_format(mono_16khz()))
    }

    fn capture_fixture<T: SpeechTranscriber>(
        tables: Vec<Vec<ProcessSnapshot>>,
        helpers: Vec<Result<ScriptedStart, PeerCaptureStartError>>,
        probabilities: &[f32],
        transcriber: T,
    ) -> (TestAdapter, TestPipeline<T>) {
        let resolver =
            PeerResolver::new(ScriptedSnapshots::new(tables), PlatformSupport::Supported);
        let adapter = PeerCaptureAdapter::new(resolver, ScriptedHelperFactory::new(helpers));
        let gating = VadGating::new(
            FakeEngine::scripted(probabilities),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let pipeline = PeerPipeline::new(gating, transcriber, "en");
        (adapter, pipeline)
    }

    #[test]
    fn capture_stage_reports_metrics_transcripts_and_run_end() {
        let helper = ScriptedHelper::new(vec![
            mono_frame(&[0.5; 1536]),
            PeerHelperEvent::Discontinuity,
            mono_frame(&[0.5; 1536]),
            PeerHelperEvent::TargetExited,
        ]);
        let probe = helper.probe();
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).with_format(mono_16khz()))],
            &[0.9; 6],
            StubTranscriber,
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        assert!(probe.stopped());
        assert_eq!(outcome.chunks, 2);
        assert_eq!(outcome.discontinuities, 2); // first chunk of the run + the scripted one
        assert_eq!(outcome.samples, 3072);
        assert_eq!(outcome.dropped_chunks, 0);
        assert_eq!(outcome.transcripts.len(), 2);
        assert!(!outcome.has_errors());

        let stage = capture_stage(outcome, Duration::from_secs(60), Duration::from_millis(7));
        assert_eq!(stage.status, StageStatus::Ok);
        assert_eq!(stage.duration_ms, 7);
        let data = stage.data.unwrap();
        assert_eq!(data["target"]["instanceId"], "100:5");
        assert_eq!(data["target"]["pid"], 100);
        assert_eq!(data["format"]["sampleRate"], 16_000);
        assert_eq!(data["format"]["sampleFormat"], "f32le");
        assert_eq!(data["chunks"], 2);
        assert_eq!(data["discontinuities"], 2);
        assert_eq!(data["droppedChunks"], 0);
        assert_eq!(data["runEnd"]["kind"], "target-exited");
        assert!((data["capturedSeconds"].as_f64().unwrap() - 0.192).abs() < 1e-9);
        assert_eq!(data["asr"]["utterances"], 2);
        assert_eq!(data["asr"]["results"][0]["text"], "en:1536");
        assert!(data["asr"]["meanRealTimeFactor"].as_f64().unwrap() > 0.0);
        assert!(data.get("captureError").is_none());
    }

    #[test]
    fn capture_stage_reports_a_missing_vrchat_as_an_error_with_the_report_intact() {
        let (mut adapter, mut pipeline) =
            capture_fixture(vec![vec![]], vec![], &[], StubTranscriber);
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        assert!(outcome.started.is_none());
        let error = outcome.capture_error.clone().unwrap();
        assert!(
            error.contains("VRChat is not running"),
            "unexpected: {error}"
        );
        let stage = capture_stage(outcome, Duration::from_secs(10), Duration::from_millis(1));
        assert_eq!(stage.status, StageStatus::Error);
        let data = stage.data.unwrap();
        assert_eq!(data["target"], Value::Null);
        assert!(
            data["captureError"]
                .as_str()
                .unwrap()
                .contains("VRChat is not running")
        );
        assert_eq!(data["asr"]["utterances"], 0);
        // An empty ASR summary serializes positive zeros, never "-0.0".
        assert!(!serde_json::to_string(&data).unwrap().contains("-0.0"));
    }

    #[test]
    fn capture_stage_preserves_transcripts_on_a_source_failure() {
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::SourceFailure("wasapi glitch".into()),
            ])],
            &[0.9, 0.9, 0.9],
            StubTranscriber,
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        // The utterance sealed by the flush after the failure survives.
        assert_eq!(outcome.transcripts.len(), 1);
        assert!(outcome.has_errors());
        let stage = capture_stage(outcome, Duration::from_secs(60), Duration::ZERO);
        assert_eq!(stage.status, StageStatus::Error);
        let data = stage.data.unwrap();
        assert_eq!(data["runEnd"]["kind"], "source-failure");
        assert_eq!(data["asr"]["results"][0]["text"], "en:1536");
        // The stage error carries diagnostics, never transcript text.
        assert!(!stage.error.unwrap().contains("en:1536"));
    }

    #[test]
    fn capture_stage_is_bounded_when_capture_stays_idle() {
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![])],
            &[],
            StubTranscriber,
        );
        let started = Instant::now();
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_millis(120));
        let elapsed = started.elapsed();
        assert!(outcome.started.is_some());
        assert_eq!(outcome.run_end, None);
        assert!(!outcome.has_errors());
        assert!(elapsed >= Duration::from_millis(120));
        assert!(elapsed < Duration::from_secs(30));
    }

    /// Helper that stays silent until stopped, then delivers its buffered
    /// tail: the native helper's stop-drain contract.
    struct StopTailHelper {
        tail: VecDeque<PeerHelperEvent>,
        stopped: bool,
    }

    impl PeerCaptureHelper for StopTailHelper {
        fn poll_event(&mut self) -> Option<PeerHelperEvent> {
            if self.stopped {
                self.tail.pop_front()
            } else {
                None
            }
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    struct StopTailFactory(Option<StopTailHelper>);

    impl PeerCaptureHelperFactory for StopTailFactory {
        fn start(
            &mut self,
            _identity: &ResolvedPeerIdentity,
        ) -> Result<StartedPeerCapture, PeerCaptureStartError> {
            self.0
                .take()
                .map(|helper| StartedPeerCapture {
                    helper: Box::new(helper),
                    format: mono_16khz(),
                    process_specific: true,
                })
                .ok_or(PeerCaptureStartError::Unavailable)
        }
    }

    fn stop_tail_capture<T: SpeechTranscriber>(
        tail: Vec<PeerHelperEvent>,
        probabilities: &[f32],
        transcriber: T,
    ) -> (
        PeerCaptureAdapter<ScriptedSnapshots, StopTailFactory>,
        TestPipeline<T>,
    ) {
        let resolver = PeerResolver::new(
            ScriptedSnapshots::new(vec![vec![vrchat_snapshot(100, 5)]]),
            PlatformSupport::Supported,
        );
        let adapter = PeerCaptureAdapter::new(
            resolver,
            StopTailFactory(Some(StopTailHelper {
                tail: tail.into(),
                stopped: false,
            })),
        );
        let gating = VadGating::new(
            FakeEngine::scripted(probabilities),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let pipeline = PeerPipeline::new(gating, transcriber, "en");
        (adapter, pipeline)
    }

    #[test]
    fn capture_stage_reports_a_source_failure_from_the_stop_tail() {
        // The deadline expires while the helper is silent; the stop-time
        // tail then carries a source failure. The stop's run end must reach
        // the outcome and the report even though the run never ended on its
        // own, and the tail audio still reaches the pipeline.
        let (mut adapter, mut pipeline) = stop_tail_capture(
            vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::SourceFailure("wasapi glitch".into()),
            ],
            &[0.9, 0.9, 0.9],
            StubTranscriber,
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_millis(120));
        assert_eq!(outcome.transcripts.len(), 1);
        assert_eq!(
            outcome.run_end,
            Some(PeerRunEnd::SourceFailure {
                instance_id: "100:5".into(),
                reason: "wasapi glitch".into(),
            })
        );
        assert!(outcome.has_errors());
        let stage = capture_stage(outcome, Duration::from_millis(120), Duration::ZERO);
        assert_eq!(stage.status, StageStatus::Error);
        let data = stage.data.unwrap();
        assert_eq!(data["runEnd"]["kind"], "source-failure");
        assert_eq!(data["asr"]["results"][0]["text"], "en:1536");
    }

    #[test]
    fn capture_stage_a_deadline_stop_with_the_target_alive_has_no_run_end() {
        // VRChat is still alive when the deadline stop lands: the tail
        // carries only audio (a parent-requested stop is never a target
        // exit), so the run has no end and the stage stays ok.
        let (mut adapter, mut pipeline) = stop_tail_capture(
            vec![mono_frame(&[0.5; 1536])],
            &[0.9, 0.9, 0.9],
            StubTranscriber,
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_millis(120));
        assert_eq!(outcome.run_end, None);
        assert!(!outcome.has_errors());
        assert_eq!(outcome.transcripts.len(), 1);
        let stage = capture_stage(outcome, Duration::from_millis(120), Duration::ZERO);
        assert_eq!(stage.status, StageStatus::Ok);
        assert_eq!(stage.data.unwrap()["runEnd"], Value::Null);
    }

    // --- overlay stage ---

    use crate::overlay_process::{
        OverlayChildCounters, OverlayChildHandle, OverlayProcessConfig, OverlayProcessFailure,
        OverlaySpawn,
    };
    use crate::overlay_protocol::{OverlayChildMessage, OverlayManifest};
    use std::io;

    /// A child that already exited with the given code before any event: the
    /// no-SteamVR startup shape (exit 20, the OpenVR failure family).
    struct ExitedOverlayHandle(i32);

    impl OverlayChildHandle for ExitedOverlayHandle {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }

        fn next_event(&mut self, _timeout: Duration) -> Option<OverlayChildMessage> {
            None
        }

        fn drain_events(&mut self) -> Vec<OverlayChildMessage> {
            Vec::new()
        }

        fn try_exit(&mut self) -> Option<i32> {
            Some(self.0)
        }

        fn terminate(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn wait_exit(&mut self, _timeout: Duration) -> Option<i32> {
            Some(self.0)
        }

        fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure> {
            Ok(())
        }

        fn counters(&self) -> OverlayChildCounters {
            OverlayChildCounters::default()
        }
    }

    struct ExitedOverlayFactory(i32);

    impl OverlayChildFactory for ExitedOverlayFactory {
        fn prepare(&self, _manifest: &OverlayManifest) -> Result<PathBuf, OverlayProcessFailure> {
            Ok(PathBuf::from("fake-overlay.exe"))
        }

        fn spawn(
            &self,
            _request: &OverlaySpawn,
        ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure> {
            Ok(Box::new(ExitedOverlayHandle(self.0)))
        }
    }

    const ENV_FAKE_OVERLAY: &str = "HEX_VRC_FAKE_OVERLAY_CHILD";

    /// The fake-overlay-child example binary, built by `cargo test` alongside
    /// the test binaries (same discovery as the overlay owner tests).
    fn fake_overlay_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("fake_overlay_child{}", std::env::consts::EXE_SUFFIX);
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("examples").join(&name);
            if candidate.exists() {
                return candidate;
            }
        }
        panic!(
            "the fake overlay example is not built; run the full `cargo test` (not --lib) so examples are built (test binary: {})",
            exe.display()
        );
    }

    fn peer_transcript(id: u64, epoch: u64, text: &str) -> PeerTranscript {
        PeerTranscript {
            utterance_id: id,
            capture_epoch: epoch,
            report: TranscriptionReport {
                text: text.into(),
                detected_language: Some("en".into()),
                audio_seconds: 1.0,
                decode_seconds: 0.5,
                real_time_factor: 0.5,
            },
            translation: None,
        }
    }

    fn offline_capture_options(overlay: bool, model: PathBuf) -> CaptureOptions {
        CaptureOptions {
            language: "en".into(),
            duration: Duration::from_secs(1),
            output: None,
            backend: BackendSelection::Cpu,
            offline: true,
            model: Some(model),
            full: false,
            translate: false,
            overlay,
        }
    }

    #[test]
    fn capture_without_overlay_never_adds_an_overlay_stage() {
        let root = TestRoot::new("overlay-disabled");
        let paths = AppPaths::under_root(root.0.join("var"));
        // Offline preparation fails fast on the missing VAD, so capture is
        // skipped; without the flag no overlay stage exists at all and no
        // overlay process is spawned.
        let options = offline_capture_options(false, root.0.join("custom.gguf"));
        let mut builder = ReportBuilder::new("capture");
        run_capture_command(&paths, &options, &mut builder);
        let report = builder.build(json!({}));
        let value = serde_json::to_value(&report).unwrap();
        let names: Vec<&str> = value["stages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stage| stage["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["models", "capture"]);
        assert_eq!(value["stages"][1]["status"], "skipped");
    }

    #[test]
    fn overlay_enabled_with_a_failed_model_preparation_skips_the_stage() {
        let root = TestRoot::new("overlay-skip");
        let paths = AppPaths::under_root(root.0.join("var"));
        let options = offline_capture_options(true, root.0.join("custom.gguf"));
        let mut builder = ReportBuilder::new("capture");
        run_capture_command(&paths, &options, &mut builder);
        let report = builder.build(json!({}));
        let value = serde_json::to_value(&report).unwrap();
        let stages = value["stages"].as_array().unwrap();
        let overlay = stages
            .iter()
            .find(|stage| stage["name"] == "overlay")
            .expect("overlay stage");
        assert_eq!(overlay["status"], "skipped");
        assert!(
            overlay["error"]
                .as_str()
                .unwrap()
                .contains("model preparation failed")
        );
    }

    #[test]
    fn overlay_stage_publishes_transcripts_and_stops_the_fake_child() {
        let _guard = crate::overlay_process::test_support::real_child_lock();
        let root = TestRoot::new("overlay-live");
        let paths = AppPaths::under_root(root.0.join("var"));
        let mut config = overlay_config(&paths);
        config.process = OverlayProcessConfig {
            startup_timeout: Duration::from_secs(5),
            graceful_shutdown_timeout: Duration::from_secs(1),
            kill_exit_timeout: Duration::from_secs(1),
        };
        // The fake child reports the initial revision in its owner status;
        // keep the acceptance deadline out of this short test's way.
        config.bridge.acceptance_timeout = Duration::from_secs(30);
        config.extra_env = vec![(ENV_FAKE_OVERLAY.to_string(), "ready".to_string())];
        let transcripts = vec![
            peer_transcript(1, 1, "peer source"),
            peer_transcript(2, 1, "second peer"),
        ];
        let stage = run_overlay_stage(
            RealOverlayChildFactory::new(fake_overlay_exe()),
            config,
            &transcripts,
            "en",
        );
        assert_eq!(stage.status, StageStatus::Ok, "{:?}", stage.error);
        let data = stage.data.unwrap();
        assert_eq!(data["enabled"], true);
        assert_eq!(data["offered"], 2);
        assert_eq!(data["published"], 2);
        assert_eq!(data["restartUsed"], false);
        assert_eq!(data["shutdownClean"], true);
    }

    #[test]
    fn overlay_stage_maps_a_no_steamvr_startup_to_the_openvr_failure_family() {
        let root = TestRoot::new("overlay-no-steamvr");
        let paths = AppPaths::under_root(root.0.join("var"));
        // The child exits 20 before any event: the OpenVR startup failure
        // family, mapped to its stable reason without a crash.
        let stage = run_overlay_stage(ExitedOverlayFactory(20), overlay_config(&paths), &[], "en");
        assert_eq!(stage.status, StageStatus::Error);
        let error = stage.error.unwrap();
        assert!(error.contains("openvr_init_failed"), "unexpected: {error}");
        let data = stage.data.unwrap();
        assert_eq!(data["enabled"], true);
        assert_eq!(data["published"], 0);
        assert_eq!(data["shutdownClean"], false);
    }

    #[test]
    fn overlay_stage_without_the_packaged_child_fails_cleanly_without_paths() {
        let root = TestRoot::new("overlay-missing-child");
        let paths = AppPaths::under_root(root.0.join("var"));
        let stage = run_overlay_stage(
            RealOverlayChildFactory::packaged(&paths.overlay_dir),
            overlay_config(&paths),
            &[],
            "en",
        );
        assert_eq!(stage.status, StageStatus::Error);
        let error = stage.error.unwrap();
        assert!(error.contains("missing_executable"), "unexpected: {error}");
        // The failure vocabulary never carries the absolute overlay path.
        assert!(
            !error.contains(root.0.to_string_lossy().as_ref()),
            "absolute root leaked: {error}"
        );
        assert!(!error.contains(":\\"), "absolute path leaked: {error}");
    }

    // --- full mode: backend matrix ---

    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn cpu_device() -> DeviceSummary {
        DeviceSummary {
            name: "Test CPU".into(),
            description: "Test CPU".into(),
            kind: "cpu".into(),
            device_type: "cpu".into(),
            device_id: None,
            memory_total: 0,
            memory_free: 0,
        }
    }

    fn vulkan_device(name: &str, device_id: Option<&str>) -> DeviceSummary {
        DeviceSummary {
            name: name.into(),
            description: name.into(),
            kind: "vulkan".into(),
            device_type: "gpu".into(),
            device_id: device_id.map(str::to_owned),
            memory_total: 0,
            memory_free: 0,
        }
    }

    /// A matrix model with scripted per-call transcription failures; every
    /// other call succeeds with a deterministic report.
    #[derive(Default)]
    struct FakeMatrixModel {
        failures: VecDeque<String>,
    }

    impl SpeechTranscriber for FakeMatrixModel {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &transcribe_cpp::CancelToken,
        ) -> Result<TranscriptionReport, String> {
            if let Some(error) = self.failures.pop_front() {
                return Err(error);
            }
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / 16_000.0,
                decode_seconds: 0.25,
                real_time_factor: 0.25 / (samples.len() as f64 / 16_000.0),
            })
        }
    }

    impl BackendModel for FakeMatrixModel {
        fn device_description(&self) -> String {
            "fake device".into()
        }
    }

    fn collected_utterances(ids: &[u64], samples: usize) -> Vec<CollectedUtterance> {
        ids.iter()
            .map(|&id| CollectedUtterance {
                id,
                epoch: 1,
                samples: vec![0.5; samples],
            })
            .collect()
    }

    fn full_capture_options(translate: bool) -> CaptureOptions {
        CaptureOptions {
            full: true,
            translate,
            ..offline_capture_options(false, PathBuf::from("custom.gguf"))
        }
    }

    fn reference_run() -> BackendRun {
        let entry = cpu_entry(None);
        let mut run = BackendRun::new(&entry, Duration::from_millis(1));
        run.device = Some("fake cpu".into());
        run.utterances.push(UtteranceRun {
            id: 1,
            epoch: 1,
            report: TranscriptionReport {
                text: "hello peer".into(),
                detected_language: Some("en".into()),
                audio_seconds: 1.0,
                decode_seconds: 0.5,
                real_time_factor: 0.5,
            },
        });
        run
    }

    #[test]
    fn full_mode_parsing_rules() {
        let parsed = parse_command(&args(&["capture", "--full", "--translate"])).unwrap();
        let ProbeCommand::Capture(options) = parsed else {
            panic!("expected a capture command");
        };
        assert!(options.full);
        assert!(options.translate);
        assert_eq!(options.backend, BackendSelection::Cpu);
        // The full matrix covers every available backend, so a
        // single-backend selection contradicts it.
        assert!(parse_command(&args(&["capture", "--full", "--backend", "vulkan"])).is_err());
        assert!(parse_command(&args(&["capture", "--full", "--backend", "cpu"])).is_err());
        assert!(parse_command(&args(&["capture", "--full", "--device", "0000:01:00.0"])).is_err());
        // Translation is the full report's opt-in and never attaches to the
        // default capture; --full is not a system option.
        assert!(parse_command(&args(&["capture", "--translate"])).is_err());
        assert!(parse_command(&args(&["system", "--full"])).is_err());
    }

    #[test]
    fn the_backend_matrix_covers_cpu_and_every_vulkan_device_with_exact_ids() {
        let (matrix, diagnostics) = backend_matrix(Ok(vec![
            cpu_device(),
            vulkan_device("GPU A", Some("0000:01:00.0")),
            vulkan_device("GPU B", Some("0000:02:00.0")),
        ]));
        assert_eq!(matrix.len(), 3);
        assert_eq!(matrix[0].id, "cpu");
        assert_eq!(matrix[0].selection, BackendSelection::Cpu);
        assert_eq!(matrix[1].id, "vulkan:0000:01:00.0");
        assert_eq!(
            matrix[1].selection,
            BackendSelection::Vulkan {
                device_id: Some("0000:01:00.0".into()),
            }
        );
        assert_eq!(
            matrix[2].selection,
            BackendSelection::Vulkan {
                device_id: Some("0000:02:00.0".into()),
            }
        );
        assert_eq!(diagnostics["vulkanDevices"], 2);
    }

    #[test]
    fn the_backend_matrix_degrades_to_cpu_only_without_vulkan() {
        let (matrix, diagnostics) = backend_matrix(Ok(vec![cpu_device()]));
        assert_eq!(matrix.len(), 1);
        assert_eq!(matrix[0].selection, BackendSelection::Cpu);
        assert_eq!(diagnostics["vulkanDevices"], 0);
        // A failed enumeration is data beside the CPU-only matrix, never a
        // silent drop of the diagnostic.
        let (matrix, diagnostics) = backend_matrix(Err("no backend modules".into()));
        assert_eq!(matrix.len(), 1);
        assert!(
            diagnostics["enumerationError"]
                .as_str()
                .unwrap()
                .contains("no backend modules")
        );
    }

    #[test]
    fn the_backend_matrix_never_loads_the_same_device_twice() {
        let (matrix, _) = backend_matrix(Ok(vec![
            vulkan_device("GPU A", Some("0000:01:00.0")),
            vulkan_device("GPU A again", Some("0000:01:00.0")),
            vulkan_device("id-less A", None),
            vulkan_device("id-less B", None),
        ]));
        let ids: Vec<&str> = matrix.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["cpu", "vulkan:0000:01:00.0", "vulkan"]);
        assert_eq!(
            matrix[2].selection,
            BackendSelection::Vulkan { device_id: None }
        );
    }

    #[test]
    fn the_matrix_runner_passes_each_entrys_exact_selection_to_the_loader() {
        let (matrix, _) = backend_matrix(Ok(vec![
            cpu_device(),
            vulkan_device("GPU A", Some("0000:01:00.0")),
        ]));
        let selections = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&selections);
        let results = run_backend_matrix(
            &matrix,
            &collected_utterances(&[1], 1536),
            "en",
            move |selection| {
                recorded.borrow_mut().push(selection.clone());
                Ok(FakeMatrixModel::default())
            },
        );
        assert_eq!(
            *selections.borrow(),
            vec![
                BackendSelection::Cpu,
                BackendSelection::Vulkan {
                    device_id: Some("0000:01:00.0".into()),
                },
            ]
        );
        assert!(results.iter().all(|run| run.status == BackendRunStatus::Ok));
        assert_eq!(results[0].utterances[0].report.text, "en:1536");
        assert_eq!(results[1].device.as_deref(), Some("fake device"));
    }

    #[test]
    fn a_missing_gpu_degrades_to_data_beside_the_cpu_results() {
        let (matrix, diagnostics) = backend_matrix(Ok(vec![
            cpu_device(),
            vulkan_device("GPU A", Some("0000:01:00.0")),
        ]));
        let results = run_backend_matrix(
            &matrix,
            &collected_utterances(&[1, 2], 1536),
            "en",
            |selection| match selection {
                BackendSelection::Cpu => Ok(FakeMatrixModel::default()),
                BackendSelection::Vulkan { device_id } => Err(format!(
                    "selected Vulkan device is unavailable: {}",
                    device_id.as_deref().unwrap_or("default")
                )),
            },
        );
        assert_eq!(results[0].status, BackendRunStatus::Ok);
        assert_eq!(results[1].status, BackendRunStatus::Error);
        let stage = backends_stage(results, diagnostics, Duration::from_millis(3));
        assert_eq!(stage.status, StageStatus::Ok);
        let data = stage.data.unwrap();
        assert_eq!(data["results"][0]["status"], "ok");
        assert_eq!(data["results"][0]["utterances"][0]["text"], "en:1536");
        assert_eq!(data["results"][1]["status"], "error");
        assert!(
            data["results"][1]["error"]
                .as_str()
                .unwrap()
                .contains("0000:01:00.0")
        );
    }

    #[test]
    fn a_backend_with_some_failed_utterances_is_partial() {
        let matrix = vec![cpu_entry(None)];
        let results =
            run_backend_matrix(&matrix, &collected_utterances(&[1, 2], 1536), "en", |_| {
                let mut model = FakeMatrixModel::default();
                model.failures.push_back("decode blew up".into());
                Ok(model)
            });
        assert_eq!(results[0].status, BackendRunStatus::Partial);
        let stage = backends_stage(results, json!({}), Duration::ZERO);
        assert_eq!(stage.status, StageStatus::Ok);
        let data = stage.data.unwrap();
        assert_eq!(data["results"][0]["status"], "partial");
        assert!(
            data["results"][0]["errors"]
                .as_str()
                .unwrap()
                .contains("decode blew up")
        );
        assert_eq!(
            data["results"][0]["utterances"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn the_backends_stage_fails_only_when_every_backend_failed() {
        let (matrix, diagnostics) = backend_matrix(Ok(vec![
            cpu_device(),
            vulkan_device("GPU A", Some("0000:01:00.0")),
        ]));
        let results = run_backend_matrix::<FakeMatrixModel, _>(
            &matrix,
            &collected_utterances(&[1], 1536),
            "en",
            |_| Err("load exploded".to_string()),
        );
        assert!(
            results
                .iter()
                .all(|run| run.status == BackendRunStatus::Error)
        );
        let stage = backends_stage(results, diagnostics, Duration::ZERO);
        assert_eq!(stage.status, StageStatus::Error);
        assert!(stage.error.unwrap().contains("every backend failed"));
        // A backend whose every utterance failed is an error too.
        let results = run_backend_matrix(
            &matrix[..1],
            &collected_utterances(&[1], 1536),
            "en",
            |_| {
                let mut model = FakeMatrixModel::default();
                model.failures.push_back("nope".into());
                Ok(model)
            },
        );
        assert_eq!(results[0].status, BackendRunStatus::Error);
    }

    #[test]
    fn full_capture_collects_utterance_audio_for_the_matrix() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::TargetExited,
            ])],
            &[0.9, 0.9, 0.9],
            CollectingTranscriber::new(Rc::clone(&sink)),
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        let utterances = collect_utterances(&outcome, &sink);
        assert_eq!(utterances.len(), 1);
        assert_eq!(utterances[0].id, outcome.transcripts[0].utterance_id);
        assert_eq!(utterances[0].samples.len(), 1536);
        let stage = full_capture_stage(
            &outcome,
            Duration::from_secs(60),
            Duration::ZERO,
            &utterances,
        );
        assert_eq!(stage.status, StageStatus::Ok);
        let data = stage.data.unwrap();
        assert_eq!(data["full"], true);
        assert_eq!(data["collectedUtterances"], 1);
        assert!((data["collectedAudioSeconds"].as_f64().unwrap() - 0.096).abs() < 1e-9);
        // ASR results live in the backends stage, never beside the metrics.
        assert!(data.get("asr").is_none());
    }

    // --- full mode: translation ---

    /// A loopback translation provider serving canned responses, one per
    /// accepted connection; `finish` reports how many requests arrived.
    struct TestProvider {
        url: String,
        handle: std::thread::JoinHandle<usize>,
    }

    impl TestProvider {
        fn start(responses: Vec<(u16, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let mut served = 0;
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    read_http_request(&mut stream);
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    served += 1;
                }
                served
            });
            Self {
                url: format!("http://{address}"),
                handle,
            }
        }

        fn finish(self) -> usize {
            self.handle.join().unwrap()
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let content_length = headers
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request body");
            bytes.extend_from_slice(&buffer[..read]);
        }
    }

    fn openai_body(text: &str) -> String {
        format!(
            "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
            serde_json::to_string(text).unwrap()
        )
    }

    fn copy_dir(source: &Path, target: &Path) {
        fs::create_dir_all(target).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let destination = target.join(entry.file_name());
            if entry.path().is_dir() {
                copy_dir(&entry.path(), &destination);
            } else {
                fs::copy(entry.path(), &destination).unwrap();
            }
        }
    }

    /// Portable paths with the real prompt assets and translation settings
    /// naming the given loopback providers; the API keys live only in the
    /// secrets file.
    fn translation_paths(root: &TestRoot, primary_url: &str, backup_url: Option<&str>) -> AppPaths {
        let paths = AppPaths::under_root(root.0.join("var"));
        copy_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
            &paths.prompts_dir,
        );
        let mut providers = serde_json::json!({
            "primary": {
                "protocol": "openai",
                "base_url": primary_url,
                "model": "translation-model",
                "secret": "translation_primary"
            }
        });
        if let Some(backup_url) = backup_url {
            providers["backup"] = serde_json::json!({
                "protocol": "openai",
                "base_url": backup_url,
                "model": "translation-model",
                "secret": "translation_backup"
            });
        }
        fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "peer_target_language": "ru",
                    "providers": providers,
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {
                    "translation_primary": "sk-probe-primary",
                    "translation_backup": "sk-probe-backup"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        paths
    }

    #[test]
    fn translation_is_skipped_without_the_explicit_opt_in() {
        let root = TestRoot::new("full-translate-off");
        let paths = AppPaths::under_root(root.0.join("var"));
        let reference = reference_run();
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(false), Some(&reference));
        assert_eq!(stage.status, StageStatus::Skipped);
        assert!(translations.is_empty());
    }

    #[test]
    fn translation_is_skipped_without_a_configured_provider_and_never_touches_the_network() {
        let root = TestRoot::new("full-translate-unconfigured");
        // No settings, no secrets, and no prompts: reaching prompt loading or
        // a provider would turn this into an error, so `skipped` proves
        // nothing was built that could touch the network.
        let paths = AppPaths::under_root(root.0.join("var"));
        let reference = reference_run();
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(true), Some(&reference));
        assert_eq!(stage.status, StageStatus::Skipped);
        assert!(
            stage
                .error
                .unwrap()
                .contains("no translation provider is configured")
        );
        assert!(translations.is_empty());
    }

    #[test]
    fn translation_is_skipped_when_no_backend_produced_results() {
        let root = TestRoot::new("full-translate-no-reference");
        let paths = AppPaths::under_root(root.0.join("var"));
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(true), None);
        assert_eq!(stage.status, StageStatus::Skipped);
        assert!(translations.is_empty());
    }

    #[test]
    fn configured_peer_translation_lands_in_the_report_without_secrets() {
        let root = TestRoot::new("full-translate-live");
        let server = TestProvider::start(vec![(200, openai_body("privet"))]);
        let paths = translation_paths(&root, &server.url, None);
        let reference = reference_run();
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(true), Some(&reference));
        assert_eq!(stage.status, StageStatus::Ok, "{:?}", stage.error);
        let data = stage.data.unwrap();
        assert_eq!(data["requested"], true);
        assert_eq!(data["referenceBackend"], "cpu");
        assert_eq!(data["translated"], 1);
        assert_eq!(data["failed"], 0);
        assert_eq!(data["utterances"][0]["translation"]["text"], "privet");
        assert_eq!(data["utterances"][0]["translation"]["provider"], "primary");
        assert_eq!(
            data["utterances"][0]["translation"]["targetLanguage"],
            "Russian"
        );
        assert_eq!(server.finish(), 1);
        // The overlay-facing transcripts carry the same translation.
        let transcripts = reference_transcripts(Some(&reference), &translations);
        assert_eq!(transcripts.len(), 1);
        assert_eq!(transcripts[0].report.text, "hello peer");
        let translation = transcripts[0]
            .translation
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(translation.text, "privet");
        // Neither the API key nor the endpoint appears in the stage.
        let text = serde_json::to_string(&data).unwrap();
        assert!(!text.contains("sk-probe-primary"));
        assert!(!text.contains("127.0.0.1"));
    }

    #[test]
    fn translation_falls_back_to_the_backup_provider_with_sanitized_errors() {
        let root = TestRoot::new("full-translate-backup");
        // The primary's error body echoes the API key; the sanitized error
        // vocabulary must never carry it into the report.
        let primary = TestProvider::start(vec![(
            503,
            "{\"error\":{\"message\":\"sk-probe-primary\"}}".into(),
        )]);
        let backup = TestProvider::start(vec![(200, openai_body("privet"))]);
        let paths = translation_paths(&root, &primary.url, Some(&backup.url));
        let reference = reference_run();
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(true), Some(&reference));
        assert_eq!(stage.status, StageStatus::Ok, "{:?}", stage.error);
        let data = stage.data.unwrap();
        assert_eq!(data["translated"], 1);
        assert_eq!(data["utterances"][0]["translation"]["provider"], "backup");
        assert_eq!(primary.finish(), 1);
        assert_eq!(backup.finish(), 1);
        let text = serde_json::to_string(&data).unwrap();
        assert!(!text.contains("sk-probe-primary"));
        assert!(!text.contains("sk-probe-backup"));
        assert_eq!(translations.len(), 1);
    }

    #[test]
    fn total_provider_failure_is_a_sanitized_per_utterance_error() {
        let root = TestRoot::new("full-translate-fail");
        let primary = TestProvider::start(vec![(500, "boom".into())]);
        let paths = translation_paths(&root, &primary.url, None);
        let reference = reference_run();
        let (stage, translations) =
            full_translation_stage(&paths, &full_capture_options(true), Some(&reference));
        // Provider failures are per-utterance data beside the preserved
        // source text, never a stage failure and never a fallback.
        assert_eq!(stage.status, StageStatus::Ok, "{:?}", stage.error);
        let data = stage.data.unwrap();
        assert_eq!(data["translated"], 0);
        assert_eq!(data["failed"], 1);
        assert_eq!(data["utterances"][0]["translation"], Value::Null);
        let error = data["utterances"][0]["translationError"].as_str().unwrap();
        assert!(error.contains("HTTP status 500"), "unexpected: {error}");
        assert!(!error.contains("sk-probe-primary"));
        let transcripts = reference_transcripts(Some(&reference), &translations);
        assert_eq!(transcripts[0].report.text, "hello peer");
        assert!(transcripts[0].translation.as_ref().unwrap().is_err());
        assert_eq!(primary.finish(), 1);
    }

    // --- full mode: report structure ---

    #[test]
    fn full_mode_skips_the_matrix_stages_when_model_preparation_fails() {
        let root = TestRoot::new("full-skip");
        let paths = AppPaths::under_root(root.0.join("var"));
        let mut options = offline_capture_options(true, root.0.join("custom.gguf"));
        options.full = true;
        let mut builder = ReportBuilder::new("capture");
        run_capture_command(&paths, &options, &mut builder);
        let report = builder.build(json!({}));
        let value = serde_json::to_value(&report).unwrap();
        let stages = value["stages"].as_array().unwrap();
        let names: Vec<&str> = stages
            .iter()
            .map(|stage| stage["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["models", "capture", "backends", "translation", "overlay"]
        );
        for stage in &stages[1..] {
            assert_eq!(stage["status"], "skipped");
        }
    }

    #[test]
    fn the_full_report_has_per_backend_metrics_and_translation_status() {
        let root = TestRoot::new("UserName-full-report");
        let paths = AppPaths::under_root(root.0.join("var"));
        let sink = Rc::new(RefCell::new(Vec::new()));
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::TargetExited,
            ])],
            &[0.9, 0.9, 0.9],
            CollectingTranscriber::new(Rc::clone(&sink)),
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        let utterances = collect_utterances(&outcome, &sink);
        let (matrix, diagnostics) = backend_matrix(Ok(vec![
            cpu_device(),
            vulkan_device("GPU A", Some("0000:01:00.0")),
        ]));
        let results = run_backend_matrix(&matrix, &utterances, "en", |selection| match selection {
            BackendSelection::Cpu => Ok(FakeMatrixModel::default()),
            BackendSelection::Vulkan { .. } => {
                Err("selected Vulkan device is unavailable".to_string())
            }
        });
        let reference = results
            .iter()
            .position(|run| run.status != BackendRunStatus::Error)
            .map(|index| &results[index]);
        let (translation, _) =
            full_translation_stage(&paths, &full_capture_options(false), reference);
        let mut builder = ReportBuilder::new("capture");
        builder.push(full_capture_stage(
            &outcome,
            Duration::from_secs(60),
            Duration::ZERO,
            &utterances,
        ));
        builder.push(backends_stage(results, diagnostics, Duration::ZERO));
        builder.push(translation);
        let report = builder.build(log_refs(&paths));
        assert_eq!(report.status, ReportStatus::Ok);
        let value = serde_json::to_value(&report).unwrap();
        let names: Vec<&str> = value["stages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stage| stage["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["capture", "backends", "translation"]);
        let capture = &value["stages"][0]["data"];
        assert_eq!(capture["full"], true);
        assert_eq!(capture["collectedUtterances"], 1);
        assert!(capture.get("asr").is_none());
        let backends = &value["stages"][1]["data"];
        assert_eq!(backends["vulkanDevices"], 1);
        assert_eq!(backends["results"][0]["id"], "cpu");
        assert_eq!(backends["results"][0]["backend"], "cpu");
        assert_eq!(backends["results"][0]["status"], "ok");
        assert!(backends["results"][0]["loadMs"].as_u64().is_some());
        assert_eq!(backends["results"][0]["utterances"][0]["text"], "en:1536");
        assert!(
            backends["results"][0]["meanRealTimeFactor"]
                .as_f64()
                .unwrap()
                > 0.0
        );
        assert_eq!(backends["results"][1]["id"], "vulkan:0000:01:00.0");
        assert_eq!(backends["results"][1]["deviceId"], "0000:01:00.0");
        assert_eq!(backends["results"][1]["status"], "error");
        assert_eq!(value["stages"][2]["status"], "skipped");
        // Positive zeros only, and no absolute paths or user segments.
        let text = serde_json::to_string(&value).unwrap();
        assert!(!text.contains("-0.0"), "negative zero leaked: {text}");
        assert!(!text.contains("UserName"), "user segment leaked: {text}");
        assert!(!text.contains(":\\"), "absolute path leaked: {text}");
    }

    // --- privacy ---

    /// A failing model destination (for example `InvalidDestination`) embeds
    /// the absolute installed path in the error; the preparation records must
    /// carry the same scrubbed portable reference as pipeline-load errors.
    /// The destinations are directories, so preparation fails before any
    /// network access.
    #[test]
    fn model_preparation_errors_never_leak_absolute_paths() {
        let root = TestRoot::new("UserName-prepare-scrub");
        let paths = AppPaths::under_root(root.0.join("var"));
        let vad_path = default_vad_path(&paths.models_dir);
        let whisper_path = WHISPER_LARGE_V3_TURBO.installed_path(&paths.models_dir);
        fs::create_dir_all(&vad_path).unwrap();
        fs::create_dir_all(&whisper_path).unwrap();
        let options = CaptureOptions {
            language: "en".into(),
            duration: Duration::from_secs(1),
            output: None,
            backend: BackendSelection::Cpu,
            offline: false,
            model: None,
            full: false,
            translate: false,
            overlay: false,
        };
        let (stage, _, asr_path) = prepare_models(&paths, &options);
        assert_eq!(stage.status, StageStatus::Error);
        assert!(asr_path.is_none());
        let data = stage.data.unwrap();
        let records = data["models"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        for record in records {
            let error = record["error"].as_str().unwrap();
            assert!(
                error.contains("invalid model destination"),
                "expected the destination failure: {error}"
            );
            assert!(
                !error.contains(root.0.to_string_lossy().as_ref()),
                "absolute root leaked: {error}"
            );
            assert!(!error.contains("UserName"), "user segment leaked: {error}");
        }
        // The scrubbed references are the portable relative paths.
        assert!(
            records[0]["error"]
                .as_str()
                .unwrap()
                .contains("models/vad/silero-vad-v6.2-F32.gguf"),
            "relative VAD reference missing: {}",
            records[0]["error"]
        );
        assert!(
            records[1]["error"]
                .as_str()
                .unwrap()
                .contains("models/asr/whisper-large-v3-turbo-Q8_0.gguf"),
            "relative ASR reference missing: {}",
            records[1]["error"]
        );
    }

    /// Serializing a full report must never leak absolute paths or
    /// user-identifying directory segments.
    #[test]
    fn reports_never_contain_absolute_paths_or_user_segments() {
        let root = TestRoot::new("UserName-privacy");
        let paths = AppPaths::under_root(root.0.join("var"));
        let mut builder = ReportBuilder::new("capture");
        builder.push(provenance_stage());
        builder.push(models_presence_stage(&paths));
        let (snapshot, stage) = collect_snapshot(&root.0.join("missing-helper.exe"));
        builder.push(stage);
        builder.push(steamvr_stage(&snapshot));
        let (mut adapter, mut pipeline) = capture_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::TargetExited,
            ])],
            &[0.9, 0.9, 0.9],
            StubTranscriber,
        );
        let outcome = run_capture_stage(&mut adapter, &mut pipeline, Duration::from_secs(60));
        builder.push(capture_stage(
            outcome,
            Duration::from_secs(60),
            Duration::ZERO,
        ));
        let report = builder.build(log_refs(&paths));
        let text = serde_json::to_string(&report).unwrap();
        assert!(!text.contains("UserName"), "user segment leaked: {text}");
        assert!(
            !text.contains(&root.0.to_string_lossy().replace('/', "\\")),
            "absolute root leaked: {text}"
        );
        assert!(!text.contains(":\\\\"), "absolute path leaked: {text}");
        assert!(!text.contains("C:/"), "absolute path leaked: {text}");
    }
}
