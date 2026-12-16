//! Thin `eframe`/`egui` frontend.
//!
//! Views render immutable [`AppSnapshot`] values and emit [`AppIntent`] values
//! through [`IntentDispatcher`]. No view touches files, the network, secrets
//! storage, native helpers, or model runtimes.

pub mod fonts;
pub mod i18n;
mod settings_view;
mod transcript_view;

use std::time::Duration;

use eframe::egui;
use zeroize::{Zeroize, Zeroizing};

use crate::app::{AppCore, AppError, AppIntent, AppNotice, AppSnapshot, NoticeCode, PipelinePhase};
use crate::locale::UiLanguage;
use crate::settings::{
    AppSettings, AudioSourceConfig, ComputeBackend, ProviderSettings, ProviderSlot, SecretString,
    VulkanPciDevice,
};
use i18n::TextKey;

pub const REPAINT_INTERVAL_MS: u64 = 150;

/// Boundary between the GUI and the application model.
pub trait IntentDispatcher {
    fn dispatch(&mut self, intent: AppIntent) -> Result<(), AppError>;
    fn poll(&mut self) -> usize;
    fn snapshot(&self) -> AppSnapshot;
}

impl IntentDispatcher for AppCore {
    fn dispatch(&mut self, intent: AppIntent) -> Result<(), AppError> {
        AppCore::dispatch(self, intent)
    }

    fn poll(&mut self) -> usize {
        AppCore::poll(self)
    }

    fn snapshot(&self) -> AppSnapshot {
        AppCore::snapshot(self)
    }
}

/// GUI-local view state: form drafts, window visibility, and the transient
/// password field. The password buffer never enters snapshots or intents other
/// than a single write-only `SetProviderSecret`.
pub struct PrototypeApp<D: IntentDispatcher> {
    dispatcher: D,
    snapshot: AppSnapshot,
    settings_draft: AppSettings,
    draft_dirty: bool,
    show_settings: bool,
    selected_provider: ProviderSlot,
    secret_input: String,
    pci_device_input: String,
    fixture_input: String,
    loopback_device_input: String,
    last_ui_error: Option<AppNotice>,
    fonts_installed: bool,
    theme_preference: egui::ThemePreference,
}

impl<D: IntentDispatcher> PrototypeApp<D> {
    pub fn new(dispatcher: D) -> Self {
        let snapshot = dispatcher.snapshot();
        let settings_draft = snapshot.settings.settings.clone();
        let pci_device_input = settings_draft
            .native
            .vulkan_device
            .map_or_else(String::new, |device| device.to_string());
        let fixture_input = match &settings_draft.audio.source {
            AudioSourceConfig::WavFixture { fixture_name } => fixture_name.clone(),
            AudioSourceConfig::Microphone { .. } | AudioSourceConfig::SystemLoopback { .. } => {
                String::new()
            }
        };
        let loopback_device_input = match &settings_draft.audio.source {
            AudioSourceConfig::SystemLoopback {
                device_name: Some(name),
                ..
            } => name.clone(),
            _ => String::new(),
        };
        Self {
            dispatcher,
            snapshot,
            settings_draft,
            draft_dirty: false,
            show_settings: false,
            selected_provider: ProviderSlot::Primary,
            secret_input: String::new(),
            pci_device_input,
            fixture_input,
            loopback_device_input,
            last_ui_error: None,
            fonts_installed: false,
            theme_preference: egui::ThemePreference::System,
        }
    }

    pub fn language(&self) -> UiLanguage {
        self.settings_draft.ui.effective_language()
    }

    /// Update only the UI language over the saved snapshot. Any dirty settings
    /// draft and typed-but-unsaved API key remain intact.
    pub fn set_language(&mut self, language: Option<UiLanguage>) {
        self.settings_draft.ui.language = language;
        if let Err(error) = self.dispatcher.dispatch(AppIntent::SetUiLanguage(language)) {
            self.last_ui_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
        }
        self.sync();
    }

    pub fn set_theme(&mut self, theme: egui::ThemePreference) {
        self.theme_preference = theme;
    }

    pub fn snapshot(&self) -> &AppSnapshot {
        &self.snapshot
    }

    pub fn settings_draft(&self) -> &AppSettings {
        &self.settings_draft
    }

    pub fn is_draft_dirty(&self) -> bool {
        self.draft_dirty
    }

    fn mark_draft_dirty(&mut self) {
        self.draft_dirty = true;
    }

    pub fn secret_input_is_empty(&self) -> bool {
        self.secret_input.is_empty()
    }

    pub fn last_ui_error(&self) -> Option<String> {
        self.last_ui_error
            .as_ref()
            .map(|notice| i18n::notice_text(self.language(), notice.code, &notice.detail))
    }

    pub fn toggle_settings(&mut self) {
        if self.show_settings {
            self.close_settings();
        } else {
            self.show_settings = true;
        }
    }

