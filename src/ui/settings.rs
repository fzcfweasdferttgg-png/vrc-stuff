//! The Settings window: per-channel ASR and VAD model, CPU/Vulkan backend,
//! and persistent Vulkan device assignment, plus logging mode and UI locale.
//!
//! Everything renders the immutable [`UiSnapshot`] and emits typed
//! [`UiIntent`]s; validation, persistence, and device enumeration all belong
//! to the application boundary and the composition root. A saved Vulkan PCI
//! device that is not currently enumerated is shown honestly as unavailable,
//! never silently replaced or implied to have been tested on this host.

use rune::tok::space;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::Kit;

use super::controls::{
    Choice, choice_select, model_display_name, note, outcome_line, section, setting_row,
};
use super::i18n::Strings;
use super::state::{GuiState, Menu, WindowKey};
use crate::application::{ModelRole, UiIntent, UiSnapshot};
use crate::domain::{AudioSource, ComputeBackend, DeviceSummary};
use crate::locale::UiLanguage;
use crate::logging::LogMode;
use crate::model_catalog::ModelDefinition;

/// The five GUI locales, in menu order. The names are endonyms (each language
/// names itself), matching `docs/gui.md`; they are not translated.
const UI_LANGUAGES: [UiLanguage; 5] = [
    UiLanguage::English,
    UiLanguage::Korean,
    UiLanguage::Japanese,
    UiLanguage::SimplifiedChinese,
    UiLanguage::Russian,
];

