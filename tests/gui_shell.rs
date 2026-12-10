//! Headless verification for the Rune GUI foundation: light/dark PNG
//! snapshots, accessibility-tree checks, and scripted intent tests that prove
//! views only emit intents while the application boundary owns every rule.
//!
//! Built only with the `gui` feature (`required-features`). GPU snapshot
//! rendering skips cleanly on machines without a usable adapter; the
//! element-tree and intent tests need no GPU, microphone, model, network, or
//! VRChat.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hex_vrc::application::{
    CaptureEvent, IntentOutcome, ModelState, PipelineState, ProbeKind, ProbeReport, ProbeState,
    TranscriptEntry, UiIntent, UiSession,
};
use hex_vrc::capture_runtime::fake_client;
use hex_vrc::locale::UiLanguage;
use hex_vrc::logging::LogMode;
use hex_vrc::settings::SettingsStore;
use hex_vrc::ui::{self, GuiState, i18n};
use rune::text::TextSystem;
use rune::{Env, Runtime};
use serde_json::Value;

const SIZE: (f32, f32) = (760.0, 600.0);
const FRAME: f64 = 1.0 / 60.0;

/// A runtime over `state` with the app's real view and poll, dark by default.
fn runtime(state: GuiState) -> Runtime<GuiState> {
    let text = TextSystem::new(rune_theme_opencode::FONTS, rune_theme_opencode::FAMILIES);
    let mut rt = Runtime::with_text(state, ui::view, SIZE, Env::new(true, 1.0), text);
    rt.poll = Some(ui::poll);
    rt.settle_all();
    rt.frame(0.0);
    rt
}

/// The named fixture scene, as `--scene` applies it.
fn scene(name: &str) -> GuiState {
    let mut state = GuiState::fixture();
    let (_, apply) = ui::SCENES
        .iter()
        .find(|(scene, _)| *scene == name)
        .unwrap_or_else(|| panic!("no scene {name}"));
    apply(&mut state);
    state
}

/// Click the center of the element keyed `key`, then run one frame.
fn click(rt: &mut Runtime<GuiState>, key: &str) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("no element keyed {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(FRAME);
}

/// Open the select behind `trigger` and choose the option whose accessible
/// name is exactly `option`, then run one frame so the emitted intent pumps.
fn choose(rt: &mut Runtime<GuiState>, trigger: &str, option: &str) {
    click(rt, trigger);
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    let node = all
        .iter()
        .copied()
        .find(|node| {
            node["role"].as_str() == Some("list-box-option")
                && node["name"].as_str() == Some(option)
        })
        .unwrap_or_else(|| panic!("the open select lists {option}"));
    let bounds = node["bounds"].as_array().expect("the option has bounds");
    let (x, y) = (
        bounds[0].as_f64().unwrap() as f32 + bounds[2].as_f64().unwrap() as f32 / 2.0,
        bounds[1].as_f64().unwrap() as f32 + bounds[3].as_f64().unwrap() as f32 / 2.0,
    );
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(FRAME);
}

/// All nodes of an accessibility JSON tree, depth-first.
fn nodes(tree: &Value) -> Vec<&Value> {
    fn walk<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
        out.push(node);
        for child in node["children"].as_array().into_iter().flatten() {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

/// The node keyed `key`, panicking with the available keys when absent.
fn node_by_key<'a>(all: &[&'a Value], key: &str) -> &'a Value {
    all.iter()
        .copied()
        .find(|node| node["key"].as_str() == Some(key))
        .unwrap_or_else(|| {
            let keys: Vec<&str> = all.iter().filter_map(|node| node["key"].as_str()).collect();
            panic!(
                "no accessible element keyed {key}; keys: {}",
                keys.join(", ")
            )
        })
}

fn has_state(node: &Value, state: &str) -> bool {
    node["states"]
        .as_array()
        .is_some_and(|states| states.iter().any(|value| value.as_str() == Some(state)))
}

// ---- PNG snapshots -------------------------------------------------------