    /// Close the settings window (X button, Close button, or header toggle)
    /// and wipe any typed-but-unsaved API key from heap memory.
    pub fn close_settings(&mut self) {
        self.show_settings = false;
        self.wipe_secret_input();
    }

    fn wipe_secret_input(&mut self) {
        self.secret_input.zeroize();
    }

    /// Explicitly add an optional provider slot to the draft.
    pub fn configure_provider(&mut self, slot: ProviderSlot) {
        let slot_mut = match slot {
            ProviderSlot::Primary => &mut self.settings_draft.translation.primary,
            ProviderSlot::Backup => &mut self.settings_draft.translation.backup,
        };
        if slot_mut.is_none() {
            *slot_mut = Some(ProviderSettings::for_slot(slot));
            self.draft_dirty = true;
        }
    }

    /// Explicitly remove an optional provider slot from the draft.
    pub fn remove_provider(&mut self, slot: ProviderSlot) {
        let slot_mut = match slot {
            ProviderSlot::Primary => &mut self.settings_draft.translation.primary,
            ProviderSlot::Backup => &mut self.settings_draft.translation.backup,
        };
        if slot_mut.take().is_some() {
            self.wipe_secret_input();
            self.draft_dirty = true;
        }
    }

    pub fn sync(&mut self) {
        self.dispatcher.poll();
        let latest = self.dispatcher.snapshot();
        if !self.draft_dirty {
            self.settings_draft = latest.settings.settings.clone();
            self.pci_device_input = self
                .settings_draft
                .native
                .vulkan_device
                .map_or_else(String::new, |device| device.to_string());
        }
        self.snapshot = latest;
    }

    pub fn toggle_pipeline(&mut self) {
        let intent = if self.snapshot.pipeline.can_stop {
            AppIntent::StopPipeline
        } else {
            AppIntent::StartPipeline
        };
        self.run_intent(intent);
    }

    pub fn select_microphone(&mut self, device_name: Option<String>) {
        self.run_intent(AppIntent::SelectAudioSource(
            AudioSourceConfig::Microphone { device_name },
        ));
    }

    pub fn select_wav_fixture(&mut self, fixture_name: String) {
        self.fixture_input.clone_from(&fixture_name);
        if fixture_name.trim().is_empty() {
            return;
        }
        self.run_intent(AppIntent::SelectAudioSource(
            AudioSourceConfig::WavFixture { fixture_name },
        ));
    }

    pub fn select_system_loopback(
        &mut self,
        device_name: Option<String>,
        consent_acknowledged: bool,
    ) {
        let source = AudioSourceConfig::SystemLoopback {
            device_name,
            consent_acknowledged,
        };
        self.settings_draft.audio.source = source.clone();
        self.draft_dirty = true;
        if consent_acknowledged {
            self.run_intent(AppIntent::SelectAudioSource(source));
        }
    }

    pub fn refresh_devices(&mut self) {
        self.run_intent(AppIntent::RefreshAudioDevices);
    }

    pub fn set_backend(&mut self, backend: ComputeBackend) {
        self.settings_draft.native.backend = backend;
        self.draft_dirty = true;
    }

    pub fn set_vulkan_pci_device(&mut self, bdf: &str) -> Result<(), String> {
        bdf.clone_into(&mut self.pci_device_input);
        if bdf.trim().is_empty() {
            self.settings_draft.native.vulkan_device = None;
            self.draft_dirty = true;
            return Ok(());
        }
        match VulkanPciDevice::from_bdf(bdf) {
            Ok(device) => {
                self.settings_draft.native.vulkan_device = Some(device);
                self.draft_dirty = true;
                Ok(())
            }
            Err(_) => Err(i18n::tr(self.language(), TextKey::InvalidPciShort).to_owned()),
        }
    }

    pub fn select_provider_slot(&mut self, slot: ProviderSlot) {
        if self.selected_provider != slot {
            self.wipe_secret_input();
            self.selected_provider = slot;
        }
    }

    pub fn save_settings(&mut self) -> Result<(), String> {
        if let Err(error) = self.dispatcher.dispatch(AppIntent::UpdateSettings(Box::new(
            self.settings_draft.clone(),
        ))) {
            let message =
                i18n::notice_text(self.language(), error.notice_code(), &error.to_string());
            self.last_ui_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
            return Err(message);
        }
        self.draft_dirty = false;
        self.wipe_secret_input();
        self.sync();
        Ok(())
    }

