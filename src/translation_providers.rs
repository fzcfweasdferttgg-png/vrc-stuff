//! Translation provider loading from the portable plaintext settings and
//! secrets files: the shared composition policy behind the self and peer
//! translation stages.
//!
//! Provider slots live in `settings.json` under `translation.providers`; API
//! keys are never stored there — each provider names its entry in
//! `secrets.json`. Keys are never accepted on the command line and never
//! written to logs or error output. Slots are validated independently: an
//! invalid or incomplete slot is dropped with a sanitized problem note and
//! never disables the other usable slot.
//!
//! Two entry points serve the two composition roots:
//!
//! - [`load_translation_providers`] is the CLI policy: requesting translation
//!   without a usable provider is a configuration error.
//! - [`load_optional_translation_providers`] is the diagnostics-probe policy:
//!   no configured provider is a reportable `skipped` state, never an error,
//!   and nothing is built (so no network access can follow) until at least
//!   one usable provider exists.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::paths::AppPaths;
use crate::prompt::{InputChannel, PromptSet};
use crate::secret::SecretsFile;
use crate::self_pipeline::TranslationStage;
use crate::settings::SettingsStore;
use crate::translate::{ProviderConfig, TranslationProtocol, Translator};

/// Translation provider settings read from the portable plaintext
/// `settings.json` under `translation.providers`. API keys are never stored
/// here; each provider names its entry in `secrets.json`.
///
/// Slots are deserialized independently: a typed-invalid slot lands in
/// `problems` and never disables the other usable slot.
#[derive(Clone, Debug, Default)]
pub struct TranslationProviders {
    pub primary: Option<ProviderSettings>,
    pub backup: Option<ProviderSettings>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub secret: String,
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
pub struct LoadedTranslationProviders {
    pub translator: Translator,
    pub prompts: PromptSet,
    /// Sanitized notes about configured slots that were dropped as invalid;
    /// empty when every configured slot is usable.
    pub problems: Vec<String>,
}

/// The outcome of the optional (probe) provider load. Only `Ready` carries
/// providers — and therefore the only state from which network access can
/// follow. The payload is boxed so the common `skipped` outcomes stay small.
pub enum OptionalProviders {
    /// No provider slots are configured at all.
    NotConfigured,
    /// Slots are configured but none is usable; the sanitized problems say
    /// why (they name secret entries, never secret values).
    Unusable(Vec<String>),
    /// At least one usable provider.
    Ready(Box<LoadedTranslationProviders>),
}

/// Load providers without treating "none configured" as an error, so a
/// diagnostics report can mark translation `skipped` instead of failing.
pub fn load_optional_translation_providers(paths: &AppPaths) -> Result<OptionalProviders, String> {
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
            return Ok(OptionalProviders::NotConfigured);
        }
        return Ok(OptionalProviders::Unusable(problems));
    }
    let prompts = PromptSet::load(&paths.prompts_dir)
        .map_err(|error| format!("translation prompts could not be loaded: {error}"))?;
    Ok(OptionalProviders::Ready(Box::new(
        LoadedTranslationProviders {
            translator: Translator::new(primary, backup),
            prompts,
            problems,
        },
    )))
}

/// Build the opt-in translation stage from the portable settings/secrets
/// files. API keys come only from `secrets.json`; they are never accepted on
/// the command line and never written to logs or error output.
///
/// Primary and backup are validated independently: an invalid or incomplete
/// slot is dropped with a warning and never disables the other usable slot.
/// The stage is created only when at least one usable provider exists.
pub fn load_translation_providers(paths: &AppPaths) -> Result<LoadedTranslationProviders, String> {
    match load_optional_translation_providers(paths)? {
        OptionalProviders::Ready(loaded) => {
            for problem in &loaded.problems {
                eprintln!("hex-vrc: ignoring translation provider ({problem})");
            }
            Ok(*loaded)
        }
        OptionalProviders::NotConfigured => Err(
            "translation was requested but no providers are configured under translation.providers in settings.json"
                .into(),
        ),
        OptionalProviders::Unusable(problems) => Err(format!(
            "translation was requested but no usable translation provider exists: {}",
            problems.join("; ")
        )),
    }
}

/// Build a translation stage from already-loaded providers. The probe's
/// optional path uses this after [`load_optional_translation_providers`];
/// the channel decides the self/peer prompt routing.
pub fn build_translation_stage(
    loaded: LoadedTranslationProviders,
    source_language: &str,
    target_language: &str,
    channel: InputChannel,
) -> TranslationStage {
    TranslationStage::new(
        loaded.translator,
        loaded.prompts,
        language_name(source_language),
        language_name(target_language),
        channel,
        true,
    )
}

/// Build a translation stage over shared, already-loaded provider and prompt
/// handles. Used when one capture run builds both the self and peer stages so
/// providers and prompt resources are loaded at most once per run.
pub fn build_shared_translation_stage(
    translator: Arc<Translator>,
    prompts: Arc<PromptSet>,
    source_language: &str,
    target_language: &str,
    channel: InputChannel,
) -> TranslationStage {
    TranslationStage::from_shared(
        translator,
        prompts,
        language_name(source_language),
        language_name(target_language),
        channel,
        true,
    )
}

