use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use hex_vrc::domain::AudioChunk;
use hex_vrc::locale::UiLanguage;
use hex_vrc::logging::Logging;
use hex_vrc::model_catalog::{ModelDefinition, prepare};
use hex_vrc::model_download::ModelProvider;
use hex_vrc::osc_chatbox::{
    Channel, ChatboxEvent, ChatboxPaginator, PAGE_INTERVAL, SystemClock, UdpOscSender,
};
use hex_vrc::overlay::{OverlaySink, OverlaySinkConfig};
use hex_vrc::overlay_process::RealOverlayChildFactory;
use hex_vrc::paths::AppPaths;
use hex_vrc::peer_capture::{
    PeerCaptureAdapter, PeerCaptureHelperFactory, PeerCaptureStarted, PeerCaptureTarget,
    PeerRunEnd, PeerSampleEncoding,
};
use hex_vrc::peer_native::{
    NativePeerFactory, NativeProcessSnapshotPort, detect_platform_support, peer_helper_path,
};
use hex_vrc::peer_pipeline::{PeerPipeline, PeerTranscript, load as load_peer_pipeline};
use hex_vrc::peer_resolver::{PeerResolver, ProcessSnapshotPort};
use hex_vrc::probe_client::{self, ProbeMode, ProbeRequest};
use hex_vrc::prompt::{InputChannel, PromptSet};
use hex_vrc::resample::resample;
use hex_vrc::scene_log::{SceneLogConfig, SceneLogWorker, default_vrchat_log_directory};
use hex_vrc::secret::SecretsFile;
use hex_vrc::self_pipeline::{
    PipelineError, SpeechTranscriber, TranslationStage, UtteranceTranscript, default_vad_path,
    load as load_pipeline,
};
use hex_vrc::settings::SettingsStore;
use hex_vrc::transcribe::{BackendSelection, GgufModel};
use hex_vrc::translate::{ProviderConfig, TranslationProtocol, Translator};
use hex_vrc::vad_runtime::FrameEngine;
use hex_vrc::wav::decode_mono_path;
use serde::Deserialize;
use transcribe_cpp::CancelToken;

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    StatusJson,
    PrepareModel {
        model: String,
        provider: ModelProvider,
    },
    Transcribe {
        model: PathBuf,
        input: PathBuf,
        language: String,
        backend: BackendSelection,
        use_vad: bool,
        translate: bool,
        osc_address: Option<SocketAddr>,
        overlay: bool,
        overlay_dir: Option<PathBuf>,
    },
    PeerTranscribe {
        model: PathBuf,
        language: String,
        backend: BackendSelection,
        duration: Duration,
        helper: Option<PathBuf>,
        translate: bool,
        overlay: bool,
        overlay_dir: Option<PathBuf>,
    },
    /// Passthrough to the optional external hex-vrc-probe component.
    Probe(ProbeRequest),
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_command(&arguments) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}\n");
            print_usage();
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Probe(request) => run_probe_passthrough(&request),
        command => match run(command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("hex-vrc: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Run the optional external probe and pass through its exit code. A missing
/// probe or a failed supervision is a clear error that affects nothing else;
/// the probe is never started except by this explicit command.
fn run_probe_passthrough(request: &ProbeRequest) -> ExitCode {
    let paths = match AppPaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("hex-vrc: {error}");
            return ExitCode::FAILURE;
        }
    };
    match probe_client::run(request, &paths) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("hex-vrc: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_command(arguments: &[String]) -> Result<Command, String> {
    match arguments {
        [] => Ok(Command::Help),
        [command] if command == "--help" || command == "-h" => Ok(Command::Help),
        [command] if command == "--version" => Ok(Command::Version),
        [command, format] if command == "status" && format == "--json" => Ok(Command::StatusJson),
        [command, ..] if command == "prepare" => parse_prepare(&arguments[1..]),
        [command, ..] if command == "transcribe" => parse_transcribe(&arguments[1..]),
        [command, ..] if command == "peer-transcribe" => parse_peer_transcribe(&arguments[1..]),
        [command, ..] if command == "probe" => parse_probe(&arguments[1..]),
        _ => Err(format!("unsupported arguments: {}", arguments.join(" "))),
    }
}

/// `probe [system|capture]`: typed passthrough to the optional external
/// hex-vrc-probe component. Only the argument shape is parsed here; option
/// values are forwarded verbatim and validated by the probe itself, so its
/// JSON report and exit-code contract pass through unchanged.
fn parse_probe(arguments: &[String]) -> Result<Command, String> {
    let mut request = ProbeRequest::default();
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "system" if index == 0 => {
                request.mode = ProbeMode::System;
                index += 1;
            }
            "capture" if index == 0 => {
                request.mode = ProbeMode::Capture;
                index += 1;
            }
            "--language" => {
                request.language = Some(required_value(arguments, index, "--language")?.to_owned());
                index += 2;
            }
            "--duration" => {
                let value = required_value(arguments, index, "--duration")?;
                request.duration = Some(parse_whole_seconds(value, "--duration")?);
                index += 2;
            }
            "--output" => {
                request.output = Some(PathBuf::from(required_value(arguments, index, "--output")?));
                index += 2;
            }
            "--timeout" => {
                let value = required_value(arguments, index, "--timeout")?;
                let seconds = parse_whole_seconds(value, "--timeout")?;
                if seconds == 0 || seconds > probe_client::MAX_TIMEOUT.as_secs() {
                    return Err(format!(
                        "--timeout must be between 1 and {} seconds",
                        probe_client::MAX_TIMEOUT.as_secs()
                    ));
                }
                request.timeout = Duration::from_secs(seconds);
                index += 2;
            }
            value => return Err(format!("unknown probe option: {value}")),
        }
    }
    Ok(Command::Probe(request))
}

fn parse_whole_seconds(value: &str, option: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| format!("{option} is not a whole number of seconds: {value}"))
}

fn parse_prepare(arguments: &[String]) -> Result<Command, String> {
    let mut model = None;
    let mut provider = ModelProvider::HuggingFace;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--source" => {
                provider = match required_value(arguments, index, "--source")? {
                    "huggingface" | "hf" => ModelProvider::HuggingFace,
                    "modelscope" | "ms" => ModelProvider::ModelScope,
                    _ => return Err("source must be huggingface or modelscope".into()),
                };
                index += 2;
            }
            value if value.starts_with('-') => return Err(format!("unknown option: {value}")),
            value => {
                if model.is_some() {
                    return Err("prepare accepts exactly one model id".into());
                }
                model = Some(value.to_owned());
                index += 1;
            }
        }
    }
    Ok(Command::PrepareModel {
        model: model.ok_or("a model id is required")?,
        provider,
    })
}

fn parse_transcribe(arguments: &[String]) -> Result<Command, String> {
    let mut model = None;
    let mut input = None;
    let mut language = None;
    let mut backend = "cpu";
    let mut use_vad = false;
    let mut translate = false;
    let mut osc_address = None;
    let mut overlay = false;
    let mut overlay_dir = None;
    let mut device = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--model" => {
                model = Some(PathBuf::from(required_value(arguments, index, "--model")?));
                index += 2;
            }
            "--language" => {
                language = Some(required_value(arguments, index, "--language")?.to_owned());
                index += 2;
            }
            "--backend" => {
                backend = required_value(arguments, index, "--backend")?;
                index += 2;
            }
            "--device" => {
                device = Some(required_value(arguments, index, "--device")?.to_owned());
                index += 2;
            }
            "--vad" => {
                use_vad = true;
                index += 1;
            }
            "--translate" => {
                translate = true;
                index += 1;
            }
            "--osc" => {
                osc_address.get_or_insert(hex_vrc::osc_chatbox::DEFAULT_DESTINATION);
                index += 1;
            }
            "--osc-address" => {
                let value = required_value(arguments, index, "--osc-address")?;
                let address = value
                    .parse::<SocketAddr>()
                    .map_err(|_| format!("--osc-address is not a socket address: {value}"))?;
                osc_address = Some(address);
                index += 2;
            }
            "--overlay" => {
                overlay = true;
                index += 1;
            }
            "--overlay-dir" => {
                overlay_dir = Some(PathBuf::from(required_value(
                    arguments,
                    index,
                    "--overlay-dir",
                )?));
                index += 2;
            }
            value if value.starts_with('-') => return Err(format!("unknown option: {value}")),
            value => {
                if input.is_some() {
                    return Err("transcribe accepts exactly one WAV input".into());
                }
                input = Some(PathBuf::from(value));
                index += 1;
            }
        }
    }
    let backend = parse_backend(backend, device)?;
    // The overlay maps completed pipeline utterances, so like --translate and
    // --osc it needs the self pipeline; the directory override alone never
    // spawns a process.
    if overlay && !use_vad {
        return Err("--overlay requires --vad (the self pipeline)".into());
    }
    if overlay_dir.is_some() && !overlay {
        return Err("--overlay-dir requires --overlay".into());
    }
    Ok(Command::Transcribe {
        model: model.ok_or("--model is required")?,
        input: input.ok_or("one WAV input is required")?,
        language: language.ok_or("--language is required")?,
        backend,
        use_vad,
        translate,
        osc_address,
        overlay,
        overlay_dir,
    })
}

/// Default bounded capture duration for `peer-transcribe`.
const DEFAULT_PEER_DURATION_SECONDS: u64 = 10;

/// Upper bound for `peer-transcribe --duration`; the smoke is always
/// time-bounded, never an unbounded wait.
const MAX_PEER_DURATION_SECONDS: u64 = 300;

/// Parse the shared `--backend`/`--device` pair. CPU is the baseline;
/// Vulkan takes an optional persistent PCI device id, and a device without
/// Vulkan is a usage error rather than a silent CPU fallback.
fn parse_backend(backend: &str, device: Option<String>) -> Result<BackendSelection, String> {
    match backend {
        "cpu" if device.is_none() => Ok(BackendSelection::Cpu),
        "cpu" => Err("--device requires --backend vulkan".into()),
        "vulkan" => Ok(BackendSelection::Vulkan { device_id: device }),
        _ => Err("backend must be cpu or vulkan".into()),
    }
}

/// Parse the bounded peer capture duration: whole seconds within
/// `1..=MAX_PEER_DURATION_SECONDS`.
fn parse_peer_duration(value: &str) -> Result<Duration, String> {
    let seconds: u64 = value
        .parse()
        .map_err(|_| format!("--duration is not a whole number of seconds: {value}"))?;
    if !(1..=MAX_PEER_DURATION_SECONDS).contains(&seconds) {
        return Err(format!(
            "--duration must be between 1 and {MAX_PEER_DURATION_SECONDS} seconds"
        ));
    }
    Ok(Duration::from_secs(seconds))
}

/// `peer-transcribe`: one bounded VRChat process-capture smoke run that
/// prints peer source-text JSON. There is no WAV input and no OSC: peer
/// output never reaches the Chatbox. Translation is explicitly opt-in
/// through `--translate`; without it no peer text leaves the machine.
fn parse_peer_transcribe(arguments: &[String]) -> Result<Command, String> {
    let mut model = None;
    let mut language = None;
    let mut backend = "cpu";
    let mut device = None;
    let mut duration = Duration::from_secs(DEFAULT_PEER_DURATION_SECONDS);
    let mut helper = None;
    let mut translate = false;
    let mut overlay = false;
    let mut overlay_dir = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--model" => {
                model = Some(PathBuf::from(required_value(arguments, index, "--model")?));
                index += 2;
            }
            "--language" => {
                language = Some(required_value(arguments, index, "--language")?.to_owned());
                index += 2;
            }
            "--backend" => {
                backend = required_value(arguments, index, "--backend")?;
                index += 2;
            }
            "--device" => {
                device = Some(required_value(arguments, index, "--device")?.to_owned());
                index += 2;
            }
            "--duration" => {
                duration = parse_peer_duration(required_value(arguments, index, "--duration")?)?;
                index += 2;
            }
            "--helper" => {
                helper = Some(PathBuf::from(required_value(arguments, index, "--helper")?));
                index += 2;
            }
            "--translate" => {
                translate = true;
                index += 1;
            }
            "--overlay" => {
                overlay = true;
                index += 1;
            }
            "--overlay-dir" => {
                overlay_dir = Some(PathBuf::from(required_value(
                    arguments,
                    index,
                    "--overlay-dir",
                )?));
                index += 2;
            }
            value if value.starts_with('-') => return Err(format!("unknown option: {value}")),
            value => return Err(format!("unexpected positional argument: {value}")),
        }
    }
    if overlay_dir.is_some() && !overlay {
        return Err("--overlay-dir requires --overlay".into());
    }
    Ok(Command::PeerTranscribe {
        model: model.ok_or("--model is required")?,
        language: language.ok_or("--language is required")?,
        backend: parse_backend(backend, device)?,
        duration,
        helper,
        translate,
        overlay,
        overlay_dir,
    })
}

