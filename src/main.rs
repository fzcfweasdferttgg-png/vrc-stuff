use std::process::ExitCode;

use hex_vrc::paths::AppPaths;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Help,
    Version,
    StatusJson,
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
        _ => Err(format!("unsupported arguments: {}", arguments.join(" "))),
    }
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
    }
    Ok(())
}

fn print_usage() {
    println!(
        "Hex VRC {}\n\nUsage:\n  hex-vrc status --json\n  hex-vrc --version",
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
    }
}
