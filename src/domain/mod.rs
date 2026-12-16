//! Pure domain value objects and speaker-attribution rules.
//!
//! Sortformer produces up to eight arrival-ordered speaker slots plus overlap
//! metadata. Those slots are never registered identities, and overlapping
//! speech never produces a single-speaker identity guess.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum number of arrival-ordered Sortformer speaker slots.
pub const MAX_SPEAKER_SLOTS: u8 = 8;
/// Maximum combined duration of two merged short utterances.
pub const MAX_MERGED_UTTERANCE_MS: u64 = 15_000;
/// Maximum silence gap allowed when merging short utterances.
pub const MAX_MERGE_GAP_MS: u64 = 400;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    #[error("speaker slot {0} is outside the 0..{MAX_SPEAKER_SLOTS} Sortformer range")]
    InvalidSpeakerSlot(u8),
    #[error("utterance span end ({end_ms} ms) precedes start ({start_ms} ms)")]
    InvalidTimeSpan { start_ms: u64, end_ms: u64 },
    #[error("encoder family must be a non-empty identifier without whitespace")]
    InvalidEncoderFamily,
    #[error("registered speaker display name must not be empty")]
    InvalidDisplayName,
    #[error("confidence must be finite and within 0..=1, got {0}")]
    InvalidConfidence(String),
    #[error("overlapping attribution requires at least two active speaker slots")]
    InsufficientOverlapSlots,
}

impl DomainError {
    pub fn notice_code(&self) -> crate::app::NoticeCode {
        match self {
            Self::InvalidConfidence(_) => crate::app::NoticeCode::InvalidIdentityConfidence,
            _ => crate::app::NoticeCode::SettingsInvalid,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct UtteranceId(pub u64);

impl fmt::Display for UtteranceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "utt-{}", self.0)
    }
}

#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct StreamId(pub u64);

impl fmt::Display for StreamId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "stream-{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TimeSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl TimeSpan {
    pub fn new(start_ms: u64, end_ms: u64) -> Result<Self, DomainError> {
        if end_ms < start_ms {
            return Err(DomainError::InvalidTimeSpan { start_ms, end_ms });
        }
        Ok(Self { start_ms, end_ms })
    }

    pub fn duration_ms(self) -> u64 {
        self.end_ms - self.start_ms
    }
}

/// Arrival-ordered Sortformer speaker slot (`0..8`), not a registered identity.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SpeakerSlot(u8);

impl SpeakerSlot {
    pub fn new(index: u8) -> Result<Self, DomainError> {
        if index >= MAX_SPEAKER_SLOTS {
            return Err(DomainError::InvalidSpeakerSlot(index));
        }
        Ok(Self(index))
    }

    pub fn index(self) -> u8 {
        self.0
    }
}

impl fmt::Display for SpeakerSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "S{}", self.0 + 1)
    }
}

/// Exact voice-embedding encoder family. Registry matching is only ever
/// permitted against the identical family string.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EncoderFamily(String);

