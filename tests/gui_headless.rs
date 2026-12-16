//! Headless `egui_kittest` GUI verification: EN/RU/KO glyph coverage (the
//! harness panics on any missing glyph), light/dark screenshots, long-text
//! wrapping, settings layout, button bounds, and typed intent mapping.
//! Uses deterministic fake runtimes only; no GPU or window is created.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::mpsc;

use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use prototype_1::app::{AppCore, AppIntent, AppNotice, NoticeCode};
use prototype_1::domain::{
    EncoderFamily, IdentityId, RegisteredSpeaker, SpeakerAttribution, SpeakerSlot, StreamId,
    TimeSpan, UtteranceId,
};
use prototype_1::gui::PrototypeApp;
use prototype_1::locale::UiLanguage;
use prototype_1::paths::AppPaths;
use prototype_1::ports::{
    AudioDeviceInfo, AudioInputPort, AudioStreamConfig, PipelineEvent, PipelineLaunchConfig,
    PipelineRuntime, PortError, VoiceEmbedding,
};
use prototype_1::settings::{
    AppSettings, ComputeBackend, ModelArtifactSpec, ModelRole, SecretsStore, SettingsStore,
};
use tempfile::tempdir;

#[derive(Default)]
struct HeadlessRuntime {
    events: Option<mpsc::Sender<PipelineEvent>>,
    stream_id: Option<StreamId>,
}

impl PipelineRuntime for HeadlessRuntime {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        self.stream_id = Some(config.stream_id);
        self.events = Some(events);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), PortError> {
        if let (Some(events), Some(stream_id)) = (&self.events, self.stream_id) {
            let _ = events.send(PipelineEvent::Stopped { stream_id });
        }
        Ok(())
    }
}

struct FakeAudio;

impl AudioInputPort for FakeAudio {
    fn list_microphones(&self) -> Result<Vec<AudioDeviceInfo>, PortError> {
        Ok(vec![AudioDeviceInfo {
            id: "mic-1".to_owned(),
            name: "Virtual Mix".to_owned(),
            is_default: true,
        }])
    }

    fn open_stream(
        &self,
        _config: AudioStreamConfig,
        _cancellation: prototype_1::ports::CancellationToken,
    ) -> Result<Box<dyn prototype_1::ports::AudioStream>, PortError> {
        Err(PortError::Unavailable("headless".to_owned()))
    }
}

fn model_spec(role: ModelRole) -> ModelArtifactSpec {
    ModelArtifactSpec {
        id: format!("headless-{role:?}"),
        role,
        repository: "headless/models".to_owned(),
        revision: "1".repeat(40),
        remote_path: "model.gguf".to_owned(),
        local_filename: format!("{role:?}.gguf"),
        byte_size: 256,
        sha256: "2".repeat(64),
        encoder_family: (role == ModelRole::Embeddings)
            .then(|| EncoderFamily::new("campplus-headless").unwrap()),
    }
}

