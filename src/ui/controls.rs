//! Shared keyed controls for the two verification windows.
//!
//! These follow Hex's generic `controls.rs` ideas (a labelled row, a card
//! section, a switch) rebuilt on `rune-kit` tokens, with a stable author key
//! on every interactive element so headless scripts and the accessibility
//! tree can address them. Components that need real overlay machinery
//! (language selects) come from `rune-kit` directly.

use rune::tok::{motion, space};
use rune::{El, Tx, col, el, row, text};
use rune_kit::{Kit, Select};

use super::i18n::Strings;
use super::state::{GuiState, Menu, WindowKey};
use crate::application::{SUPPORTED_LANGUAGES, UiIntent, UiSnapshot};
use crate::domain::AudioSource;

/// A titled card holding setting rows, with hairline separators. `grow` lets
/// the card and its body fill a bounded parent, which a scrolling list inside
/// needs to have any height at all.
pub fn section(kit: &Kit, key: &str, title: &str, rows: Vec<El>, grow: bool) -> El {
    let hair = 1.0;
    let count = rows.len();
    let mut card = col()
        .key("card")
        .padding(space::S1)
        .fill(kit.c.layer_01)
        .radius(kit.radius.lg)
        .border(hair, kit.c.border_muted);
    if grow {
        card = card.grow(1.0).min_h(0.0);
    }
    for (index, row) in rows.into_iter().enumerate() {
        card = card.child(row);
        if index + 1 < count {
            card = card.child(
                el().key(format!("sep{index}"))
                    .h(hair)
                    .ml(space::S3)
                    .mr(space::S3)
                    .fill(kit.c.border_muted)
                    .a11y_hidden(),
            );
        }
    }
    let mut body = col()
        .key(key)
        .gap(space::S2)
        .child(
            text(title)
                .key("header")
                .font(kit.ty.small_medium)
                .color(kit.c.text_muted)
                .ml(space::S3),
        )
        .child(card);
    if grow {
        body = body.grow(1.0).min_h(0.0);
    }
    body
}

/// One labelled row with its control on the right.
pub fn setting_row(kit: &Kit, key: &str, label: &str, control: El) -> El {
    row()
        .key(key)
        .h(40.0)
        .px(space::S3)
        .center_y()
        .justify_between()
        .label(label)
        .child(
            text(label)
                .key("label")
                .font(kit.ty.ui)
                .color(kit.c.text_base)
                .a11y_hidden(),
        )
        .child(control)
}

/// A keyed switch; `on_press` flips the caller's state by emitting an intent.
/// The switch carries the row's label as its accessible name.
pub fn toggle(
    kit: &Kit,
    key: &str,
    label: &str,
    on: bool,
    on_press: impl Fn(&mut GuiState) + 'static,
) -> El {
    let (w, h, knob) = (38.0, 22.0, 18.0);
    let inset = (h - knob) / 2.0;
    el().key(key)
        .role("switch")
        .label(label)
        .checked(on)
        .focusable(true)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { kit.c.bg_accent } else { kit.c.layer_04 })
        .motion(motion::SNAPPY)
        .on_press(on_press)
        .child(
            el().key("knob")
                .size(knob, knob)
                .absolute(if on { w - knob - inset } else { inset }, inset)
                .radius(knob / 2.0)
                .fill(kit.c.knob)
                .shadow(1.0, 3.0, kit.c.depth_bottom),
        )
}

/// A labelled switch row. The row and the switch get distinct keys (`{key}-row`
/// and `{key}`) so scripts and the accessibility tree address the switch
/// itself, not the row around it.
pub fn toggle_row(
    kit: &Kit,
    key: &str,
    label: &str,
    on: bool,
    on_press: impl Fn(&mut GuiState) + 'static,
) -> El {
    setting_row(
        kit,
        &format!("{key}-row"),
        label,
        toggle(kit, key, label, on, on_press),
    )
}

/// A keyed text button. `primary` paints the accent fill (Start); otherwise
/// the button is a quiet outline (Stop, Clear, Run probe).
pub fn button(
    kit: &Kit,
    key: &str,
    label: &str,
    primary: bool,
    on_press: impl Fn(&mut GuiState) + 'static,
) -> El {
    button_with_disabled(kit, key, label, primary, false, on_press)
}

/// A keyed text button that can be disabled and removed from tab focus when
/// its action is currently unavailable (for example an empty or in-flight
/// manual composer). Disabled buttons never fire `on_press`.
pub fn button_with_disabled(
    kit: &Kit,
    key: &str,
    label: &str,
    primary: bool,
    disabled: bool,
    on_press: impl Fn(&mut GuiState) + 'static,
) -> El {
    let el = button_el(kit, key, label, primary, disabled);
    if disabled { el } else { el.on_press(on_press) }
}

