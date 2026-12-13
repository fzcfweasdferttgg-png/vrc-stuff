//! The Rune GUI for Hex VRC, built only with the `gui` Cargo feature
//! (`required-features`); the normal `hex-vrc` build neither builds this
//! binary nor compiles the windowing/GPU stack.
//!
//! This is the composition root for the window: it discovers the portable
//! paths, opens the settings store, builds the application session, injects
//! the initial model inventory, and wires the probe and model preparation
//! executors. All rules stay in `hex_vrc::application`; the window only
//! renders snapshots and emits intents.
//!
//! Usage:
//!   hex-vrc-gui [--tray] [-- Rune flags such as --snap/--scene/--theme]
//!   hex-vrc-gui --command "start" [--command "self off"] ...
//!
//! `--command` is the headless proof that CLI and GUI share one command set:
//! each command parses to the same `UiIntent` the window emits, is applied
//! through the same session, and the resulting snapshot prints as JSON.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hex_vrc::application::{self, ModelState, PreparationError, ProbeKind, ProbeReport, UiSession};
use hex_vrc::asr_runtime::{AsrRuntimeConfig, AsrRuntimes, CatalogArtifacts, GgufEngineLoader};
use hex_vrc::capture_runtime::{CaptureRuntime, native_capture_factory_with_catalog};
use hex_vrc::logging::Logging;
use hex_vrc::model_catalog::{self, ModelDefinition};
use hex_vrc::model_download::{DownloadError, ModelProvider};
use hex_vrc::model_import::{
    CatalogStore, DeleteOutcome, GgufFilePicker, GgufRoleValidator, ImportOutcome,
    delete_builtin_artifact, is_safe_installed_file,
};
use hex_vrc::native_picker::Win32GgufPicker;
use hex_vrc::paths::AppPaths;
use hex_vrc::probe_client::{self, ProbeMode, ProbeRequest};
use hex_vrc::secret::SecretsStore;
use hex_vrc::self_output::{ManualTextProcessor, ProductionSelfOutput};
use hex_vrc::settings::SettingsStore;
use hex_vrc::transcribe::enumerate_devices;
use hex_vrc::translation_history::TranslationHistory;
use hex_vrc::ui::{self, DeleteExecutor, GuiState, ImportExecutor, PrepareExecutor, ProbeExecutor};
use hex_vrc::vad_cpp::{CompositeGgufRoleValidator, enumerate_helper_devices, resolve_vad_helper};

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut commands = Vec::new();
    let mut rune_arguments = Vec::new();
    let mut tray = false;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--command" => {
                index += 1;
                match arguments.get(index) {
                    Some(command) => commands.push(command.clone()),
                    None => {
                        eprintln!("hex-vrc-gui: --command needs a value");
                        return ExitCode::from(2);
                    }
                }
            }
            "--tray" => tray = true,
            other => rune_arguments.push(other.to_owned()),
        }
        index += 1;
    }

    let paths = match AppPaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("hex-vrc-gui: {error}");
            return ExitCode::FAILURE;
        }
    };
    let store = SettingsStore::load(&paths.settings_file);
    // One owned imported-model catalog shared by the session, the single
    // import worker, ASR resolution, and capture VAD loading — no globals.
    let catalog = CatalogStore::load(&paths.catalog_file, &paths.models_dir);
    let mut session = UiSession::new(store)
        .with_secrets_store(SecretsStore::load(&paths.secrets_file))
        .with_catalog_store(catalog.clone());
    // The initial model inventory is file presence only: a present file is
    // `Unverified`, never `Verified` — verification happens only through an
    // explicit preparation or import.
    session.publish_model_inventory(&model_inventory(&paths, &catalog));
    // Native CPU/Vulkan enumeration belongs to the composition root only;
    // the session and views receive the immutable device snapshot list. The
    // optional vad.cpp helper is also queried so its PCI device ids are
    // available in Settings even when only the helper's Vulkan build sees a
    // GPU. A missing optional helper simply leaves the list unchanged.
    let mut devices = enumerate_devices().unwrap_or_else(|error| {
        eprintln!("hex-vrc-gui: compute device enumeration failed: {error}");
        Vec::new()
    });
    if let Ok(helper_devices) = enumerate_helper_devices(&resolve_vad_helper(&paths.native_dir)) {
        devices.extend(helper_devices);
    }
    session.publish_devices(devices);

    if !commands.is_empty() {
        return run_commands(session, &commands);
    }

    // Start the process logger before constructing runtimes so their startup
    // diagnostics are not lost. Later mode changes reach it through the narrow
    // applier injected below, never through view I/O. Initialization is
    // best-effort: the window still runs, and a failed initialization leaves an
    // applier that honestly reports why a saved mode cannot take effect.
    let logging = match Logging::init(&paths.logs_dir, session.settings().logging.mode) {
        Ok(logging) => Some(Arc::new(logging)),
        Err(error) => {
            eprintln!("hex-vrc-gui: logging could not be initialized: {error}");
            None
        }
    };

    // The shared ASR registry: one bounded owner per model key, so a later
    // self channel acquiring the same key shares the peer's loaded model
    // instead of duplicating it. Artifacts verify before they load.
    let runtimes = match AsrRuntimes::new(
        Arc::new(CatalogArtifacts::with_catalog(
            paths.models_dir.clone(),
            catalog.clone(),
        )),
        Arc::new(GgufEngineLoader),
        AsrRuntimeConfig::default(),
    ) {
        Ok(runtimes) => Arc::new(runtimes),
        Err(error) => {
            eprintln!("hex-vrc-gui: {error}");
            return ExitCode::FAILURE;
        }
    };
    let language = session.settings().ui.language;
    // One bounded in-memory translation history is shared by the capture
    // factory and the manual self-text handler on the same capture worker.
    let history = TranslationHistory::new();
    let output = match ProductionSelfOutput::vrchat(&paths, language.code()) {
        Ok(output) => Box::new(output),
        Err(error) => {
            eprintln!("hex-vrc-gui: the OSC output could not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let manual = ManualTextProcessor::portable(paths.clone(), history.clone());
    // The capture runtime owns the single worker (self microphone, peer
    // helper, manual text, and the shared OSC/overlay output owner); the
    // window only sees the client. Dropping the runtime after `app.run()`
    // joins the worker and shuts down the overlay, so nothing outlives it.
    let (capture, capture_client) = match CaptureRuntime::with_output(
        native_capture_factory_with_catalog(
            paths.clone(),
            runtimes,
            history,
            Some(catalog.clone()),
        ),
        manual,
        output,
    ) {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("hex-vrc-gui: the capture runtime could not start: {error}");
            return ExitCode::FAILURE;
        }
    };

    let mut state = GuiState::new(session)
        .with_probe_executor(probe_executor(paths.clone()))
        .with_prepare_executor(prepare_executor(paths.clone(), catalog.clone()))
        .with_import_executor(import_executor(
            catalog.clone(),
            Arc::new(Win32GgufPicker),
            Arc::new(CompositeGgufRoleValidator::new(resolve_vad_helper(
                &paths.native_dir,
            ))),
        ))
        .with_delete_executor(delete_executor(paths.clone(), catalog))
        .with_capture_client(capture_client);
    if let Some(logging) = &logging {
        let logging = Arc::clone(logging);
        state = state.with_log_mode_applier(Arc::new(move |mode| {
            logging.set_mode(mode).map_err(|error| error.to_string())
        }));
    } else {
        state = state.with_log_mode_applier(Arc::new(|_mode| -> Result<(), String> {
            Err("the process logger is not running".to_owned())
        }));
    }
    let app = rune::App::new(ui::app_spec())
        .init(move || state)
        .args(rune_arguments);
    let handle = app.handle();
    // The tray is optional: the window works without it, and a platform
    // without a tray simply returns None.
    let _tray = tray.then(|| ui::install_tray(&handle, language)).flatten();
    app.run();
    drop(capture);
    if let Some(logging) = &logging {
        logging.flush();
        logging.shutdown();
    }
    ExitCode::SUCCESS
}

/// Apply CLI commands through the same session the window drives, then print
/// the published snapshot as JSON. stdout stays machine-readable; per-command
/// outcomes go to stderr.
fn run_commands(mut session: UiSession, commands: &[String]) -> ExitCode {
    let mut failed = false;
    for command in commands {
        let words: Vec<&str> = command.split_whitespace().collect();
        let intent = match application::parse_command(&words) {
            Ok(intent) => intent,
            Err(message) => {
                eprintln!("hex-vrc-gui: {message}");
                return ExitCode::from(2);
            }
        };
        let outcome = session.apply(intent);
        match outcome.reason() {
            Some(reason) => {
                eprintln!("hex-vrc-gui: {command}: {reason}");
                failed = true;
            }
            None => eprintln!("hex-vrc-gui: {command}: applied"),
        }
    }
    match serde_json::to_string_pretty(&session.snapshot()) {
        Ok(json) => println!("{json}"),
        Err(error) => {
            eprintln!("hex-vrc-gui: the snapshot could not be serialized: {error}");
            return ExitCode::FAILURE;
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The initial model inventory from file presence under the portable
/// `var/models` directory. Presence is honestly `Unverified`: only an
/// explicit preparation that passes exact size + SHA-256 verification may
/// publish `Verified`.
fn model_inventory(paths: &AppPaths, catalog: &CatalogStore) -> Vec<(String, ModelState)> {
    let mut inventory: Vec<(String, ModelState)> = model_catalog::DEFINITIONS
        .iter()
        .map(|definition| {
            let state = if is_safe_installed_file(&definition.installed_path(&paths.models_dir)) {
                ModelState::Unverified
            } else {
                ModelState::NotInstalled
            };
            (definition.id.to_owned(), state)
        })
        .collect();
    inventory.extend(catalog.inventory());
    inventory
}

/// The real model preparation executor: built-ins download from Hugging Face
/// (or ModelScope via the CLI `--source` option) at the host's pinned revision
/// and exact size/SHA-256; imported models only re-verify their local bytes
/// against the recorded size + SHA-256 and never touch the network.
fn prepare_executor(
    paths: AppPaths,
    catalog: hex_vrc::model_import::SharedCatalog,
) -> PrepareExecutor {
    Arc::new(move |id: &str, cancelled: &AtomicBool, on_progress| {
        if let Some(definition) = ModelDefinition::by_id(id) {
            return model_catalog::prepare_with_progress(
                definition,
                ModelProvider::HuggingFace,
                &paths.models_dir,
                cancelled,
                on_progress,
            )
            .map(|_| ())
            .map_err(|error| match error {
                DownloadError::Cancelled => PreparationError::Cancelled,
                other => PreparationError::Failed(other.to_string()),
            });
        }
        let record = catalog
            .find(id)
            .ok_or_else(|| PreparationError::Failed(format!("unknown model: {id}")))?;
        if cancelled.load(Ordering::Acquire) {
            return Err(PreparationError::Cancelled);
        }
        let path = record.installed_path(&paths.models_dir);
        if !is_safe_installed_file(&path) {
            return Err(PreparationError::Failed(
                "the imported model file is missing or unsafe; re-import the GGUF file".to_owned(),
            ));
        }
        hex_vrc::artifact::verify_file_with_progress(
            &path,
            &record.spec(),
            cancelled,
            &mut |bytes| {
                on_progress(hex_vrc::model_catalog::ModelProgress {
                    completed_bytes: bytes,
                    total_bytes: record.bytes,
                    verifying: true,
                });
            },
        )
        .map(|_| ())
        .map_err(|error| match error {
            hex_vrc::artifact::VerifyError::Cancelled => PreparationError::Cancelled,
            other => PreparationError::Failed(other.to_string()),
        })
    })
}

/// The real model delete executor: built-ins remove only their catalog-owned
/// installed file; imported models run the transactional quarantine + catalog
/// commit in the shared catalog store.
fn delete_executor(
    paths: AppPaths,
    catalog: hex_vrc::model_import::SharedCatalog,
) -> DeleteExecutor {
    Arc::new(move |id: &str, cancelled: &AtomicBool| {
        if cancelled.load(Ordering::Acquire) {
            return Err("model deletion was cancelled".to_owned());
        }
        if let Some(definition) = ModelDefinition::by_id(id) {
            return delete_builtin_artifact(definition, &paths.models_dir)
                .map(|removed_file| DeleteOutcome::Deleted { removed_file });
        }
        catalog.delete_imported(id, cancelled)
    })
}

/// The real GGUF import executor: the injected native picker port chooses the
/// source file on the worker thread, then the shared catalog streams, hashes,
/// validates the role on CPU, atomically promotes, re-verifies, and saves.
fn import_executor(
    catalog: hex_vrc::model_import::SharedCatalog,
    picker: Arc<dyn GgufFilePicker>,
    validator: Arc<dyn GgufRoleValidator>,
) -> ImportExecutor {
    Arc::new(move |role, name, cancelled| {
        if cancelled.load(Ordering::Acquire) {
            return Ok(ImportOutcome::Cancelled);
        }
        let Some(source) = picker.pick_gguf(role)? else {
            return Ok(ImportOutcome::Cancelled);
        };
        catalog.import(
            &hex_vrc::model_import::ImportRequest {
                source: &source,
                role,
                name,
                imported_at: &jiff::Timestamp::now().to_string(),
            },
            validator.as_ref(),
            cancelled,
        )
    })
}

/// The real probe executor: supervise the optional `hex-vrc-probe` component
/// through the existing client and summarize its exit contract. Parsing the
/// structured JSON report into per-metric snapshot fields is follow-up work;
/// the report path is published so the Diagnostics view can point at it.
fn probe_executor(paths: AppPaths) -> ProbeExecutor {
    Arc::new(move |kind| {
        let report = paths.logs_dir.join("probe-report.json");
        let request = ProbeRequest {
            mode: match kind {
                ProbeKind::System => ProbeMode::System,
                ProbeKind::Capture => ProbeMode::Capture,
            },
            output: Some(report.clone()),
            ..ProbeRequest::default()
        };
        match probe_client::run(&request, &paths) {
            Ok(code) if code == ExitCode::SUCCESS => Ok(ProbeReport {
                summary: "the probe completed successfully".to_owned(),
                report_path: Some(report.to_string_lossy().into_owned()),
            }),
            Ok(_) => Err(format!(
                "the probe reported a failure; see its output and report at {}",
                report.display()
            )),
            Err(message) => Err(message),
        }
    })
}
