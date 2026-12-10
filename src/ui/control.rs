//! The Control window: self/peer channels, translation and overlay switches,
//! Start/Stop, the current state, transcripts, and errors.
//!
//! Everything here renders the immutable [`UiSnapshot`] and emits typed
//! intents; no rule, setting, or adapter is touched from this module.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::Kit;

use super::controls::{
    self, BadgeTone, badge, error_line, language_select, note, section, setting_row,
    start_stop_button, toggle_row,
};
use super::i18n::Strings;
use super::state::{GuiState, Menu};
use crate::application::{PipelineState, TranscriptEntry, UiIntent, UiSnapshot};
use crate::domain::AudioSource;

/// Build the Control view. `layer` collects the select overlays, which the
/// root mounts above the page.
pub fn view(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
) -> El {
    col()
        .key("control")
        .gap(space::S3)
        .child(pipeline_card(strings, kit, snapshot.pipeline))
        .child(
            row()
                .key("columns")
                .gap(space::S3)
                .grow(1.0)
                .min_h(0.0)
                .child(
                    col()
                        .key("channels")
                        .gap(space::S3)
                        .grow(1.0)
                        .min_h(0.0)
                        .child(channel_card(snapshot, strings, kit, true, layer, open_menu))
                        .child(channel_card(
                            snapshot, strings, kit, false, layer, open_menu,
                        ))
                        .child(stages_card(snapshot, strings, kit)),
                )
                .child(
                    col()
                        .key("output")
                        .gap(space::S3)
                        .grow(1.0)
                        .min_h(0.0)
                        .child(transcripts_card(snapshot, strings, kit))
                        .child(errors_card(snapshot, strings, kit)),
                ),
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

/// The bounded transcript list, newest at the bottom.
fn transcripts_card(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let mut list = col().key("list").gap(space::S2).padding(space::S2);
    if snapshot.transcripts.is_empty() {
        list = list.child(note(kit, "empty", strings.no_transcripts));
    }
    for (index, entry) in snapshot.transcripts.iter().enumerate() {
        list = list.child(transcript_row(kit, strings, index, entry));
    }
    section(
        kit,
        "transcripts",
        strings.transcripts,
        vec![
            col()
                .key("scroll")
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(list),
        ],
        true,
    )
}

/// One transcript: a source tag, the recognized text, and its translation or
/// translation error.
fn transcript_row(kit: &Kit, strings: &Strings, index: usize, entry: &TranscriptEntry) -> El {
    let (tag, color) = match entry.source {
        AudioSource::SelfSource => (strings.tag_self, kit.c.success.fg),
        AudioSource::Peer => (strings.tag_peer, kit.c.info.fg),
    };
    let mut body = col().key("body").gap(2.0).grow(1.0).min_h(0.0).child(
        text(&entry.text)
            .key("text")
            .font(kit.ty.ui)
            .color(kit.c.text_base),
    );
    if let Some(translation) = &entry.translation {
        body = body.child(
            text(translation)
                .key("translation")
                .font(kit.ty.small)
                .color(kit.c.text_muted),
        );
    }
    if let Some(error) = &entry.error {
        body = body.child(error_line(kit, "translation-error", error));
    }
    row()
        .key(format!("transcript-{index}"))
        .gap(space::S2)
        .child(
            text(tag)
                .key("source")
                .font(kit.ty.small_medium)
                .color(color)
                .a11y_hidden(),
        )
        .child(body)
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
                .max_h(120.0)
                .scroll(ScrollSpec::default())
                .child(list),
        ],
        false,
    )
}

/// The typed result of the last intent, when it carries a reason (a rejection
/// or a rollback). Successful intents need no chrome.
fn outcome_line(snapshot: &UiSnapshot, kit: &Kit) -> El {
    match &snapshot.last_outcome {
        Some(outcome) => match outcome.reason() {
            Some(reason) => error_line(kit, "outcome", reason),
            None => el_line(kit),
        },
        None => el_line(kit),
    }
}

/// An empty placeholder so the layout keeps a stable footer row.
fn el_line(kit: &Kit) -> El {
    text("")
        .key("outcome")
        .font(kit.ty.small)
        .color(kit.c.text_faint)
}