/// Render `state` offscreen as Hex's snapshot tests do: sRGB blending into a
/// non-sRGB target. Returns None when no GPU adapter is usable.
fn render(state: GuiState, dark: bool) -> Option<(u32, u32, Vec<u8>)> {
    let gpu = rune::render::Gpu::try_new(rune::render::Gpu::instance(), None).ok()?;
    let text = TextSystem::new(rune_theme_opencode::FONTS, rune_theme_opencode::FAMILIES);
    let mut rt = Runtime::with_text(state, ui::view, SIZE, Env::new(dark, 1.0), text);
    rt.poll = Some(ui::poll);
    rt.set_srgb_blend(true);
    rt.settle_all();
    rt.frame(0.0);
    let format = rune::render::OFFSCREEN_FORMAT;
    let mut renderer = rune::render::Renderer::try_new(&gpu.device, format).ok()?;
    renderer.set_srgb_blend(true);
    let target =
        rune::render::Offscreen::with_format(&gpu.device, SIZE.0 as u32, SIZE.1 as u32, format);
    renderer.upload_images(&gpu.device, &gpu.queue, &mut rt.images);
    renderer.prepare(
        &gpu.device,
        &gpu.queue,
        &mut rt.text.atlas,
        &rt.instances,
        (target.width, target.height),
    );
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    renderer.draw(&mut encoder, &target.view, rt.clear_color());
    target.copy(&mut encoder);
    gpu.queue.submit([encoder.finish()]);
    Some((target.width, target.height, target.read(&gpu.device)))
}

fn snapshot_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/gui-snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn every_window_renders_light_and_dark_pngs() {
    let dir = snapshot_dir();
    for scene_name in ["control", "catalog", "diagnostics", "settings"] {
        let mut renders = Vec::new();
        for dark in [false, true] {
            let Some((width, height, pixels)) = render(scene(scene_name), dark) else {
                eprintln!("no usable GPU adapter; skipping {scene_name} snapshot rendering");
                return;
            };
            let theme = if dark { "dark" } else { "light" };
            rune::render::write_png(
                &dir.join(format!("{scene_name}-{theme}.png")),
                width,
                height,
                &pixels,
            )
            .unwrap();
            assert_eq!((width, height), (SIZE.0 as u32, SIZE.1 as u32));
            assert!(
                pixels
                    .chunks(4)
                    .any(|pixel| pixel[3] != 0 && pixel[..3] != [0, 0, 0]),
                "{scene_name}-{theme} rendered blank"
            );
            renders.push(pixels);
        }
        let (light, dark) = (&renders[0], &renders[1]);
        let differing = light
            .chunks(4)
            .zip(dark.chunks(4))
            .filter(|(a, b)| a != b)
            .count();
        let total = light.len() / 4;
        assert!(
            differing > total / 4,
            "{scene_name}: light and dark renders barely differ ({differing}/{total} pixels)"
        );
    }
}