fn seed_running_transcript(core: &mut AppCore) {
    core.dispatch(AppIntent::StartPipeline).unwrap();
    let stream = core.snapshot().pipeline.active_stream.unwrap();
    let family = EncoderFamily::new("campplus-headless").unwrap();
    let samples = [
        (
            "Alice",
            "The quarterly review covered localization quality, long Russian and Korean strings, and bounded audio queues across the real-time pipeline.",
            "Ежеквартальный обзор охватил качество локализации, длинные русские и корейские строки, а также ограниченные очереди звука в конвейере реального времени.",
        ),
        (
            "Борис",
            "Проверяем, чтобы ни одна кнопка не обрезалась, а текст корректно переносился на новую строку даже в узком окне приложения.",
            "버튼이 잘리지 않고 좁은 창에서도 텍스트가 올바르게 줄바꿈되는지 확인합니다.",
        ),
        (
            "김민수",
            "실시간 화자 분리와 번역 품질을 확인하기 위한 긴 한국어 문장입니다. 겹침 구간에서는 절대로 화자를 추측하지 않습니다.",
            "This is a long Korean sentence used to verify real-time speaker attribution and translation wrapping without guessing identities during overlap.",
        ),
    ];
    for (index, (name, source, target)) in samples.iter().enumerate() {
        let id = UtteranceId(index as u64 + 1);
        let slot = SpeakerSlot::new(u8::try_from(index).unwrap()).unwrap();
        let start = index as u64 * 4_000;
        core.apply_event(PipelineEvent::UtteranceDetected {
            stream_id: stream,
            id,
            span: TimeSpan {
                start_ms: start,
                end_ms: start + 2_800,
            },
        });
        if index == 2 {
            core.apply_event(PipelineEvent::AttributionUpdated {
                stream_id: stream,
                id,
                attribution: SpeakerAttribution::overlapping(
                    vec![SpeakerSlot::new(0).unwrap(), SpeakerSlot::new(1).unwrap()],
                    0.92,
                )
                .unwrap(),
            });
        } else {
            core.apply_event(PipelineEvent::IdentityMatched {
                stream_id: stream,
                id,
                speaker: RegisteredSpeaker::new(
                    slot,
                    IdentityId(index as u64 + 1),
                    *name,
                    family.clone(),
                    0.94,
                )
                .unwrap(),
            });
        }
        core.apply_event(PipelineEvent::EmbeddingCompleted {
            stream_id: stream,
            embedding: VoiceEmbedding {
                utterance_id: id,
                encoder_family: family.clone(),
                vector: vec![0.1, 0.2, 0.3],
            },
        });
        core.apply_event(PipelineEvent::SttCompleted {
            stream_id: stream,
            id,
            text: (*source).to_owned(),
        });
        core.apply_event(PipelineEvent::TranslationCompleted {
            stream_id: stream,
            id,
            text: (*target).to_owned(),
        });
    }
    // Add an uncertain short utterance to show honest uncertainty badges.
    let id = UtteranceId(4);
    core.apply_event(PipelineEvent::UtteranceDetected {
        stream_id: stream,
        id,
        span: TimeSpan {
            start_ms: 13_000,
            end_ms: 13_500,
        },
    });
    core.apply_event(PipelineEvent::SttCompleted {
        stream_id: stream,
        id,
        text: "Короткая реплика без уверенной идентификации.".to_owned(),
    });
    core.apply_event(PipelineEvent::IdentityUnresolved {
        stream_id: stream,
        id,
        slot: SpeakerSlot::new(1).unwrap(),
        best_confidence: Some(0.41),
    });
}

fn build_app(language: UiLanguage, running: bool) -> (PrototypeApp<AppCore>, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let paths = AppPaths::under_var_root(dir.path().join("var"));
    paths.ensure_directories().unwrap();
    let mut settings_store = SettingsStore::load(&paths.settings_file);
    settings_store
        .update(|settings: &mut AppSettings| {
            settings.ui.language = Some(language);
            settings.native.backend = ComputeBackend::Cpu;
            settings.models.diarization = Some(model_spec(ModelRole::Diarization));
            settings.models.stt = Some(model_spec(ModelRole::SpeechToText));
            settings.models.embeddings = Some(model_spec(ModelRole::Embeddings));
            Ok(())
        })
        .unwrap();
    let secrets = SecretsStore::load(&paths.secrets_file);
    let mut core = AppCore::with_audio_input(
        paths,
        settings_store,
        secrets,
        Box::new(HeadlessRuntime::default()),
        Some(Box::new(FakeAudio)),
    );
    core.dispatch(AppIntent::RefreshAudioDevices).unwrap();

    if running {
        seed_running_transcript(&mut core);
    } else {
        core.apply_event(PipelineEvent::Error {
            stream_id: StreamId(0),
            message: "native helper not integrated in headless fixture".to_owned(),
        });
        let _ = AppNotice::new(NoticeCode::SettingsRecovered, "synthetic recovery");
    }

    (PrototypeApp::new(core), dir)
}

fn snapshot_dir() -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_controls_within_viewport(
    harness: &Harness<'_, PrototypeApp<AppCore>>,
    width: f32,
    height: f32,
) {
    let buttons: Vec<_> = harness
        .get_all_by_role(egui::accesskit::Role::Button)
        .collect();
    assert!(buttons.len() >= 3, "expected visible buttons in header");
    for button in buttons {
        let rect = button.rect();
        assert!(
            rect.min.x >= -1.0
                && rect.min.y >= -1.0
                && rect.max.x <= width + 1.0
                && rect.max.y <= height + 1.0,
            "button rect {rect:?} escaped viewport {width}x{height}"
        );
    }
}

