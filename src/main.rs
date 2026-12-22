//! Composition root for the `prototype-1` desktop binary and local test CLI.

use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use prototype_1::adapters::audio::NativeAudioInput;
use prototype_1::adapters::models::ModelCatalog;
use prototype_1::app::AppCore;
use prototype_1::checks::{run_check, run_suite};
use prototype_1::gui::PrototypeApp;
use prototype_1::mcp::{
    ChannelBridge, McpCheckServer, ensure_pipe_token, mcp_pipe_name, pump_bridge,
};
use prototype_1::paths::AppPaths;
use prototype_1::pipeline::build_pipeline_runtime;
use prototype_1::ports::{
    CancellationToken, ModelCatalogPort, PipelineRuntime, UnavailablePipelineRuntime,
};
use prototype_1::settings::{SecretsStore, SettingsStore};
use prototype_1::speaker_identity::{
    BackendRequest, EnrollmentRequest, EvaluationRequest, SpeakerIdentityService,
};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("prototype-1: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => run_gui().map(|()| ExitCode::SUCCESS),
        Some("--version" | "-V") => {
            // Noninteractive identity probe: never discovers or creates var/.
            println!("prototype-1 {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        Some("check") => run_check_cli(&args[1..]),
        Some("speakers") => run_speakers_cli(&args[1..]),
        Some("mcp") => run_mcp_cli(&args[1..]),
        Some("--help" | "-h") => {
            print_usage();
            Ok(ExitCode::SUCCESS)
        }
        Some(other) => Err(format!("unknown command '{other}'; use --help for usage")),
    }
}

fn print_usage() {
    println!(
        "prototype-1 {version}\n\
         Usage:\n\
         \x20 prototype-1                              Launch the native GUI\n\
         \x20 prototype-1 --version                    Print version without creating var/\n\
         \x20 prototype-1 check --json [--scenario ID] Run deterministic synthetic checks\n\
         \x20 prototype-1 speakers enroll ...             Enroll a named speaker from a WAV clip\n\
         \x20 prototype-1 speakers evaluate ...           Evaluate speaker identity from a manifest\n\
         \x20 prototype-1 mcp serve [--pipe NAME]      Serve the local MCP named-pipe adapter\n\
         \x20 prototype-1 mcp stdio [--pipe NAME]      Bridge stdin/stdout to the MCP named pipe",
        version = env!("CARGO_PKG_VERSION")
    );
}

fn compose_core(
    paths: AppPaths,
    settings: SettingsStore,
    secrets: SecretsStore,
) -> Result<AppCore, String> {
    let catalog: Arc<dyn ModelCatalogPort> =
        Arc::new(ModelCatalog::with_default_models(&paths.models_dir).map_err(|e| e.to_string())?);
    // `NativeAudioInput` is stateless apart from an atomic epoch counter; the
    // pipeline and `AppCore` each receive their own lightweight handle.
    let runtime: Box<dyn PipelineRuntime> =
        match build_pipeline_runtime(&paths, Some(Box::new(NativeAudioInput::new()))) {
            Ok(runtime) => Box::new(runtime),
            Err(error) => {
                eprintln!("prototype-1: pipeline composition unavailable: {error}");
                Box::new(UnavailablePipelineRuntime)
            }
        };
    let audio_input: Box<dyn prototype_1::ports::AudioInputPort> =
        Box::new(NativeAudioInput::new());
    Ok(
        AppCore::with_audio_input(paths, settings, secrets, runtime, Some(audio_input))
            .with_model_catalog(catalog),
    )
}

fn run_gui() -> Result<(), String> {
    let paths = AppPaths::discover().map_err(|error| error.to_string())?;
    paths
        .ensure_directories()
        .map_err(|error| error.to_string())?;
    let settings = SettingsStore::load(&paths.settings_file);
    let secrets = SecretsStore::load(&paths.secrets_file);
    let core = compose_core(paths, settings, secrets)?;
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("prototype-1 - speaker-attributed translation")
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([820.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "prototype-1",
        options,
        Box::new(move |_creation_context| Ok(Box::new(PrototypeApp::new(core)))),
    )
    .map_err(|error| error.to_string())
}

fn run_check_cli(args: &[String]) -> Result<ExitCode, String> {
    if !args.iter().any(|arg| arg == "--json") {
        return Err("usage: prototype-1 check --json [--scenario <id>]".to_owned());
    }
    let scenario = args
        .windows(2)
        .find(|pair| pair[0] == "--scenario")
        .map(|pair| pair[1].as_str());
    let cancellation = CancellationToken::new();
    if let Some(scenario_id) = scenario {
        let report = run_check(scenario_id, &cancellation)?;
        let passed = report.passed;
        let json = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
        println!("{json}");
        return Ok(if passed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let suite = run_suite(&cancellation);
    let all_passed = suite.failed == 0 && suite.total > 0;
    let json = serde_json::to_string_pretty(&suite).map_err(|error| error.to_string())?;
    println!("{json}");
    Ok(if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[derive(Default)]
struct IdentityCliOptions {
    values: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

fn parse_identity_options(args: &[String]) -> Result<IdentityCliOptions, String> {
    if args.len() > 64 {
        return Err("too many speaker command arguments".to_owned());
    }
    let mut parsed = IdentityCliOptions::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if matches!(arg, "--cpu" | "--use-saved-registry") {
            if !parsed.flags.insert(arg.to_owned()) {
                return Err(format!("duplicate speaker option '{arg}'"));
            }
            index += 1;
            continue;
        }
        if !matches!(
            arg,
            "--name"
                | "--audio"
                | "--manifest"
                | "--start-ms"
                | "--end-ms"
                | "--identity-id"
                | "--vulkan-pci"
        ) {
            return Err(format!("unknown speaker option '{arg}'"));
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("speaker option '{arg}' requires a value"))?;
        if value.starts_with("--") {
            return Err(format!(
                "speaker option '{arg}' requires a value, not another option"
            ));
        }
        if parsed
            .values
            .insert(arg.to_owned(), value.clone())
            .is_some()
        {
            return Err(format!("duplicate speaker option '{arg}'"));
        }
        index += 2;
    }
    Ok(parsed)
}

fn identity_backend(options: &IdentityCliOptions) -> Result<BackendRequest, String> {
    let cpu = options.flags.contains("--cpu");
    let vulkan_pci = options.values.get("--vulkan-pci").cloned();
    if cpu && vulkan_pci.is_some() {
        return Err("--cpu cannot be combined with --vulkan-pci".to_owned());
    }
    Ok(BackendRequest {
        backend: cpu.then(|| "cpu".to_owned()),
        vulkan_pci,
    })
}

fn identity_u64(options: &IdentityCliOptions, name: &str) -> Result<Option<u64>, String> {
    options
        .values
        .get(name)
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|error| format!("{name} must be an unsigned integer: {error}"))
        })
        .transpose()
}

fn ensure_identity_mode_options(mode: &str, options: &IdentityCliOptions) -> Result<(), String> {
    let (allowed_flags, allowed_values): (&[&str], &[&str]) = match mode {
        "enroll" => (
            &["--cpu"],
            &[
                "--name",
                "--audio",
                "--start-ms",
                "--end-ms",
                "--identity-id",
                "--vulkan-pci",
            ],
        ),
        "evaluate" => (
            &["--cpu", "--use-saved-registry"],
            &["--manifest", "--vulkan-pci"],
        ),
        _ => return Err("speakers requires enroll or evaluate".to_owned()),
    };
    if options
        .flags
        .iter()
        .any(|flag| !allowed_flags.contains(&flag.as_str()))
        || options
            .values
            .keys()
            .any(|name| !allowed_values.contains(&name.as_str()))
    {
        return Err(format!("an option is not valid for speakers {mode}"));
    }
    Ok(())
}

fn print_speakers_usage() {
    println!(
        "prototype-1 speakers enroll --name NAME --audio WAV [--start-ms N --end-ms N] [--identity-id N] [--cpu | --vulkan-pci BDF]\n\
         prototype-1 speakers evaluate --manifest JSON [--use-saved-registry] [--cpu | --vulkan-pci BDF]"
    );
}

fn run_speakers_cli(args: &[String]) -> Result<ExitCode, String> {
    let Some(mode) = args.first().map(String::as_str) else {
        print_speakers_usage();
        return Err("speakers requires enroll or evaluate".to_owned());
    };
    if matches!(mode, "--help" | "-h") {
        print_speakers_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let options = parse_identity_options(&args[1..])?;
    ensure_identity_mode_options(mode, &options)?;
    let backend = identity_backend(&options)?;
    let paths = AppPaths::discover().map_err(|error| error.to_string())?;
    let service = SpeakerIdentityService::new(paths);
    match mode {
        "enroll" => {
            let display_name = options
                .values
                .get("--name")
                .cloned()
                .ok_or_else(|| "enroll requires --name".to_owned())?;
            let audio_path = options
                .values
                .get("--audio")
                .cloned()
                .ok_or_else(|| "enroll requires --audio".to_owned())?;
            let request = EnrollmentRequest {
                display_name,
                audio_path: audio_path.into(),
                start_ms: identity_u64(&options, "--start-ms")?,
                end_ms: identity_u64(&options, "--end-ms")?,
                identity_id: identity_u64(&options, "--identity-id")?,
                backend,
            };
            let result = service
                .enroll(&request)
                .map_err(|error| error.to_string())?;
            let json = serde_json::to_string_pretty(&result).map_err(|error| error.to_string())?;
            println!("{json}");
            Ok(ExitCode::SUCCESS)
        }
        "evaluate" => {
            let manifest_path = options
                .values
                .get("--manifest")
                .cloned()
                .ok_or_else(|| "evaluate requires --manifest".to_owned())?;
            let request = EvaluationRequest {
                manifest_path: manifest_path.into(),
                use_saved_registry: options.flags.contains("--use-saved-registry"),
                backend,
            };
            let report = service
                .evaluate(&request)
                .map_err(|error| error.to_string())?;
            let json = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
            println!("{json}");
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            print_speakers_usage();
            Err("speakers requires enroll or evaluate".to_owned())
        }
    }
}

fn run_mcp_cli(args: &[String]) -> Result<ExitCode, String> {
    let Some(mode) = args.first().map(String::as_str) else {
        return Err("usage: prototype-1 mcp <serve|stdio> [--pipe <name>]".to_owned());
    };
    let paths = AppPaths::discover().map_err(|error| error.to_string())?;
    paths
        .ensure_directories()
        .map_err(|error| error.to_string())?;
    let default_pipe = mcp_pipe_name(&paths.installation_root);
    let pipe_name = args
        .windows(2)
        .find(|pair| pair[0] == "--pipe")
        .map_or(default_pipe, |pair| pair[1].clone());
    let mut secrets = SecretsStore::load(&paths.secrets_file);
    let token = ensure_pipe_token(&mut secrets)?;

    match mode {
        "serve" => {
            let settings = SettingsStore::load(&paths.settings_file);
            let core = compose_core(paths, settings, secrets)?;
            serve_headless(core, pipe_name, token)?;
            Ok(ExitCode::SUCCESS)
        }
        "stdio" => {
            #[cfg(windows)]
            prototype_1::mcp::run_mcp_stdio(&pipe_name, &token)?;
            #[cfg(not(windows))]
            return Err("the MCP named-pipe stdio adapter is supported on Windows only".to_owned());
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!(
            "unknown mcp mode '{other}'; expected serve or stdio"
        )),
    }
}

fn serve_headless(mut core: AppCore, pipe_name: String, token: String) -> Result<(), String> {
    let (bridge, receiver) = ChannelBridge::new(prototype_1::mcp::COMMAND_CHANNEL_CAPACITY);
    let shutting_down = Arc::new(AtomicBool::new(false));
    let cancel = tokio_util::sync::CancellationToken::new();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|error| format!("could not start MCP runtime: {error}"))?;

    let server_cancel = cancel.clone();
    let shutdown_flag = shutting_down.clone();
    let server_error = Arc::new(std::sync::Mutex::new(None));
    let server_error_flag = server_error.clone();
    let identity = SpeakerIdentityService::new(core.paths().clone());
    let server_task = std::thread::Builder::new()
        .name("prototype-1-mcp".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                let server = McpCheckServer::new(Arc::new(bridge), shutdown_flag.clone())
                    .with_identity_service(identity);
                #[cfg(windows)]
                let result = prototype_1::mcp::run_named_pipe_server(
                    pipe_name,
                    server,
                    token,
                    server_cancel,
                )
                .await;
                #[cfg(not(windows))]
                let result: Result<(), String> = {
                    let _ = (pipe_name, server, token, server_cancel);
                    Err("the MCP named-pipe server is supported on Windows only".to_owned())
                };
                if let Err(error) = result
                    && let Ok(mut slot) = server_error_flag.lock()
                {
                    *slot = Some(error);
                }
                shutdown_flag.store(true, Ordering::Release);
            });
        })
        .map_err(|error| format!("could not spawn MCP thread: {error}"))?;

    while !shutting_down.load(Ordering::Acquire) {
        pump_bridge(&mut core, &receiver);
        std::thread::sleep(Duration::from_millis(50));
    }
    cancel.cancel();
    let _ = server_task.join();
    let error = server_error
        .lock()
        .map_err(|_| "MCP server state was poisoned".to_owned())?
        .take();
    match error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}