#[test]
fn every_gui_locale_renders_the_control_window() {
    let dir = snapshot_dir();
    for language in [
        UiLanguage::English,
        UiLanguage::Korean,
        UiLanguage::Japanese,
        UiLanguage::SimplifiedChinese,
        UiLanguage::Russian,
    ] {
        // Apply the locale through the boundary, as the settings intent would.
        let session_store = SettingsStore::load(&std::env::temp_dir().join(format!(
            "hex-vrc-gui-locale-{}-{}",
            language.code(),
            std::process::id()
        )));
        let mut session = UiSession::new(session_store);
        session.apply(UiIntent::SetUiLanguage(language));
        session.apply(UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        session.apply(UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        let state = GuiState::new(session);
        let Some((width, height, pixels)) = render(state, true) else {
            eprintln!("no usable GPU adapter; skipping locale snapshot rendering");
            return;
        };
        rune::render::write_png(
            &dir.join(format!("control-{}-dark.png", language.code())),
            width,
            height,
            &pixels,
        )
        .unwrap();
    }
}

// ---- Accessibility -------------------------------------------------------

#[test]
fn every_control_has_an_accessible_name() {
    let rt = runtime(scene("control"));
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    for node in &all {
        let role = node["role"].as_str().unwrap_or("");
        let interactive = matches!(
            role,
            "button" | "switch" | "tab" | "combo-box" | "list-box-option"
        ) || node["actions"].as_array().is_some_and(|actions| {
            actions
                .iter()
                .any(|action| action.as_str() == Some("focus"))
        });
        if interactive {
            let name = node["name"].as_str().unwrap_or("");
            assert!(
                !name.trim().is_empty(),
                "an interactive {role} has no accessible name: {node}"
            );
        }
    }

    // The tabs report which view shows.
    let control_tab = node_by_key(&all, "tab-control");
    assert_eq!(control_tab["role"].as_str(), Some("tab"));
    assert_eq!(control_tab["name"].as_str(), Some("Control"));
    assert!(has_state(control_tab, "selected"));
    let catalog_tab = node_by_key(&all, "tab-catalog");
    assert_eq!(catalog_tab["role"].as_str(), Some("tab"));
    assert_eq!(catalog_tab["name"].as_str(), Some("Model catalog"));
    assert!(has_state(catalog_tab, "unselected"));
    let diagnostics_tab = node_by_key(&all, "tab-diagnostics");
    assert!(has_state(diagnostics_tab, "unselected"));
    let settings_tab = node_by_key(&all, "tab-settings");
    assert_eq!(settings_tab["role"].as_str(), Some("tab"));
    assert_eq!(settings_tab["name"].as_str(), Some("Settings"));
    assert!(has_state(settings_tab, "unselected"));

    // The pipeline action and state are named.
    let start_stop = node_by_key(&all, "start-stop");
    assert_eq!(start_stop["role"].as_str(), Some("button"));
    assert_eq!(start_stop["name"].as_str(), Some("Start"));
    let badge = node_by_key(&all, "state-badge");
    assert_eq!(badge["name"].as_str(), Some("State: Stopped"));

    // Switches say whether they are on.
    for (key, checked) in [
        ("self-channel-enabled", true),
        ("peer-channel-enabled", true),
        ("translation-enabled", false),
        ("overlay-enabled", false),
    ] {
        let node = node_by_key(&all, key);
        assert_eq!(node["role"].as_str(), Some("switch"), "{key}");
        assert_eq!(has_state(node, "checked"), checked, "{key}");
    }

    // Language selects are named comboboxes showing their value.
    for (key, value) in [
        ("self-channel-source-language-trigger", "(en)"),
        ("peer-channel-source-language-trigger", "(ko)"),
        ("self-channel-target-language-trigger", "(en)"),
        ("peer-channel-target-language-trigger", "(ko)"),
    ] {
        let node = node_by_key(&all, key);
        assert_eq!(node["role"].as_str(), Some("combo-box"), "{key}");
        assert!(
            node["value"].as_str().unwrap_or("").contains(value),
            "{key} shows {value}: {node}"
        );
    }

    // The Diagnostics view names its probe action and state.
    let rt = runtime(scene("diagnostics"));
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    let run_probe = node_by_key(&all, "run-probe");
    assert_eq!(run_probe["role"].as_str(), Some("button"));
    assert_eq!(run_probe["name"].as_str(), Some("Run probe"));
    let probe_state = node_by_key(&all, "probe-state");
    assert_eq!(probe_state["name"].as_str(), Some("Probe: Completed"));

    // The Model catalog names its tab, actions, and honest states.
    let rt = runtime(scene("catalog"));
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    let catalog_tab = node_by_key(&all, "tab-catalog");
    assert!(has_state(catalog_tab, "selected"));
    for key in ["whisper-large-v3-turbo-prepare", "silero-vad-v6.2-prepare"] {
        let node = node_by_key(&all, key);
        assert_eq!(node["role"].as_str(), Some("button"), "{key}");
        assert_eq!(node["name"].as_str(), Some("Download and verify"), "{key}");
    }
    let whisper_state = node_by_key(&all, "whisper-large-v3-turbo-state");
    assert_eq!(whisper_state["name"].as_str(), Some("State: Not installed"));
    let silero_state = node_by_key(&all, "silero-vad-v6.2-state");
    assert_eq!(silero_state["name"].as_str(), Some("State: Verified"));

    // The Settings view names its tab and every select.
    let rt = runtime(scene("settings"));
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    let settings_tab = node_by_key(&all, "tab-settings");
    assert!(has_state(settings_tab, "selected"));
    for (key, value) in [
        ("self-model-trigger", "Default (Whisper large-v3-turbo)"),
        ("peer-model-trigger", "Default (Whisper large-v3-turbo)"),
        ("log-mode-trigger", "Normal"),
        ("ui-language-trigger", "English"),
    ] {
        let node = node_by_key(&all, key);
        assert_eq!(node["role"].as_str(), Some("combo-box"), "{key}");
        assert!(
            node["value"].as_str().unwrap_or("").contains(value),
            "{key} shows {value}: {node}"
        );
    }
}

#[test]
fn the_window_speaks_all_five_gui_locales() {
    for language in [
        UiLanguage::English,
        UiLanguage::Korean,
        UiLanguage::Japanese,
        UiLanguage::SimplifiedChinese,
        UiLanguage::Russian,
    ] {
        let mut rt = runtime(GuiState::bare());
        rt.update(|state, _| state.emit(UiIntent::SetUiLanguage(language)));
        rt.frame(FRAME);
        let strings = i18n::strings(language);
        let tree = rt.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "tab-control")["name"].as_str(),
            Some(strings.tab_control),
            "{language:?} control tab"
        );
        assert_eq!(
            node_by_key(&all, "tab-catalog")["name"].as_str(),
            Some(strings.tab_catalog),
            "{language:?} catalog tab"
        );
        assert_eq!(
            node_by_key(&all, "tab-diagnostics")["name"].as_str(),
            Some(strings.tab_diagnostics),
            "{language:?} diagnostics tab"
        );
        assert_eq!(
            node_by_key(&all, "tab-settings")["name"].as_str(),
            Some(strings.tab_settings),
            "{language:?} settings tab"
        );
        assert_eq!(
            node_by_key(&all, "start-stop")["name"].as_str(),
            Some(strings.start),
            "{language:?} start button"
        );
    }
}

