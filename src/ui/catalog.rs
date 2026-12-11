//! The Model catalog window: built-in and explicitly imported GGUF models
//! with their role, display name, exact byte size, honest state, and the
//! explicit Download/Verify and Import GGUF actions.
//!
//! Everything here renders the immutable [`UiSnapshot`] and emits typed
//! [`UiIntent`]s (or mutates GUI-local form drafts). The native file picker,
//! CPU role check, copy, and verification run in the composition root's single
//! model worker; `Verified` is only ever shown after exact size + SHA-256
//! verification — never from mere file existence.

use rune::tok::space;
use rune::{El, ScrollSpec, Tx, col, row};
use rune_kit::{Field, Kit, TextInput};

use super::controls::{
    BadgeTone, Choice, badge, button, button_with_disabled, choice_select, error_line,
    model_display_name, note, outcome_line, section,
};
use super::i18n::Strings;
use super::state::{GuiState, Menu, WindowKey};
use crate::application::{ImportState, ModelEntry, ModelRole, ModelState, UiIntent, UiSnapshot};

/// Build the Model catalog view: the explicit GGUF import card, then one card
/// per built-in or imported catalog entry.
pub fn view(state: &GuiState, strings: &Strings, kit: &Kit, layer: &mut Vec<El>) -> El {
    let snapshot = state.snapshot();
    let mut body = col()
        .key("catalog")
        .gap(space::S3)
        .scroll(ScrollSpec::default())
        .child(note(kit, "catalog-note", strings.catalog_note))
        .child(import_card(state, snapshot, strings, kit, layer));
    if let Some(warning) = &snapshot.catalog_warning {
        body = body.child(error_line(kit, "catalog-warning", warning));
    }
    for entry in &snapshot.models {
        body = body.child(model_card(entry, strings, kit));
    }
    body.child(outcome_line(snapshot, kit))
}

/// The explicit GGUF import form. Typing and role choice are GUI-local; only
/// clicking Import queues [`UiIntent::ImportGguf`] with no filesystem path.
fn import_card(
    state: &GuiState,
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let role = state.import_role();
    let role_choices = [
        Choice {
            label: "ASR".to_owned(),
            value: ModelRole::Asr,
        },
        Choice {
            label: "VAD".to_owned(),
            value: ModelRole::Vad,
        },
    ];
    let role_current = match role {
        ModelRole::Asr => "ASR",
        ModelRole::Vad => "VAD",
    };
    let busy = snapshot.import_is_busy();
    let importing = matches!(snapshot.import, ImportState::Importing { .. });
    let empty_name = state.import_name().text.trim().is_empty();

    let mut rows = vec![
        row()
            .key("import-note-row")
            .px(space::S3)
            .py(space::S1)
            .child(note(kit, "import-note", strings.import_note).wrap()),
    ];
    rows.push(
        row()
            .key("import-controls")
            .px(space::S3)
            .py(space::S1)
            .gap(space::S2)
            .child(
                Field::new()
                    .label(strings.import_role)
                    .control(choice_select(
                        kit,
                        WindowKey::ModelCatalog,
                        "import-role",
                        strings.import_role,
                        Menu::ImportRole,
                        &role_choices,
                        Some(role_current),
                        strings.not_selected,
                        false,
                        state.open_menu(WindowKey::ModelCatalog) == Some(Menu::ImportRole),
                        layer,
                        |state: &mut GuiState, role: ModelRole| {
                            state.set_import_role(role);
                        },
                    ))
                    .build(kit)
                    .key("import-role-field"),
            ),
    );
    rows.push(
        row()
            .key("import-name-row")
            .px(space::S3)
            .py(space::S1)
            .child(
                Field::new()
                    .label(strings.import_name)
                    .control(
                        TextInput::new(state.import_name())
                            .label(strings.import_name)
                            .placeholder(strings.import_name_placeholder)
                            .width(None)
                            .on_edit(|state: &mut GuiState| state.import_name_mut())
                            .on_change(|_state: &mut GuiState, tx: &mut Tx| {
                                tx.local_only();
                            })
                            .build(kit)
                            .key("import-name"),
                    )
                    .build(kit)
                    .key("import-name-field"),
            ),
    );
    rows.push(
        row()
            .key("import-actions")
            .px(space::S3)
            .py(space::S1)
            .justify_end()
            .child(button_with_disabled(
                kit,
                "import-gguf",
                if importing {
                    strings.importing
                } else {
                    strings.import_gguf
                },
                true,
                empty_name || busy,
                |state: &mut GuiState| {
                    state.request_import();
                },
            )),
    );
    match &snapshot.import {
        ImportState::Idle => {}
        ImportState::Importing { .. } => {
            rows.push(status_row(kit, "import-status", strings.importing));
        }
        ImportState::Imported { id, already_exists } => {
            let message = if *already_exists {
                strings.import_already_exists
            } else {
                // Display name only; never echo a path or raw filename.
                snapshot
                    .models
                    .iter()
                    .find(|entry| &entry.id == id)
                    .map_or(strings.imported_origin, |entry| entry.name.as_str())
            };
            rows.push(status_row(kit, "import-status", message));
        }
        ImportState::Failed(reason) => {
            rows.push(
                row()
                    .key("import-error-row")
                    .px(space::S3)
                    .py(space::S1)
                    .child(error_line(kit, "import-error", reason)),
            );
        }
    }
    section(kit, "import-gguf-card", strings.import_section, rows, false)
}

/// One model card: name, role, exact byte size, honest state, and the explicit
/// Download/Verify action. Imported cards never offer a network download.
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
    let action_label = if entry.builtin && entry.state == ModelState::NotInstalled {
        strings.prepare
    } else {
        strings.verify
    };
    let title = if entry.builtin {
        model_display_name(&entry.id).to_owned()
    } else {
        entry.name.clone()
    };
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
    ];
    if !entry.builtin {
        rows.push(detail_row(
            kit,
            &format!("{}-origin", entry.id),
            strings.imported_origin,
        ));
    }
    rows.push(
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
                action_label,
                false,
                move |state: &mut GuiState| {
                    state.emit(UiIntent::PrepareModel {
                        id: prepare_id.clone(),
                    });
                },
            )),
    );
    if let ModelState::Failed(reason) = &entry.state {
        rows.push(detail_row(kit, &format!("{}-failure", entry.id), reason));
    }
    section(kit, &format!("model-{}", entry.id), &title, rows, false)
}

fn status_row(kit: &Kit, key: &str, value: &str) -> El {
    row()
        .key(format!("{key}-row"))
        .px(space::S3)
        .py(space::S1)
        .child(note(kit, key, value))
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