/// Build the Settings view. The body scrolls when the window is too short to
/// fit every card, while the typed outcome line stays pinned at the bottom.
pub fn view(state: &GuiState, strings: &Strings, kit: &Kit, layer: &mut Vec<El>) -> El {
    let snapshot = state.snapshot();
    let open_menu = state.open_menu(WindowKey::Settings);
    let body = col()
        .key("settings")
        .gap(space::S3)
        .child(compute_card(
            snapshot,
            strings,
            kit,
            layer,
            open_menu,
            ModelRole::Asr,
        ))
        .child(compute_card(
            snapshot,
            strings,
            kit,
            layer,
            open_menu,
            ModelRole::Vad,
        ))
        .child(logging_card(snapshot, strings, kit, layer, open_menu))
        .child(language_card(snapshot, strings, kit, layer, open_menu));
    col()
        .key("settings-page")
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

/// The typed actions one role/channel row emits; views hold no rules.
#[derive(Clone, Copy)]
struct AssignmentIntents {
    model: fn(AudioSource, Option<String>) -> UiIntent,
    backend: fn(AudioSource, ComputeBackend) -> UiIntent,
    device: fn(AudioSource, Option<String>) -> UiIntent,
}

const ASR_INTENTS: AssignmentIntents = AssignmentIntents {
    model: |source, model| UiIntent::SetAsrModel { source, model },
    backend: |source, backend| UiIntent::SetAsrBackend { source, backend },
    device: |source, device_id| UiIntent::SetAsrDevice { source, device_id },
};

const VAD_INTENTS: AssignmentIntents = AssignmentIntents {
    model: |source, model| UiIntent::SetVadModel { source, model },
    backend: |source, backend| UiIntent::SetVadBackend { source, backend },
    device: |source, device_id| UiIntent::SetVadDevice { source, device_id },
};

/// The model/backend/device controls for self and peer channels of one role.
fn compute_card(
    snapshot: &UiSnapshot,
    strings: &Strings,
    kit: &Kit,
    layer: &mut Vec<El>,
    open_menu: Option<Menu>,
    role: ModelRole,
) -> El {
    let models: Vec<_> = snapshot
        .models
        .iter()
        .filter(|model| model.role == role)
        .collect();
    let default_model = ModelDefinition::default_for(role).id.as_str();
    let default_label = format!(
        "{} ({})",
        strings.default_model,
        model_display_name(default_model)
    );
    let mut choices = vec![Choice {
        label: default_label.clone(),
        value: None,
    }];
    for model in &models {
        choices.push(Choice {
            label: model_display_name(&model.id).to_owned(),
            value: Some(model.id.clone()),
        });
    }
    let current_model_label = |model: Option<&str>| match model {
        Some(id) => model_display_name(id).to_owned(),
        None => default_label.clone(),
    };

    let (intents, self_channel, peer_channel) = match role {
        ModelRole::Asr => (
            ASR_INTENTS,
            ChannelChoices::asr(
                "self",
                strings.self_channel,
                strings.self_model,
                &snapshot.self_channel,
                Menu::SelfModel,
                Menu::SelfBackend,
                Menu::SelfDevice,
            ),
            ChannelChoices::asr(
                "peer",
                strings.peer_channel,
                strings.peer_model,
                &snapshot.peer_channel,
                Menu::PeerModel,
                Menu::PeerBackend,
                Menu::PeerDevice,
            ),
        ),
        ModelRole::Vad => (
            VAD_INTENTS,
            ChannelChoices::vad(
                "self-vad",
                strings.self_channel,
                strings.self_model,
                &snapshot.self_vad,
                Menu::SelfVadModel,
                Menu::SelfVadBackend,
                Menu::SelfVadDevice,
            ),
            ChannelChoices::vad(
                "peer-vad",
                strings.peer_channel,
                strings.peer_model,
                &snapshot.peer_vad,
                Menu::PeerVadModel,
                Menu::PeerVadBackend,
                Menu::PeerVadDevice,
            ),
        ),
    };

    let mut rows = vec![note_row(
        kit,
        match role {
            ModelRole::Asr => "speech-models-note",
            ModelRole::Vad => "vad-models-note",
        },
        strings.compute_note,
    )];
    for channel in [self_channel, peer_channel] {
        rows.push(channel_header(
            kit,
            &format!("{}-header", channel.prefix),
            channel.title,
        ));
        rows.push(setting_row(
            kit,
            &format!("{}-model-row", channel.prefix),
            channel.model_label,
            choice_select(
                kit,
                WindowKey::Settings,
                &format!("{}-model", channel.prefix),
                channel.model_label,
                channel.model_menu,
                &choices,
                Some(&current_model_label(channel.model)),
                strings.not_selected,
                false,
                open_menu == Some(channel.model_menu),
                layer,
                {
                    let source = channel.source;
                    move |state: &mut GuiState, model: Option<String>| {
                        state.emit((intents.model)(source, model));
                    }
                },
            ),
        ));
        rows.push(setting_row(
            kit,
            &format!("{}-backend-row", channel.prefix),
            &format!("{}: {}", channel.title, strings.backend),
            backend_select(
                kit,
                channel.backend_key,
                &format!("{}: {}", channel.title, strings.backend),
                channel.backend_menu,
                strings,
                channel.backend,
                open_menu == Some(channel.backend_menu),
                layer,
                {
                    let source = channel.source;
                    move |state: &mut GuiState, backend: ComputeBackend| {
                        state.emit((intents.backend)(source, backend));
                    }
                },
            ),
        ));
        if channel.backend == ComputeBackend::Vulkan {
            let device_choices = device_choices(snapshot, channel.device_id, strings);
            let current_device = device_current_label(snapshot, channel.device_id, strings);
            let unavailable = channel
                .device_id
                .is_some_and(|saved| enumerated_device(snapshot, saved).is_none());
            rows.push(setting_row(
                kit,
                &format!("{}-device-row", channel.prefix),
                &format!("{}: {}", channel.title, strings.vulkan_device),
                choice_select(
                    kit,
                    WindowKey::Settings,
                    channel.device_key,
                    &format!("{}: {}", channel.title, strings.vulkan_device),
                    channel.device_menu,
                    &device_choices,
                    Some(&current_device),
                    strings.not_selected,
                    unavailable,
                    open_menu == Some(channel.device_menu),
                    layer,
                    {
                        let source = channel.source;
                        move |state: &mut GuiState, device_id: Option<String>| {
                            state.emit((intents.device)(source, device_id));
                        }
                    },
                ),
            ));
            if unavailable {
                rows.push(note_row(
                    kit,
                    &format!("{}-device-unavailable", channel.prefix),
                    strings.device_unavailable_note,
                ));
            }
        }
    }

    section(
        kit,
        match role {
            ModelRole::Asr => "speech-models",
            ModelRole::Vad => "vad-models",
        },
        match role {
            ModelRole::Asr => strings.speech_models,
            ModelRole::Vad => strings.vad_models,
        },
        rows,
        false,
    )
}

struct ChannelChoices<'a> {
    prefix: &'static str,
    source: AudioSource,
    title: &'static str,
    model_label: &'static str,
    model: Option<&'a str>,
    backend: ComputeBackend,
    device_id: Option<&'a str>,
    model_menu: Menu,
    backend_menu: Menu,
    device_menu: Menu,
    backend_key: &'static str,
    device_key: &'static str,
}

impl<'a> ChannelChoices<'a> {
    fn asr(
        prefix: &'static str,
        title: &'static str,
        model_label: &'static str,
        channel: &'a crate::application::ChannelSnapshot,
        model_menu: Menu,
        backend_menu: Menu,
        device_menu: Menu,
    ) -> Self {
        Self {
            prefix,
            source: if prefix == "self" {
                AudioSource::SelfSource
            } else {
                AudioSource::Peer
            },
            title,
            model_label,
            model: channel.model.as_deref(),
            backend: channel.backend,
            device_id: channel.device_id.as_deref(),
            model_menu,
            backend_menu,
            device_menu,
            backend_key: match prefix {
                "self" => "self-backend",
                _ => "peer-backend",
            },
            device_key: match prefix {
                "self" => "self-device",
                _ => "peer-device",
            },
        }
    }