// ---- Scripted intents ----------------------------------------------------

#[test]
fn views_only_queue_intents_and_poll_applies_them() {
    // Without the app poll, a press can only queue an intent: the snapshot
    // must not move. This is the structural proof that views hold no rules.
    let text = TextSystem::new(rune_theme_opencode::FONTS, rune_theme_opencode::FAMILIES);
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![CaptureEvent::Started]));
    let mut rt = Runtime::with_text(state, ui::view, SIZE, Env::new(true, 1.0), text);
    rt.settle_all();
    rt.frame(0.0);
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Stopped);

    let (x, y) = rt.find("start-stop").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(FRAME);
    assert_eq!(rt.state.pending_intents(), 1, "the press queued one intent");
    assert_eq!(
        rt.state.snapshot().pipeline,
        PipelineState::Stopped,
        "the view did not apply it"
    );

    // Wiring the app poll lets the boundary apply the queued intent: the
    // validated Start publishes `Starting`, and the fake worker's outcome
    // lands on the next pump.
    rt.poll = Some(ui::poll);
    rt.frame(FRAME);
    assert_eq!(rt.state.pending_intents(), 0);
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Starting);
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Running);
    // The button now offers Stop, from the published snapshot.
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "start-stop")["name"].as_str(),
        Some("Stop")
    );
}

#[test]
fn switches_and_selects_emit_typed_intents() {
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![CaptureEvent::Started]));
    let mut rt = runtime(state);

    click(&mut rt, "translation-enabled");
    assert!(rt.state.snapshot().translation.enabled);
    click(&mut rt, "overlay-enabled");
    assert!(rt.state.snapshot().overlay_enabled);

    // Channel toggles are locked while active: stop first.
    click(&mut rt, "start-stop");
    rt.frame(FRAME); // the fake worker's Started lands
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Running);
    click(&mut rt, "peer-channel-enabled");
    let outcome = rt.state.snapshot().last_outcome.clone().unwrap();
    assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
    assert!(
        rt.state.snapshot().peer_channel.enabled,
        "the rejection changed nothing"
    );
    click(&mut rt, "start-stop");
    rt.frame(FRAME); // the fake worker's Stopped lands
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Stopped);

    // Open the self source-language select and choose Arabic, the first
    // registry entry, which is inside the listbox's visible scroll window.
    click(&mut rt, "self-channel-source-language-trigger");
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    let arabic = all
        .iter()
        .copied()
        .find(|node| {
            node["role"].as_str() == Some("list-box-option")
                && node["name"]
                    .as_str()
                    .is_some_and(|name| name.contains("Arabic (ar)"))
        })
        .expect("the open select lists Arabic");
    let bounds = arabic["bounds"].as_array().expect("the option has bounds");
    let (x, y) = (
        bounds[0].as_f64().unwrap() as f32 + bounds[2].as_f64().unwrap() as f32 / 2.0,
        bounds[1].as_f64().unwrap() as f32 + bounds[3].as_f64().unwrap() as f32 / 2.0,
    );
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.source_language.as_deref(),
        Some("ar")
    );
    assert_eq!(
        rt.state.open_menu(),
        None,
        "the select closed after choosing"
    );
}

#[test]
fn a_rejected_start_explains_itself_in_the_window() {
    let mut rt = runtime(GuiState::bare());
    // No source language is selected, so Start must be rejected.
    click(&mut rt, "start-stop");
    let snapshot = rt.state.snapshot();
    assert_eq!(snapshot.pipeline, PipelineState::Stopped);
    let Some(outcome) = &snapshot.last_outcome else {
        panic!("the rejection was published");
    };
    assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
    assert!(outcome.reason().unwrap().contains("source language"));
    // The reason is drawn, not just stored.
    assert!(rt.find("outcome").is_some());
}

