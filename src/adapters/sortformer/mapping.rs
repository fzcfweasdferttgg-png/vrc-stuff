//! Pure mapping from native Sortformer per-channel segments and explicit
//! overlap intervals into the shared [`DiarizationEvent`] timeline.
//!
//! Events are partitioned at exact sample boundaries so every emitted span has
//! a constant active-slot set. Overlapping windows carry two or more slots and
//! never guess a single identity. Trailing segments that are still growing keep
//! `is_final = false` until a silence boundary or `flush` finalizes them.

use std::collections::BTreeSet;

use crate::domain::{SpeakerSlot, StreamId, TimeSpan};
use crate::ports::{DiarizationEvent, SpeakerActivity};

use super::SortformerError;
use super::protocol::{NativeSegment, SegmentsReply};

const SAMPLES_PER_MS: u64 = 16;

pub fn map_segments(
    stream_id: StreamId,
    reply: &SegmentsReply,
) -> Result<Vec<DiarizationEvent>, SortformerError> {
    if reply.segments.is_empty() {
        return Ok(Vec::new());
    }
    let mut boundaries = BTreeSet::new();
    for segment in &reply.segments {
        boundaries.insert(segment.start_sample);
        boundaries.insert(segment.end_sample);
    }
    let points: Vec<u64> = boundaries.into_iter().collect();
    let mut events: Vec<DiarizationEvent> = Vec::new();
    for pair in points.windows(2) {
        let start = pair[0];
        let end = pair[1];
        let active: Vec<&NativeSegment> = reply
            .segments
            .iter()
            .filter(|segment| segment.start_sample <= start && segment.end_sample >= end)
            .collect();
        if active.is_empty() {
            continue;
        }
        let is_final = active.iter().all(|segment| segment.final_segment);
        let span = TimeSpan {
            start_ms: start / SAMPLES_PER_MS,
            end_ms: end / SAMPLES_PER_MS,
        };
        let activities = active
            .iter()
            .map(|segment| {
                Ok(SpeakerActivity {
                    slot: SpeakerSlot::new(segment.speaker)
                        .map_err(|error| SortformerError::Protocol(error.to_string()))?,
                    span,
                    probability: segment.mean_probability,
                })
            })
            .collect::<Result<Vec<_>, SortformerError>>()?;
        let overlap_probability = if activities.len() >= 2 {
            let sum: f32 = activities.iter().map(|activity| activity.probability).sum();
            let count = f32::from(u16::try_from(activities.len()).unwrap_or(2));
            sum / count.max(1.0)
        } else {
            0.0
        };
        push_coalesced(
            &mut events,
            DiarizationEvent {
                stream_id,
                span,
                active: activities,
                overlap_probability,
                is_final,
            },
        );
    }
    Ok(events)
}

/// Map native per-channel segments 1-to-1 plus explicit overlap intervals.
///
/// Unlike [`map_segments`] (which partitions at every overlap boundary), this
/// preserves each native speaker segment as a single turn and emits each
/// overlap interval as an explicit multi-slot event. This keeps utterance IDs
/// stable for the pipeline runtime while preserving exact overlap metadata.
pub fn map_native_turns(
    stream_id: StreamId,
    reply: &SegmentsReply,
) -> Result<Vec<DiarizationEvent>, SortformerError> {
    let mut events = Vec::with_capacity(reply.segments.len() + reply.overlaps.len());
    for segment in &reply.segments {
        let slot = SpeakerSlot::new(segment.speaker)
            .map_err(|error| SortformerError::Protocol(error.to_string()))?;
        let span = TimeSpan {
            start_ms: segment.start_ms,
            end_ms: segment.end_ms,
        };
        let has_overlap = reply.overlaps.iter().any(|overlap| {
            overlap.start_sample < segment.end_sample
                && overlap.end_sample > segment.start_sample
                && overlap.speakers.contains(&segment.speaker)
        });
        let overlap_probability = if has_overlap {
            let other_probs: Vec<f32> = reply
                .segments
                .iter()
                .filter(|other| {
                    other.speaker != segment.speaker
                        && other.start_sample < segment.end_sample
                        && other.end_sample > segment.start_sample
                })
                .map(|other| other.mean_probability)
                .collect();
            if other_probs.is_empty() {
                segment.mean_probability
            } else {
                let count = f32::from(u16::try_from(other_probs.len()).unwrap_or(1));
                other_probs.iter().sum::<f32>() / count.max(1.0)
            }
        } else {
            0.0
        };
        events.push(DiarizationEvent {
            stream_id,
            span,
            active: vec![SpeakerActivity {
                slot,
                span,
                probability: segment.mean_probability,
            }],
            overlap_probability,
            is_final: segment.final_segment,
        });
    }
    for overlap in &reply.overlaps {
        let span = TimeSpan {
            start_ms: overlap.start_ms,
            end_ms: overlap.end_ms,
        };
        let active = overlap
            .speakers
            .iter()
            .map(|&speaker| {
                let slot = SpeakerSlot::new(speaker)
                    .map_err(|error| SortformerError::Protocol(error.to_string()))?;
                let probability = reply
                    .segments
                    .iter()
                    .find(|segment| {
                        segment.speaker == speaker
                            && segment.start_sample <= overlap.start_sample
                            && segment.end_sample >= overlap.end_sample
                    })
                    .map_or(0.5, |segment| segment.mean_probability);
                Ok(SpeakerActivity {
                    slot,
                    span,
                    probability,
                })
            })
            .collect::<Result<Vec<_>, SortformerError>>()?;
        let overlap_probability = if active.is_empty() {
            0.0
        } else {
            let count = f32::from(u16::try_from(active.len()).unwrap_or(1));
            active
                .iter()
                .map(|activity| activity.probability)
                .sum::<f32>()
                / count.max(1.0)
        };
        events.push(DiarizationEvent {
            stream_id,
            span,
            active,
            overlap_probability,
            is_final: reply.flushed || overlap.end_sample < reply.history_end_sample,
        });
    }
    events.sort_by_key(|event| (event.span.start_ms, event.span.end_ms, event.active.len()));
    Ok(events)
}