impl EncoderFamily {
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let value = value.into();
        if value.is_empty()
            || value.trim() != value
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(DomainError::InvalidEncoderFamily);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EncoderFamily {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IdentityId(pub u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegisteredSpeaker {
    pub slot: SpeakerSlot,
    pub identity_id: IdentityId,
    pub display_name: String,
    pub encoder_family: EncoderFamily,
    pub confidence: f32,
}

impl RegisteredSpeaker {
    pub fn new(
        slot: SpeakerSlot,
        identity_id: IdentityId,
        display_name: impl Into<String>,
        encoder_family: EncoderFamily,
        confidence: f32,
    ) -> Result<Self, DomainError> {
        validate_probability(confidence)?;
        let display_name = display_name.into();
        if display_name.trim().is_empty() {
            return Err(DomainError::InvalidDisplayName);
        }
        Ok(Self {
            slot,
            identity_id,
            display_name,
            encoder_family,
            confidence,
        })
    }
}

/// Honest speaker attribution for one timestamped utterance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SpeakerAttribution {
    /// No speech or no diarization evidence yet.
    Unknown,
    /// Diarized slot without an embedding/identity decision yet.
    SlotOnly { slot: SpeakerSlot },
    /// Utterance was too short or identity confidence was below threshold.
    /// Never promoted to a guessed identity.
    Uncertain {
        slot: SpeakerSlot,
        best_confidence: Option<f32>,
    },
    /// Matched a registered identity in the exact same encoder family.
    Registered(RegisteredSpeaker),
    /// Multiple Sortformer slots active together; identity is never guessed.
    Overlapping {
        active_slots: Vec<SpeakerSlot>,
        overlap_probability: f32,
    },
}

impl SpeakerAttribution {
    /// Checked explicit post-embedding no-match decision.
    pub fn uncertain(slot: SpeakerSlot, best_confidence: Option<f32>) -> Result<Self, DomainError> {
        if let Some(probability) = best_confidence {
            validate_probability(probability)?;
        }
        Ok(Self::Uncertain {
            slot,
            best_confidence,
        })
    }

    pub fn overlapping(
        mut active_slots: Vec<SpeakerSlot>,
        overlap_probability: f32,
    ) -> Result<Self, DomainError> {
        active_slots.sort_unstable();
        active_slots.dedup();
        if active_slots.len() < 2 {
            return Err(DomainError::InsufficientOverlapSlots);
        }
        validate_probability(overlap_probability)?;
        Ok(Self::Overlapping {
            active_slots,
            overlap_probability,
        })
    }

    pub fn slot(&self) -> Option<SpeakerSlot> {
        match self {
            Self::Unknown | Self::Overlapping { .. } => None,
            Self::SlotOnly { slot } | Self::Uncertain { slot, .. } => Some(*slot),
            Self::Registered(speaker) => Some(speaker.slot),
        }
    }

    pub fn confidence(&self) -> Option<f32> {
        match self {
            Self::Registered(speaker) => Some(speaker.confidence),
            Self::Uncertain {
                best_confidence, ..
            } => *best_confidence,
            Self::Overlapping {
                overlap_probability,
                ..
            } => Some(*overlap_probability),
            Self::Unknown | Self::SlotOnly { .. } => None,
        }
    }

    pub fn is_overlapping(&self) -> bool {
        matches!(self, Self::Overlapping { .. })
    }

    pub fn is_uncertain(&self) -> bool {
        matches!(
            self,
            Self::Unknown
                | Self::SlotOnly { .. }
                | Self::Uncertain { .. }
                | Self::Overlapping { .. }
        )
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Unknown => "unknown".to_owned(),
            Self::SlotOnly { slot } => format!("{slot} (unidentified)"),
            Self::Uncertain { slot, .. } => format!("{slot} (uncertain)"),
            Self::Registered(speaker) => speaker.display_name.clone(),
            Self::Overlapping { active_slots, .. } => {
                let slots = active_slots
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("+");
                format!("overlap ({slots})")
            }
        }
    }
}

pub fn validate_probability(value: f32) -> Result<(), DomainError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(DomainError::InvalidConfidence(value.to_string()));
    }
    Ok(())
}

/// One timestamped utterance in the shared mixed-audio timeline.
///
/// Audio is never split into per-speaker tracks; attribution is metadata
/// attached to the utterance span.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Utterance {
    pub id: UtteranceId,
    pub stream_id: StreamId,
    pub span: TimeSpan,
    pub attribution: SpeakerAttribution,
    pub source_text: Option<String>,
    pub translated_text: Option<String>,
}

impl Utterance {
    /// Whether this utterance is too short or lacks a confident identity and
    /// may be merged with `next`.
    pub fn needs_continuation(&self) -> bool {
        self.attribution.is_uncertain() && !self.attribution.is_overlapping()
    }
}

