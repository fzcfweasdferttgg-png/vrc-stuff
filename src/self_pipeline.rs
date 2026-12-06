//! Self-channel composition: VAD events -> complete utterances -> ASR.

use transcribe_cpp::CancelToken;

use crate::transcribe::{BackendSelection, GgufModel, TranscriptionReport};
use crate::vad::installed_puripuly_path;
use crate::vad_runtime::{
    FrameEngine, VadEvent, VadGating, VadGatingConfig, VadModel, VadSessionEngine,
};
use std::path::Path;

pub trait SpeechTranscriber {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: &str,
        cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String>;
}

impl SpeechTranscriber for GgufModel {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: &str,
        cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String> {
        GgufModel::transcribe(self, samples, language, cancelled)
    }
}

#[derive(Debug, PartialEq)]
pub struct UtteranceTranscript {
    pub utterance_id: u64,
    pub report: TranscriptionReport,
}

#[derive(Default)]
struct UtteranceBuilder {
    id: Option<u64>,
    samples: Vec<f32>,
}

pub struct SelfPipeline<E: FrameEngine, T: SpeechTranscriber> {
    gating: VadGating<E>,
    transcriber: T,
    language: String,
    current: UtteranceBuilder,
}

impl<E: FrameEngine, T: SpeechTranscriber> SelfPipeline<E, T> {
    pub fn new(gating: VadGating<E>, transcriber: T, language: impl Into<String>) -> Self {
        Self {
            gating,
            transcriber,
            language: language.into(),
            current: UtteranceBuilder::default(),
        }
    }

    pub fn push_samples(&mut self, samples: &[f32]) -> Result<Vec<UtteranceTranscript>, String> {
        let events = self.gating.push_samples(samples).map_err(|failure| {
            format!(
                "VAD failed: {}; completed events: {}",
                failure.error,
                failure.events.len()
            )
        })?;
        self.consume(events)
    }

    pub fn flush(&mut self) -> Result<Vec<UtteranceTranscript>, String> {
        let events = self.gating.flush().map_err(|failure| {
            format!(
                "VAD flush failed: {}; completed events: {}",
                failure.error,
                failure.events.len()
            )
        })?;
        self.consume(events)
    }

    pub fn reset(&mut self) {
        self.gating.reset();
        self.current = UtteranceBuilder::default();
    }

    pub fn gating(&self) -> &VadGating<E> {
        &self.gating
    }

    fn consume(&mut self, events: Vec<VadEvent>) -> Result<Vec<UtteranceTranscript>, String> {
        let mut completed = Vec::new();
        for event in events {
            match event {
                VadEvent::SpeechStart {
                    utterance_id,
                    pre_roll,
                    chunk,
                } => {
                    self.current.id = Some(utterance_id);
                    self.current.samples = pre_roll;
                    self.current.samples.extend(chunk);
                }
                VadEvent::SpeechChunk { chunk, .. } => self.current.samples.extend(chunk),
                VadEvent::SpeechEnd { utterance_id, .. } => {
                    if self.current.id != Some(utterance_id) {
                        return Err("VAD closed an utterance with the wrong id".into());
                    }
                    let utterance = std::mem::take(&mut self.current);
                    let report = self.transcriber.transcribe(
                        &utterance.samples,
                        &self.language,
                        &CancelToken::new(),
                    )?;
                    completed.push(UtteranceTranscript {
                        utterance_id,
                        report,
                    });
                }
            }
        }
        Ok(completed)
    }
}

pub fn load(
    vad_path: &Path,
    asr_path: &Path,
    backend: BackendSelection,
    low_latency: bool,
    language: impl Into<String>,
) -> Result<SelfPipeline<VadSessionEngine, GgufModel>, String> {
    let vad = VadModel::load_verified(vad_path)?;
    let hangover = if low_latency { 500 } else { 1_000 };
    let gating = vad.open_gating(VadGatingConfig::self_capture(hangover))?;
    let asr = GgufModel::load(asr_path, backend)?;
    Ok(SelfPipeline::new(gating, asr, language))
}

pub fn default_vad_path(models_dir: &Path) -> std::path::PathBuf {
    installed_puripuly_path(models_dir)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::resample::TARGET_SAMPLE_RATE;
    use crate::vad_runtime::VadError;

    struct FakeEngine {
        probability: f32,
        calls: usize,
    }

    impl FrameEngine for FakeEngine {
        fn frame_samples(&self) -> usize {
            512
        }

        fn score_frame(&mut self, _frame: &[f32]) -> Result<f32, VadError> {
            self.calls += 1;
            Ok(self.probability)
        }

        fn reset(&mut self) {}
    }

    struct StubTranscriber;

    impl SpeechTranscriber for StubTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE),
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    #[test]
    fn vad_events_are_assembled_into_one_complete_transcript() {
        let gating = VadGating::new(
            FakeEngine {
                probability: 0.99,
                calls: 0,
            },
            VadGatingConfig::self_capture(1),
        )
        .unwrap();
        let mut pipeline = SelfPipeline::new(gating, StubTranscriber, "en");
        let mut completed = Vec::new();
        for _ in 0..1 {
            pipeline.gating.engine_mut().probability = 0.99;
            completed.extend(pipeline.push_samples(&[0.5; 512]).unwrap());
            pipeline.gating.engine_mut().probability = 0.0;
            completed.extend(pipeline.push_samples(&[0.0; 512]).unwrap());
        }
        completed.extend(pipeline.flush().unwrap());
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 1);
        assert_eq!(completed[0].report.text, "en:1024");
    }
}
