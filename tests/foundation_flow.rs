//! End-to-end foundation checks across the public crate boundary.

#![allow(clippy::unwrap_used)]

use std::fs;

use prototype_1::app::{AppCore, AppIntent, PipelinePhase};
use prototype_1::gui::PrototypeApp;
use prototype_1::paths::AppPaths;
use prototype_1::ports::UnavailablePipelineRuntime;
use prototype_1::settings::{
    ComputeBackend, ProviderSettings, ProviderSlot, SecretsStore, SettingsStore,
};
use tempfile::tempdir;

#[test]
fn portable_bootstrap_persists_settings_and_keeps_pipeline_honest() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::for_executable(&dir.path().join("prototype-1.exe")).unwrap();
    paths.ensure_directories().unwrap();

    let mut settings = SettingsStore::load(&paths.settings_file);
    settings
        .update(|draft| {
            draft.native.backend = ComputeBackend::Cpu;
            let mut provider = ProviderSettings::for_slot(ProviderSlot::Primary);
            provider.base_url = "http://127.0.0.1:11434/v1".to_owned();
            provider.model = "local-translator".to_owned();
            draft.translation.primary = Some(provider);
            draft.translation.enabled = true;
            Ok(())
        })
        .unwrap();

    let mut secrets = SecretsStore::load(&paths.secrets_file);
    secrets
        .set(
            "translation.primary",
            prototype_1::settings::SecretString::new("sk-integration-secret"),
        )
        .unwrap();

    let core = AppCore::new(
        paths.clone(),
        settings,
        secrets,
        Box::new(UnavailablePipelineRuntime),
    );
    let mut app = PrototypeApp::new(core);

    app.toggle_pipeline();
    let snapshot = app.snapshot();
    assert_eq!(snapshot.pipeline.phase, PipelinePhase::Failed);
    assert!(snapshot.pipeline.error.is_some());
    assert!(snapshot.settings.providers[0].secret_configured);
    assert_eq!(snapshot.utterances, []);

    let secrets_raw = fs::read_to_string(&paths.secrets_file).unwrap();
    assert!(secrets_raw.contains("sk-integration-secret"));
    assert!(!format!("{:?}", app.snapshot()).contains("sk-integration-secret"));
}

#[test]
fn gui_dispatches_typed_intents_against_public_app_core() {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    paths.ensure_directories().unwrap();
    let settings = SettingsStore::load(&paths.settings_file);
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::new(
        paths,
        settings,
        secrets,
        Box::new(UnavailablePipelineRuntime),
    );
    let settings = core.snapshot().settings.settings;
    assert!(
        core.dispatch(AppIntent::UpdateSettings(Box::new(settings)))
            .is_ok()
    );
}