#[test]
fn the_window_drives_the_capture_lifecycle_through_a_fake_helper() {
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![
        CaptureEvent::Started,
        CaptureEvent::Transcript(TranscriptEntry {
            source: hex_vrc::domain::AudioSource::Peer,
            text: "peer transcript from the fake helper".to_owned(),
            translation: None,
            target_language: None,
            error: None,
        }),
    ]));
    let mut rt = runtime(state);

    // Start: the validated intent reaches the fake worker and its outcomes
    // publish back through the boundary.
    click(&mut rt, "start-stop");
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(snapshot.pipeline, PipelineState::Running);
    assert!(
        snapshot
            .transcripts
            .iter()
            .any(|entry| entry.text == "peer transcript from the fake helper"),
        "the fake helper's transcript was published"
    );
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "state-badge")["name"].as_str(),
        Some("State: Running")
    );

    // Stop: the teardown outcome settles the window back to Stopped.
    click(&mut rt, "start-stop");
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Stopped);
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "state-badge")["name"].as_str(),
        Some("State: Stopped")
    );
}

#[test]
fn a_capture_failure_is_shown_in_the_window() {
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![
        CaptureEvent::Started,
        CaptureEvent::Failed("peer capture failed: wasapi glitch".to_owned()),
    ]));
    let mut rt = runtime(state);

    click(&mut rt, "start-stop");
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(snapshot.pipeline, PipelineState::Failed);
    assert!(
        snapshot
            .errors
            .iter()
            .any(|error| error.message.contains("wasapi glitch")),
        "the sanitized reason was published"
    );
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "state-badge")["name"].as_str(),
        Some("State: Failed")
    );
    // A failed pipeline offers Start again.
    assert_eq!(
        node_by_key(&all, "start-stop")["name"].as_str(),
        Some("Start")
    );
}

#[test]
fn the_probe_runs_through_the_injected_executor() {
    let executor = Arc::new(|kind: ProbeKind| {
        Ok(ProbeReport {
            summary: format!("{kind:?} probe finished"),
            report_path: Some("logs/probe-report.json".to_owned()),
        })
    });
    let mut state = GuiState::bare().with_probe_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    click(&mut rt, "tab-diagnostics");
    click(&mut rt, "run-probe");
    // The worker is a real thread; pump frames until its result lands.
    let mut completed = false;
    for _ in 0..120 {
        rt.frame(FRAME);
        if matches!(rt.state.snapshot().probe, ProbeState::Completed { .. }) {
            completed = true;
            break;
        }
    }
    assert!(completed, "the probe completed through the executor");
    let ProbeState::Completed {
        summary,
        report_path,
        ..
    } = &rt.state.snapshot().probe
    else {
        unreachable!()
    };
    assert_eq!(summary, "System probe finished");
    assert_eq!(report_path.as_deref(), Some("logs/probe-report.json"));
    // The result is on screen.
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "probe-state")["name"].as_str(),
        Some("Probe: Completed")
    );
}

// ---- Model catalog ---------------------------------------------------------

/// The state of one catalog model in the current snapshot.
fn model_state(rt: &Runtime<GuiState>, id: &str) -> ModelState {
    rt.state
        .snapshot()
        .models
        .iter()
        .find(|model| model.id == id)
        .unwrap_or_else(|| panic!("no catalog model {id}"))
        .state
        .clone()
}

