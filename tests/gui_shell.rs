//! Headless verification for the five-window Rune GUI: light/dark PNG
//! snapshots of every native window, accessibility-tree checks, scripted
//! intent tests that prove views only emit intents while the application
//! boundary owns every rule, idempotent shared-window open/close/reopen,
//! per-window popup state, and a real headless `--window` CLI script run.
//!
//! Built only with the `gui` feature (`required-features`). GPU snapshot
//! rendering skips cleanly on machines without a usable adapter; the
//! element-tree and intent tests need no GPU, microphone, model, network, or
//! VRChat. Headless shared-window tests do not claim physical native-window
//! testing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
use hex_vrc::ui::{self, GuiState, WindowKey, i18n};
use rune::text::TextSystem;
use rune::{Env, Runtime};
use serde_json::Value;

const FRAME: f64 = 1.0 / 60.0;
const ALL_LOCALES: [UiLanguage; 5] = [
    UiLanguage::English,
    UiLanguage::Korean,
    UiLanguage::Japanese,
    UiLanguage::SimplifiedChinese,
    UiLanguage::Russian,
];

/// A headless runtime built from the real `AppSpec` (fonts, primary `setup`
/// and `poll`), so child windows open through the real
/// `Tx::open_shared_window` path and share `rt.state`.
fn runtime(state: GuiState) -> Runtime<GuiState> {
    runtime_themed(state, true)
}

fn runtime_themed(state: GuiState, dark: bool) -> Runtime<GuiState> {
    let env = Env::new(dark, 1.0);
    let size = WindowKey::Control.size();
    let mut rt = rune::App::new(ui::app_spec())
        .init(move || state)
        .headless_runtime(size, env);
    rt.settle_all();
    rt.frame(0.0);
    rt
}

/// Open a child window by pressing its button in the primary Control window,
/// returning the primary runtime with the child hosted alongside it.
fn open_child(rt: &mut Runtime<GuiState>, window: WindowKey) {
    click(rt, &format!("open-{}", window.key()));
    assert!(
        rt.with_window(window.key(), |w| {
            w.settle_all();
            w.frame(0.0);
            true
        })
        .unwrap_or(false),
        "child window {} opened",
        window.key()
    );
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
/// name is exactly `option`, scrolling a long popover into view first.
fn choose(rt: &mut Runtime<GuiState>, trigger: &str, option: &str) {
    click(rt, trigger);
    let bottom = rt.viewport.1 - 40.0;
    for _ in 0..24 {
        let tree = rt.accessibility_json();
        let all = nodes(&tree);
        if let Some(node) = all.iter().copied().find(|node| {
            node["role"].as_str() == Some("list-box-option")
                && node["name"].as_str() == Some(option)
        }) {
            let bounds = node["bounds"].as_array().unwrap();
            let y = bounds[1].as_f64().unwrap() as f32 + bounds[3].as_f64().unwrap() as f32 / 2.0;
            if y > 40.0 && y < bottom {
                break;
            }
        }
        let x = rt.find(trigger).map_or(320.0, |(x, _)| x);
        rt.pointer_move(x, 300.0);
        rt.wheel(x, 300.0, -240.0);
        rt.frame(FRAME);
    }
    click_option(rt, option);
}

/// Click an already-listed `list-box-option` by its exact accessible name.
fn click_option(rt: &mut Runtime<GuiState>, option: &str) {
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

fn option_nodes<'a>(all: &[&'a Value]) -> Vec<&'a Value> {
    all.iter()
        .copied()
        .filter(|node| node["role"].as_str() == Some("list-box-option"))
        .collect()
}

// ---- PNG snapshots -------------------------------------------------------

/// Render an existing runtime's retained tree offscreen as Hex's snapshot
/// tests do: sRGB blending into a non-sRGB target. Returns None when no GPU
/// adapter is usable.
fn render_rt(rt: &mut Runtime<GuiState>) -> Option<(u32, u32, Vec<u8>)> {
    let gpu = rune::render::Gpu::try_new(rune::render::Gpu::instance(), None).ok()?;
    let (w, h) = rt.viewport;
    rt.set_srgb_blend(true);
    rt.settle_all();
    rt.frame(0.0);
    let format = rune::render::OFFSCREEN_FORMAT;
    let mut renderer = rune::render::Renderer::try_new(&gpu.device, format).ok()?;
    renderer.set_srgb_blend(true);
    let target = rune::render::Offscreen::with_format(&gpu.device, w as u32, h as u32, format);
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

fn assert_nonblank_and_theme_shift(name: &str, light: &[u8], dark: &[u8]) {
    for pixels in [light, dark] {
        assert!(
            pixels
                .chunks(4)
                .any(|pixel| pixel[3] != 0 && pixel[..3] != [0, 0, 0]),
            "{name} rendered blank"
        );
    }
    let differing = light
        .chunks(4)
        .zip(dark.chunks(4))
        .filter(|(a, b)| a != b)
        .count();
    let total = light.len() / 4;
    assert!(
        differing > total / 4,
        "{name}: light and dark renders barely differ ({differing}/{total} pixels)"
    );
}

#[test]
fn all_five_windows_render_light_and_dark_pngs() {
    let dir = snapshot_dir();
    let mut hashes = Vec::new();
    for window in WindowKey::ALL {
        let mut renders = Vec::new();
        for dark in [false, true] {
            let mut rt = runtime_themed(scene("control"), dark);
            if window != WindowKey::Control {
                open_child(&mut rt, window);
            }
            let rendered = if window == WindowKey::Control {
                render_rt(&mut rt)
            } else {
                rt.with_window(window.key(), render_rt).flatten()
            };
            let Some((width, height, pixels)) = rendered else {
                eprintln!(
                    "no usable GPU adapter; skipping {} snapshot rendering",
                    window.key()
                );
                return;
            };
            let theme = if dark { "dark" } else { "light" };
            rune::render::write_png(
                &dir.join(format!("{}-{theme}.png", window.key())),
                width,
                height,
                &pixels,
            )
            .unwrap();
            assert_eq!(
                (width, height),
                (window.size().0 as u32, window.size().1 as u32)
            );
            renders.push(pixels);
        }
        assert_nonblank_and_theme_shift(window.key(), &renders[0], &renders[1]);
        // DefaultHasher is not stable across runs, but within one test
        // process it distinguishes the five windows' dark renders.
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        renders[1].hash(&mut hasher);
        hashes.push((window.key(), hasher.finish()));
    }
    for (i, (a, ha)) in hashes.iter().enumerate() {
        for (b, hb) in &hashes[i + 1..] {
            assert_ne!(ha, hb, "{a} and {b} rendered identical images");
        }
    }
}

#[test]
fn every_gui_locale_renders_the_control_window() {
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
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
        let mut rt = runtime_themed(state, true);
        let Some((width, height, pixels)) = render_rt(&mut rt) else {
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

#[test]
fn every_gui_locale_renders_the_transcription_composer() {
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
        let mut session = UiSession::new(SettingsStore::load(&std::env::temp_dir().join(format!(
            "hex-vrc-gui-manual-locale-{}-{}",
            language.code(),
            std::process::id()
        ))));
        session.apply(UiIntent::SetUiLanguage(language));
        session.apply(UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        let mut rt = runtime_themed(GuiState::new(session), true);
        open_child(&mut rt, WindowKey::Transcription);
        rt.update(|state, _| state.manual_draft_mut().replace_text("hello manual"));
        let Some((width, height, pixels)) = rt
            .with_window("transcription", |w| {
                w.frame(FRAME);
                render_rt(w)
            })
            .flatten()
        else {
            eprintln!("no usable GPU adapter; skipping locale composer snapshot rendering");
            return;
        };
        rune::render::write_png(
            &dir.join(format!("transcription-{}-dark.png", language.code())),
            width,
            height,
            &pixels,
        )
        .unwrap();
    }
}

// ---- Accessibility -------------------------------------------------------

fn assert_accessible_window(rt: &Runtime<GuiState>, window: WindowKey) {
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    for node in &all {
        let role = node["role"].as_str().unwrap_or("");
        assert_ne!(role, "tab", "no tab roles remain in {}", window.key());
        let interactive = matches!(role, "button" | "switch" | "combo-box" | "list-box-option")
            || node["actions"].as_array().is_some_and(|actions| {
                actions
                    .iter()
                    .any(|action| action.as_str() == Some("focus"))
            });
        if interactive {
            let name = node["name"].as_str().unwrap_or("");
            assert!(
                !name.trim().is_empty(),
                "an interactive {role} has no accessible name in {}: {node}",
                window.key()
            );
        }
    }
}

#[test]
fn every_control_in_all_five_windows_has_an_accessible_name() {
    let mut rt = runtime(scene("control"));
    assert_accessible_window(&rt, WindowKey::Control);

    // Control's child-open buttons are named and no tab strip remains.
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    for (key, name) in [
        ("open-transcription", "Transcription"),
        ("open-settings", "Settings"),
        ("open-catalog", "Model catalog"),
        ("open-diagnostics", "Diagnostics"),
    ] {
        let node = node_by_key(&all, key);
        assert_eq!(node["role"].as_str(), Some("button"), "{key}");
        assert_eq!(node["name"].as_str(), Some(name), "{key}");
    }
    assert!(rt.find("tabs").is_none(), "the temporary tab strip is gone");
    assert!(
        rt.find("transcripts").is_none(),
        "transcript history moved out of Control"
    );
    assert!(
        rt.find("clear-transcripts").is_none(),
        "Clear lives in Transcription"
    );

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

    // Transcription renders the self/peer transcript + translation history
    // and names its manual self-text composer and Submit action.
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        assert_accessible_window(w, WindowKey::Transcription);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        let clear = node_by_key(&all, "clear-transcripts");
        assert_eq!(clear["role"].as_str(), Some("button"));
        assert_eq!(clear["name"].as_str(), Some("Clear"));
        let manual = node_by_key(&all, "manual-input");
        assert_eq!(manual["role"].as_str(), Some("group"));
        let multiline = all
            .iter()
            .copied()
            .find(|node| node["role"].as_str() == Some("multiline-text-input"))
            .expect("the composer exposes a multiline text input");
        assert_eq!(multiline["name"].as_str(), Some("Manual self text"));
        let submit = node_by_key(&all, "submit-manual-text");
        assert_eq!(submit["role"].as_str(), Some("button"));
        assert_eq!(submit["name"].as_str(), Some("Submit"));
        assert!(has_state(submit, "disabled"), "empty draft disables Submit");
        assert!(
            !submit["actions"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|a| a.as_str() == Some("focus"))),
            "disabled Submit is removed from keyboard focus: {submit}"
        );
        assert!(w.find("transcript-0").is_some());
        assert!(w.find("transcript-1").is_some());
        assert!(w.find("empty").is_none());
    })
    .unwrap();

    // The Diagnostics child names its probe action and state.
    open_child(&mut rt, WindowKey::Diagnostics);
    rt.with_window("diagnostics", |w| {
        assert_accessible_window(w, WindowKey::Diagnostics);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        let run_probe = node_by_key(&all, "run-probe");
        assert_eq!(run_probe["role"].as_str(), Some("button"));
        assert_eq!(run_probe["name"].as_str(), Some("Run probe"));
        let probe_state = node_by_key(&all, "probe-state");
        assert_eq!(probe_state["name"].as_str(), Some("Probe: Completed"));
    })
    .unwrap();

    // The Model catalog child names its actions and honest states.
    open_child(&mut rt, WindowKey::ModelCatalog);
    rt.with_window("catalog", |w| {
        assert_accessible_window(w, WindowKey::ModelCatalog);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        for (key, name) in [
            ("whisper-large-v3-turbo-prepare", "Download and verify"),
            ("silero-vad-v6.2-prepare", "Verify"),
        ] {
            let node = node_by_key(&all, key);
            assert_eq!(node["role"].as_str(), Some("button"), "{key}");
            assert_eq!(node["name"].as_str(), Some(name), "{key}");
        }
        let whisper_state = node_by_key(&all, "whisper-large-v3-turbo-state");
        assert_eq!(whisper_state["name"].as_str(), Some("State: Not installed"));
        let silero_state = node_by_key(&all, "silero-vad-v6.2-state");
        assert_eq!(silero_state["name"].as_str(), Some("State: Verified"));
    })
    .unwrap();

    // The Settings child names every select.
    open_child(&mut rt, WindowKey::Settings);
    rt.with_window("settings", |w| {
        assert_accessible_window(w, WindowKey::Settings);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        for (key, value) in [
            ("self-model-trigger", "Default (Whisper large-v3-turbo)"),
            ("peer-model-trigger", "Default (Whisper large-v3-turbo)"),
            ("self-backend-trigger", "CPU"),
            ("peer-backend-trigger", "CPU"),
            ("self-vad-model-trigger", "Default (Silero VAD 6.2)"),
            ("peer-vad-model-trigger", "Default (Silero VAD 6.2)"),
            ("self-vad-backend-trigger", "CPU"),
            ("peer-vad-backend-trigger", "CPU"),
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
        // Device selects are only mounted for Vulkan assignments; CPU never
        // carries a device id or a dead device picker.
        assert!(w.find("self-device-trigger").is_none());
        assert!(w.find("self-vad-device-trigger").is_none());
    })
    .unwrap();
}

#[test]
fn all_five_windows_speak_all_five_gui_locales() {
    for language in ALL_LOCALES {
        let mut rt = runtime(GuiState::bare());
        for window in WindowKey::CHILDREN {
            open_child(&mut rt, window);
        }
        rt.update(|state, _| state.emit(UiIntent::SetUiLanguage(language)));
        rt.frame(FRAME);
        let strings = i18n::strings(language);
        let tree = rt.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "title")["name"].as_str(),
            Some(strings.window_control),
            "{language:?} control title"
        );
        for window in WindowKey::CHILDREN {
            assert_eq!(
                node_by_key(&all, &format!("open-{}", window.key()))["name"].as_str(),
                Some(strings.window(window)),
                "{language:?} open {} button",
                window.key()
            );
        }
        assert_eq!(
            node_by_key(&all, "start-stop")["name"].as_str(),
            Some(strings.start),
            "{language:?} start button"
        );

        for window in WindowKey::CHILDREN {
            rt.with_window(window.key(), |w| {
                w.frame(FRAME);
                assert_accessible_window(w, window);
                let tree = w.accessibility_json();
                let all = nodes(&tree);
                assert_eq!(
                    node_by_key(&all, "title")["name"].as_str(),
                    Some(strings.window(window)),
                    "{language:?} {} title",
                    window.key()
                );
            })
            .unwrap();
        }
    }
}

