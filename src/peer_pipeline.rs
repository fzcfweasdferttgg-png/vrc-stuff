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

use crate::chunk_stream::ChunkStream;
use crate::domain::{AudioChunk, AudioSource};
use crate::resample::TARGET_SAMPLE_RATE;
use crate::self_pipeline::{
    SpeechTranscriber, TranslationStage, UtteranceTranscript, UtteranceTranslation, consume_events,
};
use crate::transcribe::{BackendSelection, GgufModel, TranscriptionReport};
use crate::translate::TranslationError;
use crate::vad_runtime::{
    FrameEngine, VadEvent, VadGating, VadGatingConfig, VadModel, VadSessionEngine,
};

/// Default cap on one peer utterance's audio: 30 s at 16 kHz, the ASR
/// decode window. Checked after every engine-sized frame piece, so no
/// emitted utterance exceeds the cap (see the module docs).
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
    stream: ChunkStream<E>,
    transcriber: T,
    language: String,
    translation: Option<TranslationStage>,
}

impl<E: FrameEngine, T: SpeechTranscriber> PeerPipeline<E, T> {
    pub fn new(gating: VadGating<E>, transcriber: T, language: impl Into<String>) -> Self {
        Self {
            stream: ChunkStream::new(gating, MAX_PEER_UTTERANCE_SAMPLES, "peer"),
            transcriber,
            language: language.into(),
            translation: None,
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
        self.stream.set_max_utterance_samples(max_utterance_samples);
        self
    }

    /// The capture epoch currently being consumed, if any.
    pub fn capture_epoch(&self) -> Option<u64> {
        self.stream.epoch()
    }

    pub fn gating(&self) -> &VadGating<E> {
        self.stream.gating()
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
        if let Some((audio_epoch, event)) = self.stream.check_discontinuity(&chunk) {
            let sealed = self.consume(vec![event], audio_epoch, &mut completed);
            self.stream.clear_assembler();
            if let Err(error) = sealed {
                failures.push(error);
            }
        }
        let resampled = match self.stream.resample(&chunk.samples, chunk.sample_rate) {
            Ok(resampled) => resampled,
            Err(error) => {
                failures.push(error);
                return Err(PeerPipelineError {
                    error: failures.join("; "),
                    completed,
                });
            }
        };
        let epoch = self.stream.epoch().unwrap_or_default();
        let mut utterances = Vec::new();
        if let Err(error) = self.push_pieces(&resampled, &mut utterances) {
            failures.push(error);
        }
        completed.extend(utterances.into_iter().map(|item| item.into_peer(epoch)));
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(PeerPipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    /// End of the peer stream: drain the resampler tail through the same
    /// bounded piecewise rollover path, score the zero-padded final frame,
    /// and seal any active utterance as `SourceEof`. Processing state resets
    /// while the epoch/rate bookkeeping may remain, so the next chunk of the
    /// same stream starts a fresh resampler without a discontinuity seal.
    pub fn flush(&mut self) -> Result<Vec<PeerTranscript>, PeerPipelineError> {
        let mut utterances = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        match self.stream.finish_resampler() {
            Ok(Some(tail)) => {
                if let Err(error) = self.push_pieces(&tail, &mut utterances) {
                    failures.push(error);
                }
            }
            Ok(None) => {}
            Err(error) => {
                failures.push(error);
                let completed = utterances
                    .into_iter()
                    .map(|item| item.into_peer(self.stream.epoch().unwrap_or_default()))
                    .collect();
                return Err(PeerPipelineError {
                    error: failures.join("; "),
                    completed,
                });
            }
        }
        let epoch = self.stream.epoch().unwrap_or_default();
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
                    &mut utterances,
                ),
                Err(failure) => {
                    let vad_error = failure.error.to_string();
                    match consume_events(
                        assembler,
                        transcriber,
                        language,
                        translation.as_ref(),
                        failure.events,
                        &mut utterances,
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
        let completed = utterances
            .into_iter()
            .map(|item| item.into_peer(epoch))
            .collect();
        if failures.is_empty() {
            Ok(completed)
        } else {
            Err(PeerPipelineError {
                error: failures.join("; "),
                completed,
            })
        }
    }

    /// Full reset without sealing: drops the open utterance, resampler, and
    /// epoch tracking. Owner-initiated teardown; the discontinuity path in
    /// [`Self::push_chunk`] is the one that preserves pre-gap speech.
    pub fn reset(&mut self) {
        self.stream.reset();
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

    fn consume(
        &mut self,
        events: Vec<VadEvent>,
        epoch: u64,
        completed: &mut Vec<PeerTranscript>,
    ) -> Result<(), String> {
        let mut utterances = Vec::new();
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
                &mut utterances,
            )
        };
        completed.extend(utterances.into_iter().map(|item| item.into_peer(epoch)));
        result
    }
}

impl UtteranceTranscript {
    fn into_peer(self, capture_epoch: u64) -> PeerTranscript {
        PeerTranscript {
            utterance_id: self.utterance_id,
            capture_epoch,
            report: self.report,
            translation: self.translation,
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
    use crate::vad_runtime::SpeechEndReason;
    use crate::vad_runtime::VadError;
    use std::collections::VecDeque;
    use transcribe_cpp::CancelToken;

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

    fn sample_count(text: &str) -> usize {
        text.rsplit(':').next().unwrap().parse().unwrap()
    }

    #[test]
    fn six_second_chunks_and_eof_tails_never_exceed_the_cap() {
        let cap = 10_000;
        let mut pipeline = pipeline(&[0.9; 400]).with_max_utterance_samples(cap);
        pipeline
            .push_chunk(chunk(1, 0, vec![0.0; 16 * FRAME]))
            .unwrap();
        // One six-second 48 kHz chunk (288,000 samples -> 96,000 at 16 kHz).
        let mut six_second_chunk = chunk(1, 0, vec![0.5; 6 * 48_000]);
        six_second_chunk.sample_rate = 48_000;
        let mut completed = pipeline.push_chunk(six_second_chunk).unwrap();
        // 18 frames (9216) plus a partial 48 kHz tail left in the resampler.
        pipeline.push_chunk(speech_chunk(1, 0, 18)).unwrap();
        let mut tail_chunk = chunk(1, 0, vec![0.5; 512]);
        tail_chunk.sample_rate = 48_000;
        pipeline.push_chunk(tail_chunk).unwrap();
        completed.extend(pipeline.flush().unwrap());
        assert!(
            completed.len() > 6,
            "the six-second chunk rolled over repeatedly"
        );
        for item in &completed {
            assert!(
                sample_count(&item.report.text) <= cap,
                "utterance {} exceeded the cap: {}",
                item.utterance_id,
                item.report.text
            );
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
        // Cap above the 500 ms pre-roll (8000) + three-frame commit (1536).
        let cap = 10_000;
        let mut script = vec![0.0; 16];
        script.extend([0.9; 32]);
        let mut pipeline = pipeline(&script).with_max_utterance_samples(cap);
        // 16 silence frames fill the 500 ms pre-roll ring.
        assert!(
            pipeline
                .push_chunk(chunk(1, 0, vec![0.0; 16 * FRAME]))
                .unwrap()
                .is_empty()
        );
        // Three onset frames carry the full 8000-sample pre-roll: 9536 >=
        // (10000 - 512), so rollover seals utterance 1 at 9536 (<= cap).
        let first = pipeline
            .push_chunk(speech_chunk(1, 16 * FRAME as u64, 3))
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].utterance_id, 1);
        assert_eq!(first[0].report.text, "en:9536");
        // 18 frames = 9216 < 9488; the 19th crosses the threshold at 9728.
        let second = pipeline
            .push_chunk(speech_chunk(1, 19 * FRAME as u64, 19))
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].utterance_id, 2);
        assert_eq!(second[0].report.text, "en:9728");
        let third = pipeline
            .push_chunk(speech_chunk(1, 38 * FRAME as u64, 3))
            .unwrap();
        assert!(third.is_empty(), "a fresh utterance starts after rollover");
        let flushed = pipeline.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].utterance_id, 3);
        assert_eq!(flushed[0].report.text, "en:1536");
        for item in first.iter().chain(second.iter()).chain(flushed.iter()) {
            assert!(sample_count(&item.report.text) <= cap);
        }
    }

    #[test]
    fn rollover_preserves_the_unscored_partial_frame_carry() {
        // Cap 2560 has threshold 2048: four frames seal utterance 1 at 2048.
        let mut pipeline = pipeline(&[0.9; 8]).with_max_utterance_samples(2560);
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