/// The self translation stage: self channel and the self target-language
/// setting. Behavior is unchanged from before the peer stage existed.
pub fn load_translation_stage(
    paths: &AppPaths,
    source_language: &str,
) -> Result<TranslationStage, String> {
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.self_target_language.clone();
    let loaded = load_translation_providers(paths)?;
    Ok(build_translation_stage(
        loaded,
        source_language,
        &target_language,
        InputChannel::SelfUser,
    ))
}

/// The opt-in peer translation stage (`peer-transcribe --translate`): peer
/// channel and the peer target-language setting, which defaults to the
/// Windows system language. The manually selected source language is always
/// specified; there is no automatic language detection.
pub fn load_peer_translation_stage(
    paths: &AppPaths,
    source_language: &str,
) -> Result<TranslationStage, String> {
    let store = SettingsStore::load(&paths.settings_file);
    let target_language = store.settings().translation.peer_target_language.clone();
    let loaded = load_translation_providers(paths)?;
    Ok(build_translation_stage(
        loaded,
        source_language,
        &target_language,
        InputChannel::Peer,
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::secret::SecretString;
    use std::fs;
    use std::path::PathBuf;

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-providers-{label}-{}", std::process::id()));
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

    /// Portable paths whose prompt set is the real asset directory, so stage
    /// construction exercises the production prompt loading.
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

    fn write_settings(paths: &AppPaths, value: &serde_json::Value) {
        fs::create_dir_all(paths.settings_file.parent().unwrap()).unwrap();
        fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(value).unwrap(),
        )
        .unwrap();
    }

    fn write_secrets(paths: &AppPaths, value: &serde_json::Value) {
        fs::create_dir_all(paths.secrets_file.parent().unwrap()).unwrap();
        fs::write(
            &paths.secrets_file,
            serde_json::to_vec_pretty(value).unwrap(),
        )
        .unwrap();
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
        write_settings(
            &paths,
            &serde_json::json!({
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
            }),
        );
        write_secrets(
            &paths,
            &serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }),
        );
        let error = match load_translation_stage(&paths, "ko") {
            Ok(_) => panic!("expected a configuration error"),
            Err(error) => error,
        };
        assert!(error.contains("no usable translation provider"));
        assert!(error.contains("primary"));
        assert!(error.contains("backup"));
        assert!(!error.contains("sk-test"));
    }

    #[test]
    fn translation_stage_loads_from_portable_settings_and_secrets() {
        let root = TestRoot::new("configured");
        let paths = portable_paths(&root);
        write_settings(
            &paths,
            &serde_json::json!({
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
            }),
        );
        write_secrets(
            &paths,
            &serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }),
        );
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
    fn the_optional_loader_reports_not_configured_without_building_anything() {
        let root = TestRoot::new("optional-none");
        // No prompts are copied: the not-configured path must return before
        // prompt loading, so a missing prompt set cannot turn `skipped`
        // into an error.
        let paths = AppPaths::under_root(root.0.join("var"));
        match load_optional_translation_providers(&paths).unwrap() {
            OptionalProviders::NotConfigured => {}
            _ => panic!("expected NotConfigured"),
        }
    }

    #[test]
    fn the_optional_loader_reports_unusable_slots_with_sanitized_problems() {
        let root = TestRoot::new("optional-unusable");
        let paths = AppPaths::under_root(root.0.join("var"));
        write_settings(
            &paths,
            &serde_json::json!({
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "other",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }),
        );
        match load_optional_translation_providers(&paths).unwrap() {
            OptionalProviders::Unusable(problems) => {
                assert_eq!(problems.len(), 1);
                assert!(problems[0].contains("primary"));
                assert!(!problems[0].contains("sk-"));
            }
            _ => panic!("expected Unusable"),
        }
    }

    #[test]
    fn the_optional_loader_prepares_a_usable_provider_without_contacting_it() {
        let root = TestRoot::new("optional-ready");
        let paths = portable_paths(&root);
        write_settings(
            &paths,
            &serde_json::json!({
                "translation": {
                    "providers": {
                        "primary": {
                            "protocol": "openai",
                            "base_url": "https://primary.invalid",
                            "model": "primary-model",
                            "secret": "translation_primary"
                        }
                    }
                }
            }),
        );
        write_secrets(
            &paths,
            &serde_json::json!({
                "version": 1,
                "values": {"translation_primary": "sk-test"}
            }),
        );
        let loaded = match load_optional_translation_providers(&paths).unwrap() {
            OptionalProviders::Ready(loaded) => loaded,
            _ => panic!("expected Ready"),
        };
        assert!(loaded.problems.is_empty());
        let stage = build_translation_stage(*loaded, "ko", "ru", InputChannel::Peer);
        assert_eq!(stage.target_language(), "Russian");
    }
}