/// Merge adjacent windows with the identical slot set and finality so a
/// boundary introduced only by a *different* channel does not fragment a
/// single-speaker span.
// Segment durations are bounded by `segment_history_seconds <= 3600` (at most
// 3,600,000 ms < 2^24), so integer millisecond weights are exact in f32.
#[allow(clippy::cast_precision_loss)]
fn push_coalesced(events: &mut Vec<DiarizationEvent>, next: DiarizationEvent) {
    if let Some(previous) = events.last_mut()
        && previous.span.end_ms == next.span.start_ms
        && previous.is_final == next.is_final
        && previous.active.len() == next.active.len()
        && previous
            .active
            .iter()
            .zip(&next.active)
            .all(|(left, right)| left.slot == right.slot)
    {
        let previous_len = previous.span.duration_ms();
        let next_len = next.span.duration_ms();
        if let (Ok(previous_ms), Ok(next_ms)) =
            (u32::try_from(previous_len), u32::try_from(next_len))
        {
            let total_ms = (previous_ms + next_ms) as f32;
            let previous_weight = previous_ms as f32 / total_ms.max(1.0);
            let next_weight = next_ms as f32 / total_ms.max(1.0);
            for (left, right) in previous.active.iter_mut().zip(&next.active) {
                left.probability =
                    left.probability * previous_weight + right.probability * next_weight;
            }
            previous.overlap_probability = previous.overlap_probability * previous_weight
                + next.overlap_probability * next_weight;
        }
        previous.span.end_ms = next.span.end_ms;
        return;
    }
    events.push(next);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::adapters::sortformer::protocol::{NativeOverlap, SegmentsReply};

    fn segment(
        speaker: u8,
        start_ms: u64,
        end_ms: u64,
        mean: f32,
        overlap_samples: u64,
        final_segment: bool,
    ) -> NativeSegment {
        NativeSegment {
            speaker,
            start_sample: start_ms * SAMPLES_PER_MS,
            end_sample: end_ms * SAMPLES_PER_MS,
            start_ms,
            end_ms,
            mean_probability: mean,
            peak_probability: 1.0,
            overlap: overlap_samples > 0,
            overlap_samples,
            final_segment,
        }
    }

    #[test]
    fn overlap_splits_exactly_and_preserves_trailing_non_final_segment() {
        let reply = SegmentsReply {
            stream_id: 1,
            history_start_frame: 0,
            history_end_frame: 100,
            history_end_sample: 16_000,
            truncated: false,
            segments_truncated: false,
            overlaps_truncated: false,
            flushed: false,
            segments: vec![
                segment(0, 0, 1_000, 0.9, 200 * 16, false),
                segment(1, 400, 600, 0.8, 200 * 16, true),
            ],
            overlaps: vec![NativeOverlap {
                start_sample: 400 * SAMPLES_PER_MS,
                end_sample: 600 * SAMPLES_PER_MS,
                start_ms: 400,
                end_ms: 600,
                speakers: vec![0, 1],
            }],
        };
        let events = map_segments(StreamId(1), &reply).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!((events[0].span.start_ms, events[0].span.end_ms), (0, 400));
        assert!(!events[0].is_final);
        assert_eq!(
            events[0].attribution().unwrap().display_label(),
            "S1 (unidentified)"
        );
        assert_eq!((events[1].span.start_ms, events[1].span.end_ms), (400, 600));
        assert_eq!(
            events[1].attribution().unwrap().display_label(),
            "overlap (S1+S2)"
        );
        assert_eq!(events[1].overlap_probability, 0.85);
        assert_eq!(
            (events[2].span.start_ms, events[2].span.end_ms),
            (600, 1_000)
        );
        assert_eq!(
            events[2].attribution().unwrap().display_label(),
            "S1 (unidentified)"
        );

        // Once flushed, the trailing segment becomes final.
        let mut flushed = reply.clone();
        flushed.flushed = true;
        flushed.segments[0].final_segment = true;
        let final_events = map_segments(StreamId(1), &flushed).unwrap();
        assert!(final_events.iter().all(|event| event.is_final));
    }

    #[test]
    fn silence_gaps_and_adjacent_same_slot_boundaries_coalesce() {
        let reply = SegmentsReply {
            stream_id: 1,
            history_start_frame: 0,
            history_end_frame: 100,
            history_end_sample: 16_000,
            truncated: false,
            segments_truncated: false,
            overlaps_truncated: false,
            flushed: true,
            segments: vec![
                segment(0, 100, 500, 0.8, 0, true),
                segment(1, 300, 400, 0.9, 100 * 16, true),
                segment(0, 900, 1_200, 0.7, 0, true),
            ],
            overlaps: vec![NativeOverlap {
                start_sample: 300 * SAMPLES_PER_MS,
                end_sample: 400 * SAMPLES_PER_MS,
                start_ms: 300,
                end_ms: 400,
                speakers: vec![0, 1],
            }],
        };
        let events = map_segments(StreamId(1), &reply).unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!((events[0].span.start_ms, events[0].span.end_ms), (100, 300));
        assert_eq!((events[1].span.start_ms, events[1].span.end_ms), (300, 400));
        assert_eq!((events[2].span.start_ms, events[2].span.end_ms), (400, 500));
        assert_eq!(
            (events[3].span.start_ms, events[3].span.end_ms),
            (900, 1_200)
        );
        assert!(events.iter().all(|event| event.is_final));
    }
}