    /// Dispatch the write-only secret intent against the **saved** provider's
    /// `secret_name` and always zeroize the plaintext UI buffer, whether
    /// persistence succeeds or fails. Unsaved draft renames are never used.
    pub fn submit_secret(&mut self) -> Result<(), String> {
        let value = Zeroizing::new(std::mem::take(&mut self.secret_input));
        if value.is_empty() {
            return Err(i18n::tr(self.language(), TextKey::ApiKeyRequiredShort).to_owned());
        }
        let Some(secret_name) = self.saved_provider_secret_name() else {
            return Err(i18n::tr(self.language(), TextKey::ProviderMustBeSavedShort).to_owned());
        };
        let result = self
            .dispatcher
            .dispatch(AppIntent::SetProviderSecret {
                secret_name,
                value: SecretString::new(value.as_str()),
            })
            .map_err(|error| {
                self.last_ui_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
                i18n::notice_text(self.language(), error.notice_code(), &error.to_string())
            });
        self.sync();
        result
    }

    pub fn clear_secret(&mut self) -> Result<(), String> {
        self.wipe_secret_input();
        let Some(secret_name) = self.saved_provider_secret_name() else {
            return Err(i18n::tr(self.language(), TextKey::ProviderMustBeSavedShort).to_owned());
        };
        let result = self
            .dispatcher
            .dispatch(AppIntent::ClearProviderSecret { secret_name })
            .map_err(|error| {
                self.last_ui_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
                i18n::notice_text(self.language(), error.notice_code(), &error.to_string())
            });
        self.sync();
        result
    }

    /// The secret entry name from the last **saved** settings snapshot, never
    /// an unsaved draft rename.
    fn saved_provider_secret_name(&self) -> Option<String> {
        let slot = self.selected_provider;
        match slot {
            ProviderSlot::Primary => self.snapshot.settings.settings.translation.primary.as_ref(),
            ProviderSlot::Backup => self.snapshot.settings.settings.translation.backup.as_ref(),
        }
        .map(|provider| provider.secret_name.clone())
    }

    pub(crate) fn secret_entry_unsaved_rename(&self) -> Option<String> {
        let slot = self.selected_provider;
        let draft_name = match slot {
            ProviderSlot::Primary => self.settings_draft.translation.primary.as_ref(),
            ProviderSlot::Backup => self.settings_draft.translation.backup.as_ref(),
        }
        .map(|provider| provider.secret_name.as_str())?;
        let saved_name = self.saved_provider_secret_name()?;
        (draft_name != saved_name).then_some(saved_name)
    }

    pub(crate) fn run_intent(&mut self, intent: AppIntent) {
        if let Err(error) = self.dispatcher.dispatch(intent) {
            self.last_ui_error = Some(AppNotice::new(error.notice_code(), error.to_string()));
        }
        self.sync();
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        let lang = self.language();
        ui.horizontal_wrapped(|ui| {
            let button_label = if self.snapshot.pipeline.can_stop {
                i18n::tr(lang, TextKey::Stop)
            } else if self.snapshot.pipeline.phase == PipelinePhase::Starting {
                i18n::tr(lang, TextKey::StartingShort)
            } else {
                i18n::tr(lang, TextKey::Start)
            };
            let enabled = self.snapshot.pipeline.can_start || self.snapshot.pipeline.can_stop;
            if ui
                .add_enabled(enabled, egui::Button::new(button_label))
                .clicked()
            {
                self.toggle_pipeline();
            }

            let phase = self.snapshot.pipeline.phase;
            let badge_color = match phase {
                PipelinePhase::Running => egui::Color32::from_rgb(45, 120, 70),
                PipelinePhase::Failed => egui::Color32::from_rgb(150, 55, 55),
                PipelinePhase::Starting | PipelinePhase::Stopping => {
                    egui::Color32::from_rgb(135, 105, 35)
                }
                PipelinePhase::Idle => ui.visuals().faint_bg_color,
            };
            egui::Frame::new()
                .fill(badge_color)
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(i18n::phase_text(lang, phase)).strong());
                });

            let native = &self.snapshot.settings.settings.native;
            ui.label(format!(
                "{}: {}",
                i18n::tr(lang, TextKey::BackendLabel),
                i18n::backend_summary(lang, native.backend, native.vulkan_device)
            ));

            let source_label = match &self.snapshot.audio.source {
                AudioSourceConfig::Microphone { device_name } => device_name
                    .clone()
                    .unwrap_or_else(|| i18n::tr(lang, TextKey::DefaultMicrophone).to_owned()),
                AudioSourceConfig::WavFixture { fixture_name } => {
                    format!("WAV: {fixture_name}")
                }
                AudioSourceConfig::SystemLoopback { .. } => {
                    i18n::tr(lang, TextKey::LoopbackRadio).to_owned()
                }
            };
            ui.label(format!(
                "{}: {source_label}",
                i18n::tr(lang, TextKey::InputLabel)
            ));
            if ui.button(i18n::tr(lang, TextKey::RefreshMics)).clicked() {
                self.refresh_devices();
            }

            self.render_theme_selector(ui, lang);
            self.render_language_selector(ui, lang);