    fn vad(
        prefix: &'static str,
        title: &'static str,
        model_label: &'static str,
        channel: &'a crate::application::VadChannelSnapshot,
        model_menu: Menu,
        backend_menu: Menu,
        device_menu: Menu,
    ) -> Self {
        Self {
            prefix,
            source: if prefix.starts_with("self") {
                AudioSource::SelfSource
            } else {
                AudioSource::Peer
            },
            title,
            model_label,
            model: channel.model.as_deref(),
            backend: channel.backend,
            device_id: channel.device_id.as_deref(),
            model_menu,
            backend_menu,
            device_menu,
            backend_key: match prefix {
                "self-vad" => "self-vad-backend",
                _ => "peer-vad-backend",
            },
            device_key: match prefix {
                "self-vad" => "self-vad-device",
                _ => "peer-vad-device",
            },
        }
    }
}

/// The strict CPU/Vulkan backend select. CUDA/ONNX are never offered.
#[allow(clippy::too_many_arguments)]
fn backend_select(
    kit: &Kit,
    key: &str,
    label: &str,
    menu: Menu,
    strings: &Strings,
    backend: ComputeBackend,
    open: bool,
    layer: &mut Vec<El>,
    on_choose: impl Fn(&mut GuiState, ComputeBackend) + Clone + 'static,
) -> El {
    let choices = [
        Choice {
            label: strings.backend_cpu.to_owned(),
            value: ComputeBackend::Cpu,
        },
        Choice {
            label: strings.backend_vulkan.to_owned(),
            value: ComputeBackend::Vulkan,
        },
    ];
    let current = match backend {
        ComputeBackend::Cpu => strings.backend_cpu,
        ComputeBackend::Vulkan => strings.backend_vulkan,
    };
    choice_select(
        kit,
        WindowKey::Settings,
        key,
        label,
        menu,
        &choices,
        Some(current),
        strings.not_selected,
        false,
        open,
        layer,
        on_choose,
    )
}

fn enumerated_device<'a>(snapshot: &'a UiSnapshot, device_id: &str) -> Option<&'a DeviceSummary> {
    snapshot.devices.iter().find(|device| {
        device.kind.eq_ignore_ascii_case("vulkan") && device.device_id.as_deref() == Some(device_id)
    })
}

fn device_display_name(device: &DeviceSummary) -> &str {
    if device.description.trim().is_empty() {
        &device.name
    } else {
        &device.description
    }
}

/// Vulkan device choices: automatic (`None`), every enumerated Vulkan device
/// with a persistent PCI id, and a saved-but-unavailable id when present.
/// Unidentified GPUs are never assigned an enumeration index.
fn device_choices(
    snapshot: &UiSnapshot,
    saved: Option<&str>,
    strings: &Strings,
) -> Vec<Choice<Option<String>>> {
    let mut choices = vec![Choice {
        label: strings.automatic_device.to_owned(),
        value: None,
    }];
    for device in snapshot
        .devices
        .iter()
        .filter(|device| device.kind.eq_ignore_ascii_case("vulkan") && device.device_id.is_some())
    {
        if let Some(device_id) = &device.device_id {
            choices.push(Choice {
                label: format!("{} ({device_id})", device_display_name(device)),
                value: Some(device_id.clone()),
            });
        }
    }
    if let Some(saved) = saved
        && enumerated_device(snapshot, saved).is_none()
    {
        choices.push(Choice {
            label: format!("{saved} ({})", strings.device_unavailable),
            value: Some(saved.to_owned()),
        });
    }
    choices
}

fn device_current_label(snapshot: &UiSnapshot, saved: Option<&str>, strings: &Strings) -> String {
    match saved {
        None => strings.automatic_device.to_owned(),
        Some(device_id) => match enumerated_device(snapshot, device_id) {
            Some(device) => format!("{} ({device_id})", device_display_name(device)),
            None => format!("{device_id} ({})", strings.device_unavailable),
        },
    }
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
                false,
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
                false,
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

/// A subtle channel group header separating self and peer rows.
fn channel_header(kit: &Kit, key: &str, value: &str) -> El {
    row().key(key).px(space::S3).py(space::S1).child(
        text(value)
            .key("value")
            .font(kit.ty.small_medium)
            .color(kit.c.text_muted),
    )
}
