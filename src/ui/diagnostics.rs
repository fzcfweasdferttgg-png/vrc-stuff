//! The Diagnostics window: probe execution, its structured result, and the
//! bounded diagnostic log lines the application published.
//!
//! As in the Control view, everything renders the immutable snapshot and
//! emits typed intents; probe supervision itself belongs to the composition
//! root.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::Kit;

use super::controls::{BadgeTone, badge, button, note, section};
use super::i18n::Strings;
use super::state::GuiState;
use crate::application::{LogLevel, ProbeState, UiIntent, UiSnapshot};

/// Build the Diagnostics view.
pub fn view(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit, _layer: &mut Vec<El>) -> El {
    col()
        .key("diagnostics")
        .gap(space::S3)
        .child(probe_card(snapshot, strings, kit))
        .child(logs_card(snapshot, strings, kit))
}

/// Probe execution: state, the run action, and the published result.
fn probe_card(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let (state_text, tone) = match &snapshot.probe {
        ProbeState::Idle => (strings.probe_idle, BadgeTone::Idle),
        ProbeState::Running { .. } => (strings.probe_running, BadgeTone::Idle),
        ProbeState::Completed { .. } => (strings.probe_completed, BadgeTone::Ok),
        ProbeState::Failed { .. } => (strings.probe_failed, BadgeTone::Error),
    };
    // A second run while one is in flight is rejected by the boundary, so the
    // button needs no disabled state of its own.
    let mut rows = vec![
        row()
            .key("probe-status")
            .h(40.0)
            .px(space::S3)
            .center_y()
            .justify_between()
            .child(badge(kit, "probe-state", strings.probe, state_text, tone))
            .child(button(
                kit,
                "run-probe",
                strings.run_probe,
                false,
                move |state: &mut GuiState| {
                    // The system probe is the window's default action; the
                    // capture smoke stays a CLI/explicit choice for now.
                    state.emit(UiIntent::RunProbe {
                        kind: crate::application::ProbeKind::System,
                    });
                },
            )),
    ];
    match &snapshot.probe {
        ProbeState::Completed {
            kind,
            summary,
            report_path,
        } => {
            let kind = match kind {
                crate::application::ProbeKind::System => strings.probe_system,
                crate::application::ProbeKind::Capture => strings.probe_capture,
            };
            rows.push(detail_row(kit, "probe-kind", kind));
            rows.push(detail_row(kit, "probe-summary", summary));
            if let Some(path) = report_path {
                rows.push(detail_row(
                    kit,
                    "probe-report",
                    &format!("{}: {path}", strings.report),
                ));
            }
        }
        ProbeState::Failed { message, .. } => {
            rows.push(detail_row(kit, "probe-summary", message));
        }
        ProbeState::Idle | ProbeState::Running { .. } => {}
    }
    section(kit, "probe", strings.probe, rows, false)
}

/// One read-only detail line inside a card.
fn detail_row(kit: &Kit, key: &str, value: &str) -> El {
    row()
        .key(key)
        .px(space::S3)
        .py(space::S1)
        .child(note(kit, "value", value))
}

/// The bounded diagnostic log, newest at the bottom.
fn logs_card(snapshot: &UiSnapshot, strings: &Strings, kit: &Kit) -> El {
    let mut list = col().key("list").gap(space::S1).padding(space::S2);
    if snapshot.logs.is_empty() {
        list = list.child(note(kit, "empty", strings.no_logs));
    }
    for (index, entry) in snapshot.logs.iter().enumerate() {
        let color = match entry.level {
            LogLevel::Error => kit.c.danger.fg,
            LogLevel::Warn => kit.c.warning.fg,
            LogLevel::Info => kit.c.text_muted,
            LogLevel::Debug => kit.c.text_faint,
        };
        list = list.child(
            text(&entry.message)
                .key(format!("log-{index}"))
                .font(kit.ty.mono)
                .color(color),
        );
    }
    section(
        kit,
        "logs",
        strings.logs,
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