/// Pump frames until `condition` holds on the state; false once the
/// wall-clock deadline passes. The deadline is time-based, not frame-count
/// based, so a slow worker thread cannot make the test flaky, and the short
/// sleep between frames gives that worker room to make progress.
fn pump_until(rt: &mut Runtime<GuiState>, condition: impl Fn(&GuiState) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        rt.frame(FRAME);
        if condition(&rt.state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A gate that holds the preparation worker inside the executor until the
/// test releases it, so the Preparing state is deterministic.
struct PrepareGate {
    released: AtomicBool,
}

impl PrepareGate {
    fn new() -> Self {
        Self {
            released: AtomicBool::new(false),
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }

    fn wait(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.released.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the gate was never released");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn the_catalog_prepares_a_model_through_the_injected_executor() {
    let requested = Arc::new(Mutex::new(Vec::new()));
    let executor: ui::PrepareExecutor = {
        let requested = Arc::clone(&requested);
        Arc::new(move |id: &str, _cancelled| {
            requested.lock().unwrap().push(id.to_owned());
            Ok(())
        })
    };
    let mut state = scene("catalog").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    // The fixture's honest starting states: absent and verified.
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::NotInstalled
    );
    assert_eq!(model_state(&rt, "silero-vad-v6.2"), ModelState::Verified);

    click(&mut rt, "whisper-large-v3-turbo-prepare");
    assert!(
        pump_until(&mut rt, |state| {
            state.snapshot().models[0].state == ModelState::Verified
        }),
        "the preparation completed through the executor"
    );
    assert_eq!(
        requested.lock().unwrap().as_slice(),
        ["whisper-large-v3-turbo".to_owned()],
        "exactly one job ran, for the requested model"
    );
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "whisper-large-v3-turbo-state")["name"].as_str(),
        Some("State: Verified")
    );
}

#[test]
fn a_failed_preparation_is_shown_in_the_catalog() {
    let executor: ui::PrepareExecutor =
        Arc::new(|_id, _cancelled| Err("model download failed with HTTP status 404".to_owned()));
    let mut state = scene("catalog").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    click(&mut rt, "whisper-large-v3-turbo-prepare");
    assert!(
        pump_until(&mut rt, |state| matches!(
            state.snapshot().models[0].state,
            ModelState::Failed(_)
        )),
        "the failure was published"
    );
    let snapshot = rt.state.snapshot();
    let ModelState::Failed(reason) = &snapshot.models[0].state else {
        unreachable!()
    };
    assert!(reason.contains("404"));
    // The failure is drawn: the badge tone and the sanitized reason.
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "whisper-large-v3-turbo-state")["name"].as_str(),
        Some("State: Failed")
    );
    assert!(rt.find("whisper-large-v3-turbo-failure").is_some());
}

#[test]
fn overlapping_preparation_requests_are_rejected_by_the_boundary() {
    let gate = Arc::new(PrepareGate::new());
    let executor: ui::PrepareExecutor = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_id, _cancelled| {
            gate.wait();
            Ok(())
        })
    };
    let mut state = scene("catalog").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    click(&mut rt, "whisper-large-v3-turbo-prepare");
    rt.frame(FRAME); // the boundary applies the intent and spawns the worker
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::Preparing,
        "the gated worker keeps the job in flight"
    );

    // A request for the other model while the one job runs is rejected.
    click(&mut rt, "silero-vad-v6.2-prepare");
    rt.frame(FRAME);
    let outcome = rt.state.snapshot().last_outcome.clone().unwrap();
    let IntentOutcome::Rejected { reason, .. } = &outcome else {
        panic!("expected a rejection, got {outcome:?}");
    };
    assert!(reason.contains("already running"), "{reason}");
    assert_eq!(
        model_state(&rt, "silero-vad-v6.2"),
        ModelState::Verified,
        "the rejection changed nothing"
    );

    gate.release();
    assert!(
        pump_until(&mut rt, |state| {
            state.snapshot().models[0].state == ModelState::Verified
        }),
        "the gated preparation completed after release"
    );
}

#[test]
fn a_preparation_result_wakes_the_window() {
    let executor: ui::PrepareExecutor = Arc::new(|_id, _cancelled| Ok(()));
    let wakes = Arc::new(AtomicUsize::new(0));
    let mut state = scene("catalog").with_prepare_executor(executor);
    state.set_waker({
        let wakes = Arc::clone(&wakes);
        Arc::new(move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        })
    });
    let mut rt = runtime(state);

    click(&mut rt, "whisper-large-v3-turbo-prepare");
    // The result becomes visible before the worker increments the wake
    // counter, so require both observations in the same eventual predicate,
    // bounded by a wall-clock deadline rather than a frame count.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut verified_and_awake = false;
    while Instant::now() < deadline {
        rt.frame(FRAME);
        if model_state(&rt, "whisper-large-v3-turbo") == ModelState::Verified
            && wakes.load(Ordering::SeqCst) >= 1
        {
            verified_and_awake = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        verified_and_awake,
        "the worker's result reached the window and invoked the waker"
    );
}

#[test]
fn dropping_the_window_cancels_an_in_flight_preparation() {
    // A cooperative worker: it waits for the cancellation flag the state's
    // Drop sets, then finishes on its own. No download, no network.
    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let executor: ui::PrepareExecutor = Arc::new(move |_id, cancelled| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancelled.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "dropping the state never signalled cancellation"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = observed_tx.send(());
        Err("model download was cancelled".to_owned())
    });
    let mut state = scene("catalog").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    click(&mut rt, "whisper-large-v3-turbo-prepare");
    rt.frame(FRAME); // the boundary applies the intent and spawns the worker
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::Preparing,
        "the job is in flight before the window goes away"
    );

    // Dropping the window signals cancellation; the worker observes the flag
    // and finishes within the bounded wait.
    drop(rt);
    assert!(
        observed_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the worker observed cancellation and finished"
    );
}

