//! The Model catalog window: the pinned catalog definitions with their role,
//! exact byte size, honest state, and the explicit Download-and-verify
//! action.
//!
//! Everything here renders the immutable [`UiSnapshot`] and emits typed
//! [`UiIntent`]s; the download itself runs on the composition root's worker,
//! and `Verified` is only ever shown after exact size + SHA-256 verification
//! — never from mere file existence.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row};
use rune_kit::Kit;

use super::controls::{BadgeTone, badge, button, note, outcome_line, section};
use super::i18n::Strings;
use super::state::GuiState;
use crate::application::{ModelEntry, ModelRole, ModelState, UiIntent, UiSnapshot};

/// Build the Model catalog view: one card per catalog definition.
pub fn view(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let mut body = col()
        .key("catalog")
        .gap(space::S3)
        .scroll(ScrollSpec::default())
        .child(note(kit, "catalog-note", strings.catalog_note));
    for entry in &snapshot.models {
        body = body.child(model_card(entry, strings, kit));
    }
    body.child(outcome_line(snapshot, kit))
}

/// One model card: role, exact byte size, state with the Prepare action, and
/// the sanitized failure reason when the last attempt failed.
fn model_card(entry: &ModelEntry, strings: &Strings, kit: &Kit) -> El {
    let (state_text, tone) = match &entry.state {
        ModelState::Unknown => (strings.model_state_unknown, BadgeTone::Idle),
        ModelState::NotInstalled => (strings.model_state_not_installed, BadgeTone::Idle),
        ModelState::Unverified => (strings.model_state_unverified, BadgeTone::Idle),
        ModelState::Preparing => (strings.model_state_preparing, BadgeTone::Idle),
        ModelState::Verified => (strings.model_state_verified, BadgeTone::Ok),
        ModelState::Failed(_) => (strings.model_state_failed, BadgeTone::Error),
    };
    let prepare_id = entry.id.clone();
    let mut rows = vec![
        detail_row(
            kit,
            &format!("{}-role", entry.id),
            &format!("{}: {}", strings.role, role_label(entry.role)),
        ),
        detail_row(
            kit,
            &format!("{}-size", entry.id),
            &format!(
                "{}: {} {}",
                strings.size,
                exact_bytes(entry.bytes),
                strings.bytes_unit
            ),
        ),
        row()
            .key(format!("{}-status", entry.id))
            .h(40.0)
            .px(space::S3)
            .center_y()
            .justify_between()
            .child(badge(
                kit,
                &format!("{}-state", entry.id),
                strings.state,
                state_text,
                tone,
            ))
            .child(button(
                kit,
                &format!("{}-prepare", entry.id),
                strings.prepare,
                false,
                move |state: &mut GuiState| {
                    // A duplicate or overlapping request is rejected by the
                    // boundary, so the button needs no disabled state of its
                    // own — the same contract as the probe button.
                    state.emit(UiIntent::PrepareModel {
                        id: prepare_id.clone(),
                    });
                },
            )),
    ];
    if let ModelState::Failed(reason) = &entry.state {
        rows.push(detail_row(kit, &format!("{}-failure", entry.id), reason));
    }
    section(
        kit,
        &format!("model-{}", entry.id),
        display_name(&entry.id),
        rows,
        false,
    )
}

/// The catalog's display name for a stable id; unknown future ids render
/// their id rather than nothing.
fn display_name(id: &str) -> &str {
    match id {
        "whisper-large-v3-turbo" => "Whisper large-v3-turbo",
        "silero-vad-v6.2" => "Silero VAD 6.2",
        _ => id,
    }
}

/// The pipeline role as the technical acronym used in every locale.
fn role_label(role: ModelRole) -> &'static str {
    match role {
        ModelRole::Asr => "ASR",
        ModelRole::Vad => "VAD",
    }
}

/// The exact pinned byte count with thousands separators — never a rounded
/// approximation, so the user can compare against the published artifact.
fn exact_bytes(bytes: u64) -> String {
    let digits = bytes.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// One read-only detail line inside a card.
fn detail_row(kit: &Kit, key: &str, value: &str) -> El {
    row()
        .key(key)
        .px(space::S3)
        .py(space::S1)
        .child(note(kit, "value", value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_counts_render_exactly_with_separators() {
        assert_eq!(exact_bytes(0), "0");
        assert_eq!(exact_bytes(999), "999");
        assert_eq!(exact_bytes(886_381_824), "886,381,824");
        assert_eq!(exact_bytes(2_288_960), "2,288,960");
    }
}