fn required_value<'a>(
    arguments: &'a [String],
    index: usize,
    option: &str,
) -> Result<&'a str, String> {
    arguments
        .get(index + 1)
        .map(String::as_str)
        .ok_or_else(|| format!("{option} requires a value"))
}

/// Process logging for the runtime commands (`transcribe`,
/// `peer-transcribe`): the existing bounded JSON logger writing to the
/// portable `logs/` directory at the persisted `logging.mode`. Best-effort
/// by design — a failure to initialize is a concise stderr warning and never
/// prevents an otherwise valid run, and log records go only to the file and
/// stderr, so the stdout JSON envelope is never interleaved. Status and the
/// other commands keep no logger. Dropping the guard flushes and shuts the
/// logger down, a bounded teardown.
struct RuntimeLogging {
    logging: Option<Logging>,
}

impl RuntimeLogging {
    /// Discover the portable paths and start logging; any failure along the
    /// way degrades to no logger with a stderr warning.
    fn start() -> Self {
        let paths = match AppPaths::discover() {
            Ok(paths) => paths,
            Err(error) => {
                eprintln!("hex-vrc: logging is unavailable: {error}");
                return Self { logging: None };
            }
        };
        Self::start_at(&paths)
    }

    /// Start logging under already-discovered portable paths, reading the
    /// persisted `logging.mode` from the resilient settings store. The mode
    /// defaults to `normal` when settings are absent or unreadable.
    fn start_at(paths: &AppPaths) -> Self {
        let mode = SettingsStore::load(&paths.settings_file)
            .settings()
            .logging
            .mode;
        match Logging::init(&paths.logs_dir, mode) {
            Ok(logging) => Self {
                logging: Some(logging),
            },
            Err(error) => {
                eprintln!("hex-vrc: logging could not be initialized: {error}");
                Self { logging: None }
            }
        }
    }
}

impl Drop for RuntimeLogging {
    fn drop(&mut self) {
        if let Some(logging) = &self.logging {
            logging.flush();
            logging.shutdown();
        }
    }
}

fn run(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Help => print_usage(),
        Command::Version => println!("{}", env!("CARGO_PKG_VERSION")),
        // The probe passthrough returns the child's exit code and is
        // dispatched in main() before run(); reaching this arm is a
        // composition error, not a user error.
        Command::Probe(_) => {
            return Err("the probe passthrough is dispatched before run".into());
        }
        Command::StatusJson => {
            let paths = AppPaths::discover()?;
            println!(
                "{}",
                serde_json::json!({
                    "schema": "hex-vrc-status-v1",
                    "status": "foundation",
                    "version": env!("CARGO_PKG_VERSION"),
                    "portable": true,
                    "portableRoot": paths.portable_root,
                    "installationRoot": paths.installation_root,
                    "prompts": paths.prompts_dir,
                    "native": paths.native_dir,
                    "overlay": paths.overlay_dir,
                    "settings": paths.settings_file,
                    "secrets": paths.secrets_file,
                    "secretsEncryption": "none",
                    "models": paths.models_dir,
                    "logs": paths.logs_dir,
                    "pipelineRunning": false
                })
            );
        }
        Command::PrepareModel { model, provider } => {
            let paths = AppPaths::discover()?;
            let definition = ModelDefinition::by_id(&model)
                .ok_or_else(|| format!("unknown model id: {model}"))?;
            let preparation = prepare(
                definition,
                provider,
                &paths.models_dir,
                &std::sync::atomic::AtomicBool::new(false),
            )?;
            println!(
                "{}",
                serde_json::json!({
                    "schema": "hex-vrc-model-preparation-v1",
                    "model": model,
                    "provider": match provider {
                        ModelProvider::HuggingFace => "huggingface",
                        ModelProvider::ModelScope => "modelscope",
                    },
                    "action": match preparation.action {
                        hex_vrc::model_catalog::PreparationAction::AlreadyVerified => "already-verified",
                        hex_vrc::model_catalog::PreparationAction::Downloaded => "downloaded",
                    },
                    "path": preparation.path,
                    "bytes": preparation.verification.bytes,
                    "sha256": preparation.verification.sha256
                })
            );
        }
        Command::Transcribe {
            model,
            input,
            language,
            backend,
            use_vad,
            translate,
            osc_address,
            overlay,
            overlay_dir,
        } => {
            let _logging = RuntimeLogging::start();
            let decoded = decode_mono_path(&input)?;
            let source_rate = decoded.sample_rate;
            let samples = resample(&decoded.samples, source_rate)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if use_vad {
                let paths = AppPaths::discover()?;
                let vad_path = default_vad_path(&paths.models_dir);
                let (translation, mut scene_worker) = opt_in_translation(
                    translate,
                    &paths,
                    &language,
                    false,
                    &peer_helper_path(&paths.native_dir),
                    default_vrchat_log_directory(),
                )?;
                let mut pipeline = load_pipeline(
                    &vad_path,
                    &model,
                    backend,
                    true,
                    language.clone(),
                    translation,
                )?;
                // A failed push/flush still carries the utterances that
                // completed before the failure; merge them so they are
                // published and emitted before the failure is reported.
                let mut completed = Vec::new();
                let mut failures = Vec::new();
                let mut merge =
                    |result: Result<Vec<UtteranceTranscript>, PipelineError>| match result {
                        Ok(mut utterances) => completed.append(&mut utterances),
                        Err(error) => {
                            completed.extend(error.completed);
                            failures.push(error.error);
                        }
                    };
                merge(pipeline.push_samples(&samples));
                merge(pipeline.flush());
                // Every utterance has been translated; the scene worker is no
                // longer needed and is stopped before output and teardown.
                if let Some(worker) = &mut scene_worker {
                    worker.shutdown();
                }
                let osc_error = match osc_address {
                    Some(destination) => publish_chatbox(&completed, destination).err(),
                    None => None,
                };
                // The overlay opt-in maps the completed utterances after the
                // final ASR/translation, flushes, and stops before the JSON
                // envelope is printed; OSC stays independent of it.
                let overlay_errors = if overlay {
                    publish_self_overlay(
                        &completed,
                        &language,
                        OverlayOptions {
                            enabled: overlay,
                            dir: overlay_dir.as_deref(),
                        },
                    )
                } else {
                    Vec::new()
                };
                let utterances: Vec<_> = completed
                    .iter()
                    .map(|utterance| utterance_json(utterance, &language, translate))
                    .collect();
                let mut envelope = serde_json::json!({
                    "schema": "hex-vrc-self-pipeline-v1",
                    "sourceSampleRate": source_rate,
                    "normalizedSampleRate": 16_000,
                    "utterances": utterances
                });
                if !failures.is_empty()
                    && let Some(object) = envelope.as_object_mut()
                {
                    object.insert(
                        "pipelineError".into(),
                        serde_json::json!(failures.join("; ")),
                    );
                }
                let mut output_errors = failures;
                if let Some(error) = osc_error {
                    if let Some(object) = envelope.as_object_mut() {
                        object.insert("oscError".into(), serde_json::json!(error));
                    }
                    output_errors.push(error);
                }
                if !overlay_errors.is_empty() {
                    if let Some(object) = envelope.as_object_mut() {
                        object.insert(
                            "overlayError".into(),
                            serde_json::json!(overlay_errors.join("; ")),
                        );
                    }
                    output_errors.extend(overlay_errors);
                }
                println!("{envelope}");
                if !output_errors.is_empty() {
                    return Err(output_errors.join("; ").into());
                }
            } else {
                if translate {
                    return Err("--translate requires --vad (the self pipeline)".into());
                }
                if osc_address.is_some() {
                    return Err("--osc requires --vad (the self pipeline)".into());
                }
                let mut model = GgufModel::load(&model, backend)?;
                let report = model.transcribe(&samples, &language, &CancelToken::new())?;
                println!(
                    "{}",
                    serde_json::json!({
                        "schema": "hex-vrc-transcript-v1",
                        "text": report.text,
                        "detectedLanguage": report.detected_language,
                        "requestedLanguage": language,
                        "sourceSampleRate": source_rate,
                        "normalizedSampleRate": 16_000,
                        "audioSeconds": report.audio_seconds,
                        "decodeSeconds": report.decode_seconds,
                        "realTimeFactor": report.real_time_factor,
                        "device": model.model_description()
                    })
                );
            }
        }
        Command::PeerTranscribe {
            model,
            language,
            backend,
            duration,
            helper,
            translate,
            overlay,
            overlay_dir,
        } => {
            let _logging = RuntimeLogging::start();
            run_peer_transcribe(
                &model,
                &language,
                backend,
                duration,
                helper.as_deref(),
                translate,
                OverlayOptions {
                    enabled: overlay,
                    dir: overlay_dir.as_deref(),
                },
            )?;
        }
    }
    Ok(())
}

/// Pause between nonblocking capture polls.
const PEER_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Most pipeline error strings kept for the envelope; further failures are
/// counted so a persistently failing stage cannot grow the JSON without
/// bound.
const MAX_PIPELINE_ERRORS: usize = 8;

/// Longest diagnostic string placed in the envelope. Helper, VAD, and ASR
/// messages never carry audio, transcripts, or credentials; the bound keeps
/// a broken helper from growing the JSON without limit.
const MAX_ERROR_CHARS: usize = 300;

/// Everything one bounded peer smoke run produced. Completed transcripts
/// are immutable: capture, run-end, and pipeline failures are recorded
/// beside them and never discard or rewrite them.
#[derive(Default)]
struct PeerSmokeResult {
    started: Option<PeerCaptureStarted>,
    transcripts: Vec<PeerTranscript>,
    run_end: Option<PeerRunEnd>,
    capture_error: Option<String>,
    pipeline_errors: Vec<String>,
    suppressed_pipeline_errors: u64,
    dropped_chunks: u64,
    /// Helper-side loss counters of the run (frames dropped in the helper's
    /// own queues, discontinuity events it delivered). Per-run and reset on
    /// restart; a zero is the helper's report of no loss, never an
    /// unmeasured placeholder.
    helper_dropped_frames: u64,
    helper_discontinuities: u64,
}

impl PeerSmokeResult {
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

    /// Error summary for the nonzero exit. Carries diagnostics only, never
    /// transcript text.
    fn error_summary(&self) -> String {
        let mut summary = Vec::new();
        if let Some(error) = &self.capture_error {
            summary.push(format!("capture failed: {error}"));
        }
        if let Some(PeerRunEnd::SourceFailure { reason, .. }) = &self.run_end {
            summary.push(format!("capture source failed: {reason}"));
        }
        summary.extend(
            self.pipeline_errors
                .iter()
                .map(|error| format!("pipeline failed: {error}")),
        );
        if self.suppressed_pipeline_errors > 0 {
            summary.push(format!(
                "{} further pipeline error(s)",
                self.suppressed_pipeline_errors
            ));
        }
        summary.join("; ")
    }
}

/// The `--overlay` opt-in for one command: the explicit flag plus the
/// optional development directory override. `enabled == false` means no
/// overlay process is ever spawned.
#[derive(Clone, Copy, Debug, Default)]
struct OverlayOptions<'a> {
    enabled: bool,
    dir: Option<&'a Path>,
}