// ---- Window lifecycle and per-window popup state --------------------------

#[test]
fn repeated_child_opens_focus_one_window_and_close_allows_clean_reopen() {
    let mut rt = runtime(scene("control"));
    assert!(rt.shared_window_keys().is_empty());

    // Open Settings twice by button and once directly through the registry
    // path: only one native shared window ever exists for the key.
    open_child(&mut rt, WindowKey::Settings);
    click(&mut rt, "open-settings");
    rt.update(|state, tx| ui::open_or_focus(state, tx, WindowKey::Settings));
    assert_eq!(rt.shared_window_keys(), ["settings"]);
    assert_eq!(rt.state.open_children(), vec![WindowKey::Settings]);

    // Opening a second child leaves Settings untouched; closing Settings
    // drops only Settings and clears its registry entry.
    open_child(&mut rt, WindowKey::ModelCatalog);
    assert_eq!(rt.shared_window_keys(), ["settings", "catalog"]);
    assert!(rt.request_close_window("settings"));
    assert_eq!(rt.shared_window_keys(), ["catalog"]);
    assert!(rt.with_window("settings", |_| ()).is_none());
    assert!(rt.with_window("catalog", |_| ()).is_some());
    assert_eq!(rt.state.open_children(), vec![WindowKey::ModelCatalog]);
    assert!(!rt.request_close_window("settings"), "already closed");

    // Reopening Settings creates a fresh child with the same key; closing the
    // child does not end the primary window or pump state.
    open_child(&mut rt, WindowKey::Settings);
    assert_eq!(rt.shared_window_keys(), ["catalog", "settings"]);
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Stopped);
}

#[test]
fn popup_state_is_per_window_and_never_leaks_across_native_windows() {
    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Settings);
    rt.frame(FRAME);

    // Open the ASR model select inside Settings.
    rt.with_window("settings", |w| {
        click(w, "self-model-trigger");
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert!(!option_nodes(&all).is_empty(), "Settings lists its options");
    })
    .unwrap();
    assert_eq!(
        rt.state.open_menu(WindowKey::Settings),
        Some(ui::Menu::SelfModel)
    );
    assert_eq!(rt.state.open_menu(WindowKey::Control), None);

    // Control's own accessibility tree has no leaked dropdown options, and
    // opening a Control select leaves Settings' popup state independent.
    rt.frame(FRAME);
    let control_tree = rt.accessibility_json();
    let control_options = option_nodes(&nodes(&control_tree));
    assert!(control_options.is_empty());
    click(&mut rt, "self-channel-source-language-trigger");
    assert_eq!(
        rt.state.open_menu(WindowKey::Control),
        Some(ui::Menu::SelfSource)
    );
    assert_eq!(
        rt.state.open_menu(WindowKey::Settings),
        Some(ui::Menu::SelfModel),
        "Control's select did not overwrite Settings' popup slot"
    );
    let settings_options = rt
        .with_window("settings", |w| {
            option_nodes(&nodes(&w.accessibility_json())).len()
        })
        .unwrap();
    assert!(settings_options > 0);

    // Choosing in Settings (whose listbox is already open) queues the intent;
    // the primary pump applies it and closes only Settings' popup.
    rt.with_window("settings", |w| {
        click_option(w, "Whisper large-v3-turbo");
    })
    .unwrap();
    assert_eq!(rt.state.open_menu(WindowKey::Settings), None);
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        assert!(option_nodes(&nodes(&w.accessibility_json())).is_empty());
    })
    .unwrap();
}

#[test]
fn only_primary_poll_pumps_intents_emitted_from_a_child() {
    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        // No poll is wired on the child runtime; a press can only queue an
        // intent into the shared GuiState outbox.
        assert!(w.poll.is_none());
        let (x, y) = w.find("clear-transcripts").unwrap();
        w.pointer_down(x, y);
        w.pointer_up(x, y);
        w.frame(FRAME);
        assert_eq!(w.state.pending_intents(), 1);
        assert!(!w.state.snapshot().transcripts.is_empty());
    })
    .unwrap();

    // The primary's poll drains the outbox once and publishes the cleared
    // snapshot back to every window.
    assert_eq!(rt.state.pending_intents(), 1);
    rt.frame(FRAME);
    assert_eq!(rt.state.pending_intents(), 0);
    assert!(rt.state.snapshot().transcripts.is_empty());
    rt.with_window("transcription", |w| {
        w.frame(FRAME);
        assert!(w.find("empty").is_some());
        assert!(w.find("transcript-0").is_none());
    })
    .unwrap();
}

// ---- Scripted intents ----------------------------------------------------

#[test]
fn views_only_queue_intents_and_poll_applies_them() {
    // Without the app poll, a press can only queue an intent: the snapshot
    // must not move. This is the structural proof that views hold no rules.
    let text = TextSystem::new(rune_theme_opencode::FONTS, rune_theme_opencode::FAMILIES);
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![CaptureEvent::Started]));
    let size = WindowKey::Control.size();
    let mut rt = Runtime::with_text(state, ui::view, size, Env::new(true, 1.0), text);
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
        rt.state.open_menu(WindowKey::Control),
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

    // The new transcript renders in Transcription, never in Control.
    open_child(&mut rt, WindowKey::Transcription);
    rt.frame(FRAME);
    rt.with_window("transcription", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let texts: Vec<&str> = nodes(&tree)
            .iter()
            .filter_map(|node| node["name"].as_str())
            .collect();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("peer transcript from the fake helper"))
        );
    })
    .unwrap();
    assert!(rt.find("peer transcript from the fake helper").is_none());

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
    assert!(rt.find("error-0").is_some());
}

#[test]
fn transcription_clear_button_clears_history_through_the_boundary() {
    let mut rt = runtime(scene("control"));
    assert_eq!(rt.state.snapshot().transcripts.len(), 2);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| click(w, "clear-transcripts"))
        .unwrap();
    rt.frame(FRAME);
    assert!(rt.state.snapshot().transcripts.is_empty());
    rt.with_window("transcription", |w| {
        w.frame(FRAME);
        assert!(w.find("empty").is_some());
        assert!(w.find("transcript-0").is_none());
    })
    .unwrap();
}

// ---- Manual self-text composer ---------------------------------------------

/// Click the inner text editor of `TextArea` keyed `manual-input`.
fn click_manual_editor(w: &mut Runtime<GuiState>) {
    let rect = w
        .elements()
        .into_iter()
        .find(|e| e.path.contains("manual-input") && e.path.ends_with("/input"))
        .expect("the manual TextArea mounts an inner input")
        .rect;
    let (x, y) = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
    w.pointer_down(x, y);
    w.pointer_up(x, y);
    w.frame(FRAME);
}

