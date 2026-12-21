//! Bounded utterance assembly from Sortformer timestamp/overlap events.
//!
//! Converts constant-active-slot partitions into monotonic [`UtteranceId`]s,
//! seals partitions once diarization moves past them (or on `is_final` / the
//! configured duration cap), and merges short same-slot utterances before
//! dispatch only when stream, slot, gap, duration, and overlap rules agree.

use std::collections::VecDeque;

use crate::domain::{
    MAX_MERGE_GAP_MS, MAX_MERGED_UTTERANCE_MS, SpeakerAttribution, StreamId, TimeSpan, Utterance,
    UtteranceId, should_merge_utterances,
};
use crate::ports::{DiarizationEvent, PortError};

/// Utterances shorter than this may wait up to `MAX_MERGE_GAP_MS` of audio
/// time for a same-slot continuation before STT/embedding dispatch.
pub const SHORT_UTTERANCE_MS: u64 = 1_000;

#[derive(Clone, Debug, PartialEq)]
pub struct ReadyUtterance {
    pub id: UtteranceId,
    pub span: TimeSpan,
    pub attribution: SpeakerAttribution,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AssemblyAction {
    Detected {
        id: UtteranceId,
        span: TimeSpan,
    },
    Attribution {
        id: UtteranceId,
        attribution: SpeakerAttribution,
    },
    Ready(ReadyUtterance),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PartitionKey {
    start_ms: u64,
    slots: Vec<u8>,
}

impl PartitionKey {
    fn new(start_ms: u64, attribution: &SpeakerAttribution) -> Self {
        let mut slots = match attribution {
            SpeakerAttribution::Overlapping { active_slots, .. } => active_slots
                .iter()
                .map(|slot| slot.index())
                .collect::<Vec<_>>(),
            other => other
                .slot()
                .into_iter()
                .map(crate::domain::SpeakerSlot::index)
                .collect(),
        };
        slots.sort_unstable();
        Self { start_ms, slots }
    }
}

#[derive(Debug)]
struct Candidate {
    utterance: Utterance,
    key: PartitionKey,
    sealed: bool,
}

/// Recently dispatched partition keys suppress the late `is_final = true`
/// confirmation Sortformer emits for an already-dispatched overlap/turn.
const MAX_TRACKED_DISPATCHED_KEYS: usize = 128;

#[derive(Debug)]
pub struct UtteranceAssembler {
    stream_id: StreamId,
    max_utterance_ms: u64,
    next_id: u64,
    audio_end_ms: u64,
    pending: VecDeque<Candidate>,
    dispatched_keys: VecDeque<PartitionKey>,
}

impl UtteranceAssembler {
    pub fn new(stream_id: StreamId, max_utterance_ms: u64) -> Result<Self, PortError> {
        if max_utterance_ms < 100 {
            return Err(PortError::InvalidConfiguration(
                "max_utterance_ms must be at least 100 ms".to_owned(),
            ));
        }
        Ok(Self {
            stream_id,
            max_utterance_ms,
            next_id: 1,
            audio_end_ms: 0,
            pending: VecDeque::new(),
            dispatched_keys: VecDeque::new(),
        })
    }

    fn remember_dispatched(&mut self, key: PartitionKey) {
        if !self.dispatched_keys.contains(&key) {
            if self.dispatched_keys.len() >= MAX_TRACKED_DISPATCHED_KEYS {
                self.dispatched_keys.pop_front();
            }
            self.dispatched_keys.push_back(key);
        }
    }

    pub fn set_audio_end_ms(&mut self, audio_end_ms: u64) {
        self.audio_end_ms = self.audio_end_ms.max(audio_end_ms);
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Ingest Sortformer events and seal any partitions that diarization has
    /// already moved past or that reached the configured duration bound.
    pub fn ingest(&mut self, events: Vec<DiarizationEvent>) -> Result<(), PortError> {
        let mut sorted = events;
        sorted.sort_by_key(|event| (event.span.start_ms, event.span.end_ms));
        for event in sorted {
            if event.stream_id != self.stream_id || event.active.is_empty() {
                continue;
            }
            if event.span.end_ms < event.span.start_ms {
                return Err(PortError::Backend(
                    "Sortformer emitted a reversed event span".to_owned(),
                ));
            }
            let attribution = event.attribution().map_err(|error| {
                PortError::Backend(format!("invalid diarization attribution: {error}"))
            })?;
            self.ingest_partition(event.span, &attribution, event.is_final);
        }
        self.seal_passed_partitions();
        Ok(())
    }

    /// Emit dispatch actions for sealed candidates in monotonic ID order.
    /// When `flushing` is true, the short-utterance merge hold is bypassed.
    pub fn drain_ready(&mut self, flushing: bool) -> Vec<AssemblyAction> {
        let mut actions = Vec::new();
        while let Some(front) = self.pending.front() {
            if !front.sealed {
                break;
            }
            if !flushing && self.should_hold_for_merge(front) {
                break;
            }
            if let Some(next) = self.pending.get(1)
                && self.can_merge(front, next)
            {
                let Some(mut merged) = self.pending.pop_front() else {
                    break;
                };
                if let Some(absorbed) = self.pending.pop_front() {
                    self.remember_dispatched(merged.key.clone());
                    merged.utterance.span.end_ms = absorbed.utterance.span.end_ms;
                    merged.utterance.attribution = absorbed.utterance.attribution;
                    merged.sealed = absorbed.sealed;
                    merged.key = absorbed.key;
                    if !merged.sealed {
                        self.pending.push_front(merged);
                        break;
                    }
                    self.pending.push_front(merged);
                    continue;
                }
            }
            let Some(candidate) = self.pending.pop_front() else {
                break;
            };
            self.remember_dispatched(candidate.key);
            actions.push(AssemblyAction::Detected {
                id: candidate.utterance.id,
                span: candidate.utterance.span,
            });
            actions.push(AssemblyAction::Attribution {
                id: candidate.utterance.id,
                attribution: candidate.utterance.attribution.clone(),
            });
            actions.push(AssemblyAction::Ready(ReadyUtterance {
                id: candidate.utterance.id,
                span: candidate.utterance.span,
                attribution: candidate.utterance.attribution,
            }));
        }
        actions
    }

    /// Finalize all remaining candidates at end-of-stream.
    pub fn flush(&mut self) -> Vec<AssemblyAction> {
        for candidate in &mut self.pending {
            candidate.sealed = true;
        }
        self.drain_ready(true)
    }

    fn ingest_partition(
        &mut self,
        span: TimeSpan,
        attribution: &SpeakerAttribution,
        is_final: bool,
    ) {
        let mut remaining_start = span.start_ms;
        let end_ms = span.end_ms;
        loop {
            let chunk_end = remaining_start
                .saturating_add(self.max_utterance_ms)
                .min(end_ms);
            if chunk_end <= remaining_start {
                break;
            }
            let chunk_span = TimeSpan {
                start_ms: remaining_start,
                end_ms: chunk_end,
            };
            let key = PartitionKey::new(remaining_start, attribution);
            if self
                .dispatched_keys
                .iter()
                .any(|dispatched| dispatched.start_ms == remaining_start)
            {
                // Late confirmation or attribution revision of an already
                // dispatched span; its slot set may have changed, but the audio
                // start is the same and must not be dispatched twice.
                if chunk_end >= end_ms {
                    break;
                }
                remaining_start = chunk_end;
                continue;
            }
            if let Some(existing) = self
                .pending
                .iter_mut()
                .rev()
                .find(|candidate| candidate.key.start_ms == remaining_start)
            {
                // A reply can revise the active-slot set of a still-pending
                // partition (for example, single speaker -> overlap). There is
                // only one partition per start in a reply, so update the existing
                // candidate in place instead of appending a duplicate or leaving
                // an unsealed stale candidate at the queue head.
                existing.key = key;
                if is_final || chunk_end > existing.utterance.span.end_ms {
                    existing.utterance.span.end_ms = chunk_end;
                }
                existing.utterance.attribution = attribution.clone();
                existing.sealed = existing.sealed || is_final || chunk_end < end_ms;
            } else {
                let id = UtteranceId(self.next_id);
                self.next_id = self.next_id.saturating_add(1);
                self.pending.push_back(Candidate {
                    utterance: Utterance {
                        id,
                        stream_id: self.stream_id,
                        span: chunk_span,
                        attribution: attribution.clone(),
                        source_text: None,
                        translated_text: None,
                    },
                    key,
                    sealed: is_final || chunk_end < end_ms,
                });
            }
            if chunk_end >= end_ms {
                break;
            }
            remaining_start = chunk_end;
        }
    }

    fn seal_passed_partitions(&mut self) {
        let len = self.pending.len();
        for index in 0..len {
            let Some(current) = self.pending.get(index) else {
                break;
            };
            if current.sealed {
                continue;
            }
            let next_start = self
                .pending
                .get(index + 1)
                .map(|next| next.utterance.span.start_ms);
            let cap_reached = current.utterance.span.duration_ms() >= self.max_utterance_ms;
            if let Some(start) = next_start.filter(|&start| {
                start > current.utterance.span.start_ms && start < current.utterance.span.end_ms
            }) {
                // Only a strictly later partition bounds this candidate's right
                // edge; equal starts must never collapse a span to zero.
                if let Some(current) = self.pending.get_mut(index) {
                    current.utterance.span.end_ms = start;
                    current.sealed = true;
                }
            } else if (cap_reached
                || next_start.is_some_and(|start| start >= current.utterance.span.end_ms))
                && let Some(current) = self.pending.get_mut(index)
            {
                current.sealed = true;
            }
        }
    }

    fn should_hold_for_merge(&self, candidate: &Candidate) -> bool {
        if candidate.utterance.span.duration_ms() >= SHORT_UTTERANCE_MS
            || candidate.utterance.attribution.is_overlapping()
        {
            return false;
        }
        match self.pending.get(1) {
            Some(next) if self.can_merge(candidate, next) => return false,
            Some(_) => return false,
            None => {}
        }
        self.audio_end_ms
            <= candidate
                .utterance
                .span
                .end_ms
                .saturating_add(MAX_MERGE_GAP_MS)
    }

    fn can_merge(&self, previous: &Candidate, next: &Candidate) -> bool {
        if previous.utterance.attribution.is_overlapping()
            || next.utterance.attribution.is_overlapping()
            || next.utterance.span.end_ms - previous.utterance.span.start_ms
                > self.max_utterance_ms.min(MAX_MERGED_UTTERANCE_MS)
        {
            return false;
        }
        should_merge_utterances(&previous.utterance, &next.utterance)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::domain::SpeakerSlot;
    use crate::ports::SpeakerActivity;

    fn event(
        stream: u64,
        start_ms: u64,
        end_ms: u64,
        slots: &[u8],
        is_final: bool,
    ) -> DiarizationEvent {
        let span = TimeSpan::new(start_ms, end_ms).unwrap();
        DiarizationEvent {
            stream_id: StreamId(stream),
            span,
            active: slots
                .iter()
                .map(|&index| SpeakerActivity {
                    slot: SpeakerSlot::new(index).unwrap(),
                    span,
                    probability: 0.9,
                })
                .collect(),
            overlap_probability: if slots.len() > 1 { 0.85 } else { 0.0 },
            is_final,
        }
    }

    fn ready_ids(actions: &[AssemblyAction]) -> Vec<UtteranceId> {
        actions
            .iter()
            .filter_map(|action| match action {
                AssemblyAction::Ready(ready) => Some(ready.id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn trailing_partition_grows_then_seals_when_next_partition_arrives() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(400);
        assembler
            .ingest(vec![event(1, 0, 400, &[0], false)])
            .unwrap();
        assert_eq!(assembler.drain_ready(false), []);

        assembler.set_audio_end_ms(800);
        assembler
            .ingest(vec![
                event(1, 0, 350, &[0], false),
                event(1, 350, 500, &[0, 1], false),
                event(1, 500, 800, &[0], false),
            ])
            .unwrap();
        let actions = assembler.drain_ready(false);
        assert_eq!(
            ready_ids(&actions),
            vec![UtteranceId(1), UtteranceId(2)],
            "{actions:?}"
        );
        assert!(matches!(
            actions[0],
            AssemblyAction::Detected { span, .. } if span.end_ms == 350
        ));
        assert!(matches!(
            actions[2],
            AssemblyAction::Ready(ReadyUtterance {
                attribution: SpeakerAttribution::SlotOnly { .. },
                ..
            })
        ));
        assert!(matches!(
            actions[5],
            AssemblyAction::Ready(ReadyUtterance {
                attribution: SpeakerAttribution::Overlapping { .. },
                ..
            })
        ));

        assembler
            .ingest(vec![event(1, 0, 350, &[0], true)])
            .unwrap();
        assert_eq!(assembler.drain_ready(false), []);
    }

    #[test]
    fn short_same_slot_utterances_merge_before_dispatch_without_overlap() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(700);
        assembler
            .ingest(vec![event(1, 0, 300, &[0], true)])
            .unwrap();
        assert!(
            assembler.drain_ready(false).is_empty(),
            "short final utterance waits for a possible 400 ms continuation"
        );

        assembler.set_audio_end_ms(1_500);
        assembler
            .ingest(vec![event(1, 500, 1_100, &[0], true)])
            .unwrap();
        let actions = assembler.drain_ready(false);
        assert_eq!(ready_ids(&actions), vec![UtteranceId(1)]);
        assert!(matches!(
            actions[0],
            AssemblyAction::Detected { span, .. } if (span.start_ms, span.end_ms) == (0, 1_100)
        ));
        assert_eq!(assembler.pending_count(), 0);
    }

    #[test]
    fn overlap_and_long_utterances_never_merge_and_respect_cap() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 2_000).unwrap();
        assembler.set_audio_end_ms(5_000);
        assembler
            .ingest(vec![
                event(1, 0, 1_000, &[0], true),
                event(1, 1_200, 1_800, &[0, 1], true),
                event(1, 2_500, 5_000, &[0], true),
            ])
            .unwrap();
        let actions = assembler.drain_ready(false);
        let spans: Vec<(u64, u64)> = actions
            .iter()
            .filter_map(|action| match action {
                AssemblyAction::Detected { span, .. } => Some((span.start_ms, span.end_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(spans, vec![(0, 1_000), (1_200, 1_800), (2_500, 4_500)]);
        let tail = assembler.flush();
        assert_eq!(ready_ids(&tail), vec![UtteranceId(4)]);
        let attributions: Vec<&SpeakerAttribution> = actions
            .iter()
            .filter_map(|action| match action {
                AssemblyAction::Attribution { attribution, .. } => Some(attribution),
                _ => None,
            })
            .collect();
        assert!(attributions[1].is_overlapping());
    }

    #[test]
    fn equal_start_revision_preserves_id_and_never_freezes_live_dispatch() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(13_530);
        assembler
            .ingest(vec![event(1, 13_530, 14_000, &[0], false)])
            .unwrap();
        assert_eq!(assembler.pending_count(), 1);

        // A later reply broadens the same partition into an overlap. This is a
        // revision of one candidate, not a second utterance over the same PCM.
        assembler.set_audio_end_ms(14_000);
        assembler
            .ingest(vec![event(1, 13_530, 14_000, &[0, 1], false)])
            .unwrap();
        assert_eq!(assembler.pending_count(), 1);
        assert_eq!(assembler.drain_ready(false), []);

        assembler.set_audio_end_ms(15_000);
        assembler
            .ingest(vec![event(1, 14_200, 15_000, &[1], false)])
            .unwrap();
        let actions = assembler.drain_ready(false);
        assert_eq!(ready_ids(&actions), vec![UtteranceId(1)], "{actions:?}");
        assert!(matches!(
            &actions[2],
            AssemblyAction::Ready(ReadyUtterance {
                id: UtteranceId(1),
                span,
                attribution,
            }) if (*span == TimeSpan::new(13_530, 14_000).unwrap()) && attribution.is_overlapping()
        ));
        assert_eq!(assembler.pending_count(), 1);
        assert_eq!(ready_ids(&assembler.flush()), vec![UtteranceId(2)]);
    }

    #[test]
    fn nonfinal_revision_does_not_unseal_final_candidate() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(300);
        assembler
            .ingest(vec![event(1, 0, 300, &[0], true)])
            .unwrap();
        assembler
            .ingest(vec![event(1, 0, 300, &[0, 1], false)])
            .unwrap();

        let actions = assembler.drain_ready(false);
        assert_eq!(ready_ids(&actions), vec![UtteranceId(1)], "{actions:?}");
        assert!(matches!(
            &actions[2],
            AssemblyAction::Ready(ReadyUtterance { attribution, .. }) if attribution.is_overlapping()
        ));
    }

    #[test]
    fn dispatched_start_suppresses_late_attribution_revision() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(1_000);
        assembler
            .ingest(vec![event(1, 500, 1_000, &[0], true)])
            .unwrap();
        assembler.set_audio_end_ms(1_500);
        assert_eq!(
            ready_ids(&assembler.drain_ready(false)),
            vec![UtteranceId(1)]
        );

        assembler
            .ingest(vec![event(1, 500, 1_000, &[0, 1], true)])
            .unwrap();
        assert_eq!(assembler.drain_ready(false), []);
        assert_eq!(assembler.flush(), []);
    }

    #[test]
    fn flush_dispatches_held_short_tail() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(300);
        assembler
            .ingest(vec![event(1, 0, 300, &[0], false)])
            .unwrap();
        assert_eq!(assembler.drain_ready(false), []);
        let actions = assembler.flush();
        assert_eq!(ready_ids(&actions), vec![UtteranceId(1)]);
    }

    #[test]
    fn late_final_confirmation_does_not_duplicate_dispatched_overlap() {
        let mut assembler = UtteranceAssembler::new(StreamId(1), 15_000).unwrap();
        assembler.set_audio_end_ms(900);
        assembler
            .ingest(vec![
                event(1, 0, 350, &[0], false),
                event(1, 350, 500, &[0, 1], false),
                event(1, 500, 800, &[0], false),
            ])
            .unwrap();
        assert_eq!(
            ready_ids(&assembler.drain_ready(false)),
            vec![UtteranceId(1), UtteranceId(2)]
        );

        assembler.set_audio_end_ms(1_400);
        assembler
            .ingest(vec![
                event(1, 0, 350, &[0], true),
                event(1, 350, 500, &[0, 1], true),
                event(1, 500, 900, &[0], true),
            ])
            .unwrap();
        let actions = assembler.drain_ready(false);
        assert_eq!(ready_ids(&actions), vec![UtteranceId(3)]);
        assert!(matches!(
            actions[0],
            AssemblyAction::Detected { span, .. } if (span.start_ms, span.end_ms) == (500, 900)
        ));
    }
}
