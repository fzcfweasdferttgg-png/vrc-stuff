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
use crate::application::{
    DeleteState, ImportState, ModelEntry, ModelRole, ModelState, UiIntent, UiSnapshot,
};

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
        body = body.child(model_card(state, entry, strings, kit));
    }
    match &snapshot.delete {
        DeleteState::Deleted { .. } => {
            body = body.child(status_row(kit, "delete-status", strings.model_deleted));
        }
        DeleteState::Failed { reason, .. } => {
            body = body.child(error_line(kit, "delete-error", reason));
        }
        DeleteState::Idle | DeleteState::Deleting { .. } => {}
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

/// One model card: name, role, exact byte size, honest state, the explicit
/// Download/Verify action, and per-window armed Delete. While preparing, only
/// Cancel and the coalesced byte percentage are shown. Imported cards never
/// offer a network download.
fn model_card(state: &GuiState, entry: &ModelEntry, strings: &Strings, kit: &Kit) -> El {
    let preparing = entry.state == ModelState::Preparing;
    let busy = snapshot_busy(state);
    let progress_text = entry.progress.map(|progress| {
        let template = if progress.verifying {
            strings.verifying_percent
        } else {
            strings.downloading_percent
        };
        template.replace("{percent}", &progress.percent().to_string())
    });
    let (state_text, tone) = match &entry.state {
        ModelState::Unknown => (strings.model_state_unknown, BadgeTone::Idle),
        ModelState::NotInstalled => (strings.model_state_not_installed, BadgeTone::Idle),
        ModelState::Unverified => (strings.model_state_unverified, BadgeTone::Idle),
        ModelState::Preparing => (
            progress_text
                .as_deref()
                .unwrap_or(strings.model_state_preparing),
            BadgeTone::Idle,
        ),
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
            &format!("{}-capability", entry.id),
            &format!("{}: {}", strings.capability, entry.capability.label()),
        ),
        detail_row(
            kit,
            &format!("{}-tier", entry.id),
            &format!(
                "{}: {}",
                strings.tier,
                match entry.tier {
                    crate::model_catalog::ModelTier::Default => strings.tier_default,
                    crate::model_catalog::ModelTier::Extended => strings.tier_extended,
                }
            ),
        ),
        detail_row(
            kit,
            &format!("{}-provider", entry.id),
            &format!("{}: {}", strings.inference_engine, entry.provider.label()),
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
    if let Some(architecture) = &entry.architecture {
        rows.push(detail_row(
            kit,
            &format!("{}-architecture", entry.id),
            &format!("{}: {architecture}", strings.architecture),
        ));
    }
    if !entry.builtin {
        rows.push(detail_row(
            kit,
            &format!("{}-origin", entry.id),
            strings.imported_origin,
        ));
    }
    if let Some(progress_text) = &progress_text {
        rows.push(status_row(
            kit,
            &format!("{}-progress", entry.id),
            progress_text,
        ));
    }
    let mut actions = row()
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
        ));
    if preparing {
        let cancel_id = entry.id.clone();
        actions = actions.child(button(
            kit,
            &format!("{}-cancel", entry.id),
            strings.cancel_preparation,
            false,
            move |state: &mut GuiState| {
                state.emit(UiIntent::CancelPreparation {
                    id: cancel_id.clone(),
                });
            },
        ));
    } else {
        let delete_id = entry.id.clone();
        actions = actions
            .child(button_with_disabled(
                kit,
                &format!("{}-delete", entry.id),
                strings.delete_model,
                true,
                busy || state.is_delete_armed(WindowKey::ModelCatalog, &entry.id),
                move |state: &mut GuiState| {
                    state.arm_delete(WindowKey::ModelCatalog, &delete_id);
                },
            ))
            .child(button_with_disabled(
                kit,
                &format!("{}-prepare", entry.id),
                action_label,
                true,
                busy,
                move |state: &mut GuiState| {
                    state.emit(UiIntent::PrepareModel {
                        id: prepare_id.clone(),
                    });
                },
            ));
    }
    rows.push(actions);
    if state.is_delete_armed(WindowKey::ModelCatalog, &entry.id) && !preparing {
        let confirm_id = entry.id.clone();
        let dismiss_id = entry.id.clone();
        rows.push(status_row(
            kit,
            &format!("{}-delete-note", entry.id),
            strings.delete_model_note,
        ));
        rows.push(
            row()
                .key(format!("{}-delete-actions", entry.id))
                .px(space::S3)
                .py(space::S1)
                .gap(space::S2)
                .justify_end()
                .child(button(
                    kit,
                    &format!("{}-delete-cancel", entry.id),
                    strings.cancel_preparation,
                    false,
                    move |state: &mut GuiState| {
                        state.cancel_delete(WindowKey::ModelCatalog, &dismiss_id);
                    },
                ))
                .child(button(
                    kit,
                    &format!("{}-delete-confirm", entry.id),
                    strings.confirm_delete,
                    false,
                    move |state: &mut GuiState| {
                        state.confirm_delete(WindowKey::ModelCatalog, &confirm_id);
                    },
                )),
        );
    }
    if let ModelState::Failed(reason) = &entry.state {
        rows.push(detail_row(kit, &format!("{}-failure", entry.id), reason));
    }
    section(kit, &format!("model-{}", entry.id), &title, rows, false)
}

fn snapshot_busy(state: &GuiState) -> bool {
    state.snapshot().import_is_busy()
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