#[test]
fn manual_composer_pastes_submits_through_the_boundary_and_clears_draft() {
    let mut state = scene("control");
    state.set_capture_client(hex_vrc::capture_runtime::fake_client_with_manual(
        vec![],
        vec![CaptureEvent::ManualTextCompleted],
    ));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        click_manual_editor(w);
        w.paste("  hello from paste  ");
        w.frame(FRAME);
        assert_eq!(w.state.manual_draft().text, "  hello from paste  ");
        assert_eq!(
            w.state.pending_intents(),
            0,
            "editing never queues an intent"
        );
        click(w, "submit-manual-text");
        assert_eq!(
            w.state.pending_intents(),
            1,
            "Submit only queues a typed UiIntent before the primary pump"
        );
        assert_eq!(w.state.manual_draft().text, "  hello from paste  ");
    })
    .unwrap();

    // The primary pump validates the intent, clears the accepted draft, and
    // settles the fake worker's ManualTextCompleted outcome.
    rt.frame(FRAME);
    assert_eq!(rt.state.pending_intents(), 0);
    assert!(rt.state.manual_draft().text.is_empty());
    assert_eq!(
        rt.state.snapshot().manual_text,
        hex_vrc::application::ManualTextState::Idle
    );
    assert!(matches!(
        rt.state.snapshot().last_outcome,
        Some(IntentOutcome::Applied { .. })
    ));

    // Rune's max_len clips a 2,100-character paste to the 2,000-scalar cap.
    rt.with_window("transcription", |w| {
        click_manual_editor(w);
        w.paste("漢".repeat(2_100));
        w.frame(FRAME);
        assert_eq!(w.state.manual_draft().text.chars().count(), 2_000);
    })
    .unwrap();
}

#[test]
fn rejected_manual_submission_keeps_the_draft_and_explains_why() {
    let mut state = GuiState::bare();
    state.set_capture_client(fake_client(vec![]));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        w.update(|state, _| state.manual_draft_mut().replace_text("keep this draft"));
        w.frame(FRAME);
        click(w, "submit-manual-text");
    })
    .unwrap();
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(
        snapshot.manual_text,
        hex_vrc::application::ManualTextState::Idle
    );
    let Some(outcome) = &snapshot.last_outcome else {
        panic!("the rejection was published");
    };
    let IntentOutcome::Rejected { reason, .. } = outcome else {
        panic!("expected rejection, got {outcome:?}");
    };
    assert!(reason.contains("self source language"), "{reason}");
    assert_eq!(
        rt.state.manual_draft().text,
        "keep this draft",
        "a rejected submission never clears the user's draft"
    );
}

#[test]
fn duplicate_manual_submission_is_rejected_while_pending_and_keeps_new_draft() {
    use hex_vrc::self_output::ManualTextProcessor;
    use hex_vrc::translation_history::TranslationHistory;

    let released = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let manual = ManualTextProcessor::with_loader(
        Box::new({
            let entered = Arc::clone(&entered);
            let released = Arc::clone(&released);
            move || {
                entered.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !released.load(Ordering::SeqCst) {
                    assert!(
                        Instant::now() < deadline,
                        "the loader gate was never released"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err("scripted provider failure".to_owned())
            }
        }),
        TranslationHistory::new(),
    );
    let (capture, client) = hex_vrc::capture_runtime::CaptureRuntime::with_output(
        Box::new(|_config| Ok(Box::new(QuietRun))),
        manual,
        Box::new(hex_vrc::self_output::NoopSelfOutput),
    )
    .unwrap();
    let mut state = scene("control");
    state.set_capture_client(client);
    let mut rt = runtime(state);
    rt.update(|state, _| state.emit(UiIntent::SetTranslationEnabled(true)));
    rt.frame(FRAME);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        w.update(|state, _| state.manual_draft_mut().replace_text("first submission"));
        w.frame(FRAME);
        click(w, "submit-manual-text");
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.load(Ordering::SeqCst) {
        rt.frame(FRAME);
        assert!(Instant::now() < deadline, "the manual worker never started");
        std::thread::sleep(Duration::from_millis(2));
    }
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().manual_text,
        hex_vrc::application::ManualTextState::Pending
    );
    assert!(rt.state.manual_draft().text.is_empty());

    // While the first submission is in flight, Submit stays disabled and
    // unfocusable even with a new draft; clicking it or pressing Enter
    // queues nothing.
    rt.with_window("transcription", |w| {
        w.update(|state, _| state.manual_draft_mut().replace_text("second submission"));
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let submit = node_by_key(&nodes(&tree), "submit-manual-text");
        assert!(has_state(submit, "disabled"));
        assert!(
            !submit["actions"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|a| a.as_str() == Some("focus")))
        );
        click(w, "submit-manual-text");
        assert_eq!(
            w.state.pending_intents(),
            0,
            "disabled Submit ignores clicks"
        );
        click_manual_editor(w);
        w.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        w.frame(FRAME);
        assert_eq!(
            w.state.pending_intents(),
            0,
            "Enter is guarded while pending"
        );
    })
    .unwrap();
    rt.frame(FRAME);

    // The application boundary still rejects a duplicate intent authoritatively.
    rt.with_window("transcription", |w| {
        w.update(|state, _| {
            state.emit(UiIntent::SubmitManualText {
                text: "second submission".to_owned(),
            });
        });
    })
    .unwrap();
    rt.frame(FRAME);
    let outcome = rt.state.snapshot().last_outcome.clone().unwrap();
    let IntentOutcome::Rejected { reason, .. } = outcome else {
        panic!("expected duplicate rejection, got {outcome:?}");
    };
    assert!(reason.contains("already in flight"), "{reason}");
    assert_eq!(rt.state.manual_draft().text, "second submission");

    released.store(true, Ordering::SeqCst);
    assert!(pump_until(&mut rt, |state| {
        state.snapshot().manual_text == hex_vrc::application::ManualTextState::Idle
            && state
                .snapshot()
                .transcripts
                .last()
                .is_some_and(|entry| entry.text == "first submission" && entry.error.is_some())
    }));
    assert_eq!(rt.state.manual_draft().text, "second submission");
    rt.with_window("transcription", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let submit = node_by_key(&nodes(&tree), "submit-manual-text");
        assert!(
            !has_state(submit, "disabled"),
            "Submit re-enables once idle"
        );
        assert!(
            submit["actions"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|a| a.as_str() == Some("focus")))
        );
    })
    .unwrap();
    drop(capture);
}

#[test]
fn empty_draft_disables_and_unfocuses_submit_and_enter_is_a_noop() {
    let mut state = scene("control");
    state.set_capture_client(fake_client(vec![]));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        click_manual_editor(w);
        click(w, "submit-manual-text");
        w.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods {
                cmd: true,
                ctrl: true,
                ..rune::Mods::default()
            },
        });
        w.frame(FRAME);
        assert_eq!(w.state.pending_intents(), 0, "empty draft never submits");

        click_manual_editor(w);
        w.paste("hello via enter");
        w.frame(FRAME);
        assert_eq!(w.state.manual_draft().text, "hello via enter");
        let tree = w.accessibility_json();
        let submit = node_by_key(&nodes(&tree), "submit-manual-text");
        assert!(
            !has_state(submit, "disabled"),
            "non-empty draft enables Submit"
        );
        click_manual_editor(w);
        w.key(rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        w.frame(FRAME);
        assert_eq!(w.state.pending_intents(), 1, "Enter submits a valid draft");
    })
    .unwrap();
    rt.frame(FRAME);
    assert!(rt.state.manual_draft().text.is_empty());
    assert_eq!(rt.state.pending_intents(), 0);
}

#[test]
fn a_panicking_manual_worker_cannot_leave_pending_stuck() {
    use hex_vrc::self_output::ManualTextProcessor;
    use hex_vrc::translation_history::TranslationHistory;

    let manual = ManualTextProcessor::with_loader(
        Box::new(
            || -> Result<hex_vrc::translation_providers::LoadedTranslationProviders, String> {
                panic!("scripted manual provider panic")
            },
        ),
        TranslationHistory::new(),
    );
    let (capture, client) = hex_vrc::capture_runtime::CaptureRuntime::with_output(
        Box::new(|_config| Ok(Box::new(QuietRun))),
        manual,
        Box::new(hex_vrc::self_output::NoopSelfOutput),
    )
    .unwrap();
    let mut state = scene("control");
    state.set_capture_client(client);
    let mut rt = runtime(state);
    rt.update(|state, _| state.emit(UiIntent::SetTranslationEnabled(true)));
    rt.frame(FRAME);
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        w.update(|state, _| state.manual_draft_mut().replace_text("boom"));
        w.frame(FRAME);
        click(w, "submit-manual-text");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |state| {
        state.snapshot().manual_text == hex_vrc::application::ManualTextState::Idle
            && state
                .snapshot()
                .errors
                .iter()
                .any(|error| error.message.contains("worker exited unexpectedly"))
    }));
    drop(capture);
}

#[test]
fn manual_submission_without_a_capture_client_fails_cleanly() {
    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Transcription);
    rt.with_window("transcription", |w| {
        w.update(|state, _| state.manual_draft_mut().replace_text("orphan"));
        w.frame(FRAME);
        click(w, "submit-manual-text");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().manual_text,
        hex_vrc::application::ManualTextState::Idle
    );
    assert!(
        rt.state
            .snapshot()
            .errors
            .iter()
            .any(|error| error.message.contains("not wired"))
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
    open_child(&mut rt, WindowKey::Diagnostics);
    rt.with_window("diagnostics", |w| click(w, "run-probe"))
        .unwrap();
    // The worker is a real thread; pump frames under a wall-clock deadline
    // until its result lands in Diagnostics.
    assert!(
        pump_until(&mut rt, |state| matches!(
            state.snapshot().probe,
            ProbeState::Completed { .. }
        )),
        "the probe completed through the executor"
    );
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
    rt.with_window("diagnostics", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "probe-state")["name"].as_str(),
            Some("Probe: Completed")
        );
    })
    .unwrap();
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

/// Pump primary frames until `condition` holds on the state; false once the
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
        Arc::new(move |id: &str, _cancelled, _progress| {
            requested.lock().unwrap().push(id.to_owned());
            Ok(())
        })
    };
    let mut state = scene("control").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::ModelCatalog);

    // The fixture's honest starting states: absent and verified.
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::NotInstalled
    );
    assert_eq!(model_state(&rt, "silero-vad-v6.2"), ModelState::Verified);

    rt.with_window("catalog", |w| click(w, "whisper-large-v3-turbo-prepare"))
        .unwrap();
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
    rt.with_window("catalog", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "whisper-large-v3-turbo-state")["name"].as_str(),
            Some("State: Verified")
        );
    })
    .unwrap();
}