#[test]
fn a_preparation_without_an_executor_fails_cleanly() {
    let mut rt = runtime(GuiState::bare());
    rt.update(|state, _| {
        state.emit(UiIntent::PrepareModel {
            id: "whisper-large-v3-turbo".to_owned(),
        });
    });
    rt.frame(FRAME);
    let models = &rt.state.snapshot().models;
    assert_eq!(models[0].id, "whisper-large-v3-turbo");
    let ModelState::Failed(reason) = &models[0].state else {
        panic!("expected a failure, got {:?}", models[0].state);
    };
    assert!(reason.contains("not wired"), "{reason}");
    // The other model was never touched.
    assert_eq!(models[1].state, ModelState::Unknown);
}

// ---- Settings --------------------------------------------------------------

#[test]
fn the_settings_window_selects_asr_models_through_the_boundary() {
    let mut rt = runtime(scene("settings"));
    // The fixture starts on the documented default: no explicit selection,
    // which the capture runtime resolves to the pinned Whisper.
    assert_eq!(rt.state.snapshot().self_channel.model, None);
    assert_eq!(rt.state.snapshot().peer_channel.model, None);

    choose(&mut rt, "self-model-trigger", "Whisper large-v3-turbo");
    assert_eq!(
        rt.state.snapshot().self_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    assert!(matches!(
        rt.state.snapshot().last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));

    // The channels are independent: the peer selection does not touch self.
    choose(&mut rt, "peer-model-trigger", "Whisper large-v3-turbo");
    assert_eq!(
        rt.state.snapshot().peer_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    assert_eq!(
        rt.state.snapshot().self_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );

    // The default option clears the selection back to the documented default.
    choose(
        &mut rt,
        "peer-model-trigger",
        "Default (Whisper large-v3-turbo)",
    );
    assert_eq!(rt.state.snapshot().peer_channel.model, None);
    assert_eq!(
        rt.state.open_menu(),
        None,
        "the select closed after choosing"
    );
}

#[test]
fn asr_model_changes_are_rejected_while_the_pipeline_runs() {
    let mut rt = runtime(scene("running"));
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Running);
    rt.update(|state, _| state.set_tab(ui::Tab::Settings));
    rt.frame(FRAME);

    choose(&mut rt, "self-model-trigger", "Whisper large-v3-turbo");
    let snapshot = rt.state.snapshot();
    let Some(outcome) = &snapshot.last_outcome else {
        panic!("the rejection was published");
    };
    assert!(matches!(outcome, IntentOutcome::Rejected { .. }));
    assert!(outcome.reason().unwrap().contains("stop the pipeline"));
    assert_eq!(
        snapshot.self_channel.model, None,
        "the rejection changed nothing"
    );
}

#[test]
fn the_logging_mode_applies_through_the_injected_applier() {
    let applied = Arc::new(Mutex::new(Vec::new()));
    let applier: ui::LogModeApplier = {
        let applied = Arc::clone(&applied);
        Arc::new(move |mode| {
            applied.lock().unwrap().push(mode);
            Ok(())
        })
    };
    let mut state = scene("settings").with_log_mode_applier(applier);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    choose(&mut rt, "log-mode-trigger", "Debug");
    assert_eq!(rt.state.snapshot().log_mode, LogMode::Debug);
    assert_eq!(applied.lock().unwrap().as_slice(), &[LogMode::Debug]);
    // The select shows the new mode.
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert!(
        node_by_key(&all, "log-mode-trigger")["value"]
            .as_str()
            .unwrap_or("")
            .contains("Debug")
    );

    // A second change applies in order.
    choose(&mut rt, "log-mode-trigger", "Quiet");
    assert_eq!(
        applied.lock().unwrap().as_slice(),
        &[LogMode::Debug, LogMode::Quiet]
    );
}

#[test]
fn a_logging_mode_application_failure_is_an_honest_error_without_rollback() {
    let applier: ui::LogModeApplier =
        Arc::new(|_mode| Err("the logger rejected the new mode".to_owned()));
    let mut state = scene("settings").with_log_mode_applier(applier);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);

    choose(&mut rt, "log-mode-trigger", "Quiet");
    let snapshot = rt.state.snapshot();
    // The settings transaction succeeded and stays; nothing claims a rollback.
    assert_eq!(snapshot.log_mode, LogMode::Quiet);
    assert!(matches!(
        snapshot.last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));
    // The runtime application failure is published as an honest error.
    assert!(
        snapshot
            .errors
            .iter()
            .any(|error| error.message.contains("could not be applied")),
        "the application failure was published: {:?}",
        snapshot.errors
    );
}

