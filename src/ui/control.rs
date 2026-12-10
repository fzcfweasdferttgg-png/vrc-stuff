//! The compact primary Control window: Start/Stop and lifecycle state,
//! self/peer channels and languages, translation and overlay switches,
//! buttons that open the four child windows, and errors.
//!
//! Everything here renders the immutable [`UiSnapshot`] and emits typed
//! intents or asks Rune to open/focus a shared child window; no rule,
//! setting, or adapter is touched from this module.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row};
use rune_kit::Kit;

use super::controls::{
    self, BadgeTone, badge, button_tx, error_line, language_select, note, outcome_line, section,
    setting_row, start_stop_button, toggle_row,
};
use super::i18n::Strings;
use super::state::{GuiState, Menu, WindowKey};
use super::windows;
use crate::application::{PipelineState, UiIntent, UiSnapshot};
use crate::domain::AudioSource;

/// Build the Control view. `layer` collects the select overlays, which the
/// root mounts above the page.
pub fn view(state: &GuiState, strings: &Strings, kit: &Kit, layer: &mut Vec<El>) -> El {
    let snapshot = state.snapshot();
    let open_menu = state.open_menu(WindowKey::Control);
    // At the default size the compact panel fits directly; at a shrunk
    // minimum size the body scrolls so no control is ever clipped away.
    let body = col()
        .key("control")
        .gap(space::S2)
        .child(pipeline_card(strings, kit, snapshot.pipeline))
        .child(channel_card(snapshot, strings, kit, true, layer, open_menu))
        .child(channel_card(
            snapshot, strings, kit, false, layer, open_menu,
        ))
        .child(stages_card(snapshot, strings, kit))
        .child(windows_card(strings, kit))
        .child(errors_card(snapshot, strings, kit));
    col()
        .key("control-page")
        .gap(space::S2)
        .grow(1.0)
        .min_h(0.0)
        .child(
            col()
                .key("scroll")
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(body),
        )
        .child(outcome_line(snapshot, kit))
}

/// The state badge and the Start/Stop action. While the pipeline is active
/// (starting, running, or stopping) the button offers Stop; a failed or
/// stopped pipeline offers Start again.
fn pipeline_card(strings: &Strings, kit: &Kit, pipeline: PipelineState) -> El {
    let (state_text, tone) = match pipeline {
        PipelineState::Running => (strings.state_running, BadgeTone::Ok),
        PipelineState::Starting => (strings.state_starting, BadgeTone::Idle),
        PipelineState::Stopping => (strings.state_stopping, BadgeTone::Idle),
        PipelineState::Failed => (strings.state_failed, BadgeTone::Error),
        PipelineState::Stopped => (strings.state_stopped, BadgeTone::Idle),
    };
    row()
        .key("pipeline")
        .h(48.0)
        .px(space::S3)
        .center_y()
        .justify_between()
        .fill(kit.c.layer_01)
        .radius(kit.radius.lg)
        .border(1.0, kit.c.border_muted)
        .child(badge(kit, "state-badge", strings.state, state_text, tone))
        .child(start_stop_button(kit, strings, pipeline.is_active()))
}

/// One channel card: enable switch, source language, target language.
fn channel_card(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    is_self: bool,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
) -> El {
    let window = WindowKey::Control;
    let (key, title, channel, source, target, source_menu, target_menu) = if is_self {
        (
            "self-channel",
            strings.self_channel,
            &snapshot.self_channel,
            AudioSource::SelfSource,
            snapshot.translation.self_target.as_str(),
            Menu::SelfSource,
            Menu::SelfTarget,
        )
    } else {
        (
            "peer-channel",
            strings.peer_channel,
            &snapshot.peer_channel,
            AudioSource::Peer,
            snapshot.translation.peer_target.as_str(),
            Menu::PeerSource,
            Menu::PeerTarget,
        )
    };
    let enabled = channel.enabled;
    let source_language = channel.source_language.as_deref();
    section(
        kit,
        key,
        title,
        vec![
            toggle_row(
                kit,
                &format!("{key}-enabled"),
                strings.enabled,
                enabled,
                move |state: &mut GuiState| {
                    state.emit(if is_self {
                        UiIntent::SetSelfEnabled(!enabled)
                    } else {
                        UiIntent::SetPeerEnabled(!enabled)
                    });
                },
            ),
            setting_row(
                kit,
                &format!("{key}-source"),
                strings.source_language,
                language_select(
                    kit,
                    window,
                    &format!("{key}-source-language"),
                    strings.source_language,
                    source_menu,
                    strings,
                    source_language,
                    open_menu == Some(source_menu),
                    true,
                    layer,
                    move |state: &mut GuiState, code: Option<String>| {
                        state.emit(controls::source_language_intent(source, code));
                    },
                ),
            ),
            setting_row(
                kit,
                &format!("{key}-target"),
                strings.target_language,
                language_select(
                    kit,
                    window,
                    &format!("{key}-target-language"),
                    strings.target_language,
                    target_menu,
                    strings,
                    Some(target),
                    open_menu == Some(target_menu),
                    false,
                    layer,
                    move |state: &mut GuiState, code: Option<String>| {
                        if let Some(intent) = controls::target_language_intent(source, code) {
                            state.emit(intent);
                        }
                    },
                ),
            ),
        ],
        false,
    )
}

/// Translation and overlay switches. Both stay adjustable while running; the
/// application applies them at the next segment.
fn stages_card(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let translation = snapshot.translation.enabled;
    let overlay = snapshot.overlay_enabled;
    section(
        kit,
        "stages",
        strings.translation,
        vec![
            toggle_row(
                kit,
                "translation-enabled",
                strings.translation,
                translation,
                move |state: &mut GuiState| {
                    state.emit(UiIntent::SetTranslationEnabled(!translation));
                },
            ),
            toggle_row(
                kit,
                "overlay-enabled",
                strings.overlay,
                overlay,
                move |state: &mut GuiState| {
                    state.emit(UiIntent::SetOverlayEnabled(!overlay));
                },
            ),
        ],
        false,
    )
}

/// The four child-window open buttons in a compact 2x2 grid. Pressing a
/// button focuses an already-open child or opens a new shared native window.
fn windows_card(strings: &Strings, kit: &Kit) -> El {
    let mut grid = col().key("window-grid").gap(space::S2);
    for pair in WindowKey::CHILDREN.as_chunks::<2>().0 {
        let mut row = row()
            .key(format!("window-row-{}", pair[0].key()))
            .gap(space::S2);
        for window in pair {
            row = row.child(
                button_tx(
                    kit,
                    &format!("open-{}", window.key()),
                    strings.window(*window),
                    false,
                    move |state: &mut GuiState, tx: &mut rune::Tx| {
                        windows::open_or_focus(state, tx, *window);
                    },
                )
                .grow(1.0),
            );
        }
        grid = grid.child(row);
    }
    section(
        kit,
        "windows",
        strings.windows,
        vec![grid.px(space::S3).py(space::S2)],
        false,
    )
}

/// The bounded error list.
fn errors_card(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let mut list = col().key("list").gap(space::S1).padding(space::S2);
    if snapshot.errors.is_empty() {
        list = list.child(note(kit, "empty", strings.no_errors));
    }
    for (index, error) in snapshot.errors.iter().enumerate() {
        list = list.child(error_line(kit, &format!("error-{index}"), &error.message));
    }
    section(
        kit,
        "errors",
        strings.errors,
        vec![
            col()
                .key("scroll")
                .max_h(72.0)
                .scroll(ScrollSpec::default())
                .child(list),
        ],
        false,
    )
}
