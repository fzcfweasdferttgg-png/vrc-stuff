//! The native window shells: one header with the window's title and the
//! window's own body, with select overlays mounted above the page.
//!
//! Each window has its own retained view tree and accessibility tree in Rune.
//! There is no tab strip: every window renders only its own view.

use rune::tok::space;
use rune::{Cx, El, col, text};
use rune_kit::Kit;

use super::i18n::{self, Strings};
use super::state::{GuiState, WindowKey};
use super::{catalog, control, diagnostics, settings, transcription};

/// The primary Control window's view.
pub fn control_view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    window_view(state, cx, WindowKey::Control)
}

/// The Transcription child window's view.
pub fn transcription_view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    window_view(state, cx, WindowKey::Transcription)
}

/// The Settings child window's view.
pub fn settings_view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    window_view(state, cx, WindowKey::Settings)
}

/// The Model catalog child window's view.
pub fn catalog_view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    window_view(state, cx, WindowKey::ModelCatalog)
}

/// The Diagnostics child window's view.
pub fn diagnostics_view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    window_view(state, cx, WindowKey::Diagnostics)
}

/// View entry point that resolves the window from `Cx::window_key`
/// (defaulting to Control for a standalone headless `Runtime`). Handy for
/// `--window KEY` runs and single-window view tests.
pub fn view(state: &GuiState, cx: &mut Cx<GuiState>) -> El {
    let window = cx
        .window_key()
        .and_then(WindowKey::from_key)
        .unwrap_or(WindowKey::Control);
    window_view(state, cx, window)
}

fn window_view(state: &GuiState, cx: &mut Cx<GuiState>, window: WindowKey) -> El {
    let kit = rune_theme_opencode::kit(cx.system_dark());
    let strings = i18n::strings(state.snapshot().ui_language);
    let mut layer = Vec::new();
    let body = match window {
        WindowKey::Control => control::view(state, strings, kit, &mut layer),
        WindowKey::Transcription => transcription::view(state.snapshot(), strings, kit),
        WindowKey::Settings => settings::view(state, strings, kit, &mut layer),
        WindowKey::ModelCatalog => catalog::view(state.snapshot(), strings, kit),
        WindowKey::Diagnostics => diagnostics::view(state.snapshot(), strings, kit),
    };
    let base = col()
        .key(format!("window-{}", window.key()))
        .w_full()
        .h_full()
        .fill(kit.c.bg_base)
        .padding(space::S3)
        .gap(space::S2)
        .child(header(strings, window, kit))
        .child(body.grow(1.0).min_h(0.0));
    rune_kit::root(base, layer)
}

/// The window's localized title. Native window titles stay stable technical
/// names, while this header updates immediately on a locale change.
fn header(strings: &Strings, window: WindowKey, kit: &Kit) -> El {
    text(strings.window(window))
        .key("title")
        .h(28.0)
        .font(kit.ty.body_medium)
        .color(kit.c.text_base)
        .label(strings.window(window))
}
