//! Peer-channel pipeline: peer [`AudioChunk`]s -> stateful 16 kHz mono
//! resampling -> an independent peer VAD session -> ASR -> immutable
//! source-text results, with an optional opt-in translation stage after ASR.
//!
//! Rules (see `docs/architecture.md` and `docs/preflight.md`):
//!
//! - Every chunk is resampled to 16 kHz mono by a stateful
//!   [`StreamingResampler`] that is recreated whenever the stream restarts,
//!   so audio from different capture epochs is never mixed.
//! - The peer VAD session uses the PuriPuly peer gating config (0.40/0.30
//!   thresholds, three-frame start commit, 500 ms pre-roll, 500 ms
//!   hangover). Peer hangover never ends an utterance
//!   (`external_delivery_boundaries`); an utterance ends only when this
//!   pipeline seals it: end of stream ([`PeerPipeline::flush`],
//!   [`SpeechEndReason::SourceEof`]), capture discontinuity or a new epoch
//!   ([`SpeechEndReason::SourceDiscontinuity`]), or the utterance-length
//!   rollover ([`SpeechEndReason::DeliveryDeadline`]).
//! - Discontinuity rule: a new capture epoch, a chunk `discontinuity` flag,
//!   or a sample-rate change seals the active utterance (pre-gap audio only)
//!   as `SourceDiscontinuity` and transcribes it, then resets the
//!   resampler, VAD session, and assembler before the new audio is scored.
//!   Post-gap audio starts a fresh utterance; nothing crosses the gap.
//! - Gap detection relies on the producer's `discontinuity` flag, never on
//!   `first_sample` gaps: audio lost inside the native helper does not
//!   advance the adapter's sample counter, so a counter gap cannot reveal
//!   it. The pipeline therefore does not compare `first_sample` values.
//! - Rollover: an open utterance is capped at `max_utterance_samples`
//!   ([`MAX_PEER_UTTERANCE_SAMPLES`], the 30 s ASR decode window, by
//!   default). Reaching the cap seals the utterance with
//!   `DeliveryDeadline` and transcribes it; capture continues with a fresh
//!   utterance. The seal happens between chunks, so a sealed utterance may
//!   exceed the cap by up to one input chunk; memory stays bounded. The
//!   rollover seal preserves the VAD's unscored partial-frame carry, so
//!   audio already pushed but not yet scored lands in the next utterance
//!   instead of being dropped.
//!   PuriPuly's 300 ms rollover pre-roll belongs to the delivery-window
//!   milestone and is not implemented here.
//! - Results are immutable source text with utterance ids and capture-epoch
//!   metadata. A failure never discards completed results: errors carry
//!   them in [`PeerPipelineError::completed`].
//! - Peer translation is explicitly opt-in through [`PeerPipeline::with_translation`].
//!   The source report is always preserved: a successful translation is
//!   attached beside it, a total provider failure attaches a sanitized
//!   [`TranslationError`] and never substitutes partial or untranslated
//!   fallback text, and blank ASR output never reaches a provider.
//! - Peer output has no OSC Chatbox route (peer output is never
//!   Chatbox-eligible) and no overlay or GUI routing.

use std::path::Path;

use transcribe_cpp::CancelToken;

use crate::domain::{AudioChunk, AudioSource};
use crate::resample::{StreamingResampler, TARGET_SAMPLE_RATE};
use crate::self_pipeline::{SpeechTranscriber, TranslationStage, UtteranceTranslation};
use crate::transcribe::{BackendSelection, GgufModel, TranscriptionReport};
use crate::translate::TranslationError;
use crate::utterance::{
    Assembled, UtteranceAssembler, finish_batch_failures, record_batch_failure,
};
use crate::vad_runtime::{
    FrameEngine, SpeechEndReason, VadEvent, VadFailure, VadGating, VadGatingConfig, VadModel,
    VadSessionEngine,
};

/// Default cap on one peer utterance's audio: 30 s at 16 kHz, the ASR
/// decode window. Reaching it rolls the utterance over (see the module
/// docs); it is a threshold checked between chunks, not an exact cut.
pub const MAX_PEER_UTTERANCE_SAMPLES: usize = 30 * TARGET_SAMPLE_RATE as usize;

/// One immutable peer source-text result. `capture_epoch` identifies the
/// capture run the audio came from; an utterance never spans epochs.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerTranscript {
    pub utterance_id: u64,
    pub capture_epoch: u64,
    pub report: TranscriptionReport,
    /// `None` when peer translation is disabled or the ASR text is blank;
    /// `Some(Err)` when every provider failed. The source report above is
    /// always preserved beside it; peer output is never Chatbox-eligible.
    pub translation: Option<Result<UtteranceTranslation, TranslationError>>,
}