#[test]
fn choosing_a_locale_in_settings_localizes_the_window_immediately() {
    let mut rt = runtime(scene("settings"));
    choose(&mut rt, "ui-language-trigger", "한국어");
    assert_eq!(rt.state.snapshot().ui_language, UiLanguage::Korean);
    // The locale choice persists through the boundary.
    assert!(matches!(
        rt.state.snapshot().last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));
    // The very next published frame renders in the new locale.
    let strings = i18n::strings(UiLanguage::Korean);
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "tab-settings")["name"].as_str(),
        Some(strings.tab_settings)
    );
    assert_eq!(
        node_by_key(&all, "ui-language-trigger")["name"].as_str(),
        Some(strings.ui_language)
    );
    // The select shows the chosen endonym.
    assert!(
        node_by_key(&all, "ui-language-trigger")["value"]
            .as_str()
            .unwrap_or("")
            .contains("한국어")
    );
}

/// A quiet fake run for the wake regression: it publishes nothing on its
/// own, so the only worker event is `Started`.
struct QuietRun;

impl hex_vrc::capture_runtime::PeerRun for QuietRun {
    fn poll(&mut self) -> hex_vrc::peer_capture::PeerPoll {
        hex_vrc::peer_capture::PeerPoll {
            chunks: Vec::new(),
            run_end: None,
        }
    }

    fn push_chunk(
        &mut self,
        _chunk: hex_vrc::domain::AudioChunk,
    ) -> Result<
        Vec<hex_vrc::peer_pipeline::PeerTranscript>,
        hex_vrc::peer_pipeline::PeerPipelineError,
    > {
        Ok(Vec::new())
    }

    fn stop(&mut self) -> Option<hex_vrc::peer_capture::PeerRunEnd> {
        None
    }

    fn take(&mut self) -> Vec<hex_vrc::domain::AudioChunk> {
        Vec::new()
    }

    fn flush(
        &mut self,
    ) -> Result<
        Vec<hex_vrc::peer_pipeline::PeerTranscript>,
        hex_vrc::peer_pipeline::PeerPipelineError,
    > {
        Ok(Vec::new())
    }

    fn shutdown(&mut self) {}
}

#[test]
fn a_worker_event_wakes_the_window_through_the_forwarded_waker() {
    let factory: hex_vrc::capture_runtime::PeerRunFactory =
        Box::new(|_config| Ok(Box::new(QuietRun)));
    let (capture, client) = hex_vrc::capture_runtime::CaptureRuntime::new(factory).unwrap();
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut state = scene("control");
    state.set_waker({
        let wakes = Arc::clone(&wakes);
        Arc::new(move || {
            wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    });
    // Attaching a client after setup must backfill the already-installed waker.
    state.set_capture_client(client);
    let mut rt = runtime(state);

    click(&mut rt, "start-stop");
    // The event becomes visible before the worker increments the wake counter,
    // so require both observations in the same eventual predicate.
    let mut running_and_awake = false;
    for _ in 0..120 {
        rt.frame(FRAME);
        if rt.state.snapshot().pipeline == PipelineState::Running
            && wakes.load(std::sync::atomic::Ordering::SeqCst) >= 1
        {
            running_and_awake = true;
            break;
        }
    }
    assert!(
        running_and_awake,
        "the worker's Started event reached the window and invoked the backfilled waker"
    );
    drop(capture);
}

#[test]
fn cli_commands_drive_the_same_boundary_as_the_window() {
    // Parse a CLI command, feed it through the GUI's emit path, and compare
    // with applying the parsed intent straight to a session: one rule set.
    let intent = hex_vrc::application::parse_command(&["source-language", "self", "ko"]).unwrap();
    assert_eq!(
        intent,
        UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::SelfSource,
            language: Some("ko".to_owned()),
        }
    );

    let mut rt = runtime(GuiState::bare());
    rt.update(|state, _| state.emit(intent.clone()));
    rt.frame(FRAME);

    let store = SettingsStore::load(
        &std::env::temp_dir().join(format!("hex-vrc-gui-cli-share-{}", std::process::id())),
    );
    let mut session = UiSession::new(store);
    // Match the fixture's pinned English so only the command under test can
    // differ between the two paths.
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    session.apply(intent);
    assert_eq!(rt.state.snapshot(), &session.snapshot());
}
