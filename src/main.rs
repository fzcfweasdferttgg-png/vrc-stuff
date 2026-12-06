use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use hex_vrc::model_catalog::{ModelDefinition, prepare};
use hex_vrc::model_download::ModelProvider;
use hex_vrc::osc_chatbox::{
    Channel, ChatboxEvent, ChatboxPaginator, PAGE_INTERVAL, SystemClock, UdpOscSender,
};
use hex_vrc::paths::AppPaths;
use hex_vrc::prompt::{InputChannel, PromptSet};
use hex_vrc::resample::resample;
use hex_vrc::secret::SecretsFile;
use hex_vrc::self_pipeline::{
    PipelineError, TranslationStage, UtteranceTranscript, default_vad_path, load as load_pipeline,
};
use hex_vrc::settings::SettingsStore;
use hex_vrc::transcribe::{BackendSelection, GgufModel};
use hex_vrc::translate::{ProviderConfig, TranslationProtocol, Translator};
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
    },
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
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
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
        _ => Err(format!("unsupported arguments: {}", arguments.join(" "))),
    }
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
    let backend = match backend {
        "cpu" if device.is_none() => BackendSelection::Cpu,
        "cpu" => return Err("--device requires --backend vulkan".into()),
        "vulkan" => BackendSelection::Vulkan { device_id: device },
        _ => return Err("backend must be cpu or vulkan".into()),
    };
    Ok(Command::Transcribe {
        model: model.ok_or("--model is required")?,
        input: input.ok_or("one WAV input is required")?,
        language: language.ok_or("--language is required")?,
        backend,
        use_vad,
        translate,
        osc_address,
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

fn run(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Help => print_usage(),
        Command::Version => println!("{}", env!("CARGO_PKG_VERSION")),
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
        } => {
            let decoded = decode_mono_path(&input)?;
            let source_rate = decoded.sample_rate;
            let samples = resample(&decoded.samples, source_rate)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if use_vad {
                let paths = AppPaths::discover()?;
                let vad_path = default_vad_path(&paths.models_dir);
                let translation = if translate {
                    Some(load_translation_stage(&paths, &language)?)
                } else {
                    None
                };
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
                let osc_error = match osc_address {
                    Some(destination) => publish_chatbox(&completed, destination).err(),
                    None => None,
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
    }
    Ok(())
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

/// Build the opt-in translation stage from the portable settings/secrets
/// files. API keys come only from `secrets.json`; they are never accepted on
/// the command line and never written to logs or error output.
///
/// Primary and backup are validated independently: an invalid or incomplete
/// slot is dropped with a warning and never disables the other usable slot.
/// The stage is created only when at least one usable provider exists.
fn load_translation_stage(
    paths: &AppPaths,
    source_language: &str,
) -> Result<TranslationStage, String> {
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.self_target_language.clone();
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
    Ok(TranslationStage::new(
        Translator::new(primary, backup),
        prompts,
        language_name(source_language),
        language_name(&target_language),
        InputChannel::SelfUser,
        true,
    ))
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
        "Hex VRC {}\n\nUsage:\n  hex-vrc status --json\n  hex-vrc --version\n  hex-vrc prepare <model-id> [--source huggingface|modelscope]\n  hex-vrc transcribe --model <gguf> --language <code> [--backend cpu|vulkan] [--device <pci-id>] [--vad] [--translate] [--osc [--osc-address <addr>]] <wav>\n\n--translate opts into the self-pipeline translation stage (requires --vad).\nPrimary/backup providers come from translation.providers in the portable\nsettings.json and API keys from secrets.json; keys are never CLI arguments.\n--osc publishes Chatbox-eligible self text to VRChat (default 127.0.0.1:9000).",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use hex_vrc::osc_chatbox::CHATBOX_INPUT_ADDRESS;
    use hex_vrc::secret::SecretString;
    use hex_vrc::self_pipeline::UtteranceTranslation;
    use hex_vrc::transcribe::TranscriptionReport;
    use hex_vrc::translate::TranslationError;
    use rosc::{OscPacket, OscType};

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
}