/// Composition root for `peer-transcribe`: resolve the portable helper
/// (unless overridden for development), load the verified VAD and GGUF ASR
/// through the existing peer pipeline loader, wire the native snapshot port
/// and helper factory into the capture adapter, then run the bounded
/// capture. The completed envelope is printed even when capture or the
/// pipeline failed; the command exits nonzero afterward.
///
/// `--translate` is the explicit opt-in that lets peer text leave the
/// machine: without it no translation stage is built and no provider is
/// contacted. The peer stage shares the self provider/secrets policy but
/// uses the peer channel and the peer target-language setting.
///
/// `--overlay` is the explicit opt-in that starts the OpenVR overlay owner:
/// completed peer transcripts are mapped into presenter updates after the
/// final ASR/translation, flushed, and stopped before the envelope is
/// printed. Overlay failures are reported beside the transcripts, never
/// instead of them.
fn run_peer_transcribe(
    model: &Path,
    language: &str,
    backend: BackendSelection,
    duration: Duration,
    helper: Option<&Path>,
    translate: bool,
    overlay: OverlayOptions<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let paths = AppPaths::discover()?;
    let helper_path = helper
        .map(Path::to_path_buf)
        .unwrap_or_else(|| peer_helper_path(&paths.native_dir));
    let vad_path = default_vad_path(&paths.models_dir);
    // Load the pipeline before capture starts: audio is never captured for
    // a model that cannot transcribe it.
    let (translation, mut scene_worker) = opt_in_translation(
        translate,
        &paths,
        language,
        true,
        &helper_path,
        default_vrchat_log_directory(),
    )?;
    let mut pipeline = load_peer_pipeline(&vad_path, model, backend, language, translation)?;
    let resolver = PeerResolver::new(
        NativeProcessSnapshotPort::new(helper_path.clone()),
        detect_platform_support(),
    );
    let mut adapter = PeerCaptureAdapter::new(resolver, NativePeerFactory::new(helper_path));
    let result = run_peer_smoke(&mut adapter, &mut pipeline, duration);
    // Capture and translation are done; stop the scene worker before the
    // envelope is printed and the command tears down.
    if let Some(worker) = &mut scene_worker {
        worker.shutdown();
    }
    let overlay_errors = if overlay.enabled {
        publish_peer_overlay(&result.transcripts, language, overlay)
    } else {
        Vec::new()
    };
    let mut envelope = peer_smoke_envelope(&result, duration, language, translate);
    if !overlay_errors.is_empty()
        && let Some(object) = envelope.as_object_mut()
    {
        object.insert(
            "overlayError".into(),
            serde_json::json!(overlay_errors.join("; ")),
        );
    }
    println!("{envelope}");
    if result.has_errors() || !overlay_errors.is_empty() {
        let mut summary = result.error_summary();
        if !overlay_errors.is_empty() {
            if !summary.is_empty() {
                summary.push_str("; ");
            }
            summary.push_str(&overlay_errors.join("; "));
        }
        return Err(summary.into());
    }
    Ok(())
}

/// One bounded peer capture -> VAD -> ASR smoke run: start capture, poll
/// nonblocking until the run ends or the duration elapses, stop and reap
/// the helper, flush the pipeline, and collect every completed transcript.
/// Pure orchestration over the existing adapters — chunk assembly, epoch
/// rules, gating, and transcription stay in the application modules.
fn run_peer_smoke<P, F, E, T>(
    adapter: &mut PeerCaptureAdapter<P, F>,
    pipeline: &mut PeerPipeline<E, T>,
    duration: Duration,
) -> PeerSmokeResult
where
    P: ProcessSnapshotPort,
    F: PeerCaptureHelperFactory,
    E: FrameEngine,
    T: SpeechTranscriber,
{
    let mut result = PeerSmokeResult::default();
    match adapter.start(PeerCaptureTarget::VrchatProcess) {
        Ok(started) => result.started = Some(started),
        Err(error) => {
            result.capture_error = Some(error.to_string());
            return result;
        }
    }
    let deadline = Instant::now() + duration;
    loop {
        let poll = adapter.poll();
        for chunk in poll.chunks {
            push_peer_chunk(pipeline, chunk, &mut result);
        }
        if poll.run_end.is_some() {
            result.run_end = poll.run_end;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(PEER_POLL_INTERVAL);
    }
    // Drain what arrived between the last poll and the stop, then stop and
    // reap the helper. The stop itself drains the helper's stop-time tail
    // (final audio plus the terminal event) into the queue, so the take
    // below still yields it; queued chunks are never discarded silently.
    let poll = adapter.poll();
    for chunk in poll.chunks {
        push_peer_chunk(pipeline, chunk, &mut result);
    }
    if poll.run_end.is_some() {
        result.run_end = poll.run_end;
    }
    let stop_end = adapter.stop();
    for chunk in adapter.take() {
        push_peer_chunk(pipeline, chunk, &mut result);
    }
    // A run end carried by the stop-time tail (for example the target
    // exited right at the deadline) is reported when the run had not
    // already ended on its own.
    if result.run_end.is_none() {
        result.run_end = stop_end;
    }
    result.dropped_chunks = adapter.dropped_chunks();
    let metrics = adapter.helper_metrics();
    result.helper_dropped_frames = metrics.dropped_frames;
    result.helper_discontinuities = metrics.discontinuities;
    match pipeline.flush() {
        Ok(mut transcripts) => result.transcripts.append(&mut transcripts),
        Err(mut error) => {
            result.transcripts.append(&mut error.completed);
            result.record_pipeline_error(error.error);
        }
    }
    result
}

fn push_peer_chunk<E: FrameEngine, T: SpeechTranscriber>(
    pipeline: &mut PeerPipeline<E, T>,
    chunk: AudioChunk,
    result: &mut PeerSmokeResult,
) {
    match pipeline.push_chunk(chunk) {
        Ok(mut transcripts) => result.transcripts.append(&mut transcripts),
        Err(mut error) => {
            // Completed utterances survive the failure and are emitted
            // before the error is reported.
            result.transcripts.append(&mut error.completed);
            result.record_pipeline_error(error.error);
        }
    }
}

/// Composition root for the `--overlay` opt-in: start the overlay owner with
/// the packaged child from the portable `overlay/` directory (or the
/// development `--overlay-dir` override) and the portable manifest/log
/// directories. Without the flag this is never called and no overlay process
/// is spawned.
fn start_overlay(overlay: OverlayOptions<'_>) -> Result<OverlaySink, String> {
    let paths = AppPaths::discover()
        .map_err(|error| format!("the overlay portable paths are unavailable: {error}"))?;
    let overlay_dir = overlay
        .dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| paths.overlay_dir.clone());
    let mut config = OverlaySinkConfig::new(
        paths.portable_root.join("data_user"),
        paths.logs_dir.clone(),
    );
    config.locale = UiLanguage::system().code().to_string();
    OverlaySink::start(RealOverlayChildFactory::packaged(&overlay_dir), config)
        .map_err(|error| error.to_string())
}

/// Map completed self utterances into the overlay after the final
/// ASR/translation, then flush and stop the owner before the JSON envelope
/// is printed. Every failure is returned as a sanitized error string;
/// completed transcripts are never discarded because the overlay failed.
fn publish_self_overlay(
    utterances: &[UtteranceTranscript],
    language: &str,
    overlay: OverlayOptions<'_>,
) -> Vec<String> {
    let mut sink = match start_overlay(overlay) {
        Ok(sink) => sink,
        Err(error) => return vec![error],
    };
    let mut errors = Vec::new();
    for utterance in utterances {
        if let Err(error) = sink.publish_self_transcript(utterance, language) {
            errors.push(error.to_string());
            break;
        }
    }
    if let Err(error) = sink.poll() {
        errors.push(error.to_string());
    }
    errors.extend(sink.shutdown().errors());
    errors
}

/// The peer counterpart of [`publish_self_overlay`]: completed peer
/// transcripts keep their source and translation/error semantics on the
/// overlay, and peer output still never reaches OSC.
fn publish_peer_overlay(
    transcripts: &[PeerTranscript],
    language: &str,
    overlay: OverlayOptions<'_>,
) -> Vec<String> {
    let mut sink = match start_overlay(overlay) {
        Ok(sink) => sink,
        Err(error) => return vec![error],
    };
    let mut errors = Vec::new();
    for transcript in transcripts {
        if let Err(error) = sink.publish_peer_transcript(transcript, language) {
            errors.push(error.to_string());
            break;
        }
    }
    if let Err(error) = sink.poll() {
        errors.push(error.to_string());
    }
    errors.extend(sink.shutdown().errors());
    errors
}

/// Render the immutable peer smoke envelope: completed source-text
/// transcripts plus the capture identity/epoch and sanitized errors. Peer
/// output never routes to OSC, overlay, or GUI. Translation fields appear
/// only when `--translate` opted in; a provider failure keeps the source
/// text and adds a sanitized `translationError` instead of translated text.
fn peer_smoke_envelope(
    result: &PeerSmokeResult,
    duration: Duration,
    language: &str,
    translate: bool,
) -> serde_json::Value {
    let capture = result.started.as_ref().map(|started| {
        serde_json::json!({
            "instanceId": started.identity.instance_id,
            "pid": started.identity.pid,
            "executable": started.identity.executable_identity,
            "epoch": started.epoch,
            "sampleRate": started.format.sample_rate,
            "channels": started.format.channels,
            "sampleFormat": sample_encoding_name(started.format.encoding),
        })
    });
    let utterances: Vec<_> = result
        .transcripts
        .iter()
        .map(|transcript| peer_transcript_json(transcript, language, translate))
        .collect();
    let mut envelope = serde_json::json!({
        "schema": "hex-vrc-peer-pipeline-v1",
        "requestedDurationSeconds": duration.as_secs(),
        "capture": capture,
        "runEnd": result.run_end.as_ref().map(peer_run_end_json),
        "droppedChunks": result.dropped_chunks,
        // Helper-side loss counters, per run: distinct from droppedChunks
        // (the adapter's own queue). Zero means the helper reported no loss.
        "helperDroppedFrames": result.helper_dropped_frames,
        "helperDiscontinuities": result.helper_discontinuities,
        "utterances": utterances,
    });
    if let Some(object) = envelope.as_object_mut() {
        if let Some(error) = &result.capture_error {
            object.insert(
                "captureError".into(),
                serde_json::json!(sanitize_error(error)),
            );
        }
        if !result.pipeline_errors.is_empty() {
            let mut joined = result.pipeline_errors.join("; ");
            if result.suppressed_pipeline_errors > 0 {
                joined.push_str(&format!(
                    "; {} further pipeline error(s)",
                    result.suppressed_pipeline_errors
                ));
            }
            object.insert(
                "pipelineError".into(),
                serde_json::json!(sanitize_error(&joined)),
            );
        }
    }
    envelope
}

fn peer_transcript_json(
    transcript: &PeerTranscript,
    language: &str,
    translate: bool,
) -> serde_json::Value {
    let report = &transcript.report;
    let mut value = serde_json::json!({
        "id": transcript.utterance_id,
        "captureEpoch": transcript.capture_epoch,
        "text": report.text,
        "detectedLanguage": report.detected_language,
        "requestedLanguage": language,
        "audioSeconds": report.audio_seconds,
        "decodeSeconds": report.decode_seconds,
        "realTimeFactor": report.real_time_factor,
    });
    if translate && let Some(object) = value.as_object_mut() {
        match &transcript.translation {
            Some(Ok(translation)) => {
                object.insert(
                    "translation".into(),
                    serde_json::json!({
                        "text": translation.text,
                        "provider": translation.provider.to_string(),
                        "targetLanguage": translation.target_language,
                    }),
                );
            }
            Some(Err(error)) => {
                // Error-only presentation beside the preserved source text:
                // no partial or untranslated fallback is ever substituted,
                // and peer output is never OSC/Chatbox-eligible.
                object.insert("translation".into(), serde_json::Value::Null);
                object.insert(
                    "translationError".into(),
                    serde_json::json!(sanitize_error(&error.to_string())),
                );
            }
            None => {}
        }
    }
    value
}

fn peer_run_end_json(end: &PeerRunEnd) -> serde_json::Value {
    match end {
        PeerRunEnd::TargetExited { instance_id } => serde_json::json!({
            "kind": "target-exited",
            "instanceId": instance_id,
        }),
        PeerRunEnd::SourceFailure {
            instance_id,
            reason,
        } => serde_json::json!({
            "kind": "source-failure",
            "instanceId": instance_id,
            "reason": sanitize_error(reason),
        }),
    }
}

/// Bound one diagnostic string for the envelope; truncation is marked so a
/// shortened message is never mistaken for the complete one.
fn sanitize_error(message: &str) -> String {
    let mut chars = message.chars();
    let bounded: String = chars.by_ref().take(MAX_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{bounded}…")
    } else {
        bounded
    }
}

fn sample_encoding_name(encoding: PeerSampleEncoding) -> &'static str {
    match encoding {
        PeerSampleEncoding::F32 => "f32le",
        PeerSampleEncoding::I16 => "s16le",
    }
}

