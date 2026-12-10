//! The Transcription child window: a manual self-text composer plus the
//! bounded self/peer transcript and translation history with a Clear action.
//!
//! The composer draft is GUI-local visual state only. Pressing Submit (or
//! Enter) emits a typed `SubmitManualText` intent; `UiSession` validates
//! it, and the draft is cleared only when the boundary accepts it. As
//! everywhere in the GUI, this view only renders the immutable snapshot and
//! emits typed intents — no provider, capture, OSC, or overlay logic lives here.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::{Kit, TextArea};

use super::controls::{button, button_with_disabled, error_line, note, outcome_line};
use super::i18n::Strings;
use super::state::GuiState;
use crate::application::{MAX_MANUAL_TEXT_CHARS, TranscriptEntry, UiIntent, UiSnapshot};
use crate::domain::AudioSource;

/// Build the Transcription view: a Clear toolbar above the scrollable
/// transcript/translation history (newest at the bottom), with the manual
/// self-text composer pinned at the bottom.
pub fn view(state: &GuiState, strings: &Strings, kit: &Kit) -> El {
    let snapshot = state.snapshot();
    let toolbar = row()
        .key("transcription-toolbar")
        .h(32.0)
        .center_y()
        .justify_end()
        .child(button(
            kit,
            "clear-transcripts",
            strings.clear,
            false,
            |state: &mut GuiState| {
                state.emit(UiIntent::ClearTranscripts);
            },
        ));
    col()
        .key("transcription")
        .gap(space::S3)
        .child(toolbar)
        .child(
            col()
                .key("transcripts")
                .grow(1.0)
                .min_h(0.0)
                .padding(space::S2)
                .fill(kit.c.layer_01)
                .radius(kit.radius.lg)
                .border(1.0, kit.c.border_muted)
                .child(
                    col()
                        .key("scroll")
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec::default())
                        .child(transcript_list(snapshot, strings, kit)),
                ),
        )
        .child(composer(state, snapshot, strings, kit))
        .child(outcome_line(snapshot, kit))
}

/// The manual self-text composer: a labeled multiline `TextArea` with the
/// Submit action anchored at its bottom-end, plus an honest pending status or
/// the Unicode-scalar draft count.
fn composer(state: &GuiState, snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let draft_chars = state.manual_draft().text.chars().count();
    let submit = button_with_disabled(
        kit,
        "submit-manual-text",
        strings.submit_manual,
        true,
        !state.can_submit_manual(),
        |state: &mut GuiState| {
            state.submit_manual_draft();
        },
    );
    let editor = TextArea::new(state.manual_draft())
        .label(strings.manual_self_text)
        .placeholder(strings.manual_placeholder)
        .auto_grow(2, 4)
        .width(None)
        .trailing(submit)
        .on_edit(|state: &mut GuiState| state.manual_draft_mut())
        // Plain multiline TextArea: Enter submits; Shift+Enter inserts a
        // newline. Both paths stay guarded by `can_submit_manual`.
        .on_submit(|state: &mut GuiState, _tx: &mut rune::Tx| {
            state.submit_manual_draft();
        })
        .on_change(|state: &mut GuiState, tx: &mut rune::Tx| {
            // Draft and character count are GUI-local to this window.
            state.clamp_manual_draft();
            tx.local_only();
        })
        .build(kit)
        .key("manual-input");
    let status = if snapshot.manual_text.is_pending() {
        text(strings.manual_pending)
            .key("manual-status")
            .font(kit.ty.small_medium)
            .color(kit.c.text_muted)
    } else {
        text(format!("{draft_chars}/{MAX_MANUAL_TEXT_CHARS}"))
            .key("manual-count")
            .font(kit.ty.small)
            .color(kit.c.text_faint)
    };
    col()
        .key("manual-composer")
        .gap(space::S1)
        .child(
            row()
                .key("manual-header")
                .justify_between()
                .child(
                    text(strings.manual_self_text)
                        .key("manual-label")
                        .font(kit.ty.small_medium)
                        .color(kit.c.text_muted),
                )
                .child(status),
        )
        .child(editor)
}

fn transcript_list(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let mut list = col().key("list").gap(space::S2);
    if snapshot.transcripts.is_empty() {
        list = list.child(note(kit, "empty", strings.no_transcripts));
    }
    for (index, entry) in snapshot.transcripts.iter().enumerate() {
        list = list.child(transcript_row(kit, strings, index, entry));
    }
    list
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