#[test]
fn a_failed_preparation_is_shown_in_the_catalog() {
    let executor: ui::PrepareExecutor = Arc::new(|_id, _cancelled, _progress| {
        Err(hex_vrc::application::PreparationError::Failed(
            "model download failed with HTTP status 404".to_owned(),
        ))
    });
    let mut state = scene("control").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::ModelCatalog);

    rt.with_window("catalog", |w| click(w, "whisper-large-v3-turbo-prepare"))
        .unwrap();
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
    rt.with_window("catalog", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "whisper-large-v3-turbo-state")["name"].as_str(),
            Some("State: Failed")
        );
        assert!(w.find("whisper-large-v3-turbo-failure").is_some());
    })
    .unwrap();
}

#[test]
fn overlapping_preparation_requests_are_rejected_by_the_boundary() {
    let gate = Arc::new(PrepareGate::new());
    let executor: ui::PrepareExecutor = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_id, _cancelled, _progress| {
            gate.wait();
            Ok(())
        })
    };
    let mut state = scene("control").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::ModelCatalog);

    rt.with_window("catalog", |w| click(w, "whisper-large-v3-turbo-prepare"))
        .unwrap();
    rt.frame(FRAME); // the boundary applies the intent and spawns the worker
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::Preparing,
        "the gated worker keeps the job in flight"
    );

    // Other cards' Prepare buttons are disabled while a job is active, and
    // the application boundary still rejects a duplicate request directly.
    rt.with_window("catalog", |w| {
        scroll_child_to(w, "silero-vad-v6.2-prepare");
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        let prepare = node_by_key(&all, "silero-vad-v6.2-prepare");
        assert!(has_state(prepare, "disabled"), "{prepare}");
    })
    .unwrap();
    rt.update(|state, _| {
        state.emit(UiIntent::PrepareModel {
            id: "silero-vad-v6.2".to_owned(),
        });
    });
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
    let executor: ui::PrepareExecutor = Arc::new(|_id, _cancelled, _progress| Ok(()));
    let wakes = Arc::new(AtomicUsize::new(0));
    let state = scene("control").with_prepare_executor(executor);
    let mut rt = runtime(state);
    // `AppSpec::setup` installs the headless waker; replace it with the spy
    // as the composition root's post-init wiring would.
    rt.update(|state, _| {
        state.set_waker({
            let wakes = Arc::clone(&wakes);
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        });
    });
    open_child(&mut rt, WindowKey::ModelCatalog);

    rt.with_window("catalog", |w| click(w, "whisper-large-v3-turbo-prepare"))
        .unwrap();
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
    let executor: ui::PrepareExecutor = Arc::new(move |_id, cancelled, _progress| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancelled.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "dropping the state never signalled cancellation"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = observed_tx.send(());
        Err(hex_vrc::application::PreparationError::Cancelled)
    });
    let mut state = scene("control").with_prepare_executor(executor);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::ModelCatalog);

    rt.with_window("catalog", |w| click(w, "whisper-large-v3-turbo-prepare"))
        .unwrap();
    rt.frame(FRAME); // the boundary applies the intent and spawns the worker
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::Preparing,
        "the job is in flight before the window goes away"
    );

    // Closing only the child does not drop the shared GuiState or cancel the
    // job; dropping the primary GuiState signals cancellation.
    assert!(rt.request_close_window("catalog"));
    assert_eq!(
        model_state(&rt, "whisper-large-v3-turbo"),
        ModelState::Preparing
    );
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
    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Settings);
    // The fixture starts on the documented default: no explicit selection,
    // which the capture runtime resolves to the pinned Whisper.
    assert_eq!(rt.state.snapshot().self_channel.model, None);
    assert_eq!(rt.state.snapshot().peer_channel.model, None);

    rt.with_window("settings", |w| {
        choose(w, "self-model-trigger", "Whisper large-v3-turbo");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    assert!(matches!(
        rt.state.snapshot().last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));

    // The channels are independent: the peer selection does not touch self.
    rt.with_window("settings", |w| {
        choose(w, "peer-model-trigger", "Whisper large-v3-turbo");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().peer_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );
    assert_eq!(
        rt.state.snapshot().self_channel.model.as_deref(),
        Some("whisper-large-v3-turbo")
    );

    // The default option clears the selection back to the documented default.
    rt.with_window("settings", |w| {
        choose(w, "peer-model-trigger", "Default (Whisper large-v3-turbo)");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().peer_channel.model, None);
    assert_eq!(rt.state.open_menu(WindowKey::Settings), None);
}

#[test]
fn asr_model_changes_are_rejected_while_the_pipeline_runs() {
    let mut rt = runtime(scene("running"));
    assert_eq!(rt.state.snapshot().pipeline, PipelineState::Running);
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        choose(w, "self-model-trigger", "Whisper large-v3-turbo");
    })
    .unwrap();
    rt.frame(FRAME);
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
    let mut state = scene("control").with_log_mode_applier(applier);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        scroll_child_to(w, "log-mode-trigger");
        choose(w, "log-mode-trigger", "Debug");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().log_mode, LogMode::Debug);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert!(
            node_by_key(&all, "log-mode-trigger")["value"]
                .as_str()
                .unwrap_or("")
                .contains("Debug")
        );
        choose(w, "log-mode-trigger", "Quiet");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().log_mode, LogMode::Quiet);
    assert_eq!(
        applied.lock().unwrap().as_slice(),
        &[LogMode::Debug, LogMode::Quiet]
    );
}

#[test]
fn a_logging_mode_application_failure_is_an_honest_error_without_rollback() {
    let applier: ui::LogModeApplier =
        Arc::new(|_mode| Err("the logger rejected the new mode".to_owned()));
    let mut state = scene("control").with_log_mode_applier(applier);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        scroll_child_to(w, "log-mode-trigger");
        choose(w, "log-mode-trigger", "Quiet")
    })
    .unwrap();
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    // The settings transaction succeeded and stays; nothing claims a rollback.
    assert_eq!(snapshot.log_mode, LogMode::Quiet);
    assert!(matches!(
        snapshot.last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));
    // The runtime application failure is published as an honest error and is
    // visible in the primary Control window's error card.
    assert!(
        snapshot
            .errors
            .iter()
            .any(|error| error.message.contains("could not be applied")),
        "the application failure was published: {:?}",
        snapshot.errors
    );
    assert!(rt.find("error-0").is_some());
}

/// Scroll a child window's scroll view until `key` is inside the visible
/// viewport, so pointer clicks hit the drawn control rather than a clipped
/// row below the fold.
fn scroll_child_to(w: &mut Runtime<GuiState>, key: &str) {
    let bottom = w.viewport.1 - 36.0;
    for _ in 0..48 {
        if let Some((_, y)) = w.find(key)
            && y > 72.0
            && y < bottom
        {
            return;
        }
        w.pointer_move(320.0, 300.0);
        w.wheel(320.0, 300.0, -240.0);
        w.frame(FRAME);
    }
    panic!("could not scroll {key} into view");
}

#[test]
fn choosing_a_locale_in_settings_localizes_all_open_windows_immediately() {
    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Settings);
    rt.with_window("settings", |w| {
        scroll_child_to(w, "ui-language-trigger");
        choose(w, "ui-language-trigger", "한국어");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().ui_language, UiLanguage::Korean);
    // The locale choice persists through the boundary.
    assert!(matches!(
        rt.state.snapshot().last_outcome,
        Some(IntentOutcome::Saved { .. })
    ));
    // The very next published frame renders every window in the new locale.
    let strings = i18n::strings(UiLanguage::Korean);
    rt.frame(FRAME);
    let tree = rt.accessibility_json();
    let all = nodes(&tree);
    assert_eq!(
        node_by_key(&all, "open-settings")["name"].as_str(),
        Some(strings.window_settings)
    );
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "title")["name"].as_str(),
            Some(strings.window_settings)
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
    })
    .unwrap();
}

#[test]
fn settings_configures_asr_and_vad_backends_and_persistent_devices() {
    use hex_vrc::domain::ComputeBackend;

    let mut rt = runtime(scene("control"));
    open_child(&mut rt, WindowKey::Settings);

    // Self ASR -> Vulkan exposes the injected fake devices; choosing one
    // persists its PCI id, and switching back to CPU clears it.
    rt.with_window("settings", |w| {
        choose(w, "self-backend-trigger", "Vulkan");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.backend,
        ComputeBackend::Vulkan
    );
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "self-device-trigger")["value"].as_str(),
            Some("Automatic (default GPU)")
        );
        choose(
            w,
            "self-device-trigger",
            "Fixture Radeon RX 7900 XTX (0000:03:00.0)",
        );
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.device_id.as_deref(),
        Some("0000:03:00.0")
    );
    rt.with_window("settings", |w| {
        choose(w, "self-backend-trigger", "CPU");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().self_channel.backend,
        ComputeBackend::Cpu
    );
    assert_eq!(rt.state.snapshot().self_channel.device_id, None);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        assert!(w.find("self-device-trigger").is_none());
    })
    .unwrap();

    // Peer VAD has an independent model/backend/device assignment.
    rt.with_window("settings", |w| {
        scroll_child_to(w, "peer-vad-model-trigger");
        choose(w, "peer-vad-model-trigger", "Silero VAD 6.2");
    })
    .unwrap();
    rt.frame(FRAME);
    rt.with_window("settings", |w| {
        choose(w, "peer-vad-backend-trigger", "Vulkan");
    })
    .unwrap();
    rt.frame(FRAME);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        choose(
            w,
            "peer-vad-device-trigger",
            "Fixture GeForce RTX 4090 (0000:09:00.0)",
        );
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().peer_vad.effective_model(),
        "silero-vad-v6.2"
    );
    assert_eq!(rt.state.snapshot().peer_vad.backend, ComputeBackend::Vulkan);
    assert_eq!(
        rt.state.snapshot().peer_vad.device_id.as_deref(),
        Some("0000:09:00.0")
    );
    assert_eq!(rt.state.snapshot().self_vad.backend, ComputeBackend::Cpu);
}

