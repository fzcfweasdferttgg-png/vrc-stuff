//! The Settings window: self/peer ASR model selection, the logging mode, and
//! the UI locale — the settings that are meaningful today.
//!
//! Everything renders the immutable [`UiSnapshot`] and emits typed
//! [`UiIntent`]s; validation, persistence, and the runtime logging-mode
//! application all belong to the application boundary and the composition
//! root. Providers/secrets, backend/device, OSC, the VAD model, the audio
//! device, and helper paths are deliberately absent until their own
//! integration commits — no placeholder controls.

use rune::tok::space;
use rune::{El, col, row};
use rune_kit::Kit;

use super::controls::{
    Choice, choice_select, model_display_name, note, outcome_line, section, setting_row,
};
use super::i18n::Strings;
use super::state::{GuiState, Menu, WindowKey};
use crate::application::{ModelRole, UiIntent, UiSnapshot};
use crate::domain::AudioSource;
use crate::locale::UiLanguage;
use crate::logging::LogMode;

/// The five GUI locales, in menu order. The names are endonyms (each language
/// names itself), matching `docs/gui.md`; they are not translated.
const UI_LANGUAGES: [UiLanguage; 5] = [
    UiLanguage::English,
    UiLanguage::Korean,
    UiLanguage::Japanese,
    UiLanguage::SimplifiedChinese,
    UiLanguage::Russian,
];

/// Build the Settings view.
pub fn view(state: &GuiState, strings: &Strings, kit: &Kit, layer: &mut Vec<El>) -> El {
    let snapshot = state.snapshot();
    let open_menu = state.open_menu(WindowKey::Settings);
    col()
        .key("settings")
        .gap(space::S3)
        .child(models_card(snapshot, strings, kit, layer, open_menu))
        .child(logging_card(snapshot, strings, kit, layer, open_menu))
        .child(language_card(snapshot, strings, kit, layer, open_menu))
        .child(outcome_line(snapshot, kit))
}

/// Self/peer ASR model selection. The choices come from the published
/// catalog: the documented default (no explicit selection resolves to the
/// pinned Whisper) plus every ASR model. VAD models are never ASR choices.
fn models_card(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
) -> El {
    let asr_models: Vec<_> = snapshot
        .models
        .iter()
        .filter(|model| model.role == ModelRole::Asr)
        .collect();
    let default_label = format!(
        "{} ({})",
        strings.default_model,
        model_display_name(crate::capture_runtime::DEFAULT_ASR_MODEL)
    );
    let mut choices = vec![Choice {
        label: default_label.clone(),
        value: None,
    }];
    for model in &asr_models {
        choices.push(Choice {
            label: model_display_name(&model.id).to_owned(),
            value: Some(model.id.clone()),
        });
    }
    let current_label = |model: Option<&str>| match model {
        Some(id) => model_display_name(id).to_owned(),
        None => default_label.clone(),
    };
    section(
        kit,
        "speech-models",
        strings.speech_models,
        vec![
            note_row(kit, "models-note", strings.models_note),
            setting_row(
                kit,
                "self-model-row",
                strings.self_model,
                model_select(
                    kit,
                    "self-model",
                    strings.self_model,
                    Menu::SelfModel,
                    strings,
                    &choices,
                    &current_label(snapshot.self_channel.model.as_deref()),
                    AudioSource::SelfSource,
                    open_menu == Some(Menu::SelfModel),
                    layer,
                ),
            ),
            setting_row(
                kit,
                "peer-model-row",
                strings.peer_model,
                model_select(
                    kit,
                    "peer-model",
                    strings.peer_model,
                    Menu::PeerModel,
                    strings,
                    &choices,
                    &current_label(snapshot.peer_channel.model.as_deref()),
                    AudioSource::Peer,
                    open_menu == Some(Menu::PeerModel),
                    layer,
                ),
            ),
        ],
        false,
    )
}

/// One channel's ASR model select; choosing only emits the typed intent.
#[allow(clippy::too_many_arguments)]
fn model_select(
    kit: &Kit,
    key: &str,
    label: &str,
    menu: Menu,
    strings: &Strings,
    choices: &[Choice<Option<String>>],
    current: &str,
    source: AudioSource,
    open: bool,
    layer: &mut Vec<El>,
) -> El {
    choice_select(
        kit,
        WindowKey::Settings,
        key,
        label,
        menu,
        choices,
        Some(current),
        strings.not_selected,
        open,
        layer,
        move |state: &mut GuiState, model: Option<String>| {
            state.emit(UiIntent::SetAsrModel { source, model });
        },
    )
}

/// The persisted logging mode. The boundary saves it; the composition root's
/// injected applier forwards it to the process logger.
fn logging_card(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
) -> El {
    let choices = [LogMode::Quiet, LogMode::Normal, LogMode::Debug]
        .into_iter()
        .map(|mode| Choice {
            label: log_mode_label(strings, mode),
            value: mode,
        })
        .collect::<Vec<_>>();
    let current = log_mode_label(strings, snapshot.log_mode);
    section(
        kit,
        "logging",
        strings.logging,
        vec![setting_row(
            kit,
            "log-mode-row",
            strings.log_mode,
            choice_select(
                kit,
                WindowKey::Settings,
                "log-mode",
                strings.log_mode,
                Menu::LogMode,
                &choices,
                Some(&current),
                strings.not_selected,
                open_menu == Some(Menu::LogMode),
                layer,
                |state: &mut GuiState, mode: LogMode| {
                    state.emit(UiIntent::SetLogMode(mode));
                },
            ),
        )],
        false,
    )
}

/// The localized name of one logging mode.
fn log_mode_label(strings: &Strings, mode: LogMode) -> String {
    match mode {
        LogMode::Quiet => strings.log_mode_quiet,
        LogMode::Normal => strings.log_mode_normal,
        LogMode::Debug => strings.log_mode_debug,
    }
    .to_owned()
}

/// The UI locale. Choosing one emits the existing `SetUiLanguage` intent, and
/// the next published snapshot localizes the whole window immediately.
fn language_card(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
) -> El {
    let choices = UI_LANGUAGES
        .iter()
        .map(|language| Choice {
            label: ui_language_name(*language).to_owned(),
            value: *language,
        })
        .collect::<Vec<_>>();
    let current = ui_language_name(snapshot.ui_language).to_owned();
    section(
        kit,
        "language",
        strings.language,
        vec![setting_row(
            kit,
            "ui-language-row",
            strings.ui_language,
            choice_select(
                kit,
                WindowKey::Settings,
                "ui-language",
                strings.ui_language,
                Menu::UiLocale,
                &choices,
                Some(&current),
                strings.not_selected,
                open_menu == Some(Menu::UiLocale),
                layer,
                |state: &mut GuiState, language: UiLanguage| {
                    state.emit(UiIntent::SetUiLanguage(language));
                },
            ),
        )],
        false,
    )
}

/// The endonym of one GUI locale, as listed in `docs/gui.md`.
fn ui_language_name(language: UiLanguage) -> &'static str {
    match language {
        UiLanguage::English => "English",
        UiLanguage::Korean => "한국어",
        UiLanguage::Japanese => "日本語",
        UiLanguage::SimplifiedChinese => "简体中文",
        UiLanguage::Russian => "Русский",
    }
}

/// A quiet full-width note inside a card.
fn note_row(kit: &Kit, key: &str, value: &str) -> El {
    row()
        .key(key)
        .px(space::S3)
        .py(space::S1)
        .child(note(kit, "value", value))
}