/// Merge short utterances only when the previous utterance actually needs a
/// continuation, IDs and spans advance monotonically, the Sortformer speaker
/// slot is unchanged, neither utterance overlaps, and registered identities do
/// not conflict. A confident `Registered` utterance is never merged forward.
pub fn should_merge_utterances(previous: &Utterance, next: &Utterance) -> bool {
    if previous.stream_id != next.stream_id || next.id <= previous.id {
        return false;
    }
    if previous.span.end_ms < previous.span.start_ms
        || next.span.end_ms < next.span.start_ms
        || next.span.start_ms < previous.span.end_ms
    {
        return false;
    }
    if !previous.needs_continuation() || next.attribution.is_overlapping() {
        return false;
    }
    let (Some(previous_slot), Some(next_slot)) =
        (previous.attribution.slot(), next.attribution.slot())
    else {
        return false;
    };
    if previous_slot != next_slot {
        return false;
    }
    if let (SpeakerAttribution::Registered(left), SpeakerAttribution::Registered(right)) =
        (&previous.attribution, &next.attribution)
        && (left.identity_id != right.identity_id || left.encoder_family != right.encoder_family)
    {
        return false;
    }
    let gap_ms = next.span.start_ms - previous.span.end_ms;
    let combined_ms = next.span.end_ms.saturating_sub(previous.span.start_ms);
    gap_ms <= MAX_MERGE_GAP_MS && combined_ms <= MAX_MERGED_UTTERANCE_MS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp)]

    use super::*;

    fn span(start_ms: u64, end_ms: u64) -> TimeSpan {
        TimeSpan::new(start_ms, end_ms).unwrap()
    }

    fn utterance(
        id: u64,
        stream: u64,
        start: u64,
        end: u64,
        attribution: SpeakerAttribution,
    ) -> Utterance {
        Utterance {
            id: UtteranceId(id),
            stream_id: StreamId(stream),
            span: span(start, end),
            attribution,
            source_text: Some("text".to_owned()),
            translated_text: None,
        }
    }

    #[test]
    fn sortformer_slots_are_bounded_to_eight() {
        assert_eq!(SpeakerSlot::new(0).unwrap().to_string(), "S1");
        assert_eq!(SpeakerSlot::new(7).unwrap().to_string(), "S8");
        assert!(SpeakerSlot::new(8).is_err());
    }

    #[test]
    fn encoder_family_rejects_whitespace_and_empty_values() {
        assert!(EncoderFamily::new("campplus-zh-en-200k").is_ok());
        assert!(EncoderFamily::new("").is_err());
        assert!(EncoderFamily::new(" ecapa tdnn ").is_err());
    }

    #[test]
    fn overlap_never_yields_a_single_identity_or_merge() {
        let overlapping = SpeakerAttribution::overlapping(
            vec![SpeakerSlot::new(1).unwrap(), SpeakerSlot::new(0).unwrap()],
            0.91,
        )
        .unwrap();
        assert_eq!(overlapping.display_label(), "overlap (S1+S2)");
        assert!(overlapping.is_overlapping());
        assert_eq!(overlapping.slot(), None);

        let slot0 = SpeakerSlot::new(0).unwrap();
        let previous = utterance(1, 1, 0, 900, SpeakerAttribution::SlotOnly { slot: slot0 });
        let mixed = utterance(2, 1, 950, 1_500, overlapping);
        assert!(!should_merge_utterances(&previous, &mixed));
        assert!(SpeakerAttribution::overlapping(vec![slot0], 0.5).is_err());
    }

    #[test]
    fn merge_requires_continuation_same_slot_stream_and_no_identity_conflict() {
        let slot0 = SpeakerSlot::new(0).unwrap();
        let slot1 = SpeakerSlot::new(1).unwrap();
        let family_a = EncoderFamily::new("encoder-a").unwrap();
        let family_b = EncoderFamily::new("encoder-b").unwrap();

        let first = utterance(1, 1, 0, 700, SpeakerAttribution::SlotOnly { slot: slot0 });
        let uncertain_next = utterance(
            2,
            1,
            750,
            1_200,
            SpeakerAttribution::Uncertain {
                slot: slot0,
                best_confidence: Some(0.42),
            },
        );
        assert!(should_merge_utterances(&first, &uncertain_next));

        let resolved_next = utterance(
            2,
            1,
            750,
            1_200,
            SpeakerAttribution::Registered(
                RegisteredSpeaker::new(slot0, IdentityId(10), "Alice", family_a.clone(), 0.95)
                    .unwrap(),
            ),
        );
        assert!(should_merge_utterances(&first, &resolved_next));

        let other_slot = utterance(
            3,
            1,
            1_250,
            1_500,
            SpeakerAttribution::SlotOnly { slot: slot1 },
        );
        assert!(!should_merge_utterances(&first, &other_slot));

        let other_stream = utterance(4, 2, 750, 1_200, first.attribution.clone());
        assert!(!should_merge_utterances(&first, &other_stream));

        let confident_first = utterance(5, 1, 0, 700, resolved_next.attribution.clone());
        assert!(!should_merge_utterances(&confident_first, &uncertain_next));
        assert!(!should_merge_utterances(&confident_first, &resolved_next));

        let conflicting_family = utterance(
            6,
            1,
            750,
            1_200,
            SpeakerAttribution::Registered(
                RegisteredSpeaker::new(slot0, IdentityId(10), "Alice", family_b, 0.8).unwrap(),
            ),
        );
        let registered_first = utterance(7, 1, 0, 700, resolved_next.attribution.clone());
        assert!(!should_merge_utterances(
            &registered_first,
            &conflicting_family
        ));

        let late_gap = utterance(8, 1, 3_000, 3_400, uncertain_next.attribution.clone());
        assert!(!should_merge_utterances(&first, &late_gap));
    }

    #[test]
    fn merge_rejects_reversed_spans_and_non_monotonic_ids() {
        let slot0 = SpeakerSlot::new(0).unwrap();
        let uncertain = |id| {
            utterance(
                id,
                1,
                0,
                500,
                SpeakerAttribution::Uncertain {
                    slot: slot0,
                    best_confidence: None,
                },
            )
        };
        let previous = uncertain(10);
        let mut reversed_span = uncertain(11);
        reversed_span.span = TimeSpan {
            start_ms: 800,
            end_ms: 600,
        };
        assert!(!should_merge_utterances(&previous, &reversed_span));

        let mut reversed_previous = uncertain(9);
        reversed_previous.span = TimeSpan {
            start_ms: 900,
            end_ms: 100,
        };
        assert!(!should_merge_utterances(&reversed_previous, &previous));

        let overlapping_span = utterance(
            11,
            1,
            400,
            800,
            SpeakerAttribution::SlotOnly { slot: slot0 },
        );
        assert!(!should_merge_utterances(&previous, &overlapping_span));

        let same_id = utterance(10, 1, 600, 900, previous.attribution.clone());
        let older_id = utterance(4, 1, 600, 900, previous.attribution.clone());
        assert!(!should_merge_utterances(&previous, &same_id));
        assert!(!should_merge_utterances(&previous, &older_id));
    }
}