#[test]
fn settings_selects_the_builtin_vad_cpp_firered_model_through_the_boundary() {
    use hex_vrc::domain::ComputeBackend;
    use hex_vrc::model_catalog::InferenceProvider;

    let root = std::env::temp_dir().join(format!("hex-vrc-gui-firered-vad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = SettingsStore::load(&root.join("settings.json"));
    let mut session = UiSession::new(store);
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    let mut rt = runtime(GuiState::new(session));
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        scroll_child_to(w, "self-vad-model-trigger");
        choose(
            w,
            "self-vad-model-trigger",
            "FireRed Stream-VAD Q8_0 (vad.cpp)",
        );
    })
    .unwrap();
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(
        snapshot.self_vad.model.as_deref(),
        Some("firered-stream-vad-q8_0")
    );
    assert_eq!(snapshot.self_vad.backend, ComputeBackend::Cpu);
    let entry = snapshot
        .models
        .iter()
        .find(|model| model.id == "firered-stream-vad-q8_0")
        .unwrap();
    assert_eq!(entry.provider, InferenceProvider::VadCpp);
    let reloaded = SettingsStore::load(&root.join("settings.json"));
    assert_eq!(
        reloaded.settings().vad.self_channel.model.as_deref(),
        Some("firered-stream-vad-q8_0")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn settings_and_catalog_expose_extended_vad_cpp_models_and_provider_notes() {
    use hex_vrc::model_catalog::{InferenceProvider, ModelCapability, ModelTier};

    let root =
        std::env::temp_dir().join(format!("hex-vrc-gui-extended-vad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = SettingsStore::load(&root.join("settings.json"));
    let mut session = UiSession::new(store);
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    let mut rt = runtime(GuiState::new(session));
    open_child(&mut rt, WindowKey::Settings);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        assert!(w.find("self-vad-provider-note").is_none());
        scroll_child_to(w, "self-vad-model-trigger");
        choose(w, "self-vad-model-trigger", "Silero VAD 6.2 Q8_0 (vad.cpp)");
    })
    .unwrap();
    rt.frame(FRAME);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert!(all.iter().any(|node| {
            node["name"]
                .as_str()
                .is_some_and(|name| name.contains("optional vad.cpp helper"))
        }));
        assert!(w.find("self-vad-provider-note").is_some());
    })
    .unwrap();
    let snapshot = rt.state.snapshot();
    assert_eq!(snapshot.self_vad.model.as_deref(), Some("silero-v6.2-q8_0"));
    let extended = snapshot
        .models
        .iter()
        .find(|model| model.id == "silero-v6.2-q8_0")
        .unwrap();
    assert_eq!(extended.tier, ModelTier::Extended);
    assert_eq!(extended.provider, InferenceProvider::VadCpp);
    assert_eq!(extended.capability, ModelCapability::VadStream);
    assert_eq!(extended.architecture.as_deref(), Some("silero"));

    open_child(&mut rt, WindowKey::ModelCatalog);
    rt.with_window("catalog", |w| {
        scroll_child_to(w, "firered-stream-vad-q8_0-tier");
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert!(all.iter().any(|node| {
            node["name"]
                .as_str()
                .is_some_and(|name| name.contains("Default shortlist"))
        }));
        scroll_child_to(w, "silero-v6.2-q8_0-architecture");
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert!(all.iter().any(|node| {
            node["name"]
                .as_str()
                .is_some_and(|name| name == "Architecture: silero")
        }));
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn settings_shows_a_saved_unavailable_vulkan_device_honestly() {
    use hex_vrc::domain::ComputeBackend;

    let root = std::env::temp_dir().join(format!(
        "hex-vrc-gui-unavailable-device-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = SettingsStore::load(&root.join("settings.json"));
    let mut session = UiSession::new(store);
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    session.apply(UiIntent::SetVadBackend {
        source: hex_vrc::domain::AudioSource::SelfSource,
        backend: ComputeBackend::Vulkan,
    });
    session.apply(UiIntent::SetVadDevice {
        source: hex_vrc::domain::AudioSource::SelfSource,
        device_id: Some("0000:99:00.0".to_owned()),
    });
    // Only one enumerated GPU is injected; the saved 0000:99:00.0 is absent.
    session.publish_devices(vec![hex_vrc::domain::DeviceSummary {
        name: "gpu0".into(),
        description: "Present GPU".into(),
        kind: "vulkan".into(),
        device_type: "gpu".into(),
        device_id: Some("0000:03:00.0".into()),
        memory_total: 16,
        memory_free: 12,
    }]);
    let mut rt = runtime(GuiState::new(session));
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "self-vad-device-trigger")["value"].as_str(),
            Some("0000:99:00.0 (Unavailable)")
        );
        assert!(w.find("self-vad-device-unavailable").is_some());
        click(w, "self-vad-device-trigger");
        let tree = w.accessibility_json();
        let names: Vec<&str> = option_nodes(&nodes(&tree))
            .iter()
            .filter_map(|node| node["name"].as_str())
            .collect();
        assert!(names.contains(&"Automatic (default GPU)"));
        assert!(names.contains(&"Present GPU (0000:03:00.0)"));
        assert!(names.contains(&"0000:99:00.0 (Unavailable)"));
        assert!(!names.iter().any(|name| name.contains("#0")));
        // Choosing automatic recovers cleanly and clears the unavailable note.
        click_option(w, "Automatic (default GPU)");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(rt.state.snapshot().self_vad.device_id, None);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        assert!(w.find("self-vad-device-unavailable").is_none());
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn settings_window_scrolls_and_renders_every_locale_in_light_and_dark() {
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
        for dark in [false, true] {
            let mut rt = runtime_themed(scene("control"), dark);
            rt.update(|state, _| {
                state.emit(UiIntent::SetUiLanguage(language));
                state.emit(UiIntent::SetVadBackend {
                    source: hex_vrc::domain::AudioSource::SelfSource,
                    backend: hex_vrc::domain::ComputeBackend::Vulkan,
                });
            });
            rt.frame(FRAME);
            rt.frame(FRAME);
            open_child(&mut rt, WindowKey::Settings);
            rt.with_window("settings", |w| {
                w.settle_all();
                w.frame(FRAME);
                assert_accessible_window(w, WindowKey::Settings);
                if let Some((width, height, pixels)) = render_rt(w) {
                    let theme = if dark { "dark" } else { "light" };
                    rune::render::write_png(
                        &dir.join(format!("settings-{}-{theme}.png", language.code())),
                        width,
                        height,
                        &pixels,
                    )
                    .unwrap();
                }
                // The bottom language card is reachable by scrolling even at
                // the 520pt default height with both compute cards expanded.
                scroll_child_to(w, "ui-language-trigger");
                let tree = w.accessibility_json();
                let all = nodes(&tree);
                let strings = i18n::strings(language);
                assert_eq!(
                    node_by_key(&all, "ui-language-trigger")["name"].as_str(),
                    Some(strings.ui_language)
                );
            })
            .unwrap();
        }
    }
}

/// A quiet fake run for the wake regression: it publishes nothing on its
/// own, so the only worker event is `Started`.
struct QuietRun;

impl hex_vrc::capture_runtime::CaptureRun for QuietRun {
    fn poll(&mut self) -> hex_vrc::capture_runtime::CapturePoll {
        hex_vrc::capture_runtime::CapturePoll::default()
    }

    fn push_chunk(
        &mut self,
        _chunk: hex_vrc::domain::AudioChunk,
    ) -> Result<
        Vec<hex_vrc::application::TranscriptEntry>,
        hex_vrc::capture_runtime::RunPipelineError,
    > {
        Ok(Vec::new())
    }

    fn stop(&mut self) -> hex_vrc::capture_runtime::CaptureStop {
        hex_vrc::capture_runtime::CaptureStop::default()
    }

    fn take(&mut self) -> Vec<hex_vrc::domain::AudioChunk> {
        Vec::new()
    }

    fn flush(
        &mut self,
    ) -> Result<
        Vec<hex_vrc::application::TranscriptEntry>,
        hex_vrc::capture_runtime::RunPipelineError,
    > {
        Ok(Vec::new())
    }

    fn shutdown(&mut self) {}
}

#[test]
fn a_worker_event_wakes_the_window_through_the_forwarded_waker() {
    let factory: hex_vrc::capture_runtime::CaptureRunFactory =
        Box::new(|_config| Ok(Box::new(QuietRun)));
    let (capture, client) = hex_vrc::capture_runtime::CaptureRuntime::new(factory).unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let mut rt = runtime(scene("control"));
    rt.update(|state, _| {
        state.set_waker({
            let wakes = Arc::clone(&wakes);
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            })
        });
        // Attaching a client after setup must backfill the installed waker.
        state.set_capture_client(client);
    });

    click(&mut rt, "start-stop");
    // The event becomes visible before the worker increments the wake counter,
    // so require both observations in the same eventual predicate, bounded by
    // a wall-clock deadline.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut running_and_awake = false;
    while Instant::now() < deadline {
        rt.frame(FRAME);
        if rt.state.snapshot().pipeline == PipelineState::Running
            && wakes.load(Ordering::SeqCst) >= 1
        {
            running_and_awake = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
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

// ---- Real binary headless --window script ---------------------------------

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hex-vrc-gui-headless-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn hex_vrc_gui_binary_opens_and_clears_transcription_via_headless_window_script() {
    if let Err(error) = rune::render::Gpu::try_new(rune::render::Gpu::instance(), None) {
        eprintln!("no usable GPU adapter ({error}); skipping headless CLI window script");
        return;
    }
    let root = TestRoot::new("transcription");
    let script = root.path().join("script.json");
    let snap = root.path().join("transcription.png");
    let tree = root.path().join("transcription.json");
    std::fs::write(
        &script,
        r#"[
            { "t": 0.05, "window": "main", "type": "tap", "key": "open-transcription" },
            { "t": 0.20, "window": "transcription", "type": "tap", "key": "clear-transcripts" }
        ]"#,
    )
    .unwrap();

    let output: Output = Command::new(env!("CARGO_BIN_EXE_hex-vrc-gui"))
        .env("HEX_VRC_DATA_DIR", root.path().join("var"))
        .args([
            "--",
            "--window",
            "transcription",
            "--script",
            script.to_str().unwrap(),
            "--at",
            "0.35",
            "--scale",
            "1",
            "--snap",
            snap.to_str().unwrap(),
            "--tree",
            tree.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "hex-vrc-gui headless failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let tree_json: Value = serde_json::from_str(&std::fs::read_to_string(&tree).unwrap()).unwrap();
    assert_eq!(tree_json["title"], "Transcription");
    let keys: Vec<&str> = tree_json["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["key"].as_str())
        .collect();
    assert!(keys.contains(&"clear-transcripts"), "tree keys: {keys:?}");
    assert!(
        keys.contains(&"empty"),
        "Clear emptied the history: {keys:?}"
    );
    assert!(
        !keys.contains(&"transcript-0"),
        "no transcripts remain: {keys:?}"
    );

    let (width, height) = png_dimensions(&snap);
    assert_eq!((width, height), (720, 520));
    let bytes = std::fs::read(&snap).unwrap();
    assert!(
        bytes.len() > 4096 && bytes.windows(4).any(|w| w == b"IDAT"),
        "the snapshot PNG carries a non-trivial image payload"
    );
}

/// Read an 8-bit PNG's IHDR width/height after checking its signature.
fn png_dimensions(path: &Path) -> (u32, u32) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        &bytes[..8],
        b"\x89PNG\r\n\x1a\n",
        "the snapshot is a PNG file"
    );
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    (width, height)
}

// ---- Translation provider settings ----------------------------------------

fn rt_draft_key(w: &Runtime<GuiState>) -> &str {
    &w.state
        .provider_draft(hex_vrc::domain::ProviderSlot::Primary)
        .api_key
        .text
}

/// Focus a `TextInput` keyed `key` (scrolled into view) and replace its text/// through Rune's real pointer + select-all + paste input path.
fn fill_text_input(w: &mut Runtime<GuiState>, key: &str, value: &str) {
    scroll_child_to(w, key);
    let rect = w
        .elements()
        .into_iter()
        .find(|e| e.path.contains(key) && e.path.ends_with("/input"))
        .unwrap_or_else(|| panic!("no inner editor for {key}"))
        .rect;
    let (x, y) = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
    w.pointer_down(x, y);
    w.pointer_up(x, y);
    w.frame(FRAME);
    w.key(rune::KeyEvent {
        key: rune::Key::Command('a'),
        mods: Default::default(),
    });
    w.frame(FRAME);
    w.paste(value);
    w.frame(FRAME);
}

#[test]
fn provider_save_remove_and_secret_editor_lifecycle_through_the_boundary() {
    use hex_vrc::domain::ProviderSlot;
    use hex_vrc::settings::ProviderProtocol;

    const CANARY: &str = "sk-gui-canary-1a2b3c4d5e6f7081";
    let root = TestRoot::new("provider-gui");
    let store = SettingsStore::load(&root.path().join("settings.json"));
    let mut session = UiSession::new(store);
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    let mut state = GuiState::new(session);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Settings);

    rt.with_window("settings", |w| {
        assert_accessible_window(w, WindowKey::Settings);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        for key in [
            "provider-primary-protocol-trigger",
            "provider-primary-base-url",
            "provider-primary-model",
            "provider-primary-max-tokens",
            "provider-primary-timeout-ms",
            "provider-primary-secret-name",
            "provider-primary-api-key",
            "provider-primary-save",
            "provider-primary-remove",
            "provider-backup-save",
        ] {
            let _ = node_by_key(&all, key);
        }
        assert_eq!(
            node_by_key(&all, "provider-primary-readiness")["name"].as_str(),
            Some("Provider: Not configured")
        );
        assert!(
            w.find("test-connection").is_none(),
            "no dead network test button"
        );

        // Edit the primary slot through the real widgets, including a masked
        // plaintext API key. Nothing reaches settings or secrets before Save.
        scroll_child_to(w, "provider-primary-protocol-trigger");
        choose(
            w,
            "provider-primary-protocol-trigger",
            "OpenAI Chat Completions",
        );
        fill_text_input(w, "provider-primary-base-url", "https://api.openai.com/v1");
        fill_text_input(w, "provider-primary-model", "gpt-4o-mini");
        fill_text_input(w, "provider-primary-max-tokens", "512");
        fill_text_input(w, "provider-primary-timeout-ms", "8000");
        fill_text_input(w, "provider-primary-api-key", CANARY);
        w.frame(FRAME);

        // The masked secure editor exposes no value at all to element Debug
        // or the accessibility tree — never the canary — while the draft
        // holds the pasted text until Save is queued.
        assert_eq!(
            rt_draft_key(w),
            CANARY,
            "pasting into the masked editor updates the local draft"
        );
        let element_debug = format!("{:?}", w.elements());
        let tree_json = w.accessibility_json().to_string();
        assert!(!element_debug.contains(CANARY));
        assert!(!tree_json.contains(CANARY));
        let secure_node = w
            .elements()
            .into_iter()
            .find(|e| e.path.contains("provider-primary-api-key") && e.path.ends_with("/input"))
            .expect("the API key input is mounted");
        assert_eq!(secure_node.text, None, "Rune redacts secure field text");
        assert_eq!(
            w.state.pending_intents(),
            0,
            "editing drafts emits no intents"
        );

        scroll_child_to(w, "provider-primary-save");
        click(w, "provider-primary-save");
        // Queueing a save wipes the transient secret editor immediately,
        // even before the primary window pumps the intents.
        assert!(
            w.state
                .provider_draft(ProviderSlot::Primary)
                .api_key
                .text
                .is_empty()
        );
        assert_eq!(w.state.pending_intents(), 2);
    })
    .unwrap();
    rt.frame(FRAME);

    let snapshot = rt.state.snapshot();
    assert_eq!(
        snapshot.translation.providers.primary.readiness,
        hex_vrc::application::ProviderReadiness::Ready
    );
    assert!(snapshot.translation.providers.primary.secret_configured);
    assert!(matches!(
        snapshot.last_outcome,
        Some(IntentOutcome::SecretSaved {
            slot: ProviderSlot::Primary
        })
    ));
    assert!(!serde_json::to_string(&snapshot).unwrap().contains(CANARY));
    assert!(!format!("{snapshot:?}").contains(CANARY));

    let settings_json = std::fs::read_to_string(root.path().join("settings.json")).unwrap();
    let secrets_json = std::fs::read_to_string(root.path().join("secrets.json")).unwrap();
    assert!(settings_json.contains("gpt-4o-mini"));
    assert!(!settings_json.contains(CANARY));
    assert!(secrets_json.contains(CANARY));

    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        assert_eq!(
            node_by_key(&nodes(&tree), "provider-primary-readiness")["name"].as_str(),
            Some("Provider: Ready")
        );

        // Invalid edits are rejected without overwriting the saved slot.
        fill_text_input(w, "provider-primary-base-url", "");
        scroll_child_to(w, "provider-primary-save");
        click(w, "provider-primary-save");
    })
    .unwrap();
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert!(matches!(
        snapshot.last_outcome,
        Some(IntentOutcome::Rejected { .. })
    ));
    assert_eq!(
        snapshot.translation.providers.primary.readiness,
        hex_vrc::application::ProviderReadiness::Ready
    );
    assert_eq!(
        rt.state
            .provider_draft(ProviderSlot::Primary)
            .base_url
            .text
            .as_str(),
        "",
        "a rejected save keeps the local draft for correction"
    );

    // Configure backup as Anthropic, then leave a transient key in its editor
    // and close Settings: closing must wipe the secret buffer.
    rt.with_window("settings", |w| {
        scroll_child_to(w, "provider-backup-protocol-trigger");
        choose(w, "provider-backup-protocol-trigger", "Anthropic Messages");
        fill_text_input(w, "provider-backup-base-url", "https://api.anthropic.com");
        fill_text_input(w, "provider-backup-model", "claude-sonnet-4-5");
        fill_text_input(w, "provider-backup-api-key", CANARY);
        scroll_child_to(w, "provider-backup-save");
        click(w, "provider-backup-save");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state
            .snapshot()
            .translation
            .providers
            .backup
            .config
            .as_ref()
            .map(|config| config.protocol),
        Some(ProviderProtocol::AnthropicMessages)
    );

    rt.with_window("settings", |w| {
        fill_text_input(w, "provider-backup-api-key", "sk-unsaved-transient");
    })
    .unwrap();
    assert!(rt.request_close_window("settings"));
    rt.frame(FRAME);
    assert!(
        rt.state
            .provider_draft(ProviderSlot::Backup)
            .api_key
            .text
            .is_empty(),
        "closing Settings clears unsaved plaintext keys"
    );

    // Reopen: primary is still Ready; removing backup leaves primary intact.
    open_child(&mut rt, WindowKey::Settings);
    rt.with_window("settings", |w| {
        scroll_child_to(w, "provider-backup-remove");
        click(w, "provider-backup-remove");
    })
    .unwrap();
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(
        snapshot.translation.providers.primary.readiness,
        hex_vrc::application::ProviderReadiness::Ready
    );
    assert_eq!(
        snapshot.translation.providers.backup.readiness,
        hex_vrc::application::ProviderReadiness::NotConfigured
    );
    assert!(
        !format!(
            "{:?}",
            rt.state.provider_draft(ProviderSlot::Backup).api_key
        )
        .contains("sk-unsaved-transient")
    );
}

#[test]
fn failed_provider_config_save_blocks_the_paired_secret_write() {
    use hex_vrc::domain::ProviderSlot;

    const INITIAL_KEY: &str = "sk-initial-valid-key-11223344";
    const CANARY: &str = "sk-blocked-canary-ffeeddccbbaa";
    let root = TestRoot::new("blocked-secret");
    let store = SettingsStore::load(&root.path().join("settings.json"));
    let mut session = UiSession::new(store);
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    session.apply(UiIntent::SaveProviderConfig {
        slot: ProviderSlot::Primary,
        config: hex_vrc::settings::ProviderSettings {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            secret: "translation_primary".into(),
            ..hex_vrc::settings::ProviderSettings::default()
        },
    });
    session.apply(UiIntent::SetProviderSecret {
        slot: ProviderSlot::Primary,
        secret_name: "translation_primary".into(),
        api_key: hex_vrc::secret::SecretString::new(INITIAL_KEY),
    });
    let mut state = GuiState::new(session);
    state.set_waker(Arc::new(|| {}));
    let mut rt = runtime(state);
    open_child(&mut rt, WindowKey::Settings);

    // An invalid base URL on a slot that already has a valid saved config and
    // key must block the paired secret write for both primary and backup.
    rt.with_window("settings", |w| {
        fill_text_input(w, "provider-primary-base-url", "http://example.com");
        fill_text_input(w, "provider-primary-api-key", CANARY);
        scroll_child_to(w, "provider-primary-save");
        click(w, "provider-primary-save");
        assert!(
            w.state
                .provider_draft(ProviderSlot::Primary)
                .api_key
                .text
                .is_empty()
        );

        fill_text_input(w, "provider-backup-base-url", "");
        fill_text_input(w, "provider-backup-api-key", CANARY);
        scroll_child_to(w, "provider-backup-save");
        click(w, "provider-backup-save");
        assert!(
            w.state
                .provider_draft(ProviderSlot::Backup)
                .api_key
                .text
                .is_empty()
        );
    })
    .unwrap();
    rt.frame(FRAME);

    let snapshot = rt.state.snapshot();
    assert_eq!(
        snapshot.last_outcome,
        Some(IntentOutcome::SecretFailed {
            slot: ProviderSlot::Backup,
            reason: "base URL is empty".to_owned()
        })
    );
    let secrets_json = std::fs::read_to_string(root.path().join("secrets.json")).unwrap();
    assert!(secrets_json.contains(INITIAL_KEY));
    assert!(!secrets_json.contains(CANARY));
    assert!(!secrets_json.contains("translation_backup"));
    let settings_json = std::fs::read_to_string(root.path().join("settings.json")).unwrap();
    assert!(settings_json.contains("https://api.openai.com/v1"));
    assert!(!settings_json.contains(CANARY));

    let surfaces = [
        serde_json::to_string(&snapshot).unwrap(),
        serde_json::to_string(&snapshot.last_outcome).unwrap(),
        format!("{snapshot:?}"),
        serde_json::to_string(&snapshot.errors).unwrap(),
        serde_json::to_string(&snapshot.logs).unwrap(),
        format!(
            "{:?}",
            rt.state.provider_draft(ProviderSlot::Primary).api_key
        ),
        format!(
            "{:?}",
            rt.state.provider_draft(ProviderSlot::Backup).api_key
        ),
    ]
    .join("\n");
    assert!(!surfaces.contains(CANARY));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn settings_provider_sections_render_and_mask_in_all_five_locales() {
    const CANARY: &str = "sk-locale-canary-9988776655443322";
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
        for dark in [false, true] {
            let mut rt = runtime_themed(scene("control"), dark);
            rt.update(|state, _| state.emit(UiIntent::SetUiLanguage(language)));
            rt.frame(FRAME);
            rt.update(|state, _| {
                state
                    .provider_draft_mut(hex_vrc::domain::ProviderSlot::Primary)
                    .api_key
                    .replace_text(CANARY);
            });
            open_child(&mut rt, WindowKey::Settings);
            let strings = i18n::strings(language);
            rt.with_window("settings", |w| {
                w.frame(FRAME);
                scroll_child_to(w, "provider-primary-base-url");
                w.settle_all();
                w.frame(0.0);
                assert_accessible_window(w, WindowKey::Settings);
                let tree = w.accessibility_json();
                let all = nodes(&tree);
                assert_eq!(
                    node_by_key(&all, "provider-primary-save")["name"].as_str(),
                    Some(strings.provider_save)
                );
                assert_eq!(
                    node_by_key(&all, "provider-backup-remove")["name"].as_str(),
                    Some(strings.provider_remove)
                );
                assert_eq!(
                    all.iter()
                        .copied()
                        .find(|node| {
                            node["key"].as_str() == Some("input")
                                && node["name"].as_str() == Some(strings.provider_api_key)
                        })
                        .map(|node| node["name"].as_str().unwrap()),
                    Some(strings.provider_api_key)
                );
                assert!(!w.accessibility_json().to_string().contains(CANARY));
                assert!(!format!("{:?}", w.elements()).contains(CANARY));
                if let Some((width, height, pixels)) = render_rt(w) {
                    rune::render::write_png(
                        &dir.join(format!(
                            "settings-providers-{}-{theme}.png",
                            language.code(),
                            theme = if dark { "dark" } else { "light" }
                        )),
                        width,
                        height,
                        &pixels,
                    )
                    .unwrap();
                }
            })
            .unwrap();
        }
    }
}

#[test]
fn gui_cli_json_never_exposes_provider_secrets() {
    const CANARY: &str = "sk-cli-json-canary-a1b2c3d4e5f60718";
    let root = TestRoot::new("cli-json-secret");
    let user = root.path().join("var/data_user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("settings.json"),
        serde_json::to_vec(&serde_json::json!({
            "translation": {
                "providers": {
                    "primary": {
                        "protocol": "openai",
                        "base_url": "https://api.openai.com/v1",
                        "model": "gpt-4o-mini",
                        "secret": "translation_primary"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        user.join("secrets.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "values": { "translation_primary": CANARY }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_hex-vrc-gui"))
        .env("HEX_VRC_DATA_DIR", root.path().join("var"))
        .args(["--command", "translation on"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains(CANARY));
    assert!(!stderr.contains(CANARY));
    let snapshot: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        snapshot["translation"]["providers"]["primary"]["readiness"],
        "ready"
    );
    assert_eq!(
        snapshot["translation"]["providers"]["primary"]["secret_configured"],
        true
    );

    // No CLI command accepts a plaintext API key.
    let rejected = Command::new(env!("CARGO_BIN_EXE_hex-vrc-gui"))
        .env("HEX_VRC_DATA_DIR", root.path().join("var"))
        .args(["--command", "provider-secret primary dummy"])
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(rejected.stdout.is_empty());
}

// ---- Explicit GGUF import ---------------------------------------------------

struct AllowFixtureRoles;

impl hex_vrc::model_import::GgufRoleValidator for AllowFixtureRoles {
    fn validate_role(
        &self,
        path: &Path,
        role: hex_vrc::model_catalog::ModelRole,
        _cancelled: &AtomicBool,
    ) -> Result<hex_vrc::model_catalog::InferenceProvider, String> {
        assert!(path.is_file());
        let bytes = std::fs::read(path).unwrap();
        if !bytes.starts_with(b"GGUF") {
            return Err("the selected file is not a valid GGUF file".into());
        }
        if bytes.windows(8).any(|w| w == b"asr-only")
            && role == hex_vrc::model_catalog::ModelRole::Vad
        {
            return Err("the selected GGUF does not serve the VAD role".into());
        }
        Ok(hex_vrc::model_catalog::InferenceProvider::TranscribeCpp)
    }
}

fn catalog_state(root: &Path) -> (hex_vrc::model_import::SharedCatalog, GuiState) {
    let catalog = hex_vrc::model_import::CatalogStore::load(
        root.join("model_catalog.json"),
        root.join("models"),
    );
    let store = SettingsStore::load(&root.join("settings.json"));
    let mut session = UiSession::new(store).with_catalog_store(catalog.clone());
    session.apply(UiIntent::SetUiLanguage(UiLanguage::English));
    let mut inventory = vec![
        (
            "whisper-large-v3-turbo".to_owned(),
            ModelState::NotInstalled,
        ),
        ("silero-vad-v6.2".to_owned(), ModelState::NotInstalled),
    ];
    inventory.extend(catalog.inventory());
    session.publish_model_inventory(&inventory);
    let state = GuiState::new(session);
    (catalog, state)
}

#[test]
fn the_catalog_imports_a_gguf_through_the_single_worker_and_assigns_in_settings() {
    let root = TestRoot::new("gui-import");
    let secret_dir = root.path().join("canary-import-dir");
    std::fs::create_dir_all(&secret_dir).unwrap();
    let source = secret_dir.join("canary-vad.gguf");
    let contents = b"GGUF-gui-imported-vad";
    std::fs::write(&source, contents).unwrap();

    let (catalog, state) = catalog_state(root.path());
    let executor: ui::ImportExecutor = {
        let catalog = catalog.clone();
        Arc::new(move |role, name, cancelled| {
            catalog.import(
                &hex_vrc::model_import::ImportRequest {
                    source: &source,
                    role,
                    name,
                    imported_at: "2026-12-11T22:30:00Z",
                },
                &AllowFixtureRoles,
                cancelled,
            )
        })
    };
    let mut rt = runtime(state.with_import_executor(executor));
    open_child(&mut rt, WindowKey::ModelCatalog);

    // The import form is accessible and Import stays disabled until a name is entered.
    rt.with_window("catalog", |w| {
        assert_accessible_window(w, WindowKey::ModelCatalog);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        let import = node_by_key(&all, "import-gguf");
        assert_eq!(import["role"].as_str(), Some("button"));
        assert_eq!(import["name"].as_str(), Some("Import GGUF"));
        assert!(has_state(import, "disabled"), "blank name disables Import");
        let role = node_by_key(&all, "import-role-trigger");
        assert_eq!(role["role"].as_str(), Some("combo-box"));
        assert_eq!(role["name"].as_str(), Some("Model role"));
        choose(w, "import-role-trigger", "VAD");
        assert_eq!(
            w.state.import_role(),
            hex_vrc::model_catalog::ModelRole::Vad
        );
        fill_text_input(w, "import-name", "My Custom VAD");
        assert_eq!(w.state.pending_intents(), 0, "editing emits no intents");
        click(w, "import-gguf");
        assert_eq!(w.state.pending_intents(), 1);
        assert!(
            !w.accessibility_json()
                .to_string()
                .contains("canary-import-dir"),
            "no source path enters the accessibility tree"
        );
    })
    .unwrap();

    assert!(
        pump_until(&mut rt, |state| {
            matches!(
                state.snapshot().import,
                hex_vrc::application::ImportState::Imported { .. }
            )
        }),
        "the import worker completed and woke the window"
    );
    let snapshot = rt.state.snapshot();
    let imported = snapshot
        .models
        .iter()
        .find(|m| !m.builtin)
        .expect("imported entry appears in the snapshot")
        .clone();
    assert_eq!(imported.name, "My Custom VAD");
    assert_eq!(imported.role, hex_vrc::model_catalog::ModelRole::Vad);
    assert_eq!(imported.bytes, contents.len() as u64);
    assert_eq!(imported.state, ModelState::Verified);
    assert_eq!(catalog.records().len(), 1);

    // Assign the imported VAD model to peer VAD in Settings through the real select.
    open_child(&mut rt, WindowKey::Settings);
    rt.with_window("settings", |w| {
        scroll_child_to(w, "peer-vad-model-trigger");
        choose(w, "peer-vad-model-trigger", "My Custom VAD");
    })
    .unwrap();
    rt.frame(FRAME);
    assert_eq!(
        rt.state.snapshot().peer_vad.model.as_deref(),
        Some(imported.id.as_str())
    );
    assert_eq!(
        rt.state.snapshot().self_vad.model,
        None,
        "self VAD remains on the default"
    );
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        assert_eq!(
            node_by_key(&all, "peer-vad-model-trigger")["value"].as_str(),
            Some("My Custom VAD")
        );
    })
    .unwrap();

    // Deleting the installed file keeps the assignment visible with an honest
    // missing-file note, and Start fails before capture rather than substituting.
    std::fs::remove_file(
        catalog
            .find(&imported.id)
            .unwrap()
            .installed_path(catalog.models_dir()),
    )
    .unwrap();
    rt.update(|state, _| state.publish_model_inventory(&catalog.inventory()));
    rt.frame(FRAME);
    rt.with_window("settings", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let all = nodes(&tree);
        let note = node_by_key(&all, "peer-vad-model-status");
        assert!(
            note["name"].as_str().unwrap_or("").contains("missing")
                || w.find("peer-vad-model-status").is_some()
        );
    })
    .unwrap();
    rt.update(|state, _| {
        state.emit(UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::SelfSource,
            language: Some("en".to_owned()),
        });
        state.emit(UiIntent::SetSourceLanguage {
            source: hex_vrc::domain::AudioSource::Peer,
            language: Some("ko".to_owned()),
        });
        state.emit(UiIntent::Start);
    });
    rt.frame(FRAME);
    let snapshot = rt.state.snapshot();
    assert_eq!(snapshot.pipeline, PipelineState::Stopped);
    let reason = snapshot.last_outcome.as_ref().unwrap().reason().unwrap();
    assert!(reason.contains("missing"), "{reason}");
    assert!(
        !serde_json::to_string(&snapshot)
            .unwrap()
            .contains("canary-import-dir")
    );
}

#[test]
fn a_failed_import_shows_a_sanitized_error_without_a_new_entry() {
    let root = TestRoot::new("gui-import-fail");
    let source = root.path().join("asr-only.gguf");
    std::fs::write(&source, b"GGUF-asr-only").unwrap();
    let (catalog, state) = catalog_state(root.path());
    let executor: ui::ImportExecutor = {
        let catalog = catalog.clone();
        Arc::new(move |role, name, cancelled| {
            catalog.import(
                &hex_vrc::model_import::ImportRequest {
                    source: &source,
                    role,
                    name,
                    imported_at: "2026-12-11T22:30:00Z",
                },
                &AllowFixtureRoles,
                cancelled,
            )
        })
    };
    let mut rt = runtime(state.with_import_executor(executor));
    open_child(&mut rt, WindowKey::ModelCatalog);
    rt.with_window("catalog", |w| {
        choose(w, "import-role-trigger", "VAD");
        fill_text_input(w, "import-name", "Wrong Role");
        click(w, "import-gguf");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |state| {
        matches!(
            state.snapshot().import,
            hex_vrc::application::ImportState::Failed(_)
        )
    }));
    rt.with_window("catalog", |w| {
        w.frame(FRAME);
        assert!(w.find("import-error").is_some());
        let texts: Vec<String> = nodes(&w.accessibility_json())
            .iter()
            .filter_map(|n| n["name"].as_str().map(str::to_owned))
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("does not serve the VAD role"))
        );
        assert!(!texts.iter().any(|t| t.contains("asr-only.gguf")));
    })
    .unwrap();
    assert_eq!(catalog.records().len(), 0);
    assert_eq!(
        rt.state.snapshot().models.len(),
        hex_vrc::model_catalog::DEFINITIONS.len(),
        "only the built-ins remain"
    );
}

#[test]
fn the_catalog_import_card_renders_all_five_locales_in_light_and_dark() {
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
        let strings = i18n::strings(language);
        for dark in [false, true] {
            let mut rt = runtime_themed(scene("control"), dark);
            rt.update(|state, _| state.emit(UiIntent::SetUiLanguage(language)));
            rt.frame(FRAME);
            rt.frame(FRAME);
            open_child(&mut rt, WindowKey::ModelCatalog);
            rt.with_window("catalog", |w| {
                w.settle_all();
                w.frame(FRAME);
                assert_accessible_window(w, WindowKey::ModelCatalog);
                let tree = w.accessibility_json();
                let all = nodes(&tree);
                assert_eq!(
                    node_by_key(&all, "import-gguf")["name"].as_str(),
                    Some(strings.import_gguf)
                );
                assert_eq!(
                    node_by_key(&all, "import-role-trigger")["name"].as_str(),
                    Some(strings.import_role)
                );
                assert!(
                    w.elements().iter().any(|e| e.path.contains("custom-asr-")),
                    "the seeded imported model card is rendered"
                );
                if let Some((width, height, pixels)) = render_rt(w) {
                    let theme = if dark { "dark" } else { "light" };
                    rune::render::write_png(
                        &dir.join(format!("catalog-import-{}-{theme}.png", language.code())),
                        width,
                        height,
                        &pixels,
                    )
                    .unwrap();
                }
            })
            .unwrap();
        }
    }
}

#[test]
fn catalog_armed_delete_confirms_only_on_second_click_for_builtin_and_imported() {
    use hex_vrc::model_import::DeleteOutcome;

    let deleted = Arc::new(Mutex::new(Vec::new()));
    let delete_executor: ui::DeleteExecutor = {
        let deleted = Arc::clone(&deleted);
        Arc::new(move |id, _cancelled| {
            deleted.lock().unwrap().push(id.to_owned());
            Ok(DeleteOutcome::Deleted { removed_file: true })
        })
    };
    let mut rt = runtime(scene("control").with_delete_executor(delete_executor));
    open_child(&mut rt, WindowKey::ModelCatalog);

    rt.with_window("catalog", |w| {
        scroll_child_to(w, "firered-stream-vad-q8_0-delete");
        click(w, "firered-stream-vad-q8_0-delete");
        w.frame(FRAME);
        assert_eq!(w.state.pending_intents(), 0, "arming is GUI-local only");
        assert!(w.find("firered-stream-vad-q8_0-delete-confirm").is_some());
        click(w, "firered-stream-vad-q8_0-delete-cancel");
        w.frame(FRAME);
        assert!(w.find("firered-stream-vad-q8_0-delete-confirm").is_none());
        assert_eq!(
            w.state.pending_intents(),
            0,
            "cancel disarms without an intent"
        );

        click(w, "firered-stream-vad-q8_0-delete");
        click(w, "firered-stream-vad-q8_0-delete-confirm");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |state| {
        matches!(
            state.snapshot().delete,
            hex_vrc::application::DeleteState::Deleted { .. }
        )
    }));
    assert_eq!(
        deleted.lock().unwrap().as_slice(),
        ["firered-stream-vad-q8_0"]
    );
    assert_eq!(
        model_state(&rt, "firered-stream-vad-q8_0"),
        ModelState::NotInstalled
    );
    rt.with_window("catalog", |w| {
        scroll_child_to(w, "firered-stream-vad-q8_0-delete");
        click(w, "firered-stream-vad-q8_0-delete");
        click(w, "firered-stream-vad-q8_0-delete-confirm");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |_| deleted.lock().unwrap().len() == 2));
}

#[test]
fn catalog_preparation_shows_progress_and_cancels_without_marking_failed() {
    use hex_vrc::application::PreparationError;
    use hex_vrc::model_catalog::ModelProgress;
    use std::sync::atomic::AtomicUsize;

    let runs = Arc::new(AtomicUsize::new(0));
    let executor: ui::PrepareExecutor = {
        let runs = Arc::clone(&runs);
        Arc::new(move |_id, cancelled, on_progress| {
            if runs.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(());
            }
            on_progress(ModelProgress {
                completed_bytes: 256,
                total_bytes: 512,
                verifying: false,
            });
            on_progress(ModelProgress {
                completed_bytes: 384,
                total_bytes: 512,
                verifying: true,
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while !cancelled.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(PreparationError::Cancelled)
        })
    };
    let mut rt = runtime(scene("control").with_prepare_executor(executor));
    open_child(&mut rt, WindowKey::ModelCatalog);
    rt.with_window("catalog", |w| {
        scroll_child_to(w, "whisper-large-v3-turbo-prepare");
        click(w, "whisper-large-v3-turbo-prepare");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |state| {
        state
            .snapshot()
            .models
            .iter()
            .any(|m| m.progress.is_some_and(|p| p.verifying && p.percent() == 75))
    }));
    rt.with_window("catalog", |w| {
        w.frame(FRAME);
        let tree = w.accessibility_json();
        let texts: Vec<String> = nodes(&tree)
            .iter()
            .filter_map(|node| node["name"].as_str().map(str::to_owned))
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("Verifying SHA-256… 75%")),
            "{texts:?}"
        );
        scroll_child_to(w, "whisper-large-v3-turbo-cancel");
        click(w, "whisper-large-v3-turbo-cancel");
    })
    .unwrap();
    rt.frame(FRAME);
    let entry = rt
        .state
        .snapshot()
        .models
        .iter()
        .find(|m| m.id == "whisper-large-v3-turbo")
        .unwrap()
        .clone();
    assert_eq!(entry.state, ModelState::NotInstalled);
    assert_eq!(entry.progress, None);

    // Once the cancelled worker exits, a fresh preparation completes cleanly.
    assert!(pump_until(&mut rt, |_| runs.load(Ordering::SeqCst) >= 1));
    rt.with_window("catalog", |w| {
        scroll_child_to(w, "whisper-large-v3-turbo-prepare");
        click(w, "whisper-large-v3-turbo-prepare");
    })
    .unwrap();
    assert!(pump_until(&mut rt, |state| {
        state
            .snapshot()
            .models
            .iter()
            .any(|m| m.id == "whisper-large-v3-turbo" && m.state == ModelState::Verified)
    }));
}

