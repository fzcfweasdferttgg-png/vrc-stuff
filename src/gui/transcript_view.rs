use eframe::egui;

use super::{i18n, i18n::TextKey};
use crate::app::UtteranceRow;
use crate::locale::UiLanguage;

pub fn render_transcript(ui: &mut egui::Ui, rows: &[UtteranceRow], language: UiLanguage) {
    if rows.is_empty() {
        ui.add_space(12.0);
        ui.add(egui::Label::new(i18n::tr(language, TextKey::TranscriptEmpty)).wrap());
        return;
    }

    let narrow = ui.available_width() < 720.0;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if narrow {
                for row in rows {
                    render_utterance_card(ui, row, language);
                }
            } else {
                render_wide_grid(ui, rows, language);
            }
        });
}

fn render_utterance_card(ui: &mut egui::Ui, row: &UtteranceRow, language: UiLanguage) {
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.monospace(row.id.to_string());
            ui.weak(format!("{}..{}", row.span.start_ms, row.span.end_ms));
            ui.strong(i18n::speaker_label(language, &row.speaker_label));
            if row.overlapping {
                ui.colored_label(
                    egui::Color32::from_rgb(230, 170, 70),
                    i18n::tr(language, TextKey::OverlapPreserved),
                );
            } else if row.uncertain {
                ui.weak(i18n::tr(language, TextKey::UncertainIdentity));
            }
            if let Some(confidence) = row.confidence {
                ui.weak(format!("{:.0}%", confidence * 100.0));
            }
        });
        let source = if row.source_text.is_empty() {
            i18n::tr(language, TextKey::Transcribing)
        } else {
            &row.source_text
        };
        ui.add(egui::Label::new(source).wrap());
        if let Some(translated) = row.translated_text.as_deref() {
            ui.add(egui::Label::new(translated).wrap());
        }
    });
}

fn render_wide_grid(ui: &mut egui::Ui, rows: &[UtteranceRow], language: UiLanguage) {
    let available = ui.available_width();
    let speaker_width = (available * 0.18).clamp(160.0, 220.0);
    let text_width = ((available - 230.0 - speaker_width) / 2.0).max(140.0);
    egui::Grid::new("transcript-grid")
        .num_columns(5)
        .striped(true)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.strong(i18n::tr(language, TextKey::ColId));
            ui.strong(i18n::tr(language, TextKey::ColTime));
            ui.strong(i18n::tr(language, TextKey::ColSpeaker));
            ui.strong(i18n::tr(language, TextKey::ColSource));
            ui.strong(i18n::tr(language, TextKey::ColTranslation));
            ui.end_row();

            for row in rows {
                ui.monospace(row.id.to_string());
                ui.label(format!("{}..{}", row.span.start_ms, row.span.end_ms));
                ui.allocate_ui(egui::vec2(speaker_width, 0.0), |ui| {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(i18n::speaker_label(language, &row.speaker_label))
                                .wrap(),
                        );
                        if row.overlapping {
                            ui.colored_label(
                                egui::Color32::from_rgb(230, 170, 70),
                                i18n::tr(language, TextKey::LabelOverlap),
                            );
                        } else if row.uncertain {
                            ui.weak(i18n::tr(language, TextKey::UncertainIdentity));
                        }
                        if let Some(confidence) = row.confidence {
                            ui.weak(format!("{:.0}%", confidence * 100.0));
                        }
                    });
                });
                let source = if row.source_text.is_empty() {
                    i18n::tr(language, TextKey::Transcribing)
                } else {
                    &row.source_text
                };
                ui.allocate_ui(egui::vec2(text_width, 0.0), |ui| {
                    ui.add(egui::Label::new(source).wrap());
                });
                ui.allocate_ui(egui::vec2(text_width, 0.0), |ui| {
                    ui.add(egui::Label::new(row.translated_text.as_deref().unwrap_or("")).wrap());
                });
                ui.end_row();
            }
        });
}
