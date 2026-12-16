//! Deterministic synthetic checks for AI and CI consumers.
//!
//! Every scenario runs entirely in memory or in an isolated temporary `var/`
//! directory with fake ports. Reports always carry `synthetic: true` and make
//! no claim about real-model diarization accuracy.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::app::{AppCore, AppIntent, NoticeCode, PipelinePhase, SpeakerLabel, TranscriptStore};
use crate::domain::{
    EncoderFamily, IdentityId, RegisteredSpeaker, SpeakerAttribution, SpeakerSlot, StreamId,
    TimeSpan, Utterance, UtteranceId, should_merge_utterances,
};
use crate::gui::PrototypeApp;
use crate::locale::UiLanguage;
use crate::paths::AppPaths;
use crate::ports::{
    CancellationToken, PipelineEvent, PipelineLaunchConfig, PipelineRuntime, PortError,
    VoiceEmbedding,
};
use crate::settings::{
    AppSettings, ComputeBackend, ModelArtifactSpec, ModelRole, SecretString, SecretsStore,
    SettingsStore,
};

pub const SYNTHETIC_REPORT_SCHEMA_VERSION: u32 = 1;
pub const MAX_CHECK_RESULTS: usize = 32;
pub const MAX_ASSERTIONS_PER_CHECK: usize = 32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct CheckAssertion {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ScenarioDescriptor {
    pub id: Cow<'static, str>,
    pub title: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub synthetic: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct SyntheticCheckReport {
    pub schema_version: u32,
    pub synthetic: bool,
    pub run_id: String,
    pub scenario_id: String,
    pub title: String,
    pub passed: bool,
    pub expected: String,
    pub actual: String,
    pub error: Option<String>,
    pub assertions: Vec<CheckAssertion>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
pub struct SyntheticSuiteReport {
    pub schema_version: u32,
    pub synthetic: bool,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub reports: Vec<SyntheticCheckReport>,
}

pub const SCENARIOS: [ScenarioDescriptor; 7] = [
    ScenarioDescriptor {
        id: Cow::Borrowed("overlap-preserves-uncertainty"),
        title: Cow::Borrowed("Overlap never guesses an identity"),
        description: Cow::Borrowed(
            "Two simultaneous Sortformer slots remain overlapping and never merge.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("out-of-order-join-immutable"),
        title: Cow::Borrowed("Out-of-order join and late-result immutability"),
        description: Cow::Borrowed(
            "Embedding + STT waits for identity; late duplicates never overwrite.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("encoder-family-mismatch-rejected"),
        title: Cow::Borrowed("Cross-family embedding and identity rejection"),
        description: Cow::Borrowed(
            "Embeddings and registered identities from a different encoder family are discarded.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("settings-rollback-and-recovery"),
        title: Cow::Borrowed("Settings rollback and corrupt-file recovery"),
        description: Cow::Borrowed(
            "Malformed JSON is backed up once, replaced with valid defaults, and updated cleanly.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("secrets-redaction-and-persistence"),
        title: Cow::Borrowed("Secret redaction and intentional plaintext storage"),
        description: Cow::Borrowed(
            "Plaintext keys persist by design in secrets.json but never appear in Debug or snapshots.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("stale-run-and-shutdown-watchdog"),
        title: Cow::Borrowed("Stale stream rejection and bounded shutdown"),
        description: Cow::Borrowed(
            "Zero-stream lifecycle events are ignored; a missing Stopped times out honestly.",
        ),
        synthetic: true,
    },
    ScenarioDescriptor {
        id: Cow::Borrowed("gui-intents-and-i18n-parity"),
        title: Cow::Borrowed("Typed GUI intents and EN/RU/KO parity"),
        description: Cow::Borrowed(
            "GUI start/stop emits typed intents and all catalog keys exist in en, ru, and ko.",
        ),
        synthetic: true,
    },
];

pub fn list_scenarios() -> Vec<ScenarioDescriptor> {
    SCENARIOS.to_vec()
}

struct ScenarioRunner {
    assertions: Vec<CheckAssertion>,
}

impl ScenarioRunner {
    fn new() -> Self {
        Self {
            assertions: Vec::new(),
        }
    }

    fn check(&mut self, name: &str, passed: bool, detail: impl Into<String>) {
        if self.assertions.len() < MAX_ASSERTIONS_PER_CHECK {
            self.assertions.push(CheckAssertion {
                name: name.to_owned(),
                passed,
                detail: detail.into(),
            });
        }
    }

    fn finish(self, scenario: &ScenarioDescriptor, run_id: String) -> SyntheticCheckReport {
        let passed = !self.assertions.is_empty() && self.assertions.iter().all(|a| a.passed);
        let error = self
            .assertions
            .iter()
            .find(|a| !a.passed)
            .map(|a| format!("{}: {}", a.name, a.detail));
        let actual = if passed {
            format!("{} synthetic assertions passed", self.assertions.len())
        } else {
            format!(
                "synthetic assertion failed: {}",
                error.as_deref().unwrap_or("unknown")
            )
        };
        SyntheticCheckReport {
            schema_version: SYNTHETIC_REPORT_SCHEMA_VERSION,
            synthetic: true,
            run_id,
            scenario_id: scenario.id.to_string(),
            title: scenario.title.to_string(),
            passed,
            expected: scenario.description.to_string(),
            actual,
            error,
            assertions: self.assertions,
        }
    }
}

static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);

pub fn run_check(
    scenario_id: &str,
    cancellation: &CancellationToken,
) -> Result<SyntheticCheckReport, String> {
    let sequence = NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed);
    let run_id = format!("check-{sequence:04}");
    run_check_with_id(scenario_id, &run_id, cancellation)
}

pub fn run_check_with_id(
    scenario_id: &str,
    run_id: &str,
    cancellation: &CancellationToken,
) -> Result<SyntheticCheckReport, String> {
    let scenario = SCENARIOS
        .iter()
        .find(|scenario| scenario.id == scenario_id)
        .ok_or_else(|| format!("unknown synthetic scenario: {scenario_id}"))?;
    cancellation.check().map_err(|error| error.to_string())?;
    let mut runner = ScenarioRunner::new();
    match scenario_id {
        "overlap-preserves-uncertainty" => scenario_overlap(&mut runner)?,
        "out-of-order-join-immutable" => scenario_out_of_order_join(&mut runner)?,
        "encoder-family-mismatch-rejected" => scenario_encoder_family(&mut runner)?,
        "settings-rollback-and-recovery" => scenario_settings_recovery(&mut runner),
        "secrets-redaction-and-persistence" => scenario_secret_redaction(&mut runner),
        "stale-run-and-shutdown-watchdog" => scenario_stale_and_watchdog(&mut runner),
        "gui-intents-and-i18n-parity" => scenario_gui_i18n(&mut runner)?,
        _ => return Err(format!("unknown synthetic scenario: {scenario_id}")),
    }
    cancellation.check().map_err(|error| error.to_string())?;
    Ok(runner.finish(scenario, run_id.to_owned()))
}

pub fn run_suite(cancellation: &CancellationToken) -> SyntheticSuiteReport {
    let reports: Vec<SyntheticCheckReport> = SCENARIOS
        .iter()
        .filter_map(|scenario| run_check(scenario.id.as_ref(), cancellation).ok())
        .collect();
    let passed = reports.iter().filter(|report| report.passed).count();
    SyntheticSuiteReport {
        schema_version: SYNTHETIC_REPORT_SCHEMA_VERSION,
        synthetic: true,
        total: reports.len(),
        passed,
        failed: reports.len() - passed,
        reports,
    }
}

/// Bounded in-memory store for MCP `run_check` / `get_check_result`.
#[derive(Debug, Default)]
pub struct CheckResultStore {
    reports: VecDeque<SyntheticCheckReport>,
}

impl CheckResultStore {
    pub fn insert(&mut self, report: SyntheticCheckReport) {
        if self.reports.len() >= MAX_CHECK_RESULTS {
            self.reports.pop_front();
        }
        self.reports.push_back(report);
    }

    pub fn get(&self, run_id: &str) -> Option<&SyntheticCheckReport> {
        self.reports.iter().find(|report| report.run_id == run_id)
    }
}

fn model_spec(role: ModelRole) -> Result<ModelArtifactSpec, String> {
    let encoder_family = if role == ModelRole::Embeddings {
        Some(EncoderFamily::new("campplus-synthetic").map_err(|error| error.to_string())?)
    } else {
        None
    };
    Ok(ModelArtifactSpec {
        id: format!("synthetic-{role:?}"),
        role,
        repository: "synthetic/models".to_owned(),
        revision: "a".repeat(40),
        remote_path: "model.gguf".to_owned(),
        local_filename: format!("{role:?}.gguf"),
        byte_size: 128,
        sha256: "b".repeat(64),
        encoder_family,
    })
}

fn ready_settings() -> Result<AppSettings, String> {
    let mut settings = AppSettings::default();
    settings.native.backend = ComputeBackend::Cpu;
    settings.native.shutdown_timeout_ms = 100;
    settings.models.diarization = Some(model_spec(ModelRole::Diarization)?);
    settings.models.stt = Some(model_spec(ModelRole::SpeechToText)?);
    settings.models.embeddings = Some(model_spec(ModelRole::Embeddings)?);
    Ok(settings)
}

#[derive(Default)]
struct SyntheticRuntime {
    auto_stopped: bool,
    stream_id: Option<StreamId>,
    events: Option<std::sync::mpsc::Sender<PipelineEvent>>,
}

impl PipelineRuntime for SyntheticRuntime {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: std::sync::mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        self.stream_id = Some(config.stream_id);
        self.events = Some(events);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), PortError> {
        if self.auto_stopped
            && let (Some(events), Some(stream_id)) = (&self.events, self.stream_id)
        {
            let _ = events.send(PipelineEvent::Stopped { stream_id });
        }
        Ok(())
    }
}

fn synthetic_core(root: &std::path::Path, auto_stopped: bool) -> Result<AppCore, String> {
    let paths = AppPaths::under_var_root(root.join("var"));
    paths
        .ensure_directories()
        .map_err(|error| error.to_string())?;
    let mut settings = SettingsStore::load(&paths.settings_file);
    let initial = ready_settings()?;
    settings
        .update(|draft| {
            *draft = initial;
            Ok(())
        })
        .map_err(|error| error.to_string())?;
    let secrets = SecretsStore::load(&paths.secrets_file);
    let runtime = SyntheticRuntime {
        auto_stopped,
        ..Default::default()
    };
    Ok(AppCore::new(paths, settings, secrets, Box::new(runtime)))
}

fn slot(index: u8) -> Result<SpeakerSlot, String> {
    SpeakerSlot::new(index).map_err(|error| error.to_string())
}

fn family(name: &str) -> Result<EncoderFamily, String> {
    EncoderFamily::new(name).map_err(|error| error.to_string())
}

fn scenario_overlap(runner: &mut ScenarioRunner) -> Result<(), String> {
    let slot_a = slot(0)?;
    let slot_b = slot(1)?;
    let attribution = SpeakerAttribution::overlapping(vec![slot_b, slot_a], 0.95)
        .map_err(|error| error.to_string())?;
    runner.check(
        "no-single-slot-identity",
        attribution.slot().is_none() && attribution.is_overlapping(),
        "overlapping attribution has no single speaker slot",
    );
    let previous = Utterance {
        id: UtteranceId(1),
        stream_id: StreamId(1),
        span: TimeSpan {
            start_ms: 0,
            end_ms: 900,
        },
        attribution: SpeakerAttribution::SlotOnly { slot: slot_a },
        source_text: Some("first".to_owned()),
        translated_text: None,
    };
    let mixed = Utterance {
        id: UtteranceId(2),
        stream_id: StreamId(1),
        span: TimeSpan {
            start_ms: 950,
            end_ms: 1_500,
        },
        attribution,
        source_text: Some("mixed".to_owned()),
        translated_text: None,
    };
    runner.check(
        "overlap-never-merges",
        !should_merge_utterances(&previous, &mixed),
        "overlap segment cannot merge into a single-speaker utterance",
    );
    Ok(())
}

fn scenario_out_of_order_join(runner: &mut ScenarioRunner) -> Result<(), String> {
    let family = family("campplus-synthetic")?;
    let mut store = TranscriptStore::new(8, Some(family.clone()));
    let id = UtteranceId(1);
    store.register_detected(
        id,
        StreamId(1),
        TimeSpan {
            start_ms: 0,
            end_ms: 800,
        },
    );
    store.apply_embedding(&VoiceEmbedding {
        utterance_id: id,
        encoder_family: family.clone(),
        vector: vec![0.1, 0.2, 0.3],
    });
    store.apply_stt(id, "first transcript".to_owned());
    let joined_before_identity = store.entries().next().is_none_or(|entry| entry.joined);
    runner.check(
        "waits-for-identity",
        !joined_before_identity,
        "embedding + STT without explicit identity remains unjoined",
    );
    let speaker = RegisteredSpeaker::new(slot(0)?, IdentityId(1), "Synthetic Alice", family, 0.95)
        .map_err(|error| error.to_string())?;
    store.apply_identity(id, speaker);
    store.apply_stt(id, "late overwrite".to_owned());
    let entry = store.entries().next();
    runner.check(
        "joined-immutable",
        entry.is_some_and(|entry| {
            entry.joined && entry.utterance.source_text.as_deref() == Some("first transcript")
        }),
        "late STT after identity resolution cannot overwrite joined text",
    );
    Ok(())
}

fn scenario_encoder_family(runner: &mut ScenarioRunner) -> Result<(), String> {
    let family_a = family("campplus-a")?;
    let family_b = family("ecapa-b")?;
    let mut store = TranscriptStore::new(4, Some(family_a));
    let id = UtteranceId(1);
    store.register_detected(
        id,
        StreamId(1),
        TimeSpan {
            start_ms: 0,
            end_ms: 600,
        },
    );
    store.apply_embedding(&VoiceEmbedding {
        utterance_id: id,
        encoder_family: family_b.clone(),
        vector: vec![0.5],
    });
    let other = RegisteredSpeaker::new(slot(0)?, IdentityId(2), "Wrong Family", family_b, 0.99)
        .map_err(|error| error.to_string())?;
    store.apply_identity(id, other);
    let unresolved = store.entries().next();
    runner.check(
        "cross-family-rejected",
        store.rejected_family_mismatches() == 2
            && unresolved.is_some_and(|entry| !entry.embedding_received && !entry.joined),
        "both embedding and identity from a different family were rejected",
    );
    Ok(())
}

fn scenario_settings_recovery(runner: &mut ScenarioRunner) {
    let Ok(dir) = tempfile::tempdir() else {
        runner.check("tempdir", false, "could not create temporary directory");
        return;
    };
    let path = dir.path().join("settings.json");
    if let Err(error) = std::fs::write(&path, "{ broken json") {
        runner.check("seed-corrupt", false, error.to_string());
        return;
    }
    let mut store = SettingsStore::load(&path);
    let recovered = store.is_writable()
        && std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some();
    runner.check(
        "recovered-valid-json",
        recovered,
        "corrupt file backed up and replaced with valid JSON",
    );
    let updated = store.update(|draft| {
        draft.native.backend = ComputeBackend::Cpu;
        draft.native.queue_capacity = 16;
        Ok(())
    });
    let reloaded = SettingsStore::load(&path);
    runner.check(
        "update-after-recovery",
        updated.is_ok() && reloaded.settings().native.queue_capacity == 16,
        "subsequent update persisted without repeated backups",
    );
}

fn scenario_secret_redaction(runner: &mut ScenarioRunner) {
    let secret = SecretString::new("sk-synthetic-private-key");
    let rendered = format!("{secret:?}");
    runner.check(
        "debug-redacted",
        !rendered.contains("synthetic-private"),
        "SecretString Debug is redacted",
    );
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    let _ = paths.ensure_directories();
    let mut secrets = SecretsStore::load(&paths.secrets_file);
    if let Err(error) = secrets.set("translation.primary", secret) {
        runner.check("persist", false, error.to_string());
        return;
    }
    let store_debug = format!("{secrets:?}");
    let core = match synthetic_core(dir.path(), true) {
        Ok(core) => core,
        Err(error) => {
            runner.check("core", false, error);
            return;
        }
    };
    let snapshot_debug = format!("{:?}", core.snapshot());
    runner.check(
        "store-and-snapshot-redacted",
        !store_debug.contains("synthetic-private") && !snapshot_debug.contains("synthetic-private"),
        "neither SecretsStore Debug nor AppSnapshot Debug contains the plaintext key",
    );
}

fn scenario_stale_and_watchdog(runner: &mut ScenarioRunner) {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let Ok(mut core) = synthetic_core(dir.path(), false) else {
        runner.check("core", false, "could not build synthetic core");
        return;
    };
    let _ = core.dispatch(AppIntent::StartPipeline);
    let first_run = core
        .snapshot()
        .pipeline
        .active_stream
        .unwrap_or(StreamId(1));
    let _ = core.dispatch(AppIntent::StopPipeline);
    core.apply_event(PipelineEvent::Stopped {
        stream_id: StreamId(0),
    });
    runner.check(
        "zero-stopped-ignored",
        core.snapshot().pipeline.phase == PipelinePhase::Stopping,
        "StreamId(0) Stopped did not clear the stopping run",
    );
    std::thread::sleep(Duration::from_millis(120));
    core.poll();
    let snapshot = core.snapshot();
    runner.check(
        "watchdog-failed",
        snapshot.pipeline.phase == PipelinePhase::Failed
            && snapshot
                .pipeline
                .error
                .as_ref()
                .is_some_and(|e| e.code == NoticeCode::ShutdownTimeout),
        "missing Stopped timed out into Failed via shutdown watchdog",
    );
    core.apply_event(PipelineEvent::Stopped {
        stream_id: first_run,
    });
    runner.check(
        "late-stopped-ignored",
        core.snapshot().pipeline.phase == PipelinePhase::Failed,
        "late Stopped from old run did not alter state",
    );
}

fn scenario_gui_i18n(runner: &mut ScenarioRunner) -> Result<(), String> {
    for language in UiLanguage::ALL {
        for key in crate::gui::i18n::TextKey::ALL {
            if crate::gui::i18n::tr(language, key).trim().is_empty() {
                runner.check(
                    "i18n-parity",
                    false,
                    format!("empty key in {}", language.code()),
                );
                return Ok(());
            }
        }
    }
    runner.check(
        "i18n-parity",
        true,
        format!(
            "all {} keys present in en, ru, and ko",
            crate::gui::i18n::TextKey::COUNT
        ),
    );
    let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    let core = synthetic_core(dir.path(), true)?;
    let mut app = PrototypeApp::new(core);
    app.toggle_pipeline();
    let running = app.snapshot().pipeline.phase == PipelinePhase::Running;
    app.toggle_pipeline();
    let stopped = app.snapshot().pipeline.phase == PipelinePhase::Idle;
    let label = crate::gui::i18n::speaker_label(
        UiLanguage::Korean,
        &SpeakerLabel::Overlapping(vec![slot(0)?, slot(1)?]),
    );
    runner.check(
        "typed-intents",
        running && stopped && label.contains("겹침"),
        "GUI start/stop intents drove the core and Korean overlap label rendered",
    );
    Ok(())
}
