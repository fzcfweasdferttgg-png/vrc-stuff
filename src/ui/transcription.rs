//! The Transcription child window: the bounded self/peer transcript and
//! translation history with a Clear action.
//!
//! Manual self-text entry is a later increment and deliberately has no
//! placeholder here. As everywhere in the GUI, this view only renders the
//! immutable snapshot and emits typed intents.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::Kit;

use super::controls::{button, error_line, note, outcome_line};
use super::i18n::Strings;
use super::state::GuiState;
use crate::application::{TranscriptEntry, UiIntent, UiSnapshot};
use crate::domain::AudioSource;

/// Build the Transcription view: a Clear toolbar above the scrollable
/// transcript/translation history, newest at the bottom.
pub fn view(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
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
        .child(outcome_line(snapshot, kit))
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