/// The same keyed button whose handler also receives Rune's [`Tx`], for
/// window-management actions such as opening or focusing a shared child
/// window. Still only emits intents or manages GUI-local window handles.
pub fn button_tx(
    kit: &Kit,
    key: &str,
    label: &str,
    primary: bool,
    on_press: impl Fn(&mut GuiState, &mut Tx) + 'static,
) -> El {
    button_el(kit, key, label, primary, false).on_press_tx(on_press)
}

fn button_el(kit: &Kit, key: &str, label: &str, primary: bool, disabled: bool) -> El {
    let (fill, ink) = if disabled {
        (kit.c.layer_01, kit.c.text_faint)
    } else if primary {
        (kit.c.bg_accent, kit.c.text_inverse)
    } else {
        (kit.c.layer_02, kit.c.text_base)
    };
    let border = if disabled {
        kit.c.border_muted
    } else if primary {
        kit.c.bg_accent
    } else {
        kit.c.border_base
    };
    el().key(key)
        .role("button")
        .label(label)
        .focusable(!disabled)
        .disabled(disabled)
        .h(28.0)
        .px(space::S3)
        .center()
        .radius(kit.radius.md)
        .fill(fill)
        .border(1.0, border)
        .hover(if disabled { fill } else { kit.c.hover })
        .press(if disabled { fill } else { kit.c.pressed })
        .child(
            text(label)
                .key("label")
                .font(kit.ty.ui_medium)
                .color(ink)
                .a11y_hidden(),
        )
}

/// One selectable language: its registry code and display label.
#[derive(Clone, Debug)]
pub struct LanguageOption {
    pub code: Option<String>,
    pub label: String,
}

/// The registry as select options, optionally led by a "not selected" entry
/// for source languages (which may be cleared).
pub fn language_options(strings: &Strings, allow_none: bool) -> Vec<LanguageOption> {
    let mut options = Vec::new();
    if allow_none {
        options.push(LanguageOption {
            code: None,
            label: strings.not_selected.to_owned(),
        });
    }
    for info in SUPPORTED_LANGUAGES {
        options.push(LanguageOption {
            code: Some(info.code.to_owned()),
            label: format!("{} ({})", info.name, info.code),
        });
    }
    options
}

/// The display label for a registry code, or the "not selected" string.
pub fn language_label(strings: &Strings, code: Option<&str>) -> String {
    match code {
        Some(code) => SUPPORTED_LANGUAGES
            .iter()
            .find(|info| info.code == code)
            .map_or_else(
                || code.to_owned(),
                |info| format!("{} ({})", info.name, info.code),
            ),
        None => strings.not_selected.to_owned(),
    }
}

/// A keyed language select backed by the application registry. Choosing an
/// option only emits an intent; the boundary validates and persists it.
#[allow(clippy::too_many_arguments)]
pub fn language_select(
    kit: &Kit,
    window: WindowKey,
    key: &str,
    label: &str,
    menu: Menu,
    strings: &Strings,
    current: Option<&str>,
    open: bool,
    allow_none: bool,
    layer: &mut Vec<El>,
    on_choose: impl Fn(&mut GuiState, Option<String>) + Clone + 'static,
) -> El {
    let options = language_options(strings, allow_none);
    let labels: Vec<String> = options.iter().map(|option| option.label.clone()).collect();
    let current_label = language_label(strings, current);
    let chooser = options.clone();
    Select::new(key, &labels)
        .label(label)
        .placeholder(strings.not_selected)
        .current(Some(&current_label))
        .open(open)
        .step_closed(true)
        .on_toggle_tx(move |state: &mut GuiState, tx: &mut Tx| {
            state.toggle_menu(window, menu);
            tx.local_only();
        })
        .on_close_tx(move |state: &mut GuiState, tx: &mut Tx| {
            state.close_menu(window);
            tx.local_only();
        })
        .on_choose(move |state: &mut GuiState, value: &str, _tx| {
            let code = chooser
                .iter()
                .find(|option| option.label == value)
                .and_then(|option| option.code.clone());
            state.close_menu(window);
            on_choose(state, code);
        })
        .build(kit, layer)
}

/// The intent for choosing `code` as `source`'s source language.
pub fn source_language_intent(source: AudioSource, code: Option<String>) -> UiIntent {
    UiIntent::SetSourceLanguage {
        source,
        language: code,
    }
}

/// One selectable option: its display label and the typed value it stands
/// for. The label is what the select shows and what `on_choose` maps back.
#[derive(Clone, Debug)]
pub struct Choice<T> {
    pub label: String,
    pub value: T,
}

