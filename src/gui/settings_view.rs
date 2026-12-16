use eframe::egui;

use super::{AppNotice, IntentDispatcher, NoticeCode, PrototypeApp, i18n, i18n::TextKey};
use crate::app::AppIntent;
use crate::locale::UiLanguage;
use crate::ports::ModelInstallState;
use crate::settings::{
    AudioSourceConfig, ComputeBackend, ModelRole, ModelSourceHost, ProviderProtocol, ProviderSlot,
};

pub fn render_settings<D: IntentDispatcher>(app: &mut PrototypeApp<D>, ui: &mut egui::Ui) -> bool {
    let before = app.settings_draft.clone();
    let lang = app.language();
    let mut close = false;
    let scroll_max_height = (ui.ctx().viewport_rect().height() - 130.0).max(220.0);
    egui::ScrollArea::vertical()
        .max_height(scroll_max_height)
        .show(ui, |ui| {
            render_language_row(app, ui, lang);
            ui.separator();
            render_audio_section(app, ui, lang);
            ui.separator();
            render_backend_section(app, ui, lang);
            ui.separator();
            render_models_section(app, ui, lang);
            ui.separator();
            render_translation_section(app, ui, lang);
            if app.settings_draft != before {
                app.mark_draft_dirty();
            }
            ui.separator();
            close = render_footer(app, ui, lang);
        });
    close
}

fn render_language_row<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) {
    ui.horizontal_wrapped(|ui| {
        let current = match app.settings_draft.ui.language {
            None => i18n::tr(lang, TextKey::SystemDefault).to_owned(),
            Some(language) => super::language_endonym(language).to_owned(),
        };
        egui::ComboBox::from_label(format!("{}:", i18n::tr(lang, TextKey::Language)))
            .selected_text(current)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        app.settings_draft.ui.language.is_none(),
                        i18n::tr(lang, TextKey::SystemDefault),
                    )
                    .clicked()
                {
                    app.settings_draft.ui.language = None;
                }
                for language in UiLanguage::ALL {
                    if ui
                        .selectable_label(
                            app.settings_draft.ui.language == Some(language),
                            super::language_endonym(language),
                        )
                        .clicked()
                    {
                        app.settings_draft.ui.language = Some(language);
                    }
                }
            });
    });
}

fn render_audio_section<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) {
    ui.heading(i18n::tr(lang, TextKey::SectionAudio));
    let is_microphone = matches!(
        app.settings_draft.audio.source,
        AudioSourceConfig::Microphone { .. }
    );
    if ui
        .radio(is_microphone, i18n::tr(lang, TextKey::MicRadio))
        .clicked()
    {
        app.select_microphone(None);
    }
    if let AudioSourceConfig::Microphone { device_name } = &app.settings_draft.audio.source {
        let mut name = device_name.clone().unwrap_or_default();
        if ui
            .add(egui::TextEdit::singleline(&mut name).hint_text(i18n::tr(lang, TextKey::MicHint)))
            .lost_focus()
        {
            app.select_microphone(if name.trim().is_empty() {
                None
            } else {
                Some(name)
            });
        }
    }
    let is_loopback = matches!(
        app.settings_draft.audio.source,
        AudioSourceConfig::SystemLoopback { .. }
    );
    if ui
        .radio(is_loopback, i18n::tr(lang, TextKey::LoopbackRadio))
        .clicked()
    {
        app.select_system_loopback(None, false);
    }
    if let AudioSourceConfig::SystemLoopback {
        device_name,
        consent_acknowledged,
    } = &app.settings_draft.audio.source
    {
        let mut name = device_name
            .clone()
            .unwrap_or_else(|| app.loopback_device_input.clone());
        let mut acknowledged = *consent_acknowledged;
        let mut changed = false;
        if ui
            .add(
                egui::TextEdit::singleline(&mut name)
                    .hint_text(i18n::tr(lang, TextKey::LoopbackDeviceHint)),
            )
            .lost_focus()
        {
            changed = true;
        }
        if ui
            .checkbox(
                &mut acknowledged,
                i18n::tr(lang, TextKey::LoopbackConsentLabel),
            )
            .changed()
        {
            changed = true;
        }
        if changed {
            let trimmed = name.trim();
            let device = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
            app.loopback_device_input = name;
            app.select_system_loopback(device, acknowledged);
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(i18n::tr(lang, TextKey::WavFixtureLabel));
        ui.add(egui::TextEdit::singleline(&mut app.fixture_input).hint_text("two-speakers.wav"));
        if ui.button(i18n::tr(lang, TextKey::UseFixture)).clicked() {
            let name = app.fixture_input.clone();
            app.select_wav_fixture(name);
        }
    });
}