/// Publish every Chatbox-eligible utterance through the real OSC paginator.
/// Batch input is handed over one message at a time: the real-time paginator's
/// bounded pending queue and TTL must not evict an offline transcript burst,
/// and distinct one-page messages still observe the Chatbox page interval.
/// Only `chatbox_text()` output is ever sent: translated or (with translation
/// disabled) source self text, never untranslated fallback after a provider
/// failure and never blank text. Socket/drop failures are returned to the
/// caller without suppressing the transcript JSON.
fn publish_chatbox(
    utterances: &[UtteranceTranscript],
    destination: SocketAddr,
) -> Result<(), String> {
    let sender = UdpOscSender::new(destination)
        .map_err(|error| format!("OSC socket could not be opened: {error}"))?;
    let mut paginator = ChatboxPaginator::new(sender, SystemClock);
    let failures = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed_failures = failures.clone();
    paginator.set_observer(move |event| {
        let failure = match event {
            ChatboxEvent::EvictedOverload { publication_id } => Some(format!(
                "OSC message {publication_id} was evicted by overload"
            )),
            ChatboxEvent::Expired { publication_id } => Some(format!(
                "OSC message {publication_id} expired before delivery"
            )),
            ChatboxEvent::Dropped { publication_id } => {
                Some(format!("OSC message {publication_id} was dropped"))
            }
            ChatboxEvent::PageSendFailed {
                publication_id,
                page_index,
            } => Some(format!(
                "OSC message {publication_id} page {} could not be sent",
                page_index + 1
            )),
            ChatboxEvent::TypingSendFailed => {
                Some("OSC typing indicator could not be sent".to_string())
            }
            ChatboxEvent::FirstPageSent { .. } | ChatboxEvent::Completed { .. } => None,
        };
        if let Some(failure) = failure {
            observed_failures.borrow_mut().push(failure);
        }
    });
    let mut published_any = false;
    for utterance in utterances {
        if let Some(text) = utterance.chatbox_text() {
            if published_any {
                // start() intentionally sends single-page messages without
                // retaining paginator state, so the batch composition root
                // supplies the same interval between separate messages.
                std::thread::sleep(PAGE_INTERVAL);
            }
            paginator.publish(Channel::SelfUser, utterance.utterance_id, text);
            published_any = true;
            while {
                let backlog = paginator.backlog();
                backlog.active_remaining_pages > 0 || backlog.pending_messages > 0
            } {
                paginator.process_due();
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    paginator.clear_typing_reasons();
    let failures = failures.borrow();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "OSC output reported delivery errors: {}",
            failures.join("; ")
        ))
    }
}

fn utterance_json(
    utterance: &UtteranceTranscript,
    language: &str,
    translate: bool,
) -> serde_json::Value {
    let report = &utterance.report;
    let mut value = serde_json::json!({
        "id": utterance.utterance_id,
        "text": report.text,
        "detectedLanguage": report.detected_language,
        "requestedLanguage": language,
        "audioSeconds": report.audio_seconds,
        "decodeSeconds": report.decode_seconds,
        "realTimeFactor": report.real_time_factor,
    });
    if translate && let Some(object) = value.as_object_mut() {
        match &utterance.translation {
            Some(Ok(translation)) => {
                object.insert(
                    "translation".into(),
                    serde_json::json!({
                        "text": translation.text,
                        "provider": translation.provider.to_string(),
                        "targetLanguage": translation.target_language,
                    }),
                );
                object.insert(
                    "chatboxText".into(),
                    serde_json::json!(utterance.chatbox_text()),
                );
            }
            Some(Err(error)) => {
                // Error-only presentation: the sanitized provider error is
                // shown, and no untranslated text is marked Chatbox-eligible.
                object.insert("translation".into(), serde_json::Value::Null);
                object.insert(
                    "translationError".into(),
                    serde_json::json!(error.to_string()),
                );
                object.insert("chatboxText".into(), serde_json::Value::Null);
            }
            None => {}
        }
    }
    value
}

/// Translation provider settings read from the portable plaintext
/// `settings.json` under `translation.providers`. API keys are never stored
/// here; each provider names its entry in `secrets.json`.
///
/// Slots are deserialized independently: a typed-invalid slot lands in
/// `problems` and never disables the other usable slot.
#[derive(Clone, Debug, Default)]
struct TranslationProviders {
    primary: Option<ProviderSettings>,
    backup: Option<ProviderSettings>,
    problems: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct ProviderSettings {
    protocol: String,
    base_url: String,
    model: String,
    max_tokens: u32,
    timeout_ms: u64,
    secret: String,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            protocol: "openai".into(),
            base_url: String::new(),
            model: String::new(),
            max_tokens: 256,
            timeout_ms: 10_000,
            secret: String::new(),
        }
    }
}

/// Translation policy shared by the self and peer stages: validated
/// primary/backup providers from the portable settings/secrets files plus
/// the PuriPuly prompt set. Channel, source, and target selection stay with
/// the caller so the two stages share one policy implementation.
struct LoadedTranslationProviders {
    translator: Translator,
    prompts: PromptSet,
}

/// Build the opt-in translation stage from the portable settings/secrets
/// files. API keys come only from `secrets.json`; they are never accepted on
/// the command line and never written to logs or error output.
///
/// Primary and backup are validated independently: an invalid or incomplete
/// slot is dropped with a warning and never disables the other usable slot.
/// The stage is created only when at least one usable provider exists.
fn load_translation_providers(paths: &AppPaths) -> Result<LoadedTranslationProviders, String> {
    let providers = translation_providers(&paths.settings_file)?;
    let secrets = load_secrets(&paths.secrets_file)?;
    let mut problems = providers.problems.clone();
    let primary = select_provider(
        "primary",
        providers.primary.as_ref(),
        &secrets,
        &mut problems,
    );
    let backup = select_provider("backup", providers.backup.as_ref(), &secrets, &mut problems);
    if primary.is_none() && backup.is_none() {
        if problems.is_empty() {
            return Err(
                "translation was requested but no providers are configured under translation.providers in settings.json"
                    .into(),
            );
        }
        return Err(format!(
            "translation was requested but no usable translation provider exists: {}",
            problems.join("; ")
        ));
    }
    for problem in &problems {
        eprintln!("hex-vrc: ignoring translation provider ({problem})");
    }
    let prompts = PromptSet::load(&paths.prompts_dir)
        .map_err(|error| format!("translation prompts could not be loaded: {error}"))?;
    Ok(LoadedTranslationProviders {
        translator: Translator::new(primary, backup),
        prompts,
    })
}

/// The self translation stage: self channel and the self target-language
/// setting. Behavior is unchanged from before the peer stage existed.
fn load_translation_stage(
    paths: &AppPaths,
    source_language: &str,
) -> Result<TranslationStage, String> {
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.self_target_language.clone();
    let loaded = load_translation_providers(paths)?;
    Ok(TranslationStage::new(
        loaded.translator,
        loaded.prompts,
        language_name(source_language),
        language_name(&target_language),
        InputChannel::SelfUser,
        true,
    ))
}

/// The opt-in peer translation stage (`peer-transcribe --translate`): peer
/// channel and the peer target-language setting, which defaults to the
/// Windows system language. The manually selected source language is always
/// specified; there is no automatic language detection.
fn load_peer_translation_stage(
    paths: &AppPaths,
    source_language: &str,
) -> Result<TranslationStage, String> {
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.peer_target_language.clone();
    let loaded = load_translation_providers(paths)?;
    Ok(TranslationStage::new(
        loaded.translator,
        loaded.prompts,
        language_name(source_language),
        language_name(&target_language),
        InputChannel::Peer,
        true,
    ))
}

/// Build the opt-in translation stage and its read-only VRChat scene worker
/// for one command. `translate == false` builds nothing: no provider is
/// configured, no scene tailer starts, and no VRChat log is ever read. With
/// translation enabled the scene provider is attached to the stage; scene
/// discovery is best-effort, so a tailer that cannot start leaves the stage
/// without a `People: N` count instead of failing translation. The scene
/// worker's process snapshots come from `helper`, the same resolved helper
/// the capture adapter uses, so a custom `peer-transcribe --helper` is
/// honored by scene discovery too; the self pipeline passes the portable
/// default. `log_directory` is `None` when no home directory could be
/// determined — the scene then stays unavailable rather than reading a
/// guessed, current-directory-relative path. The returned worker must be
/// shut down before the command tears down (its `Drop` is the backstop).
fn opt_in_translation(
    translate: bool,
    paths: &AppPaths,
    source_language: &str,
    peer: bool,
    helper: &Path,
    log_directory: Option<PathBuf>,
) -> Result<(Option<TranslationStage>, Option<SceneLogWorker>), String> {
    if !translate {
        return Ok((None, None));
    }
    let stage = if peer {
        load_peer_translation_stage(paths, source_language)?
    } else {
        load_translation_stage(paths, source_language)?
    };
    let Some(log_directory) = log_directory else {
        log::warn!(
            "the VRChat scene log directory is unavailable: no home directory could be determined"
        );
        return Ok((Some(stage), None));
    };
    let config = SceneLogConfig::new(log_directory);
    let snapshots = scene_snapshot_port(helper);
    let (stage, worker) = match SceneLogWorker::start(config, snapshots) {
        Ok(worker) => {
            let stage = stage.with_scene_provider(worker.provider());
            (stage, Some(worker))
        }
        Err(error) => {
            eprintln!("hex-vrc: the VRChat scene tailer could not start: {error}");
            (stage, None)
        }
    };
    Ok((Some(stage), worker))
}

/// The scene provider's process snapshot port, built from the same resolved
/// helper path the capture adapter uses: a custom `peer-transcribe --helper`
/// is honored by scene discovery, and the self pipeline's portable default
/// is unchanged.
fn scene_snapshot_port(helper: &Path) -> NativeProcessSnapshotPort {
    NativeProcessSnapshotPort::new(helper.to_path_buf())
}

/// Validate one provider slot. An invalid slot is reported in `problems` and
/// dropped instead of failing the whole stage, so the other slot stays usable.
fn select_provider(
    slot: &str,
    settings: Option<&ProviderSettings>,
    secrets: &SecretsFile,
    problems: &mut Vec<String>,
) -> Option<ProviderConfig> {
    let settings = settings?;
    match provider_config(settings, secrets) {
        Ok(config) => Some(config),
        Err(problem) => {
            problems.push(format!("{slot}: {problem}"));
            None
        }
    }
}

fn translation_providers(settings_file: &Path) -> Result<TranslationProviders, String> {
    let bytes = match std::fs::read(settings_file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TranslationProviders::default());
        }
        Err(error) => return Err(format!("settings could not be read: {error}")),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("settings JSON is invalid: {error}"))?;
    let providers = value
        .get("translation")
        .and_then(|translation| translation.get("providers"));
    Ok(providers.map_or_else(TranslationProviders::default, parse_providers))
}

/// Deserialize each provider slot independently so a typed-invalid slot is
/// reported in `problems` without disabling the other slot.
fn parse_providers(value: &serde_json::Value) -> TranslationProviders {
    if !value.is_object() {
        return TranslationProviders {
            problems: vec!["translation.providers must be an object".into()],
            ..TranslationProviders::default()
        };
    }
    let mut problems = Vec::new();
    let primary = parse_provider_slot(value, "primary", &mut problems);
    let backup = parse_provider_slot(value, "backup", &mut problems);
    TranslationProviders {
        primary,
        backup,
        problems,
    }
}

fn parse_provider_slot(
    value: &serde_json::Value,
    slot: &str,
    problems: &mut Vec<String>,
) -> Option<ProviderSettings> {
    let slot_value = value.get(slot)?;
    match serde_json::from_value::<ProviderSettings>(slot_value.clone()) {
        Ok(settings) => Some(settings),
        Err(error) => {
            // serde_json's Display can quote the offending value. Settings
            // are not a secret store, but users can paste a key into the
            // wrong field, so diagnostics retain only the error category.
            problems.push(format!(
                "{slot}: invalid provider settings ({:?} at line {}, column {})",
                error.classify(),
                error.line(),
                error.column()
            ));
            None
        }
    }
}

fn load_secrets(secrets_file: &Path) -> Result<SecretsFile, String> {
    let bytes = match std::fs::read(secrets_file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SecretsFile::default());
        }
        Err(error) => return Err(format!("secrets could not be read: {error}")),
    };
    serde_json::from_slice(&bytes).map_err(|error| format!("secrets JSON is invalid: {error}"))
}