/// A keyed select over typed choices, mirroring [`language_select`]. Choosing
/// an option only emits through `on_choose`; the boundary validates and
/// persists it. Rune returns only the selected string, so labels must be
/// unique within one select; debug builds reject a collision loudly.
#[allow(clippy::too_many_arguments)]
pub fn choice_select<T: Clone + 'static>(
    kit: &Kit,
    window: WindowKey,
    key: &str,
    label: &str,
    menu: Menu,
    choices: &[Choice<T>],
    current: Option<&str>,
    placeholder: &str,
    invalid: bool,
    open: bool,
    layer: &mut Vec<El>,
    on_choose: impl Fn(&mut GuiState, T) + Clone + 'static,
) -> El {
    let labels: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
    debug_assert_eq!(
        labels
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        labels.len(),
        "choice select {key} requires unique option labels"
    );
    let chooser = choices.to_vec();
    Select::new(key, &labels)
        .label(label)
        .placeholder(placeholder)
        .current(current)
        .invalid(invalid)
        .open(open)
        .step_closed(true)
        .on_toggle_tx(move |state: &mut GuiState, tx: &mut Tx| {
            state.toggle_menu(window, menu);
            tx.local_only();
        })
        .on_close_tx(move |state: &mut GuiState, tx: &mut Tx| {
            state.close_menu(window);
            tx.local_only();
        })
        .on_choose(move |state: &mut GuiState, value: &str, _tx| {
            state.close_menu(window);
            if let Some(choice) = chooser.iter().find(|choice| choice.label == value) {
                on_choose(state, choice.value.clone());
            }
        })
        .build(kit, layer)
}

/// The catalog's display name for a stable id; unknown future ids render
/// their id rather than nothing.
pub fn model_display_name(id: &str) -> &str {
    match id {
        "whisper-large-v3-turbo" => "Whisper large-v3-turbo",
        "silero-vad-v6.2" => "Silero VAD 6.2",
        _ => id,
    }
}

/// The intent for choosing `code` as `source`'s target language. The select
/// offers no empty target, so a missing code is ignored.
pub fn target_language_intent(source: AudioSource, code: Option<String>) -> Option<UiIntent> {
    code.map(|language| UiIntent::SetTargetLanguage { source, language })
}

/// A small status pill: a coloured dot plus text, named for screen readers.
pub fn badge(kit: &Kit, key: &str, label: &str, text_value: &str, tone: BadgeTone) -> El {
    let color = match tone {
        BadgeTone::Ok => kit.c.success.fg,
        BadgeTone::Idle => kit.c.text_muted,
        BadgeTone::Error => kit.c.danger.fg,
    };
    row()
        .key(key)
        .role("status")
        .label(format!("{label}: {text_value}"))
        .center_y()
        .gap(space::S2)
        .child(
            el().key("dot")
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(color)
                .a11y_hidden(),
        )
        .child(
            text(text_value)
                .key("value")
                .font(kit.ty.ui_medium)
                .color(kit.c.text_base)
                .a11y_hidden(),
        )
}

/// The tone of a [`badge`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadgeTone {
    Ok,
    Idle,
    Error,
}

/// A quiet one-line note (empty states, report paths).
pub fn note(kit: &Kit, key: &str, value: &str) -> El {
    text(value)
        .key(key)
        .font(kit.ty.small)
        .color(kit.c.text_faint)
}

/// A danger-coloured line for a rejected or reverted intent.
pub fn error_line(kit: &Kit, key: &str, value: &str) -> El {
    text(value)
        .key(key)
        .font(kit.ty.small)
        .color(kit.c.danger.fg)
}

/// The typed result of the last intent, when it carries a reason (a rejection
/// or a rollback). Successful intents need no chrome. Shared by the views
/// that can trigger rejections so the explanation appears where the user is.
pub fn outcome_line(snapshot: &UiSnapshot, kit: &Kit) -> El {
    match &snapshot.last_outcome {
        Some(outcome) => match outcome.reason() {
            Some(reason) => error_line(kit, "outcome", reason),
            None => placeholder_line(kit),
        },
        None => placeholder_line(kit),
    }
}

/// An empty placeholder so the layout keeps a stable footer row.
fn placeholder_line(kit: &Kit) -> El {
    text("")
        .key("outcome")
        .font(kit.ty.small)
        .color(kit.c.text_faint)
}

/// The window's primary action button for the pipeline, shared by the header
/// and tests: Start when the pipeline is at rest (stopped or failed), Stop
/// while it is active (starting, running, or stopping).
pub fn start_stop_button(kit: &Kit, strings: &Strings, active: bool) -> El {
    if active {
        button(
            kit,
            "start-stop",
            strings.stop,
            false,
            |state: &mut GuiState| {
                state.emit(UiIntent::Stop);
            },
        )
    } else {
        button(
            kit,
            "start-stop",
            strings.start,
            true,
            |state: &mut GuiState| {
                state.emit(UiIntent::Start);
            },
        )
    }
}
