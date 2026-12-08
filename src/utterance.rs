//! Shared VAD-event utterance assembly for the self and peer pipelines.
//!
//! Both channels turn the same [`VadEvent`] stream into complete utterances:
//! a start opens the buffer (pre-roll plus onset frame), chunks extend it,
//! and an end seals it. The assembler never overwrites an unfinished
//! utterance; contradictory events are reported as desyncs and the in-flight
//! audio is kept, so a VAD desync never silently loses audio.

use crate::vad_runtime::VadEvent;

/// Maximum failure messages kept per batch; further failures are counted and
/// reported as one summary line.
pub(crate) const MAX_BATCH_FAILURES: usize = 16;

/// Record one batch failure, bounding the report at [`MAX_BATCH_FAILURES`].
pub(crate) fn record_batch_failure(
    failures: &mut Vec<String>,
    suppressed: &mut usize,
    failure: String,
) {
    if failures.len() < MAX_BATCH_FAILURES {
        failures.push(failure);
    } else {
        *suppressed += 1;
    }
}

/// Append the suppression summary line when failures were dropped.
pub(crate) fn finish_batch_failures(failures: &mut Vec<String>, suppressed: usize) {
    if suppressed > 0 {
        failures.push(format!(
            "{suppressed} additional pipeline failures were suppressed"
        ));
    }
}

/// One sealed utterance's complete 16 kHz mono audio.
#[derive(Debug, PartialEq)]
pub(crate) struct CompletedUtterance {
    pub utterance_id: u64,
    pub samples: Vec<f32>,
}

/// Outcome of feeding one [`VadEvent`] to a [`UtteranceAssembler`].
#[derive(Debug, PartialEq)]
pub(crate) enum Assembled {
    /// The event started or extended the open utterance.
    Pending,
    /// The event sealed the open utterance; its audio is complete.
    Completed(CompletedUtterance),
    /// The event contradicted the open utterance. The open utterance (if
    /// any) was left untouched; the message describes the desync.
    Desync(String),
}

/// Assembles one channel's VAD event stream into complete utterances.
#[derive(Default)]
pub(crate) struct UtteranceAssembler {
    id: Option<u64>,
    samples: Vec<f32>,
}

impl UtteranceAssembler {
    /// Samples buffered for the open utterance (0 when none is open).
    pub fn buffered_samples(&self) -> usize {
        self.samples.len()
    }

    /// Drop the open utterance without sealing it.
    pub fn reset(&mut self) {
        self.id = None;
        self.samples.clear();
    }

    /// Feed one VAD event. See [`Assembled`] for the possible outcomes.
    pub fn push(&mut self, event: VadEvent) -> Assembled {
        match event {
            VadEvent::SpeechStart {
                utterance_id,
                pre_roll,
                chunk,
            } => {
                if let Some(in_flight) = self.id {
                    // Never overwrite an unfinished utterance: its audio
                    // would be lost. The foreign utterance's chunks and end
                    // are rejected by id below.
                    return Assembled::Desync(format!(
                        "VAD started utterance {utterance_id} while utterance {in_flight} was still open"
                    ));
                }
                self.id = Some(utterance_id);
                self.samples = pre_roll;
                self.samples.extend(chunk);
                Assembled::Pending
            }
            VadEvent::SpeechChunk {
                utterance_id,
                chunk,
            } => {
                if self.id == Some(utterance_id) {
                    self.samples.extend(chunk);
                    Assembled::Pending
                } else {
                    Assembled::Desync(format!(
                        "VAD sent a chunk for utterance {utterance_id} while utterance {:?} was open",
                        self.id
                    ))
                }
            }
            VadEvent::SpeechEnd { utterance_id, .. } => {
                if self.id != Some(utterance_id) {
                    return Assembled::Desync(format!(
                        "VAD closed utterance {utterance_id} while utterance {:?} was open",
                        self.id
                    ));
                }
                self.id = None;
                Assembled::Completed(CompletedUtterance {
                    utterance_id,
                    samples: std::mem::take(&mut self.samples),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::vad_runtime::SpeechEndReason;

    fn start(utterance_id: u64, pre_roll: usize, chunk: usize) -> VadEvent {
        VadEvent::SpeechStart {
            utterance_id,
            pre_roll: vec![0.25; pre_roll],
            chunk: vec![0.5; chunk],
        }
    }

    fn end(utterance_id: u64) -> VadEvent {
        VadEvent::SpeechEnd {
            utterance_id,
            trailing_silence_ms: 0,
            reason: SpeechEndReason::Silence,
        }
    }

    #[test]
    fn an_utterance_assembles_pre_roll_chunks_and_seal() {
        let mut assembler = UtteranceAssembler::default();
        assert_eq!(assembler.push(start(1, 100, 512)), Assembled::Pending);
        assert_eq!(assembler.buffered_samples(), 612);
        assert_eq!(
            assembler.push(VadEvent::SpeechChunk {
                utterance_id: 1,
                chunk: vec![0.5; 512],
            }),
            Assembled::Pending
        );
        let Assembled::Completed(utterance) = assembler.push(end(1)) else {
            panic!("expected completion");
        };
        assert_eq!(utterance.utterance_id, 1);
        assert_eq!(utterance.samples.len(), 1124);
        assert_eq!(assembler.buffered_samples(), 0);
        // The next utterance starts clean.
        assert_eq!(assembler.push(start(2, 0, 256)), Assembled::Pending);
        assert_eq!(assembler.buffered_samples(), 256);
    }

    #[test]
    fn contradictory_events_are_desyncs_and_keep_the_open_utterance() {
        let mut assembler = UtteranceAssembler::default();
        assembler.push(start(1, 0, 512));
        let Assembled::Desync(message) = assembler.push(start(2, 0, 256)) else {
            panic!("expected a desync");
        };
        assert!(message.contains("utterance 2"));
        assert!(message.contains("utterance 1"));
        let Assembled::Desync(message) = assembler.push(VadEvent::SpeechChunk {
            utterance_id: 2,
            chunk: vec![0.5; 16],
        }) else {
            panic!("expected a desync");
        };
        assert!(message.contains("utterance 2"));
        let Assembled::Desync(message) = assembler.push(end(2)) else {
            panic!("expected a desync");
        };
        assert!(message.contains("utterance 2"));
        // The open utterance kept its original audio and still seals.
        let Assembled::Completed(utterance) = assembler.push(end(1)) else {
            panic!("expected completion");
        };
        assert_eq!(utterance.samples.len(), 512);
    }

    #[test]
    fn failure_reporting_is_bounded() {
        let mut failures = Vec::new();
        let mut suppressed = 0;
        for index in 0..100 {
            record_batch_failure(&mut failures, &mut suppressed, format!("failure {index}"));
        }
        finish_batch_failures(&mut failures, suppressed);
        assert_eq!(failures.len(), MAX_BATCH_FAILURES + 1);
        assert_eq!(
            failures.last().unwrap(),
            "84 additional pipeline failures were suppressed"
        );
    }
}
