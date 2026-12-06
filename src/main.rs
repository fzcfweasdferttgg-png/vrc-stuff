use std::path::PathBuf;
use std::process::ExitCode;

use hex_vrc::model_catalog::{ModelDefinition, prepare};
use hex_vrc::model_download::ModelProvider;
use hex_vrc::paths::AppPaths;
use hex_vrc::resample::resample;
use hex_vrc::self_pipeline::{default_vad_path, load as load_pipeline};
use hex_vrc::transcribe::{BackendSelection, GgufModel};
use hex_vrc::wav::decode_mono_path;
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
        } => {
            let decoded = decode_mono_path(&input)?;
            let source_rate = decoded.sample_rate;
            let samples = resample(&decoded.samples, source_rate)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if use_vad {
                let paths = AppPaths::discover()?;
                let vad_path = default_vad_path(&paths.models_dir);
                let mut pipeline =
                    load_pipeline(&vad_path, &model, backend, true, language.clone())?;
                let mut completed = pipeline.push_samples(&samples)?;
                completed.extend(pipeline.flush()?);
                let utterances: Vec<_> = completed
                    .into_iter()
                    .map(|utterance| {
                        let report = utterance.report;
                        serde_json::json!({
                            "id": utterance.utterance_id,
                            "text": report.text,
                            "detectedLanguage": report.detected_language,
                            "requestedLanguage": language,
                            "audioSeconds": report.audio_seconds,
                            "decodeSeconds": report.decode_seconds,
                            "realTimeFactor": report.real_time_factor,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({
                        "schema": "hex-vrc-self-pipeline-v1",
                        "sourceSampleRate": source_rate,
                        "normalizedSampleRate": 16_000,
                        "utterances": utterances
                    })
                );
            } else {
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

fn print_usage() {
    println!(
        "Hex VRC {}\n\nUsage:\n  hex-vrc status --json\n  hex-vrc --version\n  hex-vrc prepare <model-id> [--source huggingface|modelscope]\n  hex-vrc transcribe --model <gguf> --language <code> [--backend cpu|vulkan] [--device <pci-id>] [--vad] <wav>",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