            if ui.button(i18n::tr(lang, TextKey::Settings)).clicked() {
                self.toggle_settings();
            }
        });
    }

    fn render_theme_selector(&mut self, ui: &mut egui::Ui, lang: UiLanguage) {
        let current_theme_label = match self.theme_preference {
            egui::ThemePreference::Light => i18n::tr(lang, TextKey::LightTheme),
            egui::ThemePreference::Dark => i18n::tr(lang, TextKey::DarkTheme),
            egui::ThemePreference::System => i18n::tr(lang, TextKey::SystemDefault),
        };
        egui::ComboBox::from_label(format!("{}:", i18n::tr(lang, TextKey::ThemeLabel)))
            .selected_text(current_theme_label)
            .show_ui(ui, |ui| {
                for (pref, key) in [
                    (egui::ThemePreference::System, TextKey::SystemDefault),
                    (egui::ThemePreference::Light, TextKey::LightTheme),
                    (egui::ThemePreference::Dark, TextKey::DarkTheme),
                ] {
                    if ui
                        .selectable_label(self.theme_preference == pref, i18n::tr(lang, key))
                        .clicked()
                    {
                        self.set_theme(pref);
                    }
                }
            });
    }

    fn render_language_selector(&mut self, ui: &mut egui::Ui, lang: UiLanguage) {
        let saved_language = self.snapshot.settings.settings.ui.language;
        let current_lang_label = match saved_language {
            None => i18n::tr(lang, TextKey::SystemDefault).to_owned(),
            Some(language) => language_endonym(language).to_owned(),
        };
        egui::ComboBox::from_label(format!("{}:", i18n::tr(lang, TextKey::Language)))
            .selected_text(current_lang_label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        saved_language.is_none(),
                        i18n::tr(lang, TextKey::SystemDefault),
                    )
                    .clicked()
                {
                    self.set_language(None);
                }
                for language in UiLanguage::ALL {
                    if ui
                        .selectable_label(
                            saved_language == Some(language),
                            language_endonym(language),
                        )
                        .clicked()
                    {
                        self.set_language(Some(language));
                    }
                }
            });
    }

    fn render_error_banner(&mut self, ui: &mut egui::Ui) {
        let lang = self.language();
        if let Some(error) = &self.snapshot.pipeline.error {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "{}: {}",
                        i18n::tr(lang, TextKey::PipelineErrorPrefix),
                        i18n::notice_text(lang, error.code, &error.detail)
                    ))
                    .color(egui::Color32::from_rgb(225, 100, 100)),
                )
                .wrap(),
            );
        }
        if let Some(notice) = self.last_ui_error.clone() {
            let text = format!(
                "{}: {}",
                i18n::tr(lang, TextKey::ActionErrorPrefix),
                i18n::notice_text(lang, notice.code, &notice.detail)
            );
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text).color(egui::Color32::from_rgb(225, 160, 80)),
                    )
                    .wrap(),
                );
                if ui.small_button(i18n::tr(lang, TextKey::Dismiss)).clicked() {
                    self.last_ui_error = None;
                }
            });
        }
        let mut dismissed_notice = None;
        for (index, notice) in self.snapshot.notices.iter().enumerate() {
            let text = format!(
                "{}: {}",
                i18n::tr(lang, TextKey::NoticePrefix),
                i18n::notice_text(lang, notice.code, &notice.detail)
            );
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(text).wrap());
                if ui.small_button("x").clicked() {
                    dismissed_notice = Some(index);
                }
            });
        }
        if let Some(index) = dismissed_notice {
            self.run_intent(AppIntent::DismissNotice(index));
        }
    }

    /// Poll the application model and report whether another repaint must be
    /// scheduled. `Starting`, `Running`, and `Stopping` all schedule repaints
    /// even though `can_stop` is false during `Stopping`, so an asynchronous
    /// `Stopped` event drains without requiring user input.
    fn poll_and_should_repaint(&mut self) -> bool {
        self.sync();
        self.snapshot.pipeline.phase.is_active()
    }
}

impl<D: IntentDispatcher> eframe::App for PrototypeApp<D> {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.poll_and_should_repaint() {
            ctx.request_repaint_after(Duration::from_millis(REPAINT_INTERVAL_MS));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.fonts_installed {
            fonts::install_fonts(ui.ctx());
            self.fonts_installed = true;
        }
        ui.ctx().set_theme(self.theme_preference);
        let lang = self.language();

        egui::Panel::top("prototype-header").show(ui, |ui| {
            self.render_header(ui);
            self.render_error_banner(ui);
        });

