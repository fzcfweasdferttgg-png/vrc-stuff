//! The Rune GUI shell for Hex VRC: the Control and Diagnostics verification
//! windows, the Model catalog, and the first Settings window (`docs/gui.md`).
//!
//! The boundary is structural: view modules render an immutable
//! [`UiSnapshot`](crate::application::UiSnapshot) and emit typed
//! [`UiIntent`](crate::application::UiIntent) values through
//! [`GuiState::emit`]; only the app `poll` pumps them into the application
//! session. The GUI owns no capture, model, provider, settings persistence,
//! logging, or overlay lifecycle.

mod catalog;
mod control;
mod controls;
mod diagnostics;
pub mod i18n;
mod settings;
mod state;
mod views;

use rune::{AppSpec, Tx, Waker};

use crate::application::UiIntent;
use crate::locale::UiLanguage;

pub use state::{GuiState, LogModeApplier, Menu, PrepareExecutor, ProbeExecutor, Tab};
pub use views::view;

/// App `poll`: pump queued intents through the application boundary and
/// republish the snapshot when anything changed.
pub fn poll(state: &mut GuiState, _clock: f64, _tx: &mut Tx) -> bool {
    state.pump()
}

/// App `setup`: keep the waker so the probe worker can wake a resting window.
pub fn setup(state: &mut GuiState, waker: Waker) {
    state.set_waker(waker);
}

/// One named starting state and the mutation that enters it.
pub type Scene = (&'static str, fn(&mut GuiState));

/// Named starting states for headless snapshots and scripts (`--scene`).
/// Each builds on the deterministic [`GuiState::fixture`]. The `running`
/// scene wires the synchronous fake capture client, so Start reaches
/// `Running` without a worker, model, or VRChat.
pub const SCENES: &[Scene] = &[
    ("control", |_| {}),
    ("catalog", |state| state.set_tab(Tab::ModelCatalog)),
    ("diagnostics", |state| state.set_tab(Tab::Diagnostics)),
    ("settings", |state| state.set_tab(Tab::Settings)),
    ("empty", |state| *state = GuiState::bare()),
    ("running", |state| {
        state.set_capture_client(crate::capture_runtime::fake_client(vec![
            crate::application::CaptureEvent::Started,
        ]));
        state.emit(UiIntent::Start);
        // One pump applies the intent and queues the fake start; the next
        // drains the published outcome.
        state.pump();
        state.pump();
    }),
    ("rejected", |state| {
        state.emit(UiIntent::Stop);
        state.pump();
    }),
];

/// The window as a Rune app spec. The composition root overrides `init` with
/// the real session (`App::init`); the fixture default keeps headless runs
/// and tests deterministic.
pub fn app_spec() -> AppSpec<GuiState> {
    AppSpec::<GuiState> {
        min_size: Some((640.0, 480.0)),
        scenes: SCENES,
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(setup),
        poll: Some(poll),
        ..AppSpec::new("Hex VRC", (760.0, 600.0), GuiState::fixture, view)
    }
}

/// Install the optional tray entry point: Open, Start/Stop, and Quit. The
/// callbacks only show the window or emit the same intents the window emits;
/// a tray that cannot start is not an error, the window works without it.
pub fn install_tray(
    handle: &rune::AppHandle<GuiState>,
    language: UiLanguage,
) -> Option<rune::Tray> {
    let strings = i18n::strings(language);
    let spec = rune::TraySpec::new("dev.hex-vrc.gui", "Hex VRC", tray_icon())
        .tooltip("Hex VRC")
        .menu(vec![
            rune::TrayItem::action("open", strings.open_window),
            rune::TrayItem::action("start", strings.start),
            rune::TrayItem::action("stop", strings.stop),
            rune::TrayItem::Separator,
            rune::TrayItem::action("quit", strings.quit),
        ]);
    let handle = handle.clone();
    rune::Tray::new(spec, move |event| match event {
        rune::TrayEvent::Activate { .. } => {
            handle.show();
            handle.focus();
        }
        rune::TrayEvent::Menu(id) => match id.as_str() {
            "open" => {
                handle.show();
                handle.focus();
            }
            "start" => handle.update(|state, _| state.emit(UiIntent::Start)),
            "stop" => handle.update(|state, _| state.emit(UiIntent::Stop)),
            "quit" => handle.quit(),
            _ => {}
        },
        _ => {}
    })
    .ok()
}

/// A generated 16×16 brand mark, so the tray needs no asset file.
fn tray_icon() -> rune::TrayIcon {
    const SIZE: u32 = 16;
    const RADIUS: i64 = 4;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (x, y) = (i64::from(x), i64::from(y));
            let corner_x = x.clamp(RADIUS, i64::from(SIZE) - 1 - RADIUS);
            let corner_y = y.clamp(RADIUS, i64::from(SIZE) - 1 - RADIUS);
            let dx = x - corner_x;
            let dy = y - corner_y;
            if dx * dx + dy * dy <= RADIUS * RADIUS {
                let offset = ((y as u32 * SIZE + x as u32) * 4) as usize;
                // OpenCode ember, the brand's hot colour.
                pixels[offset..offset + 4].copy_from_slice(&[0xF5, 0x6C, 0x2C, 0xFF]);
            }
        }
    }
    rune::TrayIcon::rgba(SIZE, SIZE, pixels)
}
