//! Self-channel composition: live microphone [`AudioChunk`]s -> stateful
//! 16 kHz mono resampling -> an independent self VAD session -> complete
//! utterances -> ASR, with an optional translation stage after ASR.
//!
//! Live chunks follow the exact same stream rules as
//! [`PeerPipeline`](crate::peer_pipeline::PeerPipeline) through the shared
//! `ChunkStream`: a new capture epoch, a discontinuity flag, or a sample-rate
//! change seals pre-gap speech as
//! [`SpeechEndReason::SourceDiscontinuity`](crate::vad_runtime::SpeechEndReason::SourceDiscontinuity)
//! before the triggering chunk is processed, and bounded utterance rollover
//! seals as [`SpeechEndReason::DeliveryDeadline`](crate::vad_runtime::SpeechEndReason::DeliveryDeadline)
//! while preserving the VAD's unscored partial-frame carry. Unlike peer, the
//! self VAD's hangover also seals utterances naturally
//! ([`SpeechEndReason::Silence`](crate::vad_runtime::SpeechEndReason::Silence)). The sample-based
//! [`SelfPipeline::push_samples`] API remains unchanged for offline/WAV use.

use transcribe_cpp::CancelToken;

use crate::chunk_stream::ChunkStream;
use crate::domain::{AudioChunk, AudioSource};
use crate::prompt::{InputChannel, PeerRequestKind, PromptSet};
use crate::resample::TARGET_SAMPLE_RATE;
use crate::scene::SceneSnapshotProvider;
use crate::transcribe::{BackendSelection, GgufModel, TranscriptionReport};
use crate::translate::{ProviderSlot, TranslationError, TranslationRequest, Translator};
use crate::translation_history::TranslationHistory;
use crate::utterance::{Assembled, finish_batch_failures, record_batch_failure};
use crate::vad::installed_puripuly_path;
use crate::vad_runtime::{
    FrameEngine, VadEvent, VadGating, VadGatingConfig, VadModel, VadSessionEngine,
};
use std::path::Path;
use std::sync::Arc;

/// Default cap on one self utterance's audio: 30 s at 16 kHz, the ASR decode
/// window. Checked after every engine-sized frame piece, like the peer
/// pipeline's rollover cap.
pub const MAX_SELF_UTTERANCE_SAMPLES: usize = 30 * TARGET_SAMPLE_RATE as usize;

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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UtteranceTranslation {
    pub text: String,
    pub provider: ProviderSlot,
    pub target_language: String,
}

#[derive(Debug, PartialEq)]
pub struct UtteranceTranscript {
    pub utterance_id: u64,
    pub report: TranscriptionReport,
    /// `None` when translation is disabled; `Some(Err)` when every provider
    /// failed. A translation error is error-only presentation: the source
    /// text and report stay available for overlay/JSON output, but sinks must
    /// never route the untranslated text to OSC Chatbox.
    pub translation: Option<Result<UtteranceTranslation, TranslationError>>,
}