/// A failed push or flush. `completed` carries every utterance that
/// finished before the failure (including utterances the VAD sealed into
/// the failed batch), so a VAD/ASR error never discards finished audio or
/// transcripts.
#[derive(Debug, PartialEq)]
pub struct PeerPipelineError {
    pub error: String,
    pub completed: Vec<PeerTranscript>,
}

impl std::fmt::Display for PeerPipelineError {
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

impl std::error::Error for PeerPipelineError {}

pub struct PeerPipeline<E: FrameEngine, T: SpeechTranscriber> {
    gating: VadGating<E>,
    transcriber: T,
    language: String,
    translation: Option<TranslationStage>,
    assembler: UtteranceAssembler,
    resampler: Option<StreamingResampler>,
    epoch: Option<u64>,
    sample_rate: Option<u32>,
    max_utterance_samples: usize,
}

impl<E: FrameEngine, T: SpeechTranscriber> PeerPipeline<E, T> {
    pub fn new(gating: VadGating<E>, transcriber: T, language: impl Into<String>) -> Self {
        Self {
            gating,
            transcriber,
            language: language.into(),
            translation: None,
            assembler: UtteranceAssembler::default(),
            resampler: None,
            epoch: None,
            sample_rate: None,
            max_utterance_samples: MAX_PEER_UTTERANCE_SAMPLES,
        }
    }

    /// Enable the opt-in translation stage for every completed utterance.
    /// The source report is always preserved; a provider failure attaches a
    /// sanitized error instead of replacing the source text.
    pub fn with_translation(mut self, stage: TranslationStage) -> Self {
        self.translation = Some(stage);
        self
    }

    /// Override the utterance-length cap (see the module docs). Primarily
    /// for deterministic tests and future tuning.
    pub fn with_max_utterance_samples(mut self, max_utterance_samples: usize) -> Self {
        self.max_utterance_samples = max_utterance_samples.max(1);
        self
    }

    /// The capture epoch currently being consumed, if any.
    pub fn capture_epoch(&self) -> Option<u64> {
        self.epoch
    }

    pub fn gating(&self) -> &VadGating<E> {
        &self.gating
    }