#[test]
fn localized_main_and_settings_screenshots_have_no_missing_glyphs_or_clipped_buttons() {
    let cases = [
        (UiLanguage::English, "en"),
        (UiLanguage::Russian, "ru"),
        (UiLanguage::Korean, "ko"),
    ];
    let out = snapshot_dir();

    for (language, code) in cases {
        for (theme, theme_name) in [(egui::Theme::Dark, "dark"), (egui::Theme::Light, "light")] {
            let (app, _dir) = build_app(language, true);
            let mut harness = Harness::builder()
                .with_size(egui::vec2(1120.0, 720.0))
                .with_theme(theme)
                .build_eframe(|_cc| app);
            harness.run();
            assert_controls_within_viewport(&harness, 1120.0, 720.0);
            let image = harness.render().unwrap();
            image
                .save(out.join(format!("gui-{code}-{theme_name}.png")))
                .unwrap();

            // Open Settings through the localized button via AccessKit.
            let settings_label = match language {
                UiLanguage::English => "Settings",
                UiLanguage::Russian => "Настройки",
                UiLanguage::Korean => "설정",
            };
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, settings_label)
                .click();
            harness.run();
            assert_eq!(
                harness.state().snapshot().settings.settings.ui.language,
                Some(language)
            );
            let settings_image = harness.render().unwrap();
            settings_image
                .save(out.join(format!("gui-{code}-settings-{theme_name}.png")))
                .unwrap();
        }
    }
}

#[test]
fn narrow_viewport_wraps_long_localized_text_without_horizontal_overflow() {
    for (language, code) in [(UiLanguage::Russian, "ru"), (UiLanguage::Korean, "ko")] {
        let (app, _dir) = build_app(language, true);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(680.0, 640.0))
            .with_theme(egui::Theme::Dark)
            .build_eframe(|_cc| app);
        harness.run();
        assert_controls_within_viewport(&harness, 680.0, 640.0);
        assert_interactive_rects_within_width(&harness, 680.0);
        let image = harness.render().unwrap();
        image
            .save(snapshot_dir().join(format!("gui-{code}-narrow-dark.png")))
            .unwrap();

        let settings_label = match language {
            UiLanguage::Russian => "Настройки",
            UiLanguage::Korean => "설정",
            UiLanguage::English => "Settings",
        };
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, settings_label)
            .click();
        harness.run();
        let settings_image = harness.render().unwrap();
        settings_image
            .save(snapshot_dir().join(format!("gui-{code}-settings-narrow-dark.png")))
            .unwrap();

        let window = harness.get_by_role(egui::accesskit::Role::Window);
        let window_rect = window.rect();
        assert!(
            window_rect.min.x >= -1.0
                && window_rect.min.y >= -1.0
                && window_rect.max.x <= 681.0
                && window_rect.max.y <= 641.0,
            "narrow settings window {window_rect:?} escaped 680x640"
        );
        let header_settings =
            harness.get_by_role_and_label(egui::accesskit::Role::Button, settings_label);
        let header_rect = header_settings.rect();
        assert!(header_rect.min.y >= -1.0 && header_rect.max.y <= 641.0);
        assert_interactive_rects_within_width(&harness, 680.0);

        // Scroll the footer into view and verify its buttons stay inside the viewport.
        let close_label = match language {
            UiLanguage::Russian => "Закрыть",
            UiLanguage::Korean => "닫기",
            UiLanguage::English => "Close",
        };
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, close_label)
            .scroll_to_me();
        harness.run();
        let close_rect = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, close_label)
            .rect();
        assert!(
            close_rect.min.y >= -1.0
                && close_rect.max.y <= 641.0
                && close_rect.min.x >= -1.0
                && close_rect.max.x <= 681.0,
            "footer close button {close_rect:?} escaped 680x640 after scroll"
        );
    }
}

fn assert_interactive_rects_within_width(harness: &Harness<'_, PrototypeApp<AppCore>>, width: f32) {
    for role in [
        egui::accesskit::Role::Button,
        egui::accesskit::Role::ComboBox,
        egui::accesskit::Role::TextInput,
        egui::accesskit::Role::RadioButton,
    ] {
        for node in harness.query_all_by_role(role) {
            let rect = node.rect();
            assert!(
                rect.min.x >= -1.0 && rect.max.x <= width + 1.0,
                "role {role:?} rect {rect:?} overflowed horizontal width {width}"
            );
        }
    }
}

#[test]
fn localized_start_button_emits_typed_start_intent() {
    for (language, start_label) in [
        (UiLanguage::English, "Start"),
        (UiLanguage::Russian, "Старт"),
        (UiLanguage::Korean, "시작"),
    ] {
        let (app, _dir) = build_app(language, false);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1120.0, 720.0))
            .with_theme(egui::Theme::Dark)
            .build_eframe(|_cc| app);
        harness.run();
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, start_label)
            .click();
        harness.run();
        assert_eq!(
            harness.state().snapshot().pipeline.phase,
            prototype_1::app::PipelinePhase::Running
        );
    }
}