fn render_backend_section<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) {
    ui.heading(i18n::tr(lang, TextKey::SectionBackend));
    egui::ComboBox::from_label(format!("{}:", i18n::tr(lang, TextKey::BackendLabel)))
        .selected_text(match app.settings_draft.native.backend {
            ComputeBackend::Vulkan => "Vulkan GPU",
            ComputeBackend::Cpu => "CPU",
        })
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(
                    app.settings_draft.native.backend == ComputeBackend::Vulkan,
                    "Vulkan GPU",
                )
                .clicked()
            {
                app.set_backend(ComputeBackend::Vulkan);
            }
            if ui
                .selectable_label(
                    app.settings_draft.native.backend == ComputeBackend::Cpu,
                    "CPU",
                )
                .clicked()
            {
                app.set_backend(ComputeBackend::Cpu);
            }
        });
    if app.settings_draft.native.backend == ComputeBackend::Vulkan {
        ui.horizontal_wrapped(|ui| {
            ui.label(i18n::tr(lang, TextKey::VulkanPciLabel));
            let response = ui.add(
                egui::TextEdit::singleline(&mut app.pci_device_input)
                    .hint_text("0000:03:00.0")
                    .desired_width(130.0),
            );
            if response.lost_focus() {
                let value = app.pci_device_input.clone();
                let _ = app.set_vulkan_pci_device(&value);
            }
        });
        ui.add(egui::Label::new(i18n::tr(lang, TextKey::NoSilentFallback)).wrap());
    }
}

fn render_models_section<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) {
    ui.heading(i18n::tr(lang, TextKey::SectionModels));
    if (app.settings_draft.models.diarization.is_none()
        || app.settings_draft.models.stt.is_none()
        || app.settings_draft.models.embeddings.is_none())
        && ui
            .button(i18n::tr(lang, TextKey::ModelUseDefaults))
            .clicked()
    {
        app.run_intent(AppIntent::SelectDefaultModels);
    }
    let model_installs = app.snapshot().settings.model_installs.clone();
    for (key, role, spec) in [
        (
            TextKey::ModelDiarization,
            ModelRole::Diarization,
            app.settings_draft.models.diarization.as_ref(),
        ),
        (
            TextKey::ModelStt,
            ModelRole::SpeechToText,
            app.settings_draft.models.stt.as_ref(),
        ),
        (
            TextKey::ModelEmbeddings,
            ModelRole::Embeddings,
            app.settings_draft.models.embeddings.as_ref(),
        ),
    ]
    .into_iter()
    .map(|(key, role, spec)| {
        (
            key,
            role,
            spec.map(|s| (s.id.clone(), s.repository.clone())),
        )
    })
    .collect::<Vec<_>>()
    {
        let label = i18n::tr(lang, key);
        match spec {
            Some((id, repository)) => {
                ui.add(egui::Label::new(format!("{label}: {id} ({repository})")).wrap());
            }
            None => {
                ui.weak(format!(
                    "{label}: {}",
                    i18n::tr(lang, TextKey::ModelNotConfigured)
                ));
            }
        }
        let status = model_installs
            .iter()
            .find(|entry| entry.role == role)
            .cloned();
        if let Some(status) = status {
            match &status.install {
                Some(ModelInstallState::Ready) => {
                    ui.weak(format!(
                        "{label}: {}",
                        i18n::tr(lang, TextKey::ModelReadyShort)
                    ));
                }
                Some(ModelInstallState::Corrupt { reason }) => {
                    ui.colored_label(
                        egui::Color32::from_rgb(225, 160, 80),
                        format!("{label}: {reason}"),
                    );
                }
                Some(ModelInstallState::Missing) | None => {}
            }
            if status.preparing {
                ui.weak(format!(
                    "{label}: {}",
                    i18n::tr(lang, TextKey::ModelDownloading)
                ));
            } else if ui
                .button(format!(
                    "{} ({label})",
                    i18n::tr(lang, TextKey::ModelDownload)
                ))
                .clicked()
            {
                app.run_intent(AppIntent::PrepareModel {
                    role,
                    host: ModelSourceHost::HuggingFace,
                });
            }
        }
    }
}

