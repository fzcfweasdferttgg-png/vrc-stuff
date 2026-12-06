use hex_vrc::paths::AppPaths;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.as_slice() {
        [command] if command == "--version" => {
            println!("{}", env!("CARGO_PKG_VERSION"));
        }
        [command, format] if command == "status" && format == "--json" => {
            let paths = AppPaths::discover()?;
            println!(
                "{}",
                serde_json::json!({
                    "schema": "hex-vrc-status-v1",
                    "status": "foundation",
                    "version": env!("CARGO_PKG_VERSION"),
                    "portable": true,
                    "portableRoot": paths.portable_root,
                    "settings": paths.settings_file,
                    "secrets": paths.secrets_file,
                    "secretsEncryption": "none",
                    "models": paths.models_dir,
                    "logs": paths.logs_dir,
                    "pipelineRunning": false
                })
            );
        }
        _ => {
            println!(
                "Hex VRC {}\n\nUsage:\n  hex-vrc status --json\n  hex-vrc --version",
                env!("CARGO_PKG_VERSION")
            );
        }
    }
    Ok(())
}