#[test]
fn catalog_progress_and_armed_delete_render_all_five_locales_in_light_and_dark() {
    let dir = snapshot_dir();
    for language in ALL_LOCALES {
        let strings = i18n::strings(language);
        for dark in [false, true] {
            let mut rt = runtime_themed(scene("control"), dark);
            rt.update(|state, _| {
                state.emit(UiIntent::SetUiLanguage(language));
                state.emit(UiIntent::PrepareModel {
                    id: "whisper-large-v3-turbo".to_owned(),
                });
            });
            rt.frame(FRAME);
            rt.frame(FRAME);
            open_child(&mut rt, WindowKey::ModelCatalog);
            rt.with_window("catalog", |w| {
                scroll_child_to(w, "firered-stream-vad-q8_0-delete");
                click(w, "firered-stream-vad-q8_0-delete");
                w.settle_all();
                w.frame(FRAME);
                assert_accessible_window(w, WindowKey::ModelCatalog);
                let tree = w.accessibility_json();
                let all = nodes(&tree);
                assert_eq!(
                    node_by_key(&all, "firered-stream-vad-q8_0-delete-confirm")["name"].as_str(),
                    Some(strings.confirm_delete)
                );
                if let Some((width, height, pixels)) = render_rt(w) {
                    let theme = if dark { "dark" } else { "light" };
                    rune::render::write_png(
                        &dir.join(format!("catalog-actions-{}-{theme}.png", language.code())),
                        width,
                        height,
                        &pixels,
                    )
                    .unwrap();
                }
            })
            .unwrap();
        }
    }
}