impl UtteranceTranscript {
    /// Text eligible for the self OSC Chatbox sink.
    ///
    /// Returns `None` when translation was requested but failed (that outcome
    /// is error-only presentation) or when there is no text worth publishing
    /// (blank ASR output or blank translation), so a sink never sends empty
    /// or untranslated fallback text to OSC. Peer-channel output is never
    /// Chatbox-eligible and must not use this.
    pub fn chatbox_text(&self) -> Option<&str> {
        let text = match &self.translation {
            None => self.report.text.as_str(),
            Some(Ok(translation)) => translation.text.as_str(),
            Some(Err(_)) => return None,
        };
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

/// Notified synchronously when a real self translation attempt starts (`true`)
/// and when it finishes (`false`, including on error or panic unwind).
pub type TypingCallback = std::sync::Arc<dyn Fn(bool) + Send + Sync>;

/// RAII guard that clears the self typing indicator on every exit path of a
/// translation attempt: success, provider error, or panic unwind.
struct TypingActivityGuard(Option<TypingCallback>);

impl TypingActivityGuard {
    fn start(callback: &TypingCallback) -> Self {
        callback(true);
        Self(Some(Arc::clone(callback)))
    }
}

impl Drop for TypingActivityGuard {
    fn drop(&mut self) {
        if let Some(callback) = &self.0 {
            callback(false);
        }
    }
}

/// Optional translation stage applied to every completed utterance.
///
/// The stage owns the primary/backup [`Translator`] and the existing
/// [`PromptSet`]; each utterance becomes one [`TranslationRequest`] with the
/// configured source/target names and channel. A bounded in-memory
/// [`TranslationHistory`] supplies the `<context>` block: the stage snapshots
/// it before recording the current utterance (an utterance is never part of
/// its own context) and records at admission, before the provider call, so a
/// failed translation still leaves its source in history — PuriPuly Heart's
/// admission rule. Admission runs inside the translator, only when a real
/// provider attempt is about to start with the same provider snapshot, so a
/// concurrent provider replacement cannot split admission from the attempt;
/// with no provider configured nothing is recorded. History locks are never
/// held across a provider call.
///
/// An optional [`SceneSnapshotProvider`] supplies the VRChat scene: every
/// translation request reads a fresh snapshot, and only a `ready` snapshot
/// contributes a participant count to the `<scene>` block (PuriPuly's
/// `_scene_participant_count` rule). Without a provider the stage behaves
/// exactly as before and emits no scene block.
pub struct TranslationStage {
    translator: Arc<Translator>,
    prompts: Arc<PromptSet>,
    source_name: String,
    target_name: String,
    channel: InputChannel,
    source_specified: bool,
    history: TranslationHistory,
    scene: Option<Arc<dyn SceneSnapshotProvider>>,
    typing: Option<TypingCallback>,
}

impl TranslationStage {
    pub fn new(
        translator: Translator,
        prompts: PromptSet,
        source_name: impl Into<String>,
        target_name: impl Into<String>,
        channel: InputChannel,
        source_specified: bool,
    ) -> Self {
        Self::from_shared(
            Arc::new(translator),
            Arc::new(prompts),
            source_name,
            target_name,
            channel,
            source_specified,
        )
    }

    /// Build a stage over shared provider and prompt handles so the self and
    /// peer stages of one capture run load providers and prompt resources at
    /// most once. Prompts are immutable; the translator's interior locks make
    /// the handle thread-safe. Callers that share one [`Translator`] across
    /// channels must serialize `translate` calls (the capture worker does)
    /// because each call advances the translator's latest-request generation.
    pub fn from_shared(
        translator: Arc<Translator>,
        prompts: Arc<PromptSet>,
        source_name: impl Into<String>,
        target_name: impl Into<String>,
        channel: InputChannel,
        source_specified: bool,
    ) -> Self {
        Self {
            translator,
            prompts,
            source_name: source_name.into(),
            target_name: target_name.into(),
            channel,
            source_specified,
            history: TranslationHistory::new(),
            scene: None,
            typing: None,
        }
    }

    /// Attach a shared history handle. The future composition root hands one
    /// handle to the self and peer stages so both channels see each other's
    /// recent source text, like PuriPuly's integrated context. Without this
    /// the stage keeps its own private history.
    pub fn with_history(mut self, history: TranslationHistory) -> Self {
        self.history = history;
        self
    }

    /// Attach a VRChat scene snapshot provider. Each translation request
    /// reads a fresh snapshot; only a `ready` snapshot sets the participant
    /// count. Without a provider no scene block is emitted.
    pub fn with_scene_provider(mut self, provider: Arc<dyn SceneSnapshotProvider>) -> Self {
        self.scene = Some(provider);
        self
    }

    /// Attach a synchronous translation-activity callback (self Chatbox
    /// typing indicator). Fires immediately before the first real provider
    /// attempt and clears on completion, failure, or panic.
    pub fn with_typing_callback(mut self, callback: TypingCallback) -> Self {
        self.typing = Some(callback);
        self
    }

    /// Update or clear the typing callback on an existing stage.
    pub fn set_typing_callback(&mut self, callback: Option<TypingCallback>) {
        self.typing = callback;
    }

    pub fn target_language(&self) -> &str {
        &self.target_name
    }

    /// Translate one completed ASR text. Callers skip blank ASR output before
    /// calling this so a provider is never asked to fabricate a translation.
    pub fn translate(&self, text: &str) -> Result<UtteranceTranslation, TranslationError> {
        // Snapshot before recording: the current utterance is never part of
        // its own context.
        let context = self.history.context();
        // A fresh scene snapshot per request; only a ready snapshot sets the
        // participant count, exactly PuriPuly's rule.
        let participants = self
            .scene
            .as_ref()
            .and_then(|provider| provider.snapshot().translation_participant_count());
        let request = TranslationRequest {
            source_name: self.source_name.clone(),
            target_name: self.target_name.clone(),
            channel: self.channel,
            source_specified: self.source_specified,
            peer_kind: PeerRequestKind::Normal,
            text: text.to_owned(),
            context,
            participants,
        };
        let mut typing_guard = None;
        // PuriPuly admits the source into history before the provider call,
        // so a failed translation still leaves its source as context for
        // later turns. The translator invokes the admission closure only
        // when a real provider attempt will start, from the same provider
        // snapshot and generation that perform the attempt, so a concurrent
        // replace_providers can never produce record/no-attempt or
        // no-record/success. With no provider configured nothing is recorded
        // and no typing indicator is raised.
        self.translator
            .translate_admitted(&self.prompts, &request, || {
                self.history.record(self.channel, text);
                typing_guard = self.typing.as_ref().map(TypingActivityGuard::start);
            })
            .map(|output| UtteranceTranslation {
                text: output.text,
                provider: output.provider,
                target_language: self.target_name.clone(),
            })
        // `typing_guard` drops here on Ok, Err, and panic unwind.
    }
}

/// A failed push or flush. `completed` carries every utterance that finished
/// before the failure (including utterances the VAD sealed into the failed
/// batch), so a VAD/ASR error never discards finished audio or transcripts.
#[derive(Debug, PartialEq)]
pub struct PipelineError {
    pub error: String,
    pub completed: Vec<UtteranceTranscript>,
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.error)?;
        if !self.completed.is_empty() {
            write!(
                formatter,
                " ({} completed utterance(s) preserved)",
                self.completed.len()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for PipelineError {}

pub struct SelfPipeline<E: FrameEngine, T: SpeechTranscriber> {
    stream: ChunkStream<E>,
    transcriber: T,
    language: String,
    translation: Option<TranslationStage>,
}

impl<E: FrameEngine, T: SpeechTranscriber> SelfPipeline<E, T> {
    pub fn new(gating: VadGating<E>, transcriber: T, language: impl Into<String>) -> Self {
        Self {
            stream: ChunkStream::new(gating, MAX_SELF_UTTERANCE_SAMPLES, "self"),
            transcriber,
            language: language.into(),
            translation: None,
        }
    }

    /// Enable the translation stage for every completed utterance.
    pub fn with_translation(mut self, stage: TranslationStage) -> Self {
        self.translation = Some(stage);
        self
    }

    /// Attach or update the typing callback on this self pipeline's
    /// translation stage, if one is configured.
    pub fn set_translation_typing_callback(&mut self, callback: Option<TypingCallback>) {
        if let Some(stage) = &mut self.translation {
            stage.set_typing_callback(callback);
        }
    }

    /// Override the utterance-length cap. Primarily for deterministic tests.
    pub fn with_max_utterance_samples(mut self, max_utterance_samples: usize) -> Self {
        self.stream.set_max_utterance_samples(max_utterance_samples);
        self
    }

    /// The capture epoch currently being consumed, if any.
    pub fn capture_epoch(&self) -> Option<u64> {
        self.stream.epoch()
    }

    pub fn push_samples(
        &mut self,
        samples: &[f32],
    ) -> Result<Vec<UtteranceTranscript>, PipelineError> {
        let mut completed = Vec::new();
        let result = self.push_pieces(samples, &mut completed);
        finish_result(result, completed)
    }

    /// Resample one self microphone chunk once to 16 kHz mono, then feed it
    /// in bounded frame-sized pieces with rollover checked after each piece.
    /// A discontinuity seal that fails does not drop the triggering chunk:
    /// the chunk is still processed, and failures are aggregated in a stable
    /// order (the seal failure first, then the new chunk's).
    pub fn push_chunk(
        &mut self,
        chunk: AudioChunk,
    ) -> Result<Vec<UtteranceTranscript>, PipelineError> {
        if chunk.source != AudioSource::SelfSource {
            // Microphone and process-audio clocks are never merged.
            return Err(PipelineError {
                error: "the self pipeline received a non-self audio chunk".into(),
                completed: Vec::new(),
            });
        }
        let mut completed = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        if let Some((_audio_epoch, event)) = self.stream.check_discontinuity(&chunk) {
            let sealed = self.consume(vec![event]);
            self.stream.clear_assembler();
            match sealed {
                Ok(mut utterances) => completed.append(&mut utterances),
                Err(error) => {
                    completed.extend(error.completed);
                    failures.push(error.error);
                }
            }
        }
        let resampled = match self.stream.resample(&chunk.samples, chunk.sample_rate) {
            Ok(resampled) => resampled,
            Err(error) => {
                failures.push(error);
                return Err(PipelineError {
                    error: failures.join("; "),
                    completed,
                });
            }
        };
        if let Err(error) = self.push_pieces(&resampled, &mut completed) {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(PipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    /// End of stream: drain any live resampler tail through the same bounded
    /// piecewise rollover path, then score the zero-padded final frame and
    /// seal any active utterance as `SourceEof`.
    pub fn flush(&mut self) -> Result<Vec<UtteranceTranscript>, PipelineError> {
        let mut completed = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        match self.stream.finish_resampler() {
            Ok(Some(tail)) => {
                if let Err(error) = self.push_pieces(&tail, &mut completed) {
                    failures.push(error);
                }
            }
            Ok(None) => {}
            Err(error) => {
                failures.push(error);
                return Err(PipelineError {
                    error: failures.join("; "),
                    completed,
                });
            }
        }
        let flushed = {
            let Self {
                stream,
                transcriber,
                language,
                translation,
            } = self;
            let flushed_events = stream.gating_mut().flush();
            let assembler = stream.assembler_mut();
            match flushed_events {
                Ok(events) => consume_events(
                    assembler,
                    transcriber,
                    language,
                    translation.as_ref(),
                    events,
                    &mut completed,
                ),
                Err(failure) => {
                    let vad_error = failure.error.to_string();
                    match consume_events(
                        assembler,
                        transcriber,
                        language,
                        translation.as_ref(),
                        failure.events,
                        &mut completed,
                    ) {
                        Ok(()) => Err(format!("VAD failed: {vad_error}")),
                        Err(error) => Err(format!("VAD failed: {vad_error}; {error}")),
                    }
                }
            }
        };
        if let Err(error) = flushed {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(PipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    fn push_pieces(
        &mut self,
        normalized: &[f32],
        completed: &mut Vec<UtteranceTranscript>,
    ) -> Result<(), String> {
        let Self {
            stream,
            transcriber,
            language,
            translation,
        } = self;
        stream.push_pieces(normalized, |assembler, events| {
            consume_events(
                assembler,
                transcriber,
                language,
                translation.as_ref(),
                events,
                completed,
            )
        })
    }

    pub fn reset(&mut self) {
        self.stream.reset();
    }

    pub fn gating(&self) -> &VadGating<E> {
        self.stream.gating()
    }

    pub fn gating_mut(&mut self) -> &mut VadGating<E> {
        self.stream.gating_mut()
    }

    fn consume(
        &mut self,
        events: Vec<VadEvent>,
    ) -> Result<Vec<UtteranceTranscript>, PipelineError> {
        let mut completed = Vec::new();
        let result = {
            let Self {
                stream,
                transcriber,
                language,
                translation,
            } = self;
            consume_events(
                stream.assembler_mut(),
                transcriber,
                language,
                translation.as_ref(),
                events,
                &mut completed,
            )
        };
        finish_result(result, completed)
    }
}

fn finish_result(
    result: Result<(), String>,
    completed: Vec<UtteranceTranscript>,
) -> Result<Vec<UtteranceTranscript>, PipelineError> {
    match result {
        Ok(()) => Ok(completed),
        Err(error) => Err(PipelineError { error, completed }),
    }
}

/// Assemble and transcribe every utterance in `events`, appending completed
/// utterances to `completed`. ASR/translation failures and VAD desyncs are
/// aggregated in a stable bounded order instead of aborting the batch.
pub(crate) fn consume_events<T: SpeechTranscriber>(
    assembler: &mut crate::utterance::UtteranceAssembler,
    transcriber: &mut T,
    language: &str,
    translation: Option<&TranslationStage>,
    events: Vec<VadEvent>,
    completed: &mut Vec<UtteranceTranscript>,
) -> Result<(), String> {
    let mut failures: Vec<String> = Vec::new();
    let mut suppressed_failures = 0;
    for event in events {
        match assembler.push(event) {
            Assembled::Pending => {}
            Assembled::Desync(message) => {
                record_batch_failure(&mut failures, &mut suppressed_failures, message);
            }
            Assembled::Completed(utterance) => {
                match transcriber.transcribe(&utterance.samples, language, &CancelToken::new()) {
                    Ok(report) => {
                        let translation = if report.text.trim().is_empty() {
                            // Blank ASR output is never sent to a translation
                            // provider (it could fabricate an answer) and
                            // never becomes Chatbox-eligible.
                            None
                        } else {
                            translation.map(|stage| stage.translate(&report.text))
                        };
                        completed.push(UtteranceTranscript {
                            utterance_id: utterance.utterance_id,
                            report,
                            translation,
                        });
                    }
                    Err(error) => {
                        // Keep processing the batch: later utterances are
                        // still assembled and transcribed. The assembler was
                        // already cleared by the seal.
                        record_batch_failure(
                            &mut failures,
                            &mut suppressed_failures,
                            format!(
                                "ASR failed for utterance {}: {error}",
                                utterance.utterance_id
                            ),
                        );
                    }
                }
            }
        }
    }
    finish_batch_failures(&mut failures, suppressed_failures);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

pub fn load(
    vad_path: &Path,
    asr_path: &Path,
    backend: BackendSelection,
    low_latency: bool,
    language: impl Into<String>,
    translation: Option<TranslationStage>,
) -> Result<SelfPipeline<VadSessionEngine, GgufModel>, String> {
    let vad = VadModel::load_verified(vad_path)?;
    let hangover = if low_latency { 500 } else { 1_000 };
    let gating = vad.open_gating(VadGatingConfig::self_capture(hangover))?;
    let asr = GgufModel::load(asr_path, backend)?;
    let pipeline = SelfPipeline::new(gating, asr, language);
    Ok(match translation {
        Some(stage) => pipeline.with_translation(stage),
        None => pipeline,
    })
}

pub fn default_vad_path(models_dir: &Path) -> std::path::PathBuf {
    installed_puripuly_path(models_dir)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::resample::TARGET_SAMPLE_RATE;
    use crate::scene::{
        SceneSnapshot, SceneSnapshotProvider, SceneStatus, SharedSceneTracker,
        parse_vrchat_scene_line,
    };
    use crate::secret::SecretString;
    use crate::translate::ProviderConfig;
    use crate::vad_runtime::{SpeechEndReason, VadError};
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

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

    /// ASR stub that returns whitespace-only text, as real models do for
    /// silence or non-speech noise.
    struct BlankTranscriber;

    impl SpeechTranscriber for BlankTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            Ok(TranscriptionReport {
                text: "  ".into(),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE),
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    fn prompts() -> PromptSet {
        PromptSet::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
        )
        .unwrap()
    }

    fn test_gating() -> VadGating<FakeEngine> {
        VadGating::new(
            FakeEngine {
                probability: 0.99,
                calls: 0,
            },
            VadGatingConfig::self_capture(1),
        )
        .unwrap()
    }

    fn pipeline(
        translation: Option<TranslationStage>,
    ) -> SelfPipeline<FakeEngine, StubTranscriber> {
        let pipeline = SelfPipeline::new(test_gating(), StubTranscriber, "en");
        match translation {
            Some(stage) => pipeline.with_translation(stage),
            None => pipeline,
        }
    }

    fn blank_pipeline(
        translation: Option<TranslationStage>,
    ) -> SelfPipeline<FakeEngine, BlankTranscriber> {
        let pipeline = SelfPipeline::new(test_gating(), BlankTranscriber, "en");
        match translation {
            Some(stage) => pipeline.with_translation(stage),
            None => pipeline,
        }
    }

    fn complete_one_utterance<T: SpeechTranscriber>(
        pipeline: &mut SelfPipeline<FakeEngine, T>,
    ) -> UtteranceTranscript {
        let mut completed = Vec::new();
        pipeline.gating_mut().engine_mut().probability = 0.99;
        completed.extend(pipeline.push_samples(&[0.5; 512]).unwrap());
        pipeline.gating_mut().engine_mut().probability = 0.0;
        completed.extend(pipeline.push_samples(&[0.0; 512]).unwrap());
        completed.extend(pipeline.flush().unwrap());
        assert_eq!(completed.len(), 1);
        completed.remove(0)
    }

    /// Frame engine driven by a per-frame script of probabilities or failures.
    struct ScriptedEngine {
        script: std::collections::VecDeque<Result<f32, VadError>>,
    }

    impl FrameEngine for ScriptedEngine {
        fn frame_samples(&self) -> usize {
            512
        }

        fn score_frame(&mut self, _frame: &[f32]) -> Result<f32, VadError> {
            self.script.pop_front().unwrap_or(Ok(0.0))
        }

        fn reset(&mut self) {}
    }

    fn scripted_pipeline(
        script: Vec<Result<f32, VadError>>,
    ) -> SelfPipeline<ScriptedEngine, StubTranscriber> {
        let gating = VadGating::new(
            ScriptedEngine {
                script: script.into(),
            },
            VadGatingConfig::self_capture(1),
        )
        .unwrap();
        SelfPipeline::new(gating, StubTranscriber, "en")
    }

    #[test]
    fn a_vad_abort_preserves_completed_utterances_from_the_failed_batch() {
        let mut pipeline = scripted_pipeline(vec![
            Ok(0.99),               // utterance 1 onset
            Ok(0.0),                // utterance 1 sealed by the hangover
            Ok(0.99),               // utterance 2 onset
            Err(VadError::Aborted), // engine abort seals utterance 2
        ]);
        let error = pipeline.push_samples(&[0.5; 512 * 4]).unwrap_err();
        assert!(error.error.contains("VAD failed"));
        // The completed utterance and the abort-sealed one are both preserved.
        assert_eq!(error.completed.len(), 2);
        assert_eq!(error.completed[0].utterance_id, 1);
        assert_eq!(error.completed[0].report.text, "en:1024");
        assert_eq!(error.completed[1].utterance_id, 2);
        // 512 onset samples plus the 1024-sample pre-roll ring (by design).
        assert_eq!(error.completed[1].report.text, "en:1536");
        assert!(error.to_string().contains("2 completed utterance(s)"));
    }

    /// ASR stub that fails the first transcription and then recovers.
    struct FailFirstTranscriber {
        calls: usize,
    }

    impl SpeechTranscriber for FailFirstTranscriber {
        fn transcribe(
            &mut self,
            samples: &[f32],
            language: &str,
            _cancelled: &CancelToken,
        ) -> Result<TranscriptionReport, String> {
            self.calls += 1;
            if self.calls == 1 {
                return Err("asr boom".into());
            }
            Ok(TranscriptionReport {
                text: format!("{language}:{}", samples.len()),
                detected_language: Some(language.into()),
                audio_seconds: samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE),
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            })
        }
    }

    fn speech_start(utterance_id: u64, samples: usize) -> VadEvent {
        VadEvent::SpeechStart {
            utterance_id,
            pre_roll: Vec::new(),
            chunk: vec![0.5; samples],
        }
    }

    fn speech_end(utterance_id: u64) -> VadEvent {
        VadEvent::SpeechEnd {
            utterance_id,
            trailing_silence_ms: 0,
            reason: SpeechEndReason::Silence,
        }
    }

    #[test]
    fn an_asr_failure_keeps_later_utterances_and_the_builder_recovers() {
        let mut pipeline =
            SelfPipeline::new(test_gating(), FailFirstTranscriber { calls: 0 }, "en");
        let error = pipeline
            .consume(vec![
                speech_start(1, 512),
                speech_end(1),
                speech_start(2, 256),
                speech_end(2),
            ])
            .unwrap_err();
        // The failed utterance is reported, the later one is not dropped.
        assert!(error.error.contains("ASR failed for utterance 1"));
        assert!(error.error.contains("asr boom"));
        assert_eq!(error.completed.len(), 1);
        assert_eq!(error.completed[0].utterance_id, 2);
        assert_eq!(error.completed[0].report.text, "en:256");
        // The builder is back in sync: the next utterance completes normally.
        let recovered = pipeline
            .consume(vec![speech_start(3, 128), speech_end(3)])
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].utterance_id, 3);
        assert_eq!(recovered[0].report.text, "en:128");
    }

    #[test]
    fn a_new_speech_start_never_overwrites_an_in_flight_utterance() {
        let mut pipeline = pipeline(None);
        let started = pipeline
            .consume(vec![VadEvent::SpeechStart {
                utterance_id: 1,
                pre_roll: Vec::new(),
                chunk: vec![0.5; 512],
            }])
            .unwrap();
        assert!(started.is_empty());
        let error = pipeline
            .consume(vec![VadEvent::SpeechStart {
                utterance_id: 2,
                pre_roll: Vec::new(),
                chunk: vec![0.25; 256],
            }])
            .unwrap_err();
        assert!(error.completed.is_empty());
        assert!(error.error.contains("utterance 2"));
        assert!(error.error.contains("utterance 1"));
        // The in-flight utterance kept its original 512 samples.
        let completed = pipeline
            .consume(vec![VadEvent::SpeechEnd {
                utterance_id: 1,
                trailing_silence_ms: 0,
                reason: SpeechEndReason::Silence,
            }])
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 1);
        assert_eq!(completed[0].report.text, "en:512");
    }

    #[test]
    fn desynchronized_chunk_failures_have_a_bounded_report() {
        let mut pipeline = pipeline(None);
        let error = pipeline
            .consume(
                (0..100)
                    .map(|utterance_id| VadEvent::SpeechChunk {
                        utterance_id,
                        chunk: vec![0.5; 16],
                    })
                    .collect(),
            )
            .unwrap_err();
        assert!(error.completed.is_empty());
        assert!(error.error.contains("84 additional pipeline failures"));
        assert!(!error.error.contains("utterance 99"));
        assert!(error.error.len() < 3_000);
    }

    struct RecordedRequest {
        path: String,
        body: Value,
    }

    /// Deterministic loopback fake for one translation provider. It never
    /// leaves the machine and scripts one canned response per connection.
    struct FakeProvider {
        url: String,
        records: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: thread::JoinHandle<()>,
    }

    impl FakeProvider {
        fn start(responses: Vec<(u16, String)>) -> Self {
            Self::start_with_delay(responses, Duration::ZERO)
        }

        /// Like [`Self::start`], but waits `delay` after recording each
        /// request before responding, so tests can act while an attempt is
        /// in flight.
        fn start_with_delay(responses: Vec<(u16, String)>, delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let records = Arc::new(Mutex::new(Vec::new()));
            let server_records = Arc::clone(&records);
            let handle = thread::spawn(move || {
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = read_request(&mut stream);
                    server_records.lock().unwrap().push(request);
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                url: format!("http://{address}"),
                records,
                handle,
            }
        }

        fn config(&self, key: &str) -> ProviderConfig {
            ProviderConfig::new(
                crate::translate::TranslationProtocol::OpenAiChatCompletions,
                &self.url,
                "translation-model",
                SecretString::new(key),
                64,
                Duration::from_secs(2),
            )
        }

        fn finish(self) -> Vec<RecordedRequest> {
            self.handle.join().unwrap();
            std::mem::take(&mut *self.records.lock().unwrap())
        }
    }

    fn read_request(stream: &mut TcpStream) -> RecordedRequest {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let path = headers
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let content_length = headers
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "connection closed before request body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        let body = serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap();
        RecordedRequest { path, body }
    }

    fn translation_success(text: &str) -> (u16, String) {
        (
            200,
            format!(
                "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                serde_json::to_string(text).unwrap(),
            ),
        )
    }

    fn translation_failure() -> (u16, String) {
        (503, "{\"error\":{\"message\":\"unavailable\"}}".into())
    }

    fn stage(primary: ProviderConfig, backup: Option<ProviderConfig>) -> TranslationStage {
        TranslationStage::new(
            Translator::new(Some(primary), backup),
            prompts(),
            "Korean",
            "English",
            InputChannel::SelfUser,
            true,
        )
    }

    #[test]
    fn vad_events_are_assembled_into_one_complete_transcript() {
        let mut pipeline = pipeline(None);
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.utterance_id, 1);
        assert_eq!(completed.report.text, "en:1024");
        assert_eq!(completed.translation, None);
        assert_eq!(completed.chatbox_text(), Some("en:1024"));
    }

    /// Frame engine that records every scored frame for chunk-accounting
    /// assertions.
    struct RecordingEngine {
        script: std::collections::VecDeque<Result<f32, VadError>>,
        scored: Vec<Vec<f32>>,
    }

    impl RecordingEngine {
        fn scripted(probabilities: &[f32]) -> Self {
            Self {
                script: probabilities.iter().map(|&p| Ok(p)).collect(),
                scored: Vec::new(),
            }
        }
    }

    impl FrameEngine for RecordingEngine {
        fn frame_samples(&self) -> usize {
            512
        }

        fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
            assert_eq!(frame.len(), 512);
            self.scored.push(frame.to_vec());
            self.script.pop_front().unwrap_or(Ok(0.0))
        }

        fn reset(&mut self) {}
    }

    fn chunk_pipeline(probabilities: &[f32]) -> SelfPipeline<RecordingEngine, StubTranscriber> {
        let gating = VadGating::new(
            RecordingEngine::scripted(probabilities),
            VadGatingConfig::self_capture(1),
        )
        .unwrap();
        SelfPipeline::new(gating, StubTranscriber, "en")
    }

    fn self_chunk(
        epoch: u64,
        first_sample: u64,
        sample_rate: u32,
        samples: Vec<f32>,
    ) -> AudioChunk {
        AudioChunk {
            source: AudioSource::SelfSource,
            capture_epoch: epoch,
            first_sample,
            sample_rate,
            discontinuity: false,
            samples,
        }
    }

    #[test]
    fn native_rate_chunks_seal_on_hangover_and_flush() {
        let mut pipeline = chunk_pipeline(&[0.99, 0.0]);
        let first = pipeline
            .push_chunk(self_chunk(4, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]))
            .unwrap();
        assert_eq!(first.len(), 1, "one onset frame plus one hangover frame");
        assert_eq!(first[0].report.text, "en:1024");
        // A partial trailing frame is scored zero-padded by the EOF flush.
        pipeline
            .push_chunk(self_chunk(4, 1024, TARGET_SAMPLE_RATE, vec![0.5; 100]))
            .unwrap();
        pipeline.gating_mut().engine_mut().script.extend([Ok(0.99)]);
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        // 1024-sample pre-roll ring from before the onset plus the 512-sample
        // zero-padded tail frame.
        assert_eq!(flushed[0].report.text, "en:1536");
        assert_eq!(pipeline.capture_epoch(), Some(4));
    }

    #[test]
    fn native_rate_48khz_chunks_match_the_one_shot_resample() {
        let source: Vec<f32> = (0..48_000)
            .map(|index| (index as f32 * 0.01).sin() * 0.5)
            .collect();
        let expected = crate::resample::resample(&source, 48_000).unwrap();
        let mut pipeline = chunk_pipeline(&[]);
        for (index, part) in source.chunks(7_321).enumerate() {
            pipeline
                .push_chunk(self_chunk(1, (index * 7_321) as u64, 48_000, part.to_vec()))
                .unwrap();
        }
        pipeline.flush().unwrap();
        let flat: Vec<f32> = pipeline
            .gating()
            .engine()
            .scored
            .iter()
            .flatten()
            .copied()
            .collect();
        assert_eq!(flat.len(), expected.len().div_ceil(512) * 512);
        assert_eq!(&flat[..expected.len()], &expected[..]);
    }

    #[test]
    fn discontinuity_seals_pre_gap_speech_and_keeps_the_triggering_chunk() {
        let mut pipeline = chunk_pipeline(&[0.99, 0.99, 0.99]);
        // 512 samples of speech open utterance 1.
        pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 512]))
            .unwrap();
        let mut flagged = self_chunk(1, 512, TARGET_SAMPLE_RATE, vec![0.5; 1024]);
        flagged.discontinuity = true;
        let completed = pipeline.push_chunk(flagged).unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:512");
        // The triggering chunk's 1024 samples started a fresh utterance.
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].report.text, "en:1024");

        // A sample-rate change within the same epoch behaves identically.
        let mut pipeline = chunk_pipeline(&[0.99, 0.99, 0.99, 0.99]);
        pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]))
            .unwrap();
        let completed = pipeline
            .push_chunk(self_chunk(1, 1024, 48_000, vec![0.5; 3_072]))
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1024");
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        // 3072 samples at 48 kHz = 1024 at 16 kHz, one full frame + tail.
        assert_eq!(flushed[0].report.text, "en:1024");
    }

    #[test]
    fn failed_discontinuity_seal_does_not_drop_the_new_epoch_chunk() {
        let gating = VadGating::new(
            RecordingEngine::scripted(&[0.99, 0.99, 0.0, 0.99, 0.99]),
            VadGatingConfig::self_capture(1),
        )
        .unwrap();
        let mut pipeline = SelfPipeline::new(gating, FailFirstTranscriber { calls: 0 }, "en");
        pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]))
            .unwrap();
        let error = pipeline
            .push_chunk(self_chunk(2, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]))
            .unwrap_err();
        assert!(error.error.contains("ASR failed for utterance 1"));
        assert!(error.completed.is_empty());
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 2);
        assert_eq!(completed[0].report.text, "en:1024");
    }

    #[test]
    fn rollover_seals_at_the_cap_and_preserves_unscored_carry() {
        // Cap 2560 has threshold 2048: four frames seal at 2048 (<= cap).
        let mut pipeline = chunk_pipeline(&[0.99; 8]).with_max_utterance_samples(2560);
        let mut first = vec![0.5; 4 * 512];
        first.extend([0.7; 200]);
        let sealed = pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, first))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].report.text, "en:2048");

        let mut second = vec![0.8; 312];
        second.extend([0.5; 2 * 512]);
        assert!(
            pipeline
                .push_chunk(self_chunk(1, 2248, TARGET_SAMPLE_RATE, second))
                .unwrap()
                .is_empty()
        );
        let mut carried = vec![0.7; 200];
        carried.extend([0.8; 312]);
        assert_eq!(pipeline.gating().engine().scored[4], carried);
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].utterance_id, 2);
        assert_eq!(flushed[0].report.text, "en:1536");
    }

    #[test]
    fn push_samples_and_eof_tails_enforce_the_rollover_cap() {
        let cap = 10_000;
        let mut pipeline = chunk_pipeline(&[0.99; 400]).with_max_utterance_samples(cap);
        // 16 silence frames fill the 500 ms pre-roll ring.
        pipeline.push_samples(&[0.0; 16 * 512]).unwrap();
        // One six-second offline slice (96,000 samples) rolls over in pieces.
        let mut completed = pipeline.push_samples(&[0.5; 6 * 16_000]).unwrap();
        // 18 frames (9216) plus a partial 48 kHz resampler tail at EOF.
        pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 18 * 512]))
            .unwrap();
        pipeline
            .push_chunk(self_chunk(1, 0, 48_000, vec![0.5; 512]))
            .unwrap();
        completed.extend(pipeline.flush().unwrap());
        assert!(completed.len() > 6);
        for item in &completed {
            let samples: usize = item
                .report
                .text
                .rsplit(':')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                samples <= cap,
                "utterance {} exceeded the cap: {}",
                item.utterance_id,
                item.report.text
            );
        }
    }

    #[test]
    fn a_non_self_chunk_is_rejected_without_touching_state() {
        let mut pipeline = chunk_pipeline(&[0.99, 0.0]);
        let mut wrong = self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]);
        wrong.source = AudioSource::Peer;
        let error = pipeline.push_chunk(wrong).unwrap_err();
        assert!(error.error.contains("non-self"));
        assert_eq!(pipeline.capture_epoch(), None);
        let completed = pipeline
            .push_chunk(self_chunk(1, 0, TARGET_SAMPLE_RATE, vec![0.5; 1024]))
            .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1024");
    }

    #[test]
    fn successful_translation_preserves_the_source_and_identifies_the_provider() {
        let primary = FakeProvider::start(vec![translation_success("translated text")]);
        let mut pipeline = pipeline(Some(stage(primary.config("primary-test-key"), None)));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.report.text, "en:1024");
        assert_eq!(
            completed.translation,
            Some(Ok(UtteranceTranslation {
                text: "translated text".into(),
                provider: ProviderSlot::Primary,
                target_language: "English".into(),
            }))
        );
        assert_eq!(completed.chatbox_text(), Some("translated text"));

        let requests = primary.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/chat/completions");
        let system = requests[0].body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Source: Korean"));
        assert!(system.contains("Target: English"));
        assert!(system.contains("Channel: self"));
        let user = requests[0].body["messages"][1]["content"].as_str().unwrap();
        assert_eq!(user, "<input>\nen:1024\n</input>");
    }

    #[test]
    fn primary_failure_falls_back_to_the_backup_provider() {
        let primary = FakeProvider::start(vec![translation_failure()]);
        let backup = FakeProvider::start(vec![translation_success("backup translation")]);
        let mut pipeline = pipeline(Some(stage(
            primary.config("primary-test-key"),
            Some(backup.config("backup-test-key")),
        )));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.report.text, "en:1024");
        assert_eq!(
            completed.translation,
            Some(Ok(UtteranceTranslation {
                text: "backup translation".into(),
                provider: ProviderSlot::Backup,
                target_language: "English".into(),
            }))
        );
        assert_eq!(completed.chatbox_text(), Some("backup translation"));
        assert_eq!(primary.finish().len(), 1);
        assert_eq!(backup.finish().len(), 1);
    }

    #[test]
    fn total_provider_failure_is_error_only_and_never_chatbox_eligible() {
        let primary = FakeProvider::start(vec![translation_failure()]);
        let backup = FakeProvider::start(vec![translation_failure()]);
        let mut pipeline = pipeline(Some(stage(
            primary.config("primary-test-key"),
            Some(backup.config("backup-test-key")),
        )));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.report.text, "en:1024");
        let error = match &completed.translation {
            Some(Err(error)) => error,
            other => panic!("expected a translation error, got {other:?}"),
        };
        match error {
            TranslationError::AllProvidersFailed { failures } => assert_eq!(failures.len(), 2),
            other => panic!("expected total provider failure, got {other:?}"),
        }
        assert_eq!(completed.chatbox_text(), None);
        let rendered = format!("{error}\n{error:?}");
        for forbidden in ["en:1024", "primary-test-key", "backup-test-key"] {
            assert!(
                !rendered.contains(forbidden),
                "translation error disclosed {forbidden}"
            );
        }
        primary.finish();
        backup.finish();
    }

    #[test]
    fn blank_transcripts_skip_translation_and_are_not_chatbox_eligible() {
        // The fake serves no responses, so any request would surface as a
        // translation error; the empty record list proves none was made.
        let primary = FakeProvider::start(vec![]);
        let mut pipeline = blank_pipeline(Some(stage(primary.config("primary-test-key"), None)));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.report.text, "  ");
        assert_eq!(completed.translation, None);
        assert_eq!(completed.chatbox_text(), None);
        assert!(primary.finish().is_empty());
    }

    #[test]
    fn blank_transcripts_without_translation_are_not_chatbox_eligible() {
        let mut pipeline = blank_pipeline(None);
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.translation, None);
        assert_eq!(completed.chatbox_text(), None);
    }

    #[test]
    fn a_second_request_sees_the_first_utterance_as_context() {
        let primary = FakeProvider::start(vec![
            translation_success("first translation"),
            translation_success("second translation"),
        ]);
        let mut pipeline = pipeline(Some(stage(primary.config("primary-test-key"), None)));
        let first = complete_one_utterance(&mut pipeline);
        let second = complete_one_utterance(&mut pipeline);
        assert_eq!(first.chatbox_text(), Some("first translation"));
        assert_eq!(second.chatbox_text(), Some("second translation"));

        let requests = primary.finish();
        assert_eq!(requests.len(), 2);
        // The first request has no context: the history starts empty and an
        // utterance is never part of its own context.
        assert_eq!(
            requests[0].body["messages"][1]["content"].as_str().unwrap(),
            "<input>\nen:1024\n</input>"
        );
        // The second request sees the first utterance's source text.
        assert_eq!(
            requests[1].body["messages"][1]["content"].as_str().unwrap(),
            "<context>\n- [self] \"en:1024\"\n</context>\n\n<input>\nen:1024\n</input>"
        );
    }

    #[test]
    fn a_failed_translation_still_leaves_its_source_in_history() {
        let primary = FakeProvider::start(vec![translation_failure(), translation_failure()]);
        let backup = FakeProvider::start(vec![translation_failure(), translation_failure()]);
        let mut pipeline = pipeline(Some(stage(
            primary.config("primary-test-key"),
            Some(backup.config("backup-test-key")),
        )));
        let first = complete_one_utterance(&mut pipeline);
        let second = complete_one_utterance(&mut pipeline);
        // Both translations failed; the failure stays error-only and never
        // becomes Chatbox-eligible.
        assert!(matches!(first.translation, Some(Err(_))));
        assert!(matches!(second.translation, Some(Err(_))));
        assert_eq!(first.chatbox_text(), None);
        assert_eq!(second.chatbox_text(), None);

        let requests = primary.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].body["messages"][1]["content"].as_str().unwrap(),
            "<input>\nen:1024\n</input>"
        );
        // PuriPuly admits the source into history before the provider call,
        // so the failed first utterance is still context for the second
        // request.
        assert_eq!(
            requests[1].body["messages"][1]["content"].as_str().unwrap(),
            "<context>\n- [self] \"en:1024\"\n</context>\n\n<input>\nen:1024\n</input>"
        );
        backup.finish();
    }

    #[test]
    fn self_and_peer_stages_can_share_one_history() {
        let provider = FakeProvider::start(vec![
            translation_success("self translation"),
            translation_success("peer translation"),
        ]);
        let history = TranslationHistory::new();
        let self_stage =
            stage(provider.config("primary-test-key"), None).with_history(history.clone());
        let peer_stage = TranslationStage::new(
            Translator::new(Some(provider.config("primary-test-key")), None),
            prompts(),
            "Korean",
            "English",
            InputChannel::Peer,
            true,
        )
        .with_history(history.clone());
        let self_translation = self_stage.translate("hello from self").unwrap();
        let peer_translation = peer_stage.translate("hello from peer").unwrap();
        assert_eq!(self_translation.text, "self translation");
        assert_eq!(peer_translation.text, "peer translation");

        let requests = provider.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].body["messages"][1]["content"].as_str().unwrap(),
            "<input>\nhello from self\n</input>"
        );
        // The peer request sees the self utterance with its channel label.
        assert_eq!(
            requests[1].body["messages"][1]["content"].as_str().unwrap(),
            "<context>\n- [self] \"hello from self\"\n</context>\n\n<input>\nhello from peer\n</input>"
        );
        // The shared handle holds both channels in chronological order.
        assert_eq!(
            history.context(),
            "- [self] \"hello from self\"\n- [peer] \"hello from peer\""
        );
    }

    #[test]
    fn typing_callback_wraps_real_provider_attempts_and_clears_on_panic_unwind() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let callback: TypingCallback = {
            let events = Arc::clone(&events);
            Arc::new(move |active| events.lock().unwrap().push(active))
        };
        // No configured provider: no attempt starts, so typing never flickers.
        let offline = TranslationStage::new(
            Translator::new(None, None),
            prompts(),
            "Korean",
            "English",
            InputChannel::SelfUser,
            true,
        )
        .with_typing_callback(Arc::clone(&callback));
        assert_eq!(
            offline.translate("hello"),
            Err(TranslationError::NoProviders)
        );
        assert!(events.lock().unwrap().is_empty());

        // Success: true immediately before the provider call, false after.
        let provider = FakeProvider::start(vec![translation_success("translated")]);
        let online = stage(provider.config("k"), None).with_typing_callback(Arc::clone(&callback));
        assert_eq!(online.translate("hello").unwrap().text, "translated");
        assert_eq!(events.lock().unwrap().as_slice(), &[true, false]);
        provider.finish();

        // Total provider failure: true then false, never left stuck on.
        let failing = FakeProvider::start(vec![translation_failure()]);
        let online = stage(failing.config("k"), None).with_typing_callback(Arc::clone(&callback));
        assert!(online.translate("hello").is_err());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[true, false, true, false]
        );
        failing.finish();

        // Panic unwind drops the RAII guard and clears the indicator.
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = TypingActivityGuard::start(&callback);
            panic!("simulated translation panic");
        }));
        assert!(unwind.is_err());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[true, false, true, false, true, false]
        );
    }

    #[test]
    fn without_providers_nothing_is_recorded_in_history() {
        let history = TranslationHistory::new();
        let offline = TranslationStage::new(
            Translator::new(None, None),
            prompts(),
            "Korean",
            "English",
            InputChannel::SelfUser,
            true,
        )
        .with_history(history.clone());
        assert_eq!(
            offline.translate("hello from self"),
            Err(TranslationError::NoProviders)
        );
        // PuriPuly admits context only for requests that can reach a
        // provider, so an unavailable translation records nothing.
        assert_eq!(history.context(), "");

        let provider = FakeProvider::start(vec![translation_success("translation")]);
        let online = stage(provider.config("primary-test-key"), None).with_history(history);
        online.translate("hello again").unwrap();
        let requests = provider.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].body["messages"][1]["content"].as_str().unwrap(),
            "<input>\nhello again\n</input>"
        );
    }

    #[test]
    fn replacing_providers_mid_translation_keeps_admission_and_attempt_together() {
        // The response is delayed so the replacement lands while the attempt
        // is in flight.
        let provider = FakeProvider::start_with_delay(
            vec![translation_success("too late")],
            Duration::from_millis(150),
        );
        let history = TranslationHistory::new();
        let stage = stage(provider.config("primary-test-key"), None).with_history(history.clone());
        let result = thread::scope(|scope| {
            let running = scope.spawn(|| stage.translate("hello race"));
            let deadline = Instant::now() + Duration::from_secs(2);
            while provider.records.lock().unwrap().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "translation attempt did not start"
                );
                thread::yield_now();
            }
            // The attempt is in flight, so admission already ran with the
            // same provider snapshot. Replacing providers now must not split
            // admission from the attempt.
            stage.translator.replace_providers(None, None);
            running.join().unwrap()
        });
        // The in-flight completion is superseded by the replacement.
        assert_eq!(result, Err(TranslationError::Stale));
        // Admission and attempt agree: the source was recorded exactly
        // because one real attempt started with that snapshot.
        assert_eq!(history.context(), "- [self] \"hello race\"");
        assert_eq!(provider.finish().len(), 1);
    }

    fn stage_with_scene(
        primary: ProviderConfig,
        backup: Option<ProviderConfig>,
        scene: Arc<dyn SceneSnapshotProvider>,
    ) -> TranslationStage {
        stage(primary, backup).with_scene_provider(scene)
    }

    fn user_message(request: &RecordedRequest) -> &str {
        request.body["messages"][1]["content"].as_str().unwrap()
    }

    /// PuriPuly's sequence scene provider: each read advances, clamped to the
    /// last snapshot.
    struct SequenceScene {
        snapshots: Vec<SceneSnapshot>,
        position: AtomicUsize,
    }

    impl SequenceScene {
        fn new(snapshots: Vec<SceneSnapshot>) -> Self {
            Self {
                snapshots,
                position: AtomicUsize::new(0),
            }
        }
    }

    impl SceneSnapshotProvider for SequenceScene {
        fn snapshot(&self) -> SceneSnapshot {
            let position = self.position.fetch_add(1, Ordering::SeqCst);
            self.snapshots[position.min(self.snapshots.len() - 1)]
        }
    }

    #[test]
    fn a_ready_scene_provider_adds_the_people_block() {
        let primary = FakeProvider::start(vec![translation_success("translated text")]);
        let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(SceneSnapshot::ready(3).unwrap());
        let mut pipeline = pipeline(Some(stage_with_scene(
            primary.config("primary-test-key"),
            None,
            scene,
        )));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.chatbox_text(), Some("translated text"));

        let requests = primary.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            user_message(&requests[0]),
            "<scene>\nPeople: 3\n</scene>\n\n<input>\nen:1024\n</input>"
        );
    }

    #[test]
    fn non_ready_scene_statuses_keep_the_user_message_byte_identical() {
        for snapshot in [
            SceneSnapshot::UNAVAILABLE,
            SceneSnapshot::SYNCING,
            SceneSnapshot::DEGRADED,
        ] {
            let primary = FakeProvider::start(vec![translation_success("translated text")]);
            let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(snapshot);
            let mut pipeline = pipeline(Some(stage_with_scene(
                primary.config("primary-test-key"),
                None,
                scene,
            )));
            let completed = complete_one_utterance(&mut pipeline);
            assert_eq!(completed.chatbox_text(), Some("translated text"));

            let requests = primary.finish();
            assert_eq!(requests.len(), 1);
            // Identical to a stage without any scene provider: no scene block.
            assert_eq!(user_message(&requests[0]), "<input>\nen:1024\n</input>");
        }
    }

    #[test]
    fn each_request_reads_a_fresh_scene_snapshot() {
        let primary = FakeProvider::start(vec![
            translation_success("first translation"),
            translation_success("second translation"),
        ]);
        let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(SequenceScene::new(vec![
            SceneSnapshot::ready(2).unwrap(),
            SceneSnapshot::ready(5).unwrap(),
        ]));
        let mut pipeline = pipeline(Some(stage_with_scene(
            primary.config("primary-test-key"),
            None,
            scene,
        )));
        let first = complete_one_utterance(&mut pipeline);
        let second = complete_one_utterance(&mut pipeline);
        assert_eq!(first.chatbox_text(), Some("first translation"));
        assert_eq!(second.chatbox_text(), Some("second translation"));

        let requests = primary.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            user_message(&requests[0]),
            "<scene>\nPeople: 2\n</scene>\n\n<input>\nen:1024\n</input>"
        );
        // The second request reads a fresh snapshot (5, not 2) and still
        // carries the first utterance as history context.
        assert_eq!(
            user_message(&requests[1]),
            "<context>\n- [self] \"en:1024\"\n</context>\n\n<scene>\nPeople: 5\n</scene>\n\n<input>\nen:1024\n</input>"
        );
    }

    #[test]
    fn a_scene_provider_leaves_the_system_prompt_and_context_unchanged() {
        let primary = FakeProvider::start(vec![
            translation_success("first translation"),
            translation_success("second translation"),
        ]);
        let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(SceneSnapshot::ready(2).unwrap());
        let mut pipeline = pipeline(Some(stage_with_scene(
            primary.config("primary-test-key"),
            None,
            scene,
        )));
        complete_one_utterance(&mut pipeline);
        complete_one_utterance(&mut pipeline);

        let requests = primary.finish();
        assert_eq!(requests.len(), 2);
        let expected_system = prompts()
            .render_kind(
                "Korean",
                "English",
                InputChannel::SelfUser,
                true,
                PeerRequestKind::Normal,
                Some("translation-model"),
            )
            .unwrap();
        for request in &requests {
            assert_eq!(
                request.body["messages"][0]["content"].as_str().unwrap(),
                expected_system
            );
        }
        // History behaves exactly as without a scene provider: the first
        // request has no context, the second sees the first utterance.
        assert_eq!(
            user_message(&requests[1]),
            "<context>\n- [self] \"en:1024\"\n</context>\n\n<scene>\nPeople: 2\n</scene>\n\n<input>\nen:1024\n</input>"
        );
    }

    #[test]
    fn the_backup_attempt_receives_the_same_scene_count() {
        let primary = FakeProvider::start(vec![translation_failure()]);
        let backup = FakeProvider::start(vec![translation_success("backup translation")]);
        let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(SceneSnapshot::ready(4).unwrap());
        let mut pipeline = pipeline(Some(stage_with_scene(
            primary.config("primary-test-key"),
            Some(backup.config("backup-test-key")),
            scene,
        )));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.chatbox_text(), Some("backup translation"));

        let primary_requests = primary.finish();
        let backup_requests = backup.finish();
        assert_eq!(primary_requests.len(), 1);
        assert_eq!(backup_requests.len(), 1);
        for request in primary_requests.iter().chain(backup_requests.iter()) {
            assert_eq!(
                user_message(request),
                "<scene>\nPeople: 4\n</scene>\n\n<input>\nen:1024\n</input>"
            );
        }
    }

    #[test]
    fn a_log_driven_shared_tracker_feeds_the_translation_scene() {
        let tracker = SharedSceneTracker::new();
        let lines = [
            "2026.09.08 23:15:21 Debug      -  [Behaviour] Entering Room: VRChat Home",
            "2026.09.08 23:15:22 Debug      -  [Behaviour] OnPlayerJoined Self (usr_self)",
            "2026.09.08 23:15:23 Debug      -  [Behaviour] OnPlayerJoined Other (usr_other)",
            "2026.09.08 23:15:24 Debug      -  [Behaviour] Initialized PlayerAPI \"Self\" is local",
        ];
        for line in lines {
            if let Some(event) = parse_vrchat_scene_line(line) {
                tracker.on_event(&event);
            }
        }
        tracker.settle_if_quiet();
        let snapshot = SceneSnapshotProvider::snapshot(&tracker);
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(2));

        let primary = FakeProvider::start(vec![translation_success("translated text")]);
        let scene: Arc<dyn SceneSnapshotProvider> = Arc::new(tracker);
        let mut pipeline = pipeline(Some(stage_with_scene(
            primary.config("primary-test-key"),
            None,
            scene,
        )));
        let completed = complete_one_utterance(&mut pipeline);
        assert_eq!(completed.chatbox_text(), Some("translated text"));

        let requests = primary.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            user_message(&requests[0]),
            "<scene>\nPeople: 2\n</scene>\n\n<input>\nen:1024\n</input>"
        );
    }
}