fn render_translation_section<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) {
    ui.heading(i18n::tr(lang, TextKey::SectionTranslation));
    ui.checkbox(
        &mut app.settings_draft.translation.enabled,
        i18n::tr(lang, TextKey::EnableTranslation),
    );
    ui.horizontal_wrapped(|ui| {
        let source_label = ui.label(i18n::tr(lang, TextKey::SourceLanguage));
        ui.add(
            egui::TextEdit::singleline(&mut app.settings_draft.translation.source_language)
                .desired_width(80.0),
        )
        .labelled_by(source_label.id);
        let target_label = ui.label(i18n::tr(lang, TextKey::TargetLanguage));
        ui.add(
            egui::TextEdit::singleline(&mut app.settings_draft.translation.target_language)
                .desired_width(80.0),
        )
        .labelled_by(target_label.id);
    });
    ui.horizontal_wrapped(|ui| {
        for slot in [ProviderSlot::Primary, ProviderSlot::Backup] {
            if ui
                .selectable_label(
                    app.selected_provider == slot,
                    i18n::provider_slot_label(lang, slot),
                )
                .clicked()
            {
                app.select_provider_slot(slot);
            }
        }
    });

    let slot = app.selected_provider;
    let slot_label = i18n::provider_slot_label(lang, slot);
    let draft_provider = match slot {
        ProviderSlot::Primary => app.settings_draft.translation.primary.as_mut(),
        ProviderSlot::Backup => app.settings_draft.translation.backup.as_mut(),
    };
    if let Some(provider) = draft_provider {
        egui::ComboBox::from_label(format!("{}:", i18n::tr(lang, TextKey::SectionTranslation)))
            .selected_text(provider.protocol.label())
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut provider.protocol,
                    ProviderProtocol::OpenAiChatCompletions,
                    ProviderProtocol::OpenAiChatCompletions.label(),
                );
                ui.selectable_value(
                    &mut provider.protocol,
                    ProviderProtocol::AnthropicMessages,
                    ProviderProtocol::AnthropicMessages.label(),
                );
            });
        ui.add(
            egui::TextEdit::singleline(&mut provider.base_url)
                .hint_text("https://api.openai.com/v1 (or http://127.0.0.1:port/v1)"),
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(i18n::tr(lang, TextKey::ModelLabel));
            ui.add(egui::TextEdit::singleline(&mut provider.model).desired_width(140.0));
            ui.label(i18n::tr(lang, TextKey::SecretEntryLabel));
            ui.add(egui::TextEdit::singleline(&mut provider.secret_name).desired_width(130.0));
        });
        if ui
            .button(format!(
                "{} ({slot_label})",
                i18n::tr(lang, TextKey::RemoveProvider)
            ))
            .clicked()
        {
            app.remove_provider(slot);
        }
    } else {
        ui.weak(format!(
            "{slot_label}: {}",
            i18n::tr(lang, TextKey::NoProviderConfigured)
        ));
        if ui
            .button(format!(
                "{} ({slot_label})",
                i18n::tr(lang, TextKey::ConfigureProvider)
            ))
            .clicked()
        {
            app.configure_provider(slot);
        }
    }

    render_secret_row(app, ui, lang, slot);
}

fn render_secret_row<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
    slot: ProviderSlot,
) {
    let configured = app
        .snapshot()
        .settings
        .providers
        .iter()
        .find(|status| status.slot == slot)
        .is_some_and(|status| status.secret_configured);
    if let Some(saved_name) = app.secret_entry_unsaved_rename() {
        ui.add(
            egui::Label::new(format!(
                "{} '{saved_name}'",
                i18n::tr(lang, TextKey::UnsavedRenameHint)
            ))
            .wrap(),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut app.secret_input)
                .password(true)
                .hint_text(i18n::tr(lang, TextKey::ApiKeyHint)),
        );
        if ui.button(i18n::tr(lang, TextKey::SaveApiKey)).clicked() {
            let _ = app.submit_secret();
        }
        if ui
            .add_enabled(
                configured,
                egui::Button::new(i18n::tr(lang, TextKey::ClearApiKey)),
            )
            .clicked()
        {
            let _ = app.clear_secret();
        }
    });
    ui.weak(i18n::tr(
        lang,
        if configured {
            TextKey::KeySavedStatus
        } else {
            TextKey::KeyMissingStatus
        },
    ));
}

fn render_footer<D: IntentDispatcher>(
    app: &mut PrototypeApp<D>,
    ui: &mut egui::Ui,
    lang: UiLanguage,
) -> bool {
    let mut close = false;
    ui.horizontal_wrapped(|ui| {
        if ui.button(i18n::tr(lang, TextKey::SaveSettings)).clicked() {
            let pci_value = app.pci_device_input.clone();
            let valid_pci = app.settings_draft.native.backend == ComputeBackend::Cpu
                || pci_value.trim().is_empty()
                || app.set_vulkan_pci_device(&pci_value).is_ok();
            if valid_pci {
                let _ = app.save_settings();
            } else {
                let message = i18n::tr(lang, TextKey::InvalidPciShort);
                app.last_ui_error = Some(AppNotice::new(
                    NoticeCode::PciDeviceInvalid,
                    message.to_owned(),
                ));
            }
        }
        if ui.button(i18n::tr(lang, TextKey::Close)).clicked() {
            close = true;
        }
        if app.is_draft_dirty() {
            ui.weak(i18n::tr(lang, TextKey::UnsavedSettings));
        }
    });
    close
}