fn provider_config(
    settings: &ProviderSettings,
    secrets: &SecretsFile,
) -> Result<ProviderConfig, String> {
    let protocol = match settings.protocol.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-chat-completions" | "chat-completions" => {
            TranslationProtocol::OpenAiChatCompletions
        }
        "anthropic" | "anthropic-messages" | "messages" => TranslationProtocol::AnthropicMessages,
        other => return Err(format!("unknown translation protocol: {other}")),
    };
    if settings.base_url.trim().is_empty() {
        return Err("base URL is empty".into());
    }
    if settings.model.trim().is_empty() {
        return Err("model is empty".into());
    }
    if settings.max_tokens == 0 {
        return Err("max_tokens must be positive".into());
    }
    if settings.timeout_ms == 0 {
        return Err("timeout must be positive".into());
    }
    if settings.secret.trim().is_empty() {
        return Err("no secret name is configured".into());
    }
    let api_key = secrets
        .values
        .get(&settings.secret)
        .cloned()
        .ok_or_else(|| {
            format!(
                "translation secret '{}' is not set in secrets.json",
                settings.secret
            )
        })?;
    if api_key.expose().is_empty() {
        return Err(format!(
            "translation secret '{}' is empty in secrets.json",
            settings.secret
        ));
    }
    Ok(ProviderConfig::new(
        protocol,
        settings.base_url.clone(),
        settings.model.clone(),
        api_key,
        settings.max_tokens,
        Duration::from_millis(settings.timeout_ms),
    ))
}

/// Map an ASR/settings language code to the display name used by the
/// translation prompts. Unknown codes pass through unchanged.
fn language_name(code: &str) -> String {
    let normalized = code.trim().to_ascii_lowercase().replace('_', "-");
    let name = match normalized.as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-sg" | "chinese" | "chinese-simplified"
        | "simplified-chinese" | "mandarin" => "Chinese (Simplified)",
        "zh-tw" | "zh-hant" | "zh-hk" | "zh-mo" | "chinese-traditional" | "traditional-chinese" => {
            "Chinese (Traditional)"
        }
        _ => match normalized.split('-').next().unwrap_or_default() {
            "en" | "eng" | "english" => "English",
            "ko" | "kor" | "korean" => "Korean",
            "ja" | "jpn" | "jp" | "japanese" => "Japanese",
            "ru" | "rus" | "russian" => "Russian",
            "de" | "deu" | "ger" | "german" => "German",
            "fr" | "fra" | "fre" | "french" => "French",
            "es" | "spa" | "spanish" => "Spanish",
            "pt" | "por" | "portuguese" => "Portuguese",
            "it" | "ita" | "italian" => "Italian",
            "vi" | "vie" | "vietnamese" => "Vietnamese",
            "th" | "tha" | "thai" => "Thai",
            "id" | "ind" | "indonesian" => "Indonesian",
            _ => return code.trim().to_owned(),
        },
    };
    name.to_owned()
}