    /// Resample one peer chunk to 16 kHz mono, score it through the peer
    /// VAD session, and transcribe every utterance the events seal. A
    /// discontinuity seal that fails (for example an ASR error on the
    /// pre-gap audio) does not drop the triggering chunk: the chunk is
    /// still processed, and the failures are aggregated in a stable order
    /// (the seal failure first, then the new chunk's).
    pub fn push_chunk(
        &mut self,
        chunk: AudioChunk,
    ) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
        if chunk.source != AudioSource::Peer {
            // Microphone and process-audio clocks are never merged.
            return Err(PeerPipelineError {
                error: "the peer pipeline received a non-peer audio chunk".into(),
                completed: Vec::new(),
            });
        }
        let mut completed = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        if self.epoch != Some(chunk.capture_epoch)
            || chunk.discontinuity
            || self.sample_rate != Some(chunk.sample_rate)
        {
            // A failed seal must not drop the triggering chunk: the chunk
            // belongs to the new epoch and is processed below.
            if let Err(error) = self.seal_for_discontinuity(&mut completed) {
                failures.push(error);
            }
            self.epoch = Some(chunk.capture_epoch);
            self.sample_rate = Some(chunk.sample_rate);
        }
        if self.resampler.is_none() {
            match StreamingResampler::new(chunk.sample_rate) {
                Ok(resampler) => self.resampler = Some(resampler),
                Err(error) => {
                    failures.push(format!("could not create the peer resampler: {error}"));
                    return Err(PeerPipelineError {
                        error: failures.join("; "),
                        completed,
                    });
                }
            }
        }
        let Some(resampler) = self.resampler.as_mut() else {
            // Unreachable after the initialization above; kept panic-free.
            failures.push("the peer resampler is unavailable".into());
            return Err(PeerPipelineError {
                error: failures.join("; "),
                completed,
            });
        };
        let resampled = match resampler.push(&chunk.samples) {
            Ok(resampled) => resampled,
            Err(error) => {
                // The resampler rejects non-finite audio before any state
                // changes, so the stream stays usable after this error.
                failures.push(format!("peer audio resampling failed: {error}"));
                return Err(PeerPipelineError {
                    error: failures.join("; "),
                    completed,
                });
            }
        };
        let epoch = chunk.capture_epoch;
        match self.gating.push_samples(&resampled) {
            Ok(events) => {
                if let Err(error) = self.consume(events, epoch, &mut completed) {
                    failures.push(error);
                    return Err(PeerPipelineError {
                        error: failures.join("; "),
                        completed,
                    });
                }
            }
            Err(failure) => {
                let salvaged = self.salvage(failure, epoch, completed);
                failures.push(salvaged.error);
                return Err(PeerPipelineError {
                    error: failures.join("; "),
                    completed: salvaged.completed,
                });
            }
        }
        if let Err(error) = self.rollover(&mut completed) {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(PeerPipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    /// End of the peer stream: drain the resampler tail into the VAD, score
    /// the zero-padded final frame, and seal any active utterance as
    /// [`SpeechEndReason::SourceEof`]. Processing state resets — the
    /// resampler is drained and dropped, the VAD gating seals and resets —
    /// while the epoch and sample-rate bookkeeping may remain, so the next
    /// chunk of the same stream starts a fresh resampler without a
    /// discontinuity seal.
    pub fn flush(&mut self) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
        let mut completed = Vec::new();
        let epoch = self.epoch.unwrap_or_default();
        if let Some(resampler) = self.resampler.take() {
            match resampler.finish() {
                Ok(tail) => match self.gating.push_samples(&tail) {
                    Ok(events) => {
                        if let Err(error) = self.consume(events, epoch, &mut completed) {
                            return Err(PeerPipelineError { error, completed });
                        }
                    }
                    Err(failure) => return Err(self.salvage(failure, epoch, completed)),
                },
                Err(error) => {
                    return Err(PeerPipelineError {
                        error: format!("peer audio resampling failed: {error}"),
                        completed,
                    });
                }
            }
        }
        match self.gating.flush() {
            Ok(events) => {
                if let Err(error) = self.consume(events, epoch, &mut completed) {
                    return Err(PeerPipelineError { error, completed });
                }
            }
            Err(failure) => return Err(self.salvage(failure, epoch, completed)),
        }
        Ok(completed)
    }

    /// Full reset without sealing: drops the open utterance, resampler, and
    /// epoch tracking. Owner-initiated teardown; the discontinuity path in
    /// [`Self::push_chunk`] is the one that preserves pre-gap speech.
    pub fn reset(&mut self) {
        self.gating.reset();
        self.assembler.reset();
        self.resampler = None;
        self.epoch = None;
        self.sample_rate = None;
    }

    /// Discontinuity rule: seal the active utterance (pre-gap audio) as
    /// [`SpeechEndReason::SourceDiscontinuity`] and transcribe it, then
    /// reset every stream state so no audio crosses the gap. The sealed
    /// transcript is stamped with the epoch its audio belongs to. A
    /// transcription failure comes back as a plain error string with the
    /// completions left in `completed`, so the caller can still process the
    /// chunk that triggered the discontinuity.
    fn seal_for_discontinuity(
        &mut self,
        completed: &mut Vec<PeerTranscript>,
    ) -> Result<(), String> {
        // The sealed audio belongs to the epoch that is ending; with no
        // previous epoch no utterance can be active, so the stamp is unused.
        let audio_epoch = self.epoch.unwrap_or_default();
        let event = self
            .gating
            .seal_active(SpeechEndReason::SourceDiscontinuity);
        let result = match event {
            Some(event) => self.consume(vec![event], audio_epoch, completed),
            None => Ok(()),
        };
        // seal_active already reset the gating. Reset the rest even when
        // transcription failed, so a failure cannot leave stream state that
        // would mix audio across the gap; any desynced assembler leftover is
        // dropped (its desync was already reported).
        self.assembler.reset();
        self.resampler = None;
        self.epoch = None;
        self.sample_rate = None;
        result
    }

    /// Utterance-length cap: seal and transcribe the open utterance when it
    /// reaches `max_utterance_samples`; capture then continues fresh. The
    /// continuing seal preserves the VAD's unscored partial-frame carry, so
    /// pushed-but-unscored audio lands in the next utterance.
    fn rollover(&mut self, completed: &mut Vec<PeerTranscript>) -> Result<(), String> {
        if self.assembler.buffered_samples() < self.max_utterance_samples {
            return Ok(());
        }
        if let Some(event) = self.gating.seal_active_continuing() {
            let epoch = self.epoch.unwrap_or_default();
            self.consume(vec![event], epoch, completed)?;
        }
        Ok(())
    }

    /// Consume whatever the failed VAD batch emitted before the failure (the
    /// gating seals any active utterance into `VadFailure::events`), then
    /// surface the VAD error with those completions attached instead of
    /// dropping them.
    fn salvage(
        &mut self,
        failure: VadFailure,
        epoch: u64,
        mut completed: Vec<PeerTranscript>,
    ) -> PeerPipelineError {
        let vad_error = failure.error.to_string();
        match self.consume(failure.events, epoch, &mut completed) {
            Ok(()) => PeerPipelineError {
                error: format!("VAD failed: {vad_error}"),
                completed,
            },
            Err(error) => PeerPipelineError {
                error: format!("VAD failed: {vad_error}; {error}"),
                completed,
            },
        }
    }

    /// Assemble and transcribe every utterance in `events`, stamping results
    /// with `epoch`. Failures (ASR errors, VAD desync) are aggregated
    /// instead of aborting the batch, so later utterances are never dropped
    /// and the assembler never desyncs; completed utterances are always
    /// appended to `completed`.
    fn consume(
        &mut self,
        events: Vec<VadEvent>,
        epoch: u64,
        completed: &mut Vec<PeerTranscript>,
    ) -> Result<(), String> {
        let mut failures: Vec<String> = Vec::new();
        let mut suppressed_failures = 0;
        for event in events {
            match self.assembler.push(event) {
                Assembled::Pending => {}
                Assembled::Desync(message) => {
                    record_batch_failure(&mut failures, &mut suppressed_failures, message);
                }
                Assembled::Completed(utterance) => {
                    match self.transcriber.transcribe(
                        &utterance.samples,
                        &self.language,
                        &CancelToken::new(),
                    ) {
                        Ok(report) => {
                            let translation = if report.text.trim().is_empty() {
                                // Blank ASR output is never sent to a
                                // translation provider (it could fabricate an
                                // answer) and keeps its source-only result.
                                None
                            } else {
                                self.translation
                                    .as_ref()
                                    .map(|stage| stage.translate(&report.text))
                            };
                            completed.push(PeerTranscript {
                                utterance_id: utterance.utterance_id,
                                capture_epoch: epoch,
                                report,
                                translation,
                            });
                        }
                        Err(error) => {
                            // Keep processing the batch: later utterances are
                            // still assembled and transcribed. The assembler
                            // was already cleared by the seal.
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
}

/// Load the verified peer VAD (PuriPuly peer gating config) and the GGUF
/// ASR model, wired into a [`PeerPipeline`]. The opt-in translation stage is
/// attached only when the caller explicitly provides one.
pub fn load(
    vad_path: &Path,
    asr_path: &Path,
    backend: BackendSelection,
    language: impl Into<String>,
    translation: Option<TranslationStage>,
) -> Result<PeerPipeline<VadSessionEngine, GgufModel>, String> {
    let vad = VadModel::load_verified(vad_path)?;
    let gating = vad.open_gating(VadGatingConfig::peer_capture())?;
    let asr = GgufModel::load(asr_path, backend)?;
    let pipeline = PeerPipeline::new(gating, asr, language);
    Ok(match translation {
        Some(stage) => pipeline.with_translation(stage),
        None => pipeline,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::vad_runtime::VadError;
    use std::collections::VecDeque;

    const FRAME: usize = 512;

    /// Frame engine driven by a per-frame script; records every scored
    /// frame so tests can verify exact frame accounting.
    struct FakeEngine {
        script: VecDeque<Result<f32, VadError>>,
        scored: Vec<Vec<f32>>,
        resets: usize,
    }

    impl FakeEngine {
        fn scripted(probabilities: &[f32]) -> Self {
            Self {
                script: probabilities.iter().map(|&p| Ok(p)).collect(),
                scored: Vec::new(),
                resets: 0,
            }
        }
    }

    impl FrameEngine for FakeEngine {
        fn frame_samples(&self) -> usize {
            FRAME
        }

        fn score_frame(&mut self, frame: &[f32]) -> Result<f32, VadError> {
            assert_eq!(frame.len(), FRAME, "engines see exact frames");
            self.scored.push(frame.to_vec());
            self.script.pop_front().unwrap_or(Ok(0.0))
        }

        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    /// ASR stub that encodes the sample count in the text.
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
            StubTranscriber.transcribe(samples, language, _cancelled)
        }
    }

    fn pipeline(probabilities: &[f32]) -> PeerPipeline<FakeEngine, StubTranscriber> {
        let gating = VadGating::new(
            FakeEngine::scripted(probabilities),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        PeerPipeline::new(gating, StubTranscriber, "en")
    }

    fn chunk(epoch: u64, first_sample: u64, samples: Vec<f32>) -> AudioChunk {
        AudioChunk {
            source: AudioSource::Peer,
            capture_epoch: epoch,
            first_sample,
            sample_rate: TARGET_SAMPLE_RATE,
            discontinuity: false,
            samples,
        }
    }

    fn speech_chunk(epoch: u64, first_sample: u64, frames: usize) -> AudioChunk {
        chunk(epoch, first_sample, vec![0.5; frames * FRAME])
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
    fn peer_speech_commits_after_three_frames_and_flush_seals_it() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9]);
        // Two onset frames: no commit yet (three-frame start).
        assert!(
            pipeline
                .push_chunk(speech_chunk(1, 0, 2))
                .unwrap()
                .is_empty()
        );
        // The third frame commits; nothing is transcribed before a seal.
        assert!(
            pipeline
                .push_chunk(speech_chunk(1, 2 * FRAME as u64, 1))
                .unwrap()
                .is_empty()
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 1);
        assert_eq!(completed[0].capture_epoch, 1);
        // Three frames, no pre-roll at the start of the stream.
        assert_eq!(completed[0].report.text, "en:1536");
    }

    #[test]
    fn peer_onset_carries_the_pre_roll_ring() {
        let mut script = vec![0.0; 16];
        script.extend([0.9, 0.9, 0.9]);
        let mut pipeline = pipeline(&script);
        pipeline.push_chunk(speech_chunk(1, 0, 16)).unwrap();
        pipeline
            .push_chunk(speech_chunk(1, 16 * FRAME as u64, 3))
            .unwrap();
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        // The 500 ms pre-roll ring (8000 samples) precedes the onset frames.
        assert_eq!(completed[0].report.text, format!("en:{}", 8000 + 3 * FRAME));
    }

    #[test]
    fn peer_hangover_never_ends_speech() {
        let mut script = vec![0.9, 0.9, 0.9];
        script.extend(std::iter::repeat_n(0.0, 20));
        let mut pipeline = pipeline(&script);
        let completed = pipeline.push_chunk(speech_chunk(1, 0, 23)).unwrap();
        assert!(
            completed.is_empty(),
            "hangover must not seal a peer utterance"
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, format!("en:{}", 23 * FRAME));
    }

    #[test]
    fn exact_frame_accounting_at_the_target_rate() {
        let mut pipeline = pipeline(&[0.0; 4]);
        let audio: Vec<f32> = (0..1000).map(|index| (index % 13) as f32 / 13.0).collect();
        pipeline.push_chunk(chunk(1, 0, audio.clone())).unwrap();
        assert_eq!(
            pipeline.gating().engine().scored.len(),
            1,
            "only one exact frame so far"
        );
        pipeline.push_chunk(chunk(1, 1000, vec![0.25; 24])).unwrap();
        let scored = &pipeline.gating().engine().scored;
        assert_eq!(scored.len(), 2);
        let mut expected = audio;
        expected.extend([0.25; 24]);
        assert_eq!(
            scored.concat(),
            expected,
            "16 kHz audio passes through unchanged and in order"
        );
        pipeline.flush().unwrap();
        assert_eq!(
            pipeline.gating().engine().scored.len(),
            2,
            "flush with an empty carry adds nothing"
        );
    }

    #[test]
    fn audio_is_resampled_to_16khz_and_the_tail_is_flushed() {
        let source: Vec<f32> = (0..48_000)
            .map(|index| (index as f32 * 0.01).sin() * 0.5)
            .collect();
        let expected = crate::resample::resample(&source, 48_000).unwrap();
        let mut pipeline = pipeline(&[]);
        let mut source_chunk = chunk(1, 0, source);
        source_chunk.sample_rate = 48_000;
        pipeline.push_chunk(source_chunk).unwrap();
        pipeline.flush().unwrap();
        let scored = &pipeline.gating().engine().scored;
        let flat = scored.concat();
        assert_eq!(flat.len(), expected.len().div_ceil(FRAME) * FRAME);
        assert_eq!(
            &flat[..expected.len()],
            &expected[..],
            "resampled audio matches the one-shot reference"
        );
    }

    #[test]
    fn a_new_epoch_seals_pre_gap_speech_and_never_mixes_audio() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9, 0.9, 0.9, 0.9]);
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap(); // utterance 1 open
        let completed = pipeline.push_chunk(speech_chunk(2, 0, 3)).unwrap();
        assert_eq!(
            completed.len(),
            1,
            "the epoch change seals the open utterance"
        );
        assert_eq!(completed[0].utterance_id, 1);
        assert_eq!(completed[0].capture_epoch, 1);
        assert_eq!(completed[0].report.text, "en:1536");
        // The new epoch's audio starts a fresh utterance after the reset.
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 2);
        assert_eq!(completed[0].capture_epoch, 2);
        assert_eq!(
            completed[0].report.text, "en:1536",
            "no pre-gap audio leaked into the new epoch's utterance"
        );
    }

    #[test]
    fn the_discontinuity_flag_resets_within_the_same_epoch() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9, 0.9, 0.9, 0.9]);
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap();
        let mut flagged = speech_chunk(1, 3 * FRAME as u64, 3);
        flagged.discontinuity = true;
        let completed = pipeline.push_chunk(flagged).unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].capture_epoch, 1);
        assert_eq!(completed[0].report.text, "en:1536");
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(
            completed[0].report.text, "en:1536",
            "a flagged discontinuity resets like a new epoch"
        );
    }

    #[test]
    fn a_sample_rate_change_resets_the_resampler() {
        // Three onset frames for the first utterance, three for the second.
        let mut pipeline = pipeline(&[0.9; 6]);
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap(); // 16 kHz, open
        let mut rate_changed = chunk(1, 3 * FRAME as u64, vec![0.5; 4_800]);
        rate_changed.sample_rate = 48_000;
        let completed = pipeline.push_chunk(rate_changed).unwrap();
        assert_eq!(completed.len(), 1, "a rate change is a discontinuity");
        assert_eq!(completed[0].report.text, "en:1536");
        // 4800 samples at 48 kHz resample to exactly 1600 at 16 kHz, scored
        // as three full frames plus one zero-padded flush frame.
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].capture_epoch, 1);
        assert_eq!(completed[0].report.text, "en:2048");
    }

    #[test]
    fn rollover_seals_at_the_cap_and_capture_continues() {
        let mut pipeline = pipeline(&[0.9; 12]).with_max_utterance_samples(2048);
        let first = pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap(); // 1536 < 2048
        assert!(first.is_empty());
        let second = pipeline.push_chunk(speech_chunk(1, 1536, 3)).unwrap(); // 3072 >= 2048
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].utterance_id, 1);
        assert_eq!(second[0].report.text, "en:3072");
        let third = pipeline.push_chunk(speech_chunk(1, 3072, 3)).unwrap();
        assert!(third.is_empty(), "a fresh utterance starts after rollover");
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].utterance_id, 2);
        assert_eq!(flushed[0].report.text, "en:1536");
    }

    #[test]
    fn rollover_preserves_the_unscored_partial_frame_carry() {
        let mut pipeline = pipeline(&[0.9; 8]).with_max_utterance_samples(2048);
        // Four onset frames commit utterance 1 (2048 buffered, at the cap);
        // 200 samples of a fifth frame stay unscored in the VAD carry when
        // the rollover seal fires.
        let mut first = vec![0.5; 4 * FRAME];
        first.extend([0.7; 200]);
        let sealed = pipeline.push_chunk(chunk(1, 0, first)).unwrap();
        assert_eq!(sealed.len(), 1, "the cap rollover seals utterance 1");
        assert_eq!(sealed[0].report.text, "en:2048");
        // 312 new samples complete the carried frame; two more frames commit
        // utterance 2 below the cap. The carried samples must be scored into
        // the new stream, not dropped with the seal.
        let mut second = vec![0.8; 312];
        second.extend([0.5; 2 * FRAME]);
        assert!(
            pipeline
                .push_chunk(chunk(1, 2248, second))
                .unwrap()
                .is_empty()
        );
        let scored = &pipeline.gating().engine().scored;
        assert_eq!(scored.len(), 7);
        let mut carried_frame = vec![0.7; 200];
        carried_frame.extend([0.8; 312]);
        assert_eq!(
            scored[4], carried_frame,
            "the unscored carry is scored into the next stream"
        );
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].utterance_id, 2);
        assert_eq!(flushed[0].report.text, "en:1536");
    }

    #[test]
    fn a_failed_discontinuity_seal_does_not_drop_the_new_epoch_chunk() {
        let gating = VadGating::new(
            FakeEngine::scripted(&[0.9; 6]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline = PeerPipeline::new(gating, FailFirstTranscriber { calls: 0 }, "en");
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap(); // utterance 1 open
        let error = pipeline.push_chunk(speech_chunk(2, 0, 3)).unwrap_err();
        assert!(error.error.contains("ASR failed for utterance 1"));
        assert!(error.error.contains("asr boom"));
        assert!(error.completed.is_empty());
        // The triggering chunk was still processed: the new epoch was
        // adopted and its audio scored, so flush seals its transcript.
        assert_eq!(pipeline.capture_epoch(), Some(2));
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 2);
        assert_eq!(completed[0].capture_epoch, 2);
        assert_eq!(completed[0].report.text, "en:1536");
    }

    #[test]
    fn a_seal_failure_and_a_new_chunk_failure_aggregate_in_order() {
        let gating = VadGating::new(
            FakeEngine::scripted(&[0.9; 6]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline = PeerPipeline::new(gating, FailFirstTranscriber { calls: 0 }, "en");
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap(); // utterance 1 open
        let mut poisoned = speech_chunk(2, 0, 3);
        poisoned.samples[0] = f32::NAN;
        let error = pipeline.push_chunk(poisoned).unwrap_err();
        let seal_at = error.error.find("ASR failed for utterance 1").unwrap();
        let chunk_at = error.error.find("resampling failed").unwrap();
        assert!(
            seal_at < chunk_at,
            "the seal failure precedes the new chunk's: {}",
            error.error
        );
        assert!(error.completed.is_empty());
        // The new epoch's stream is intact: valid audio still scores.
        assert!(
            pipeline
                .push_chunk(speech_chunk(2, 0, 3))
                .unwrap()
                .is_empty()
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].capture_epoch, 2);
        assert_eq!(completed[0].report.text, "en:1536");
    }

    #[test]
    fn completed_results_survive_a_later_asr_failure() {
        let gating =
            VadGating::new(FakeEngine::scripted(&[]), VadGatingConfig::peer_capture()).unwrap();
        let mut pipeline = PeerPipeline::new(gating, FailFirstTranscriber { calls: 0 }, "en");
        let mut completed = Vec::new();
        let error = pipeline
            .consume(
                vec![
                    speech_start(1, 512),
                    speech_end(1),
                    speech_start(2, 256),
                    speech_end(2),
                ],
                7,
                &mut completed,
            )
            .unwrap_err();
        assert!(error.contains("ASR failed for utterance 1"));
        assert!(error.contains("asr boom"));
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 2);
        assert_eq!(completed[0].capture_epoch, 7);
        assert_eq!(completed[0].report.text, "en:256");
    }

    #[test]
    fn a_vad_failure_salvages_sealed_utterances() {
        let engine = FakeEngine {
            script: [
                Ok(0.9),
                Ok(0.9),
                Ok(0.9),
                Err(VadError::Engine("synthetic failure".into())),
            ]
            .into(),
            scored: Vec::new(),
            resets: 0,
        };
        let gating = VadGating::new(engine, VadGatingConfig::peer_capture()).unwrap();
        let mut pipeline = PeerPipeline::new(gating, StubTranscriber, "en");
        let error = pipeline.push_chunk(speech_chunk(1, 0, 4)).unwrap_err();
        assert!(error.error.contains("VAD failed"));
        assert!(error.error.contains("synthetic failure"));
        assert_eq!(error.completed.len(), 1);
        assert_eq!(error.completed[0].utterance_id, 1);
        assert_eq!(error.completed[0].capture_epoch, 1);
        assert_eq!(error.completed[0].report.text, "en:1536");
        assert!(error.to_string().contains("1 completed utterance(s)"));
    }

    #[test]
    fn a_non_peer_chunk_is_rejected_without_touching_state() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9]);
        let mut wrong = speech_chunk(1, 0, 3);
        wrong.source = AudioSource::SelfSource;
        let error = pipeline.push_chunk(wrong).unwrap_err();
        assert!(error.error.contains("non-peer"));
        assert!(error.completed.is_empty());
        // The pipeline is untouched: peer audio still works.
        assert!(
            pipeline
                .push_chunk(speech_chunk(1, 0, 3))
                .unwrap()
                .is_empty()
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1536");
    }

    #[test]
    fn non_finite_audio_is_rejected_without_advancing_the_stream() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9]);
        let error = pipeline
            .push_chunk(chunk(1, 0, vec![0.5, f32::NAN]))
            .unwrap_err();
        assert!(error.error.contains("resampling failed"));
        assert!(error.completed.is_empty());
        // The stream continues: valid audio in the same epoch is scored.
        assert!(
            pipeline
                .push_chunk(speech_chunk(1, 2, 3))
                .unwrap()
                .is_empty()
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1536");
    }

    #[test]
    fn flush_without_audio_is_quiet() {
        let mut pipeline = pipeline(&[]);
        assert!(pipeline.flush().unwrap().is_empty());
        assert!(pipeline.flush().unwrap().is_empty());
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

    fn prompts() -> crate::prompt::PromptSet {
        crate::prompt::PromptSet::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("prompts"),
        )
        .unwrap()
    }

    /// A peer translation stage with no configured providers: any provider
    /// attempt fails deterministically with `NoProviders` and never touches
    /// the network.
    fn offline_peer_stage() -> TranslationStage {
        TranslationStage::new(
            crate::translate::Translator::new(None, None),
            prompts(),
            "Korean",
            "English",
            crate::prompt::InputChannel::Peer,
            true,
        )
    }

    #[test]
    fn translation_is_disabled_by_default() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9]);
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap();
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1536");
        assert_eq!(completed[0].translation, None);
    }

    #[test]
    fn a_translation_failure_preserves_the_immutable_source_text() {
        let gating = VadGating::new(
            FakeEngine::scripted(&[0.9, 0.9, 0.9]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline =
            PeerPipeline::new(gating, StubTranscriber, "en").with_translation(offline_peer_stage());
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap();
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].utterance_id, 1);
        assert_eq!(completed[0].capture_epoch, 1);
        // The source report is untouched; the failure rides beside it.
        assert_eq!(completed[0].report.text, "en:1536");
        assert_eq!(
            completed[0].translation,
            Some(Err(TranslationError::NoProviders))
        );
    }

    #[test]
    fn blank_asr_output_never_reaches_a_provider() {
        let gating = VadGating::new(
            FakeEngine::scripted(&[0.9, 0.9, 0.9]),
            VadGatingConfig::peer_capture(),
        )
        .unwrap();
        let mut pipeline = PeerPipeline::new(gating, BlankTranscriber, "en")
            .with_translation(offline_peer_stage());
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap();
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "  ");
        // With no providers configured, any provider call would surface as
        // Some(Err(NoProviders)); None proves the stage was never invoked.
        assert_eq!(completed[0].translation, None);
    }

    #[test]
    fn reset_drops_the_open_utterance_without_sealing() {
        let mut pipeline = pipeline(&[0.9, 0.9, 0.9, 0.9, 0.9, 0.9]);
        pipeline.push_chunk(speech_chunk(1, 0, 3)).unwrap();
        pipeline.reset();
        assert_eq!(pipeline.capture_epoch(), None);
        // After the reset the same audio starts over cleanly.
        assert!(
            pipeline
                .push_chunk(speech_chunk(1, 0, 3))
                .unwrap()
                .is_empty()
        );
        let completed = pipeline.flush().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].report.text, "en:1536");
    }

    /// Optional real-model smoke test: set HEX_VRC_VAD_GGUF,
    /// HEX_VRC_ASR_GGUF, and HEX_VRC_VAD_WAV (16 kHz mono PCM16 with speech)
    /// to run it. Foreign fixtures load unverified; the pinned VAD artifact
    /// is verified by size first, like `vad_runtime`'s smoke test.
    #[test]
    fn real_model_smoke() {
        let (Some(vad_path), Some(asr_path), Some(wav_path)) = (
            std::env::var_os("HEX_VRC_VAD_GGUF"),
            std::env::var_os("HEX_VRC_ASR_GGUF"),
            std::env::var_os("HEX_VRC_VAD_WAV"),
        ) else {
            return;
        };

        let vad_path = Path::new(&vad_path);
        let pinned = crate::vad::puripuly_artifact_spec();
        let vad = if std::fs::metadata(vad_path).is_ok_and(|meta| meta.len() == pinned.bytes) {
            VadModel::load_verified(vad_path).unwrap()
        } else {
            VadModel::load(vad_path).unwrap()
        };
        let gating = vad.open_gating(VadGatingConfig::peer_capture()).unwrap();
        let asr = GgufModel::load(Path::new(&asr_path), BackendSelection::Cpu).unwrap();
        let mut pipeline = PeerPipeline::new(gating, asr, "en");

        let mut reader = hound::WavReader::open(Path::new(&wav_path)).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1, "fixture must be mono");
        assert_eq!(
            spec.sample_rate, TARGET_SAMPLE_RATE,
            "fixture must be 16 kHz"
        );
        assert_eq!(spec.bits_per_sample, 16, "fixture must be PCM16");
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32768.0)
            .collect();

        let mut completed = Vec::new();
        let mut first_sample = 0_u64;
        for block in audio.chunks(4 * FRAME) {
            completed.extend(
                pipeline
                    .push_chunk(chunk(1, first_sample, block.to_vec()))
                    .unwrap(),
            );
            first_sample += block.len() as u64;
        }
        completed.extend(pipeline.flush().unwrap());
        assert!(
            !completed.is_empty(),
            "speech fixture must produce a peer transcript"
        );
        assert!(completed.iter().all(|item| item.capture_epoch == 1));
    }
}