        egui::Panel::left("prototype-speakers")
            .resizable(true)
            .default_size(190.0)
            .min_size(140.0)
            .max_size(320.0)
            .show(ui, |ui| {
                ui.heading(i18n::tr(lang, TextKey::Speakers));
                if self.snapshot.speakers.is_empty() {
                    ui.weak(i18n::tr(lang, TextKey::NoSpeakerActivity));
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for speaker in &self.snapshot.speakers {
                        ui.group(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(i18n::speaker_label(lang, &speaker.label))
                                        .strong(),
                                )
                                .wrap(),
                            );
                            ui.weak(format!(
                                "{} {}",
                                i18n::tr(lang, TextKey::Slot),
                                speaker.slot
                            ));
                            if let Some(confidence) = speaker.last_confidence {
                                ui.weak(format!(
                                    "{}: {:.0}%",
                                    i18n::tr(lang, TextKey::Confidence),
                                    confidence * 100.0
                                ));
                            }
                            ui.weak(format!(
                                "{} {}",
                                speaker.utterance_count,
                                i18n::tr(lang, TextKey::UtterancesUnit)
                            ));
                        });
                    }
                });
            });

        egui::CentralPanel::default_margins().show(ui, |ui| {
            ui.heading(i18n::tr(lang, TextKey::TranscriptHeading));
            ui.weak(i18n::tr(lang, TextKey::TranscriptSubtitle));
            ui.separator();
            transcript_view::render_transcript(ui, &self.snapshot.utterances, lang);
        });

        if self.show_settings {
            let mut open = true;
            let mut close_requested = false;
            let max_width = (ui.available_width() - 24.0).max(300.0);
            let max_height = (ui.available_height() - 24.0).max(360.0);
            egui::Window::new(i18n::tr(lang, TextKey::Settings))
                .open(&mut open)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .default_width(540.0_f32.min(max_width))
                .max_width(max_width)
                .default_height(580.0_f32.min(max_height))
                .min_height(320.0)
                .max_height(max_height)
                .show(ui.ctx(), |ui| {
                    close_requested = settings_view::render_settings(self, ui);
                });
            if !open || close_requested {
                self.close_settings();
            }
        }
    }
}

fn language_endonym(language: UiLanguage) -> &'static str {
    match language {
        UiLanguage::English => "English",
        UiLanguage::Russian => "Русский",
        UiLanguage::Korean => "한국어",
    }
}

impl<D: IntentDispatcher> Drop for PrototypeApp<D> {
    fn drop(&mut self) {
        self.wipe_secret_input();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::settings::ProviderProtocol;

    struct RecordingDispatcher {
        snapshot: AppSnapshot,
        intents: Vec<AppIntent>,
        fail_next: bool,
    }

    impl RecordingDispatcher {
        fn new() -> Self {
            Self {
                snapshot: AppSnapshot::empty_for_test(&AppSettings::default()),
                intents: Vec::new(),
                fail_next: false,
            }
        }
    }

    impl IntentDispatcher for RecordingDispatcher {
        fn dispatch(&mut self, intent: AppIntent) -> Result<(), AppError> {
            if self.fail_next {
                self.fail_next = false;
                return Err(AppError::invalid(
                    NoticeCode::OperationFailed,
                    "simulated write failure",
                ));
            }
            match &intent {
                AppIntent::StartPipeline => {
                    self.snapshot.pipeline.phase = PipelinePhase::Running;
                    self.snapshot.pipeline.can_start = false;
                    self.snapshot.pipeline.can_stop = true;
                }
                AppIntent::StopPipeline => {
                    self.snapshot.pipeline.phase = PipelinePhase::Idle;
                    self.snapshot.pipeline.can_start = true;
                    self.snapshot.pipeline.can_stop = false;
                }
                AppIntent::UpdateSettings(settings) => {
                    self.snapshot.settings.settings = settings.as_ref().clone();
                }
                AppIntent::SetUiLanguage(language) => {
                    self.snapshot.settings.settings.ui.language = *language;
                }
                AppIntent::SetProviderSecret { secret_name, .. } => {
                    if let Some(provider) = self
                        .snapshot
                        .settings
                        .providers
                        .iter_mut()
                        .find(|status| status.secret_name == *secret_name)
                    {
                        provider.secret_configured = true;
                    }
                }
                AppIntent::ClearProviderSecret { secret_name } => {
                    if let Some(provider) = self
                        .snapshot
                        .settings
                        .providers
                        .iter_mut()
                        .find(|status| status.secret_name == *secret_name)
                    {
                        provider.secret_configured = false;
                    }
                }
                _ => {}
            }
            self.intents.push(intent);
            Ok(())
        }

        fn poll(&mut self) -> usize {
            0
        }

        fn snapshot(&self) -> AppSnapshot {
            self.snapshot.clone()
        }
    }

    #[test]
    fn start_stop_transitions_emit_expected_intents() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        app.toggle_pipeline();
        assert_eq!(app.snapshot().pipeline.phase, PipelinePhase::Running);
        app.toggle_pipeline();
        assert_eq!(app.snapshot().pipeline.phase, PipelinePhase::Idle);
        assert_eq!(
            app.dispatcher.intents,
            vec![AppIntent::StartPipeline, AppIntent::StopPipeline]
        );
    }