fn print_usage() {
    println!(
        "Hex VRC {}\n\nUsage:\n  hex-vrc status --json\n  hex-vrc --version\n  hex-vrc prepare <model-id> [--source huggingface|modelscope]\n  hex-vrc transcribe --model <gguf> --language <code> [--backend cpu|vulkan] [--device <pci-id>] [--vad] [--translate] [--osc [--osc-address <addr>]] [--overlay [--overlay-dir <path>]] <wav>\n  hex-vrc peer-transcribe --model <gguf> --language <code> [--backend cpu|vulkan] [--device <pci-id>] [--duration <seconds>] [--helper <path>] [--translate] [--overlay [--overlay-dir <path>]]\n  hex-vrc probe [system|capture] [--language <code>] [--duration <seconds>] [--output <report.json>] [--timeout <seconds>]\n\n--translate opts into the translation stage (self pipeline requires --vad).\nPrimary/backup providers come from translation.providers in the portable\nsettings.json and API keys from secrets.json; keys are never CLI arguments.\nWith --translate the VRChat scene (People: N) is read read-only from\nVRChat's own output_log files when available; without it no VRChat log is\nread. --osc publishes Chatbox-eligible self text to VRChat (default 127.0.0.1:9000).\n--overlay opts into the OpenVR overlay: the packaged child under overlay/ is\nstarted, completed transcripts are shown, and the child is stopped before the\nJSON envelope is printed (self requires --vad; --overlay-dir overrides the\noverlay directory for development and requires --overlay). Without --overlay\nno overlay process is spawned.\npeer-transcribe captures VRChat process audio through the native peer capture\nhelper for a bounded duration (default 10 s, max 300 s) and prints peer\nsource-text JSON. Peer translation is separately opt-in: without --translate\nno peer text leaves the machine, and with it the peer target language comes\nfrom translation.peer_target_language (default: the Windows system language).\nPeer output is never sent to OSC.\nprobe runs the optional hex-vrc-probe component (found beside the executable\nor under native/probe/) as a supervised child and passes through its JSON\nreport and exit code; the probe is never started automatically, and a missing\nprobe is a clear optional-component error that affects nothing else.",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use hex_vrc::osc_chatbox::CHATBOX_INPUT_ADDRESS;
    use hex_vrc::peer_capture::{
        PeerCaptureHelper, PeerCaptureHelperFactory, PeerCaptureStartError, PeerFrame,
        PeerHelperEvent, PeerHelperMetrics, PeerStreamFormat, ScriptedHelper,
        ScriptedHelperFactory, ScriptedStart, StartedPeerCapture,
    };
    use hex_vrc::peer_resolver::{
        PlatformSupport, ProcessSnapshot, ResolvedPeerIdentity, ScriptedSnapshots,
    };
    use hex_vrc::secret::SecretString;
    use hex_vrc::self_pipeline::UtteranceTranslation;
    use hex_vrc::transcribe::TranscriptionReport;
    use hex_vrc::translate::TranslationError;
    use hex_vrc::vad_runtime::{VadError, VadGating, VadGatingConfig};
    use rosc::{OscPacket, OscType};
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn valid_commands_and_invalid_usage_are_distinguished() {
        assert_eq!(parse_command(&[]), Ok(Command::Help));
        assert_eq!(
            parse_command(&["status".into(), "--json".into()]),
            Ok(Command::StatusJson)
        );
        assert!(parse_command(&["statsu".into(), "--json".into()]).is_err());
        assert!(
            parse_command(&[
                "prepare".into(),
                "silero-vad-v6.2".into(),
                "--source".into(),
                "huggingface".into(),
            ])
            .is_ok()
        );
        assert!(
            parse_command(&[
                "transcribe".into(),
                "--model".into(),
                "model.gguf".into(),
                "--language".into(),
                "ko".into(),
                "sample.wav".into(),
            ])
            .is_ok()
        );
    }

    #[test]
    fn probe_passthrough_parses_mode_and_typed_options() {
        assert_eq!(
            parse_command(&["probe".into()]),
            Ok(Command::Probe(ProbeRequest::default()))
        );
        assert_eq!(
            parse_command(&["probe".into(), "system".into()]),
            Ok(Command::Probe(ProbeRequest::default()))
        );
        let parsed = parse_command(&[
            "probe".into(),
            "capture".into(),
            "--language".into(),
            "ko".into(),
            "--duration".into(),
            "45".into(),
            "--output".into(),
            "out/report.json".into(),
            "--timeout".into(),
            "120".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::Probe(ProbeRequest {
                mode: ProbeMode::Capture,
                language: Some("ko".into()),
                duration: Some(45),
                output: Some(PathBuf::from("out/report.json")),
                timeout: Duration::from_secs(120),
            })
        );
        // Values are forwarded verbatim (the probe validates them), but the
        // argument shape itself is checked here.
        assert!(parse_command(&["probe".into(), "--duration".into(), "abc".into()]).is_err());
        assert!(parse_command(&["probe".into(), "--timeout".into(), "0".into()]).is_err());
        assert!(parse_command(&["probe".into(), "--timeout".into(), "999999".into()]).is_err());
        assert!(parse_command(&["probe".into(), "--bogus".into()]).is_err());
        assert!(parse_command(&["probe".into(), "system".into(), "extra".into()]).is_err());
        assert!(parse_command(&["probe".into(), "capture".into(), "capture".into()]).is_err());
    }

    #[test]
    fn translation_is_opt_in_on_the_transcribe_command() {
        let plain = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "ko".into(),
            "--vad".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        let translated = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "ko".into(),
            "--vad".into(),
            "--translate".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        match (plain, translated) {
            (
                Command::Transcribe {
                    translate: false, ..
                },
                Command::Transcribe {
                    translate: true, ..
                },
            ) => {}
            other => panic!("unexpected commands: {other:?}"),
        }
    }

    #[test]
    fn osc_output_is_opt_in_with_a_default_or_explicit_address() {
        let plain = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
            "--vad".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        let osc = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
            "--vad".into(),
            "--osc".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        let addressed = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
            "--vad".into(),
            "--osc-address".into(),
            "127.0.0.1:9999".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        match (plain, osc, addressed) {
            (
                Command::Transcribe {
                    osc_address: None, ..
                },
                Command::Transcribe {
                    osc_address: Some(default),
                    ..
                },
                Command::Transcribe {
                    osc_address: Some(address),
                    ..
                },
            ) => {
                assert_eq!(default, hex_vrc::osc_chatbox::DEFAULT_DESTINATION);
                assert_eq!(address, "127.0.0.1:9999".parse().unwrap());
            }
            other => panic!("unexpected commands: {other:?}"),
        }
        assert!(
            parse_command(&[
                "transcribe".into(),
                "--model".into(),
                "model.gguf".into(),
                "--language".into(),
                "en".into(),
                "--osc-address".into(),
                "not-an-address".into(),
                "sample.wav".into(),
            ])
            .is_err()
        );
    }

    fn utterance(
        utterance_id: u64,
        text: &str,
        translation: Option<Result<UtteranceTranslation, TranslationError>>,
    ) -> UtteranceTranscript {
        UtteranceTranscript {
            utterance_id,
            report: TranscriptionReport {
                text: text.into(),
                detected_language: Some("en".into()),
                audio_seconds: 1.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            },
            translation,
        }
    }

    #[test]
    fn osc_publication_reaches_a_loopback_receiver() {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let destination = receiver.local_addr().unwrap();
        let utterances = vec![
            utterance(1, "hello vrchat", None),
            // Total provider failure: never published.
            utterance(
                2,
                "must not be sent",
                Some(Err(TranslationError::AllProvidersFailed {
                    failures: Vec::new(),
                })),
            ),
            // Blank transcript: never published.
            utterance(3, "   ", None),
        ];
        publish_chatbox(&utterances, destination).unwrap();
        let mut buffer = [0_u8; 2048];
        let (size, _) = receiver.recv_from(&mut buffer).unwrap();
        let (_, packet) = rosc::decoder::decode_udp(&buffer[..size]).unwrap();
        let OscPacket::Message(message) = packet else {
            panic!("expected an OSC message");
        };
        assert_eq!(message.addr, CHATBOX_INPUT_ADDRESS);
        assert_eq!(message.args[0], OscType::String("hello vrchat".into()));
        // Only the eligible utterance produced a packet.
        assert!(receiver.recv_from(&mut buffer).is_err());
    }

    #[test]
    fn distinct_one_page_osc_messages_observe_the_page_interval() {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        let destination = receiver.local_addr().unwrap();
        let received = std::thread::spawn(move || {
            let mut arrivals = Vec::new();
            let mut buffer = [0_u8; 2048];
            for _ in 0..2 {
                receiver.recv_from(&mut buffer).unwrap();
                arrivals.push(std::time::Instant::now());
            }
            arrivals
        });
        publish_chatbox(
            &[
                utterance(1, "first short message", None),
                utterance(2, "second short message", None),
            ],
            destination,
        )
        .unwrap();
        let arrivals = received.join().unwrap();
        assert!(
            arrivals[1].duration_since(arrivals[0]) >= PAGE_INTERVAL - Duration::from_millis(250)
        );
    }

    #[test]
    fn language_codes_map_to_prompt_display_names() {
        assert_eq!(language_name("ko"), "Korean");
        assert_eq!(language_name("en-US"), "English");
        assert_eq!(language_name("zh_CN"), "Chinese (Simplified)");
        assert_eq!(language_name("zh-Hant"), "Chinese (Traditional)");
        assert_eq!(language_name("french"), "French");
        assert_eq!(language_name("tlh"), "tlh");
    }

    #[test]
    fn provider_settings_use_defaults_and_named_secrets() {
        let providers = parse_providers(&serde_json::json!({
            "primary": {
                "protocol": "openai",
                "base_url": "https://primary.invalid",
                "model": "primary-model",
                "secret": "translation_primary"
            },
            "backup": {
                "protocol": "anthropic",
                "base_url": "https://backup.invalid",
                "model": "backup-model",
                "max_tokens": 99,
                "timeout_ms": 5,
                "secret": "translation_backup"
            }
        }));
        assert!(providers.problems.is_empty());
        let primary = providers.primary.unwrap();
        assert_eq!(primary.max_tokens, 256);
        assert_eq!(primary.timeout_ms, 10_000);
        let secrets = SecretsFile {
            values: std::collections::BTreeMap::from([
                (
                    "translation_primary".into(),
                    SecretString::new("sk-primary"),
                ),
                ("translation_backup".into(), SecretString::new("sk-backup")),
            ]),
            ..SecretsFile::default()
        };
        let config = provider_config(&primary, &secrets).unwrap();
        assert_eq!(config.protocol, TranslationProtocol::OpenAiChatCompletions);
        assert_eq!(config.api_key.expose(), "sk-primary");
        let backup = provider_config(&providers.backup.unwrap(), &secrets).unwrap();
        assert_eq!(backup.protocol, TranslationProtocol::AnthropicMessages);
        assert_eq!(backup.max_tokens, 99);
        assert_eq!(backup.timeout, Duration::from_millis(5));
    }

    #[test]
    fn a_typed_invalid_slot_does_not_disable_the_other_slot() {
        let providers = parse_providers(&serde_json::json!({
            "primary": {
                "protocol": "openai",
                "base_url": "https://primary.invalid",
                "model": "primary-model",
                "max_tokens": "not-a-number",
                "secret": "translation_primary"
            },
            "backup": {
                "protocol": "anthropic",
                "base_url": "https://backup.invalid",
                "model": "backup-model",
                "secret": "translation_backup"
            }
        }));
        assert!(providers.primary.is_none());
        assert!(providers.backup.is_some());
        assert_eq!(providers.problems.len(), 1);
        assert!(providers.problems[0].contains("primary"));
        assert!(providers.problems[0].contains("invalid provider settings"));
        assert!(!providers.problems[0].contains("not-a-number"));
    }

    #[test]
    fn a_missing_secret_is_an_error_that_names_only_the_secret_entry() {
        let settings = ProviderSettings {
            base_url: "https://primary.invalid".into(),
            model: "primary-model".into(),
            secret: "translation_primary".into(),
            ..ProviderSettings::default()
        };
        let error = provider_config(&settings, &SecretsFile::default()).unwrap_err();
        assert!(error.contains("translation_primary"));
        let settings = ProviderSettings {
            protocol: "other".into(),
            ..ProviderSettings::default()
        };
        assert!(provider_config(&settings, &SecretsFile::default()).is_err());
    }

    #[test]
    fn an_invalid_slot_never_disables_the_other_usable_provider() {
        let providers = TranslationProviders {
            primary: Some(ProviderSettings {
                protocol: "other".into(),
                base_url: "https://primary.invalid".into(),
                model: "primary-model".into(),
                secret: "translation_primary".into(),
                ..ProviderSettings::default()
            }),
            backup: Some(ProviderSettings {
                protocol: "anthropic".into(),
                base_url: "https://backup.invalid".into(),
                model: "backup-model".into(),
                secret: "translation_backup".into(),
                ..ProviderSettings::default()
            }),
            problems: Vec::new(),
        };
        let secrets = SecretsFile {
            values: std::collections::BTreeMap::from([
                (
                    "translation_primary".into(),
                    SecretString::new("sk-primary"),
                ),
                ("translation_backup".into(), SecretString::new("sk-backup")),
            ]),
            ..SecretsFile::default()
        };
        let mut problems = Vec::new();
        let primary = select_provider(
            "primary",
            providers.primary.as_ref(),
            &secrets,
            &mut problems,
        );
        let backup = select_provider("backup", providers.backup.as_ref(), &secrets, &mut problems);
        assert!(primary.is_none());
        assert_eq!(
            backup.map(|config| config.protocol),
            Some(TranslationProtocol::AnthropicMessages)
        );
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("primary"));
        assert!(problems[0].contains("unknown translation protocol"));
        assert!(!problems[0].contains("sk-primary"));
    }

    #[test]
    fn translation_fails_only_when_no_provider_is_usable() {
        let root = TestRoot::new("unusable");
        let paths = portable_paths(&root);
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "self_target_language": "en",
                    "providers": {
                        "primary": {
                            "protocol": "other",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        },
                        "backup": {
                            "protocol": "openai",
                            "base_url": "https://backup.invalid",
                            "model": "backup-model",
                            "secret": "translation_backup"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }))
            .unwrap(),
        )
        .unwrap();
        let error = match load_translation_stage(&paths, "ko") {
            Ok(_) => panic!("expected a configuration error"),
            Err(error) => error,
        };
        assert!(error.contains("no usable translation provider"));
        assert!(error.contains("primary"));
        assert!(error.contains("backup"));
        assert!(!error.contains("sk-test"));
    }

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-translate-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn copy_dir(source: &Path, target: &Path) {
        std::fs::create_dir_all(target).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let destination = target.join(entry.file_name());
            if entry.path().is_dir() {
                copy_dir(&entry.path(), &destination);
            } else {
                std::fs::copy(entry.path(), &destination).unwrap();
            }
        }
    }

    fn portable_paths(root: &TestRoot) -> AppPaths {
        let paths = AppPaths::under_root(root.0.join("var"));
        copy_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
            &paths.prompts_dir,
        );
        paths
    }

    #[test]
    fn translation_stage_loads_from_portable_settings_and_secrets() {
        let root = TestRoot::new("configured");
        let paths = portable_paths(&root);
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "self_target_language": "en",
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }))
            .unwrap(),
        )
        .unwrap();
        let stage = load_translation_stage(&paths, "ko").unwrap();
        assert_eq!(stage.target_language(), "English");
    }

    #[test]
    fn translation_without_configured_providers_is_a_clear_error() {
        let root = TestRoot::new("unconfigured");
        let paths = portable_paths(&root);
        let error = match load_translation_stage(&paths, "ko") {
            Ok(_) => panic!("expected a configuration error"),
            Err(error) => error,
        };
        assert!(error.contains("no providers"));
    }

    #[test]
    fn disabled_translation_starts_no_scene_tailer() {
        let root = TestRoot::new("scene-gating");
        let paths = portable_paths(&root);
        let log_directory = root.0.join("vrchat-logs");
        std::fs::create_dir_all(&log_directory).unwrap();
        let helper = root.0.join("helper.exe");
        for peer in [false, true] {
            let (stage, worker) = opt_in_translation(
                false,
                &paths,
                "ko",
                peer,
                &helper,
                Some(log_directory.clone()),
            )
            .unwrap();
            // Without --translate there is no stage and no scene worker, so
            // no VRChat log is ever read.
            assert!(stage.is_none());
            assert!(worker.is_none());
        }
    }

    #[test]
    fn an_opted_in_translation_stage_reads_the_scene_provider() {
        let root = TestRoot::new("scene-opted-in");
        let paths = portable_paths(&root);
        let provider = FakePeerProvider::start(vec![peer_translation_success("privet")]);
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "self_target_language": "en",
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": provider.url,
                            "model": "translation-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }))
            .unwrap(),
        )
        .unwrap();
        let log_directory = root.0.join("vrchat-logs");
        std::fs::create_dir_all(&log_directory).unwrap();

        let helper = root.0.join("helper.exe");
        let (stage, worker) =
            opt_in_translation(true, &paths, "en", false, &helper, Some(log_directory)).unwrap();
        let stage = stage.unwrap();
        let mut worker = worker.unwrap();
        // Stop the tailer before driving the tracker, so its polls cannot
        // interfere; the shared tracker keeps working after shutdown.
        worker.shutdown();
        let tracker = worker.tracker();
        tracker.on_event(&hex_vrc::scene::SceneEvent::InstanceTransition);
        tracker.on_event(&hex_vrc::scene::SceneEvent::PlayerJoined("usr_self".into()));
        tracker.on_event(&hex_vrc::scene::SceneEvent::PlayerJoined(
            "usr_other".into(),
        ));
        tracker.on_event(&hex_vrc::scene::SceneEvent::LocalPlayerInitialized);
        tracker.settle_if_quiet();

        let translation = stage.translate("hello from self").unwrap();
        assert_eq!(translation.text, "privet");
        let requests = provider.finish();
        assert_eq!(requests.len(), 1);
        // The attached scene provider contributes the ready roster count.
        assert_eq!(
            requests[0].body["messages"][1]["content"].as_str().unwrap(),
            "<scene>\nPeople: 2\n</scene>\n\n<input>\nhello from self\n</input>"
        );
    }

    /// Write the minimal translation settings/secrets so an opt-in stage
    /// builds; the provider URL is never contacted by these tests.
    fn write_translation_settings(paths: &AppPaths) {
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "self_target_language": "en",
                    "peer_target_language": "ru",
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn the_scene_snapshot_port_uses_the_same_resolved_helper_as_capture() {
        // Regression: the scene provider's snapshot port must be built from
        // the resolved peer `--helper`, not re-derived as the portable
        // default, so capture and scene discovery share one helper.
        let root = TestRoot::new("scene-helper");
        let paths = portable_paths(&root);
        let custom = root.0.join("custom-helper.exe");
        let scene = scene_snapshot_port(&custom);
        let capture = NativeProcessSnapshotPort::new(custom.clone());
        let factory = NativePeerFactory::new(custom.clone());
        assert_eq!(scene.helper_path(), custom.as_path());
        assert_eq!(capture.helper_path(), custom.as_path());
        assert_eq!(factory.helper_path(), custom.as_path());
        // The portable default stays the native-tree helper.
        let default = peer_helper_path(&paths.native_dir);
        assert_eq!(
            scene_snapshot_port(&default).helper_path(),
            default.as_path()
        );
    }

    #[test]
    fn an_opted_in_peer_scene_uses_the_custom_helper_and_starts() {
        let root = TestRoot::new("scene-custom-helper");
        let paths = portable_paths(&root);
        write_translation_settings(&paths);
        let log_directory = root.0.join("vrchat-logs");
        std::fs::create_dir_all(&log_directory).unwrap();
        let custom = root.0.join("custom-helper.exe");
        let (stage, worker) =
            opt_in_translation(true, &paths, "en", true, &custom, Some(log_directory)).unwrap();
        assert!(stage.is_some());
        let mut worker = worker.unwrap();
        worker.shutdown();
    }

    #[test]
    fn a_missing_home_leaves_the_scene_unavailable_but_translation_intact() {
        let root = TestRoot::new("scene-no-home");
        let paths = portable_paths(&root);
        write_translation_settings(&paths);
        let helper = root.0.join("helper.exe");
        // No home directory: no guessed log path, no scene worker, but the
        // translation stage itself is unaffected.
        let (stage, worker) = opt_in_translation(true, &paths, "en", false, &helper, None).unwrap();
        assert!(stage.is_some());
        assert!(worker.is_none());
    }

    #[test]
    fn runtime_logging_writes_to_the_portable_logs_dir_at_the_persisted_mode() {
        let root = TestRoot::new("runtime-logging");
        let paths = portable_paths(&root);
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "logging": {"mode": "debug"}
            }))
            .unwrap(),
        )
        .unwrap();
        let logging = RuntimeLogging::start_at(&paths);
        // Debug mode is persisted, so a debug record must reach the file.
        log::debug!("hex-vrc-runtime-logging-marker");
        // Bounded teardown: flush and shut down before reading the file.
        drop(logging);
        let contents = std::fs::read_dir(&paths.logs_dir)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<String>();
        assert!(contents.contains("hex-vrc-runtime-logging-marker"));
    }

    const PEER_TEST_FRAME: usize = 512;

    type TestAdapter = PeerCaptureAdapter<ScriptedSnapshots, ScriptedHelperFactory>;
    type TestPipeline<T> = PeerPipeline<FakePeerEngine, T>;

    /// VAD frame engine driven by a per-frame probability script, like the
    /// peer pipeline's own fixtures.
    struct FakePeerEngine {
        script: VecDeque<Result<f32, VadError>>,
    }

    impl FakePeerEngine {
        fn scripted(probabilities: &[f32]) -> Self {
            Self {
                script: probabilities.iter().map(|&p| Ok(p)).collect(),
            }
        }
    }

    impl FrameEngine for FakePeerEngine {
        fn frame_samples(&self) -> usize {
            PEER_TEST_FRAME
        }

        fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
            assert_eq!(frame.len(), PEER_TEST_FRAME, "engines see exact frames");
            self.script.pop_front().unwrap_or(Ok(0.0))
        }

        fn reset(&mut self) {}
    }

    /// ASR stub that encodes the sample count in the text.
    struct StubPeerTranscriber;

    impl SpeechTranscriber for StubPeerTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / 16_000.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    /// ASR stub that fails the first transcription and then recovers.
    struct FailFirstPeerTranscriber {
        calls: usize,
    }

    impl SpeechTranscriber for FailFirstPeerTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            self.calls += 1;
            if self.calls == 1 {
                return Err("asr boom".into());
            }
            StubPeerTranscriber.transcribe(samples, language, cancelled)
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

    fn peer_smoke_fixture<T: SpeechTranscriber>(
        tables: Vec<Vec<ProcessSnapshot>>,
        helpers: Vec<Result<ScriptedStart, PeerCaptureStartError>>,
        probabilities: &[f32],
        transcriber: T,
    ) -> (TestAdapter, TestPipeline<T>) {
        let resolver =
            PeerResolver::new(ScriptedSnapshots::new(tables), PlatformSupport::Supported);
        let adapter = PeerCaptureAdapter::new(resolver, ScriptedHelperFactory::new(helpers));
        let gating = VadGating::new(
            FakePeerEngine::scripted(probabilities),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let pipeline = PeerPipeline::new(gating, transcriber, "en");
        (adapter, pipeline)
    }

    #[test]
    fn peer_transcribe_parses_defaults_and_full_options() {
        let parsed = parse_command(&[
            "peer-transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::PeerTranscribe {
                model: PathBuf::from("model.gguf"),
                language: "en".into(),
                backend: BackendSelection::Cpu,
                duration: Duration::from_secs(10),
                helper: None,
                translate: false,
                overlay: false,
                overlay_dir: None,
            }
        );
        let parsed = parse_command(&[
            "peer-transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "ko".into(),
            "--backend".into(),
            "vulkan".into(),
            "--device".into(),
            "0000:01:00.0".into(),
            "--duration".into(),
            "45".into(),
            "--helper".into(),
            "dev-helper.exe".into(),
            "--translate".into(),
            "--overlay".into(),
            "--overlay-dir".into(),
            "dev-overlay".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::PeerTranscribe {
                model: PathBuf::from("model.gguf"),
                language: "ko".into(),
                backend: BackendSelection::Vulkan {
                    device_id: Some("0000:01:00.0".into()),
                },
                duration: Duration::from_secs(45),
                helper: Some(PathBuf::from("dev-helper.exe")),
                translate: true,
                overlay: true,
                overlay_dir: Some(PathBuf::from("dev-overlay")),
            }
        );
    }

    #[test]
    fn overlay_is_an_explicit_opt_in_on_both_transcribe_commands() {
        // Self: --overlay needs the self pipeline, works alongside
        // --translate, and leaves OSC independent.
        assert!(
            parse_command(&[
                "transcribe".into(),
                "--model".into(),
                "model.gguf".into(),
                "--language".into(),
                "en".into(),
                "--overlay".into(),
                "sample.wav".into(),
            ])
            .is_err()
        );
        let parsed = parse_command(&[
            "transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
            "--vad".into(),
            "--translate".into(),
            "--osc".into(),
            "--overlay".into(),
            "sample.wav".into(),
        ])
        .unwrap();
        match parsed {
            Command::Transcribe {
                overlay: true,
                overlay_dir: None,
                translate: true,
                osc_address: Some(_),
                ..
            } => {}
            other => panic!("unexpected command: {other:?}"),
        }
        // The directory override alone never spawns an overlay process.
        for command in ["transcribe", "peer-transcribe"] {
            let mut arguments = vec![
                command.to_string(),
                "--model".into(),
                "model.gguf".into(),
                "--language".into(),
                "en".into(),
                "--overlay-dir".into(),
                "dev-overlay".into(),
            ];
            if command == "transcribe" {
                arguments.push("--vad".into());
                arguments.push("sample.wav".into());
            }
            assert!(
                parse_command(&arguments).is_err(),
                "--overlay-dir without --overlay must be rejected for {command}"
            );
        }
        // Peer: --overlay is independent of translation.
        let parsed = parse_command(&[
            "peer-transcribe".into(),
            "--model".into(),
            "model.gguf".into(),
            "--language".into(),
            "en".into(),
            "--overlay".into(),
        ])
        .unwrap();
        match parsed {
            Command::PeerTranscribe {
                overlay: true,
                overlay_dir: None,
                translate: false,
                ..
            } => {}
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn peer_transcribe_validates_usage() {
        let base = ["peer-transcribe", "--model", "m.gguf", "--language", "en"];
        let with = |extra: &[&str]| {
            base.iter()
                .chain(extra.iter())
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        // The bounded duration accepts 1..=300 whole seconds only.
        assert!(parse_command(&with(&["--duration", "1"])).is_ok());
        assert!(parse_command(&with(&["--duration", "300"])).is_ok());
        for bad in ["0", "301", "ten", "1.5", "-3"] {
            assert!(
                parse_command(&with(&["--duration", bad])).is_err(),
                "duration {bad} must be rejected"
            );
        }
        // Required options.
        assert!(
            parse_command(&["peer-transcribe".into(), "--language".into(), "en".into(),]).is_err()
        );
        assert!(
            parse_command(&["peer-transcribe".into(), "--model".into(), "m.gguf".into(),]).is_err()
        );
        // --device requires Vulkan, as on the self command.
        assert!(parse_command(&with(&["--device", "0000:01:00.0"])).is_err());
        // Unknown options and positional arguments are rejected; peer
        // output has no OSC switch. Translation is a separate explicit
        // opt-in, never implied by any other option.
        assert!(parse_command(&with(&["--translate"])).is_ok());
        assert!(parse_command(&with(&["--osc"])).is_err());
        assert!(parse_command(&with(&["input.wav"])).is_err());
    }

    #[test]
    fn peer_smoke_captures_transcribes_and_stops_the_helper() {
        let helper = ScriptedHelper::new(vec![
            mono_frame(&[0.5; 1536]),
            PeerHelperEvent::TargetExited,
        ]);
        let probe = helper.probe();
        let (mut adapter, mut pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).with_format(mono_16khz()))],
            &[0.9, 0.9, 0.9],
            StubPeerTranscriber,
        );
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        let started = result.started.as_ref().unwrap();
        assert_eq!(started.epoch, 1);
        assert_eq!(started.identity.instance_id, "100:5");
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].utterance_id, 1);
        assert_eq!(result.transcripts[0].capture_epoch, 1);
        assert_eq!(result.transcripts[0].report.text, "en:1536");
        assert_eq!(
            result.run_end,
            Some(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
        assert!(!result.has_errors());
        assert_eq!(result.dropped_chunks, 0);
        // The helper was stopped by the run, never left behind.
        assert!(probe.stopped());

        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", false);
        assert_eq!(envelope["schema"], "hex-vrc-peer-pipeline-v1");
        assert_eq!(envelope["requestedDurationSeconds"], 60);
        assert_eq!(envelope["capture"]["instanceId"], "100:5");
        assert_eq!(envelope["capture"]["epoch"], 1);
        assert_eq!(envelope["capture"]["sampleRate"], 16_000);
        assert_eq!(envelope["capture"]["sampleFormat"], "f32le");
        assert_eq!(envelope["runEnd"]["kind"], "target-exited");
        assert_eq!(envelope["droppedChunks"], 0);
        // The helper-side loss counters ride the same envelope; a scripted
        // fake reports its (zero) counters rather than omitting them.
        assert_eq!(envelope["helperDroppedFrames"], 0);
        assert_eq!(envelope["helperDiscontinuities"], 0);
        assert_eq!(envelope["utterances"][0]["text"], "en:1536");
        assert_eq!(envelope["utterances"][0]["captureEpoch"], 1);
        assert!(envelope.get("captureError").is_none());
        assert!(envelope.get("pipelineError").is_none());
    }

    #[test]
    fn peer_smoke_reports_capture_start_failure_with_an_empty_envelope() {
        let (mut adapter, mut pipeline) =
            peer_smoke_fixture(vec![vec![]], vec![], &[], StubPeerTranscriber);
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        assert!(result.started.is_none());
        assert!(result.transcripts.is_empty());
        let error = result.capture_error.as_deref().unwrap();
        assert!(
            error.contains("VRChat is not running"),
            "unexpected: {error}"
        );
        assert!(result.has_errors());
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", false);
        assert_eq!(envelope["capture"], serde_json::Value::Null);
        assert!(
            envelope["captureError"]
                .as_str()
                .unwrap()
                .contains("VRChat is not running")
        );
        assert_eq!(envelope["utterances"], serde_json::json!([]));
        assert!(!result.error_summary().is_empty());
    }

    #[test]
    fn peer_smoke_preserves_completed_transcripts_on_a_source_failure() {
        let (mut adapter, mut pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::SourceFailure("wasapi glitch".into()),
            ])],
            &[0.9, 0.9, 0.9],
            StubPeerTranscriber,
        );
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        // The utterance sealed by the flush after the failure survives.
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].report.text, "en:1536");
        match &result.run_end {
            Some(PeerRunEnd::SourceFailure {
                instance_id,
                reason,
            }) => {
                assert_eq!(instance_id, "100:5");
                assert!(reason.contains("wasapi glitch"));
            }
            other => panic!("expected a source failure, got {other:?}"),
        }
        assert!(result.has_errors());
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", false);
        assert_eq!(envelope["runEnd"]["kind"], "source-failure");
        assert_eq!(envelope["utterances"][0]["text"], "en:1536");
        // The exit summary carries diagnostics, never transcript text.
        assert!(!result.error_summary().contains("en:1536"));
    }

    #[test]
    fn peer_smoke_preserves_completed_transcripts_on_pipeline_failure() {
        let (mut adapter, mut pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::Discontinuity,
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::TargetExited,
            ])],
            &[0.9; 6],
            FailFirstPeerTranscriber { calls: 0 },
        );
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        // Utterance 1's seal failed on the first ASR call, but the
        // discontinuity chunk was still processed and utterance 2 completed
        // at the flush.
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].utterance_id, 2);
        assert_eq!(result.transcripts[0].report.text, "en:1536");
        assert_eq!(result.pipeline_errors.len(), 1);
        assert!(result.pipeline_errors[0].contains("ASR failed for utterance 1"));
        assert!(result.has_errors());
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", false);
        assert!(
            envelope["pipelineError"]
                .as_str()
                .unwrap()
                .contains("ASR failed for utterance 1")
        );
        assert_eq!(envelope["utterances"][0]["text"], "en:1536");
    }

    #[test]
    fn peer_smoke_is_bounded_when_capture_stays_idle() {
        let (mut adapter, mut pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![ok_start(vec![])],
            &[],
            StubPeerTranscriber,
        );
        let started = Instant::now();
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_millis(120));
        let elapsed = started.elapsed();
        assert!(result.started.is_some());
        assert_eq!(result.run_end, None);
        assert!(result.transcripts.is_empty());
        assert!(!result.has_errors());
        // The wait is bounded by the requested duration, never unbounded.
        assert!(elapsed >= Duration::from_millis(120));
        assert!(elapsed < Duration::from_secs(30));
    }

    /// Helper that stays silent until stopped, then delivers its buffered
    /// tail with scripted loss counters: the native helper's stop-drain
    /// contract.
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

        fn metrics(&self) -> PeerHelperMetrics {
            PeerHelperMetrics {
                dropped_frames: 2,
                discontinuities: 1,
            }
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

    #[test]
    fn peer_smoke_drains_the_stop_time_tail_before_the_pipeline_flush() {
        // The helper delivers nothing while polled; the audio and the
        // terminal event arrive only inside the stop. They must still reach
        // the pipeline (before the flush) and the envelope.
        let helper = StopTailHelper {
            tail: VecDeque::from(vec![
                mono_frame(&[0.5; 1536]),
                PeerHelperEvent::TargetExited,
            ]),
            stopped: false,
        };
        let resolver = PeerResolver::new(
            ScriptedSnapshots::new(vec![vec![vrchat_snapshot(100, 5)]]),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(resolver, StopTailFactory(Some(helper)));
        let gating = VadGating::new(
            FakePeerEngine::scripted(&[0.9, 0.9, 0.9]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline = PeerPipeline::new(gating, StubPeerTranscriber, "en");
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_millis(120));
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].report.text, "en:1536");
        // The tail's terminal metadata is reported even though the run was
        // stopped at the deadline, not by the target exit.
        assert_eq!(
            result.run_end,
            Some(PeerRunEnd::TargetExited {
                instance_id: "100:5".into(),
            })
        );
        // The helper's loss counters reach the envelope; a zero elsewhere
        // would hide them.
        assert_eq!(result.helper_dropped_frames, 2);
        assert_eq!(result.helper_discontinuities, 1);
        assert!(!result.has_errors());
        let envelope = peer_smoke_envelope(&result, Duration::from_millis(120), "en", false);
        assert_eq!(envelope["runEnd"]["kind"], "target-exited");
        assert_eq!(envelope["helperDroppedFrames"], 2);
        assert_eq!(envelope["helperDiscontinuities"], 1);
        assert_eq!(envelope["utterances"][0]["text"], "en:1536");
    }

    #[test]
    fn peer_smoke_a_deadline_stop_with_the_target_alive_has_no_run_end() {
        // VRChat is still alive when the deadline lands: the helper's
        // stop-time tail carries only audio (a parent-requested stop is
        // never a target exit), so the run has no end and the envelope
        // reports none — while the tail audio still transcribes.
        let helper = StopTailHelper {
            tail: VecDeque::from(vec![mono_frame(&[0.5; 1536])]),
            stopped: false,
        };
        let resolver = PeerResolver::new(
            ScriptedSnapshots::new(vec![vec![vrchat_snapshot(100, 5)]]),
            PlatformSupport::Supported,
        );
        let mut adapter = PeerCaptureAdapter::new(resolver, StopTailFactory(Some(helper)));
        let gating = VadGating::new(
            FakePeerEngine::scripted(&[0.9, 0.9, 0.9]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline = PeerPipeline::new(gating, StubPeerTranscriber, "en");
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_millis(120));
        assert_eq!(result.run_end, None);
        assert!(!result.has_errors());
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].report.text, "en:1536");
        let envelope = peer_smoke_envelope(&result, Duration::from_millis(120), "en", false);
        assert_eq!(envelope["runEnd"], serde_json::Value::Null);
        assert_eq!(envelope["utterances"][0]["text"], "en:1536");
    }

    #[test]
    fn peer_envelope_bounds_and_marks_truncated_errors() {
        let long = "x".repeat(MAX_ERROR_CHARS * 3);
        let result = PeerSmokeResult {
            capture_error: Some(long.clone()),
            run_end: Some(PeerRunEnd::SourceFailure {
                instance_id: "100:5".into(),
                reason: long,
            }),
            ..PeerSmokeResult::default()
        };
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(10), "en", false);
        let capture_error = envelope["captureError"].as_str().unwrap();
        assert_eq!(capture_error.chars().count(), MAX_ERROR_CHARS + 1);
        assert!(capture_error.ends_with('…'));
        let reason = envelope["runEnd"]["reason"].as_str().unwrap();
        assert_eq!(reason.chars().count(), MAX_ERROR_CHARS + 1);
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn peer_envelope_counts_suppressed_pipeline_errors() {
        let mut result = PeerSmokeResult::default();
        for index in 0..(MAX_PIPELINE_ERRORS + 3) {
            result.record_pipeline_error(format!("failure {index}"));
        }
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(10), "en", false);
        let pipeline_error = envelope["pipelineError"].as_str().unwrap();
        assert!(pipeline_error.contains("failure 0"));
        assert!(pipeline_error.contains("failure 7"));
        assert!(!pipeline_error.contains("failure 8"));
        assert!(pipeline_error.contains("3 further pipeline error(s)"));
    }

    struct PeerRecordedRequest {
        path: String,
        body: serde_json::Value,
    }

    /// Deterministic loopback fake for one peer translation provider. It
    /// never leaves the machine and scripts one canned response per
    /// connection, like the self pipeline's provider fake.
    struct FakePeerProvider {
        url: String,
        records: Arc<Mutex<Vec<PeerRecordedRequest>>>,
        handle: thread::JoinHandle<()>,
    }

    impl FakePeerProvider {
        fn start(responses: Vec<(u16, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let records = Arc::new(Mutex::new(Vec::new()));
            let server_records = Arc::clone(&records);
            let handle = thread::spawn(move || {
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = read_peer_request(&mut stream);
                    server_records.lock().unwrap().push(request);
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                url: format!("http://{address}"),
                records,
                handle,
            }
        }

        fn config(&self, key: &str) -> ProviderConfig {
            ProviderConfig::new(
                TranslationProtocol::OpenAiChatCompletions,
                &self.url,
                "translation-model",
                SecretString::new(key),
                64,
                Duration::from_secs(2),
            )
        }

        fn finish(self) -> Vec<PeerRecordedRequest> {
            self.handle.join().unwrap();
            std::mem::take(&mut *self.records.lock().unwrap())
        }
    }

    fn read_peer_request(stream: &mut std::net::TcpStream) -> PeerRecordedRequest {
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
        let path = headers
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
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
        let body = serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap();
        PeerRecordedRequest { path, body }
    }

    fn peer_translation_success(text: &str) -> (u16, String) {
        (
            200,
            format!(
                "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                serde_json::to_string(text).unwrap(),
            ),
        )
    }

    fn peer_translation_failure() -> (u16, String) {
        (503, "{\"error\":{\"message\":\"unavailable\"}}".into())
    }

    /// A peer translation stage with the manually selected source language
    /// and the peer (system-language) target, exactly as the CLI builds it.
    fn peer_stage(primary: ProviderConfig, backup: Option<ProviderConfig>) -> TranslationStage {
        TranslationStage::new(
            Translator::new(Some(primary), backup),
            PromptSet::load(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("assets")
                    .join("prompts"),
            )
            .unwrap(),
            "English",
            "Russian",
            InputChannel::Peer,
            true,
        )
    }

    /// ASR stub that returns whitespace-only text, as real models do for
    /// silence or non-speech noise.
    struct BlankPeerTranscriber;

    impl SpeechTranscriber for BlankPeerTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: "  ".into(),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / 16_000.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    /// One scripted peer smoke run with an attached translation stage,
    /// rendered with `--translate` output enabled.
    fn peer_translation_smoke<T: SpeechTranscriber>(
        transcriber: T,
        stage: TranslationStage,
    ) -> (PeerSmokeResult, serde_json::Value) {
        let helper = ScriptedHelper::new(vec![
            mono_frame(&[0.5; 1536]),
            PeerHelperEvent::TargetExited,
        ]);
        let (mut adapter, pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).with_format(mono_16khz()))],
            &[0.9, 0.9, 0.9],
            transcriber,
        );
        let mut pipeline = pipeline.with_translation(stage);
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", true);
        (result, envelope)
    }

    #[test]
    fn peer_output_without_translate_is_source_only_and_contacts_nothing() {
        // No translation stage is built without --translate, so there is no
        // provider that peer text could leave the machine through.
        let helper = ScriptedHelper::new(vec![
            mono_frame(&[0.5; 1536]),
            PeerHelperEvent::TargetExited,
        ]);
        let (mut adapter, mut pipeline) = peer_smoke_fixture(
            vec![vec![vrchat_snapshot(100, 5)]],
            vec![Ok(ScriptedStart::new(helper).with_format(mono_16khz()))],
            &[0.9, 0.9, 0.9],
            StubPeerTranscriber,
        );
        let result = run_peer_smoke(&mut adapter, &mut pipeline, Duration::from_secs(60));
        assert_eq!(result.transcripts.len(), 1);
        assert_eq!(result.transcripts[0].translation, None);
        let envelope = peer_smoke_envelope(&result, Duration::from_secs(60), "en", false);
        let utterance = &envelope["utterances"][0];
        assert_eq!(utterance["text"], "en:1536");
        assert!(utterance.get("translation").is_none());
        assert!(utterance.get("translationError").is_none());
    }

    #[test]
    fn peer_translation_primary_success_adds_translation_beside_the_source() {
        let primary = FakePeerProvider::start(vec![peer_translation_success("privet")]);
        let (result, envelope) = peer_translation_smoke(
            StubPeerTranscriber,
            peer_stage(primary.config("peer-primary-key"), None),
        );
        assert!(!result.has_errors());
        let utterance = &envelope["utterances"][0];
        // The immutable source text is always preserved beside the
        // translation; only success adds translated fields.
        assert_eq!(utterance["text"], "en:1536");
        assert_eq!(utterance["translation"]["text"], "privet");
        assert_eq!(utterance["translation"]["provider"], "primary");
        assert_eq!(utterance["translation"]["targetLanguage"], "Russian");
        assert!(utterance.get("translationError").is_none());

        let requests = primary.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/chat/completions");
        let system = requests[0].body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Source: English"));
        assert!(system.contains("Target: Russian"));
        assert!(system.contains("Channel: peer"));
        let user = requests[0].body["messages"][1]["content"].as_str().unwrap();
        assert_eq!(user, "<input>\nen:1536\n</input>");
    }

    #[test]
    fn peer_translation_primary_failure_falls_back_to_the_backup() {
        let primary = FakePeerProvider::start(vec![peer_translation_failure()]);
        let backup = FakePeerProvider::start(vec![peer_translation_success("backup privet")]);
        let (result, envelope) = peer_translation_smoke(
            StubPeerTranscriber,
            peer_stage(
                primary.config("peer-primary-key"),
                Some(backup.config("peer-backup-key")),
            ),
        );
        assert!(!result.has_errors());
        let utterance = &envelope["utterances"][0];
        assert_eq!(utterance["text"], "en:1536");
        assert_eq!(utterance["translation"]["text"], "backup privet");
        assert_eq!(utterance["translation"]["provider"], "backup");
        assert_eq!(utterance["translation"]["targetLanguage"], "Russian");
        assert_eq!(primary.finish().len(), 1);
        assert_eq!(backup.finish().len(), 1);
    }

    #[test]
    fn peer_translation_total_failure_keeps_the_source_and_reports_a_sanitized_error() {
        let primary = FakePeerProvider::start(vec![peer_translation_failure()]);
        let backup = FakePeerProvider::start(vec![peer_translation_failure()]);
        let (result, envelope) = peer_translation_smoke(
            StubPeerTranscriber,
            peer_stage(
                primary.config("peer-primary-key"),
                Some(backup.config("peer-backup-key")),
            ),
        );
        // A translation failure is not a pipeline failure: the run still
        // succeeds and the completed JSON keeps the source text.
        assert!(!result.has_errors());
        let utterance = &envelope["utterances"][0];
        assert_eq!(utterance["text"], "en:1536");
        assert_eq!(utterance["translation"], serde_json::Value::Null);
        let error = utterance["translationError"].as_str().unwrap();
        assert!(error.contains("all translation providers failed"));
        for forbidden in ["en:1536", "peer-primary-key", "peer-backup-key"] {
            assert!(
                !error.contains(forbidden),
                "translationError disclosed {forbidden}"
            );
        }
        // Peer output has no Chatbox route, translated or not.
        assert!(utterance.get("chatboxText").is_none());
        primary.finish();
        backup.finish();
    }

    #[test]
    fn peer_blank_asr_output_never_contacts_a_provider() {
        // The fake serves no responses, so any request would surface as a
        // translation error; the empty record list proves none was made.
        let primary = FakePeerProvider::start(vec![]);
        let (result, envelope) = peer_translation_smoke(
            BlankPeerTranscriber,
            peer_stage(primary.config("peer-primary-key"), None),
        );
        assert!(!result.has_errors());
        let utterance = &envelope["utterances"][0];
        assert_eq!(utterance["text"], "  ");
        assert!(utterance.get("translation").is_none());
        assert!(utterance.get("translationError").is_none());
        assert!(primary.finish().is_empty());
    }

    #[test]
    fn peer_translation_stage_uses_the_peer_target_setting() {
        let root = TestRoot::new("peer-configured");
        let paths = portable_paths(&root);
        std::fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "translation": {
                    "self_target_language": "en",
                    "peer_target_language": "ru",
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }))
            .unwrap(),
        )
        .unwrap();
        let peer = load_peer_translation_stage(&paths, "en").unwrap();
        assert_eq!(peer.target_language(), "Russian");
        // The self stage keeps its own target setting: the shared provider
        // policy did not change self behavior.
        let self_stage = load_translation_stage(&paths, "en").unwrap();
        assert_eq!(self_stage.target_language(), "English");
    }
}