    #[test]
    fn settings_draft_isolates_edits_until_saved() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        app.set_backend(ComputeBackend::Cpu);
        assert!(app.is_draft_dirty());
        assert_eq!(
            app.snapshot().settings.settings.native.backend,
            ComputeBackend::Vulkan
        );
        app.save_settings().unwrap();
        assert!(!app.is_draft_dirty());
        assert_eq!(
            app.snapshot().settings.settings.native.backend,
            ComputeBackend::Cpu
        );
    }

    #[test]
    fn failed_settings_save_keeps_draft_and_reports_error() {
        let mut dispatcher = RecordingDispatcher::new();
        dispatcher.fail_next = true;
        let mut app = PrototypeApp::new(dispatcher);
        app.set_backend(ComputeBackend::Cpu);
        assert!(app.save_settings().is_err());
        assert!(app.is_draft_dirty());
        assert_eq!(app.settings_draft().native.backend, ComputeBackend::Cpu);
        assert!(app.last_ui_error().is_some());
    }

    fn dispatcher_with_saved_primary() -> RecordingDispatcher {
        let mut dispatcher = RecordingDispatcher::new();
        let mut provider = ProviderSettings::for_slot(ProviderSlot::Primary);
        provider.base_url = "https://api.openai.com/v1".to_owned();
        provider.model = "gpt-4o-mini".to_owned();
        dispatcher.snapshot.settings.settings.translation.primary = Some(provider);
        dispatcher
            .snapshot
            .settings
            .providers
            .push(crate::app::ProviderSnapshot {
                slot: ProviderSlot::Primary,
                protocol: ProviderProtocol::OpenAiChatCompletions,
                base_url: "https://api.openai.com/v1".to_owned(),
                model: "gpt-4o-mini".to_owned(),
                secret_name: "translation.primary".to_owned(),
                secret_configured: false,
                validation_error: None,
            });
        dispatcher
    }

    #[test]
    fn secret_submission_clears_plaintext_buffer_even_on_failure() {
        let mut app = PrototypeApp::new(dispatcher_with_saved_primary());
        app.secret_input = "sk-gui-typed-secret".to_owned();
        app.submit_secret().unwrap();
        assert!(app.secret_input_is_empty());
        assert!(app.snapshot().settings.providers[0].secret_configured);
        assert!(app.dispatcher.intents.iter().any(|intent| matches!(
            intent,
            AppIntent::SetProviderSecret { secret_name, .. } if secret_name == "translation.primary"
        )));
        assert!(!format!("{:?}", app.snapshot()).contains("sk-gui-typed-secret"));
        assert!(!format!("{:?}", app.dispatcher.intents).contains("sk-gui-typed-secret"));

        app.dispatcher.fail_next = true;
        app.secret_input = "sk-second-secret".to_owned();
        assert!(app.submit_secret().is_err());
        assert!(app.secret_input_is_empty());
    }

    #[test]
    fn header_language_change_preserves_dirty_draft_and_typed_secret() {
        let mut app = PrototypeApp::new(dispatcher_with_saved_primary());
        app.settings_draft
            .translation
            .primary
            .as_mut()
            .unwrap()
            .base_url = "https://draft.example.com/v1".to_owned();
        app.mark_draft_dirty();
        app.secret_input = "sk-typed-but-unsaved".to_owned();

        app.set_language(Some(UiLanguage::Russian));

        assert_eq!(app.language(), UiLanguage::Russian);
        assert!(
            app.is_draft_dirty(),
            "dirty provider draft must remain dirty"
        );
        assert_eq!(app.secret_input, "sk-typed-but-unsaved");
        assert_eq!(
            app.settings_draft()
                .translation
                .primary
                .as_ref()
                .unwrap()
                .base_url,
            "https://draft.example.com/v1"
        );
        assert_eq!(
            app.snapshot()
                .settings
                .settings
                .translation
                .primary
                .as_ref()
                .unwrap()
                .base_url,
            "https://api.openai.com/v1",
            "dirty provider draft must not be persisted by a language switch"
        );
        assert_eq!(
            app.snapshot().settings.settings.ui.language,
            Some(UiLanguage::Russian)
        );
        assert!(!app.dispatcher.intents.iter().any(|intent| matches!(
            intent,
            AppIntent::UpdateSettings(_) | AppIntent::SetProviderSecret { .. }
        )));
    }

    #[test]
    fn switching_provider_slots_clears_typed_secret() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        app.secret_input = "sk-for-primary".to_owned();
        app.select_provider_slot(ProviderSlot::Backup);
        assert!(app.secret_input_is_empty());
        assert!(app.saved_provider_secret_name().is_none());
    }

    #[test]
    fn unrelated_save_does_not_create_unconfigured_provider() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        assert!(app.settings_draft().translation.primary.is_none());
        app.set_backend(ComputeBackend::Cpu);
        app.save_settings().unwrap();
        assert!(app.settings_draft().translation.primary.is_none());
        assert!(
            app.snapshot()
                .settings
                .settings
                .translation
                .primary
                .is_none()
        );
        assert_eq!(app.saved_provider_secret_name(), None);
    }

    #[test]
    fn configure_and_remove_provider_are_explicit_actions() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        app.configure_provider(ProviderSlot::Backup);
        assert!(app.is_draft_dirty());
        let draft = app.settings_draft().translation.backup.as_ref().unwrap();
        assert_eq!(draft.secret_name, "translation.backup");
        app.save_settings().unwrap();
        assert_eq!(
            app.saved_provider_secret_name(),
            None,
            "primary was never configured"
        );

        app.select_provider_slot(ProviderSlot::Backup);
        assert_eq!(
            app.saved_provider_secret_name().as_deref(),
            Some("translation.backup")
        );
        app.secret_input = "sk-unsaved-backup".to_owned();
        app.remove_provider(ProviderSlot::Backup);
        assert!(app.settings_draft().translation.backup.is_none());
        assert!(app.secret_input_is_empty());
    }

    #[test]
    fn secret_write_and_clear_target_saved_name_not_unsaved_draft_name() {
        let mut app = PrototypeApp::new(dispatcher_with_saved_primary());
        app.secret_input = "sk-initial".to_owned();
        app.submit_secret().unwrap();
        assert!(app.snapshot().settings.providers[0].secret_configured);

        // Rename the secret entry in the draft without saving settings.
        app.settings_draft
            .translation
            .primary
            .as_mut()
            .unwrap()
            .secret_name = "unsaved.custom.name".to_owned();
        app.mark_draft_dirty();
        assert_eq!(
            app.secret_entry_unsaved_rename().as_deref(),
            Some("translation.primary")
        );

        app.secret_input = "sk-renamed-draft".to_owned();
        app.submit_secret().unwrap();
        app.secret_input = "sk-to-clear".to_owned();
        app.clear_secret().unwrap();

        assert!(app.secret_input_is_empty());
        assert!(!app.snapshot().settings.providers[0].secret_configured);
        let secret_intents: Vec<&AppIntent> = app
            .dispatcher
            .intents
            .iter()
            .filter(|intent| {
                matches!(
                    intent,
                    AppIntent::SetProviderSecret { .. } | AppIntent::ClearProviderSecret { .. }
                )
            })
            .collect();
        assert_eq!(secret_intents.len(), 3);
        for intent in secret_intents {
            let (AppIntent::SetProviderSecret {
                secret_name: name, ..
            }
            | AppIntent::ClearProviderSecret { secret_name: name }) = intent
            else {
                unreachable!()
            };
            assert_eq!(name, "translation.primary");
        }
        assert!(!format!("{:?}", app.dispatcher.intents).contains("sk-"));
    }

    #[test]
    fn all_settings_close_paths_and_drop_wipe_secret_buffer() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        app.toggle_settings();
        assert!(app.show_settings);
        app.secret_input = "sk-close-via-header".to_owned();
        let capacity = app.secret_input.capacity();
        app.toggle_settings();
        assert!(!app.show_settings);
        assert!(app.secret_input_is_empty());
        assert_eq!(app.secret_input.capacity(), capacity, "zeroized in place");

        app.toggle_settings();
        app.secret_input = "sk-close-via-x-or-button".to_owned();
        app.close_settings();
        assert!(!app.show_settings);
        assert!(app.secret_input_is_empty());

        app.toggle_settings();
        app.secret_input = "sk-drop-secret".to_owned();
        drop(app);
    }

    #[test]
    fn invalid_pci_device_input_is_rejected_without_mutating_draft() {
        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        assert!(app.set_vulkan_pci_device("not-a-bdf").is_err());
        assert!(app.settings_draft().native.vulkan_device.is_none());
        app.set_vulkan_pci_device("0000:03:00.0").unwrap();
        assert_eq!(
            app.settings_draft()
                .native
                .vulkan_device
                .unwrap()
                .to_string(),
            "0000:03:00.0"
        );
    }

    #[test]
    fn repaint_scheduling_covers_starting_running_and_stopping() {
        assert!(PipelinePhase::Starting.is_active());
        assert!(PipelinePhase::Running.is_active());
        assert!(PipelinePhase::Stopping.is_active());
        assert!(!PipelinePhase::Idle.is_active());
        assert!(!PipelinePhase::Failed.is_active());

        let mut app = PrototypeApp::new(RecordingDispatcher::new());
        assert!(!app.poll_and_should_repaint());
        app.dispatcher.snapshot.pipeline.phase = PipelinePhase::Stopping;
        app.dispatcher.snapshot.pipeline.can_stop = false;
        assert!(app.poll_and_should_repaint());
        app.dispatcher.snapshot.pipeline.phase = PipelinePhase::Starting;
        app.dispatcher.snapshot.pipeline.can_stop = true;
        assert!(app.poll_and_should_repaint());
        app.dispatcher.snapshot.pipeline.phase = PipelinePhase::Idle;
        assert!(!app.poll_and_should_repaint());
    }

    #[derive(Default)]
    struct DelayedStopRuntime {
        events: Option<std::sync::mpsc::Sender<crate::ports::PipelineEvent>>,
        stream_id: Option<crate::domain::StreamId>,
    }

    impl crate::ports::PipelineRuntime for DelayedStopRuntime {
        fn start(
            &mut self,
            config: crate::ports::PipelineLaunchConfig,
            events: std::sync::mpsc::Sender<crate::ports::PipelineEvent>,
        ) -> Result<(), crate::ports::PortError> {
            self.stream_id = Some(config.stream_id);
            self.events = Some(events);
            Ok(())
        }

        fn stop(&mut self) -> Result<(), crate::ports::PortError> {
            if let (Some(events), Some(stream_id)) = (self.events.take(), self.stream_id) {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(40));
                    let _ = events.send(crate::ports::PipelineEvent::Stopped { stream_id });
                });
            }
            Ok(())
        }
    }

    struct CountingDispatcher<D: IntentDispatcher> {
        inner: D,
        polls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<D: IntentDispatcher> IntentDispatcher for CountingDispatcher<D> {
        fn dispatch(&mut self, intent: AppIntent) -> Result<(), AppError> {
            self.inner.dispatch(intent)
        }

        fn poll(&mut self) -> usize {
            self.polls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.poll()
        }

        fn snapshot(&self) -> AppSnapshot {
            self.inner.snapshot()
        }
    }

    fn test_model_spec(role: crate::settings::ModelRole) -> crate::settings::ModelArtifactSpec {
        crate::settings::ModelArtifactSpec {
            id: format!("gui-test-{role:?}"),
            role,
            repository: "owner/models".to_owned(),
            revision: "d".repeat(40),
            remote_path: "model.gguf".to_owned(),
            local_filename: format!("{role:?}.gguf"),
            byte_size: 64,
            sha256: "e".repeat(64),
            encoder_family: (role == crate::settings::ModelRole::Embeddings)
                .then(|| crate::domain::EncoderFamily::new("campplus-200k").unwrap()),
        }
    }

    #[test]
    fn idle_gui_in_stopping_keeps_polling_until_async_stopped_arrives() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::app::AppCore;
        use crate::paths::AppPaths;
        use crate::settings::{ComputeBackend, ModelRole, SecretsStore, SettingsStore};
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let paths = AppPaths::under_var_root(dir.path().join("var"));
        paths.ensure_directories().unwrap();
        let mut settings_store = SettingsStore::load(&paths.settings_file);
        settings_store
            .update(|settings| {
                settings.native.backend = ComputeBackend::Cpu;
                settings.models.diarization = Some(test_model_spec(ModelRole::Diarization));
                settings.models.stt = Some(test_model_spec(ModelRole::SpeechToText));
                settings.models.embeddings = Some(test_model_spec(ModelRole::Embeddings));
                Ok(())
            })
            .unwrap();
        let secrets = SecretsStore::load(&paths.secrets_file);
        let core = AppCore::new(
            paths,
            settings_store,
            secrets,
            Box::new(DelayedStopRuntime::default()),
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let mut app = PrototypeApp::new(CountingDispatcher {
            inner: core,
            polls: polls.clone(),
        });

        app.toggle_pipeline();
        assert_eq!(app.snapshot().pipeline.phase, PipelinePhase::Running);
        app.toggle_pipeline();
        assert_eq!(app.snapshot().pipeline.phase, PipelinePhase::Stopping);
        assert!(!app.snapshot().pipeline.can_stop);

        let polls_at_stop = polls.load(Ordering::Relaxed);
        assert!(
            app.poll_and_should_repaint(),
            "Stopping must schedule repaints even though can_stop is false"
        );

        // No clicks or pointer movement: only the scheduled logic ticks run.
        let mut completed = false;
        for _ in 0..100 {
            if !app.poll_and_should_repaint() {
                completed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            completed,
            "asynchronous Stopped must complete without input"
        );
        assert_eq!(app.snapshot().pipeline.phase, PipelinePhase::Idle);
        assert_eq!(app.snapshot().pipeline.active_stream, None);
        assert!(polls.load(Ordering::Relaxed) > polls_at_stop + 1);
    }
}
