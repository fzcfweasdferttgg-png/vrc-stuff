//! Pure, bounded utterance join reducer.
//!
//! Independent STT and embedding results join by monotonic [`UtteranceId`].
//! Once an utterance is joined, a late result never overwrites it. Registered
//! identities are accepted only when the encoder family matches the configured
//! embedding model exactly.

use std::collections::{BTreeMap, VecDeque};

use crate::domain::{
    DomainError, EncoderFamily, RegisteredSpeaker, SpeakerAttribution, SpeakerSlot, StreamId,
    TimeSpan, Utterance, UtteranceId,
};
use crate::ports::VoiceEmbedding;

#[derive(Clone, Debug)]
pub struct TranscriptEntry {
    pub utterance: Utterance,
    pub embedding_received: bool,
    /// Set only by an explicit identity decision: `Registered`, `Overlapping`,
    /// or a post-embedding no-match (`IdentityUnresolved`). Receiving an
    /// embedding or an early diarization `Uncertain` is not resolution.
    pub identity_resolved: bool,
    pub joined: bool,
}

#[derive(Debug)]
pub struct TranscriptStore {
    capacity: usize,
    expected_family: Option<EncoderFamily>,
    entries: BTreeMap<UtteranceId, TranscriptEntry>,
    order: VecDeque<UtteranceId>,
    rejected_family_mismatches: usize,
}

impl TranscriptStore {
    pub fn new(capacity: usize, expected_family: Option<EncoderFamily>) -> Self {
        Self {
            capacity: capacity.max(1),
            expected_family,
            entries: BTreeMap::new(),
            order: VecDeque::new(),
            rejected_family_mismatches: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    pub fn reconfigure(&mut self, capacity: usize, expected_family: Option<EncoderFamily>) {
        self.capacity = capacity.max(1);
        self.expected_family = expected_family;
        while self.order.len() > self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }

    pub fn rejected_family_mismatches(&self) -> usize {
        self.rejected_family_mismatches
    }

    pub fn contains(&self, id: UtteranceId) -> bool {
        self.entries.contains_key(&id)
    }

    fn ensure_entry(&mut self, id: UtteranceId, stream_id: StreamId, span: TimeSpan) {
        if let std::collections::btree_map::Entry::Vacant(slot) = self.entries.entry(id) {
            slot.insert(TranscriptEntry {
                utterance: Utterance {
                    id,
                    stream_id,
                    span,
                    attribution: SpeakerAttribution::Unknown,
                    source_text: None,
                    translated_text: None,
                },
                embedding_received: false,
                identity_resolved: false,
                joined: false,
            });
            self.order.push_back(id);
            while self.order.len() > self.capacity {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
        }
    }

    pub fn register_detected(&mut self, id: UtteranceId, stream_id: StreamId, span: TimeSpan) {
        if let Some(entry) = self.entries.get_mut(&id) {
            // A still-growing trailing Sortformer segment (`final == false`)
            // may extend its span before it closes or is joined.
            if !entry.joined && entry.utterance.stream_id == stream_id {
                entry.utterance.span = span;
            }
            return;
        }
        self.ensure_entry(id, stream_id, span);
    }

    pub fn apply_attribution(&mut self, id: UtteranceId, attribution: SpeakerAttribution) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.joined {
            return;
        }
        if attribution.is_overlapping() {
            entry.identity_resolved = true;
        } else if entry.identity_resolved {
            // A late slot-only/uncertain diarization update must not erase an
            // explicit identity decision that already arrived.
            return;
        }
        entry.utterance.attribution = attribution;
        Self::maybe_join(entry);
    }

    pub fn apply_stt(&mut self, id: UtteranceId, text: String) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.joined {
            return;
        }
        entry.utterance.source_text = Some(text);
        Self::maybe_join(entry);
    }

    pub fn apply_embedding(&mut self, embedding: &VoiceEmbedding) {
        if !self.family_matches(&embedding.encoder_family) {
            self.rejected_family_mismatches += 1;
            return;
        }
        let Some(entry) = self.entries.get_mut(&embedding.utterance_id) else {
            return;
        };
        if entry.joined {
            return;
        }
        entry.embedding_received = true;
        Self::maybe_join(entry);
    }

    pub fn apply_identity(&mut self, id: UtteranceId, speaker: RegisteredSpeaker) {
        if !self.family_matches(&speaker.encoder_family) {
            self.rejected_family_mismatches += 1;
            return;
        }
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.joined || entry.utterance.attribution.is_overlapping() {
            return;
        }
        entry.utterance.attribution = SpeakerAttribution::Registered(speaker);
        entry.identity_resolved = true;
        Self::maybe_join(entry);
    }

    pub fn apply_identity_unresolved(
        &mut self,
        id: UtteranceId,
        slot: SpeakerSlot,
        best_confidence: Option<f32>,
    ) -> Result<(), DomainError> {
        // Validate before touching entry state so NaN/Inf/out-of-range values
        // leave the utterance Unknown, unresolved, and unjoined.
        let attribution = SpeakerAttribution::uncertain(slot, best_confidence)?;
        let Some(entry) = self.entries.get_mut(&id) else {
            return Ok(());
        };
        if entry.joined || entry.utterance.attribution.is_overlapping() {
            return Ok(());
        }
        entry.utterance.attribution = attribution;
        entry.identity_resolved = true;
        Self::maybe_join(entry);
        Ok(())
    }

    pub fn apply_translation(&mut self, id: UtteranceId, text: String) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        // Translation is a downstream stage that normally finishes after the
        // speaker+text join. The first translation may attach, but a late or
        // duplicate result never overwrites an already populated translation.
        if entry.utterance.translated_text.is_some() {
            return;
        }
        entry.utterance.translated_text = Some(text);
    }

    fn family_matches(&self, family: &EncoderFamily) -> bool {
        self.expected_family
            .as_ref()
            .is_none_or(|expected| expected == family)
    }

    fn maybe_join(entry: &mut TranscriptEntry) {
        if entry.utterance.source_text.is_some() && entry.identity_resolved {
            entry.joined = true;
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = &TranscriptEntry> {
        self.order.iter().filter_map(|id| self.entries.get(id))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::domain::{IdentityId, SpeakerSlot};

    fn setup() -> (TranscriptStore, UtteranceId, EncoderFamily) {
        let family = EncoderFamily::new("campplus-200k").unwrap();
        let mut store = TranscriptStore::new(2, Some(family.clone()));
        let id = UtteranceId(1);
        store.register_detected(id, StreamId(1), TimeSpan::new(0, 1_000).unwrap());
        (store, id, family)
    }

    fn alice(slot: SpeakerSlot, family: &EncoderFamily) -> RegisteredSpeaker {
        RegisteredSpeaker::new(slot, IdentityId(7), "Alice", family.clone(), 0.93).unwrap()
    }

    #[test]
    fn embedding_then_stt_waits_for_explicit_identity_decision() {
        let (mut store, id, family) = setup();
        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: family.clone(),
            vector: vec![0.1, 0.2],
        });
        store.apply_stt(id, "hello world".to_owned());
        let entry = store.entries().next().unwrap();
        assert!(entry.embedding_received);
        assert!(!entry.joined, "embedding + STT alone must not join");

        store.apply_identity(id, alice(SpeakerSlot::new(0).unwrap(), &family));
        let entry = store.entries().next().unwrap();
        assert!(entry.joined);
        assert_eq!(entry.utterance.attribution.display_label(), "Alice");
    }

    #[test]
    fn stt_then_embedding_then_identity_preserves_order() {
        let (mut store, id, family) = setup();
        store.apply_stt(id, "second order".to_owned());
        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: family.clone(),
            vector: vec![0.4],
        });
        assert!(!store.entries().next().unwrap().joined);

        store.apply_identity(id, alice(SpeakerSlot::new(1).unwrap(), &family));
        assert!(store.entries().next().unwrap().joined);
    }

    #[test]
    fn early_uncertain_attribution_does_not_block_later_identity() {
        let (mut store, id, family) = setup();
        store.apply_attribution(
            id,
            SpeakerAttribution::Uncertain {
                slot: SpeakerSlot::new(0).unwrap(),
                best_confidence: Some(0.3),
            },
        );
        store.apply_stt(id, "early uncertain".to_owned());
        assert!(!store.entries().next().unwrap().joined);

        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: family.clone(),
            vector: vec![0.2, 0.3],
        });
        assert!(!store.entries().next().unwrap().joined);

        store.apply_identity(id, alice(SpeakerSlot::new(0).unwrap(), &family));
        let entry = store.entries().next().unwrap();
        assert!(entry.joined);
        assert_eq!(entry.utterance.attribution.display_label(), "Alice");
    }

    #[test]
    fn explicit_post_embedding_no_match_resolves_uncertain_without_guessing() {
        let (mut store, id, family) = setup();
        let slot = SpeakerSlot::new(2).unwrap();
        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: family,
            vector: vec![0.7],
        });
        store
            .apply_identity_unresolved(id, slot, Some(0.51))
            .unwrap();
        store.apply_stt(id, "unknown speaker".to_owned());
        let entry = store.entries().next().unwrap();
        assert!(entry.joined);
        assert!(entry.utterance.attribution.is_uncertain());
        assert_eq!(
            entry.utterance.attribution.display_label(),
            "S3 (uncertain)"
        );
    }

    #[test]
    fn late_results_never_overwrite_an_already_joined_utterance() {
        let (mut store, id, family) = setup();
        let slot = SpeakerSlot::new(0).unwrap();
        store.apply_stt(id, "first transcript".to_owned());
        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: family.clone(),
            vector: vec![0.3],
        });
        store.apply_identity(id, alice(slot, &family));
        assert!(store.entries().next().unwrap().joined);

        store.apply_stt(id, "late overwrite".to_owned());
        store.apply_translation(id, "first translation".to_owned());
        store.apply_translation(id, "late translation".to_owned());
        store
            .apply_identity_unresolved(id, SpeakerSlot::new(4).unwrap(), None)
            .unwrap();
        store.apply_attribution(
            id,
            SpeakerAttribution::SlotOnly {
                slot: SpeakerSlot::new(3).unwrap(),
            },
        );
        let entry = store.entries().next().unwrap();
        assert_eq!(
            entry.utterance.source_text.as_deref(),
            Some("first transcript")
        );
        assert_eq!(
            entry.utterance.translated_text.as_deref(),
            Some("first translation")
        );
        assert_eq!(entry.utterance.attribution.display_label(), "Alice");
    }

    #[test]
    fn mismatched_encoder_family_is_rejected_for_embeddings_and_identity() {
        let (mut store, id, _) = setup();
        let other = EncoderFamily::new("ecapa-other").unwrap();
        store.apply_embedding(&VoiceEmbedding {
            utterance_id: id,
            encoder_family: other.clone(),
            vector: vec![0.5],
        });
        let speaker = RegisteredSpeaker::new(
            SpeakerSlot::new(0).unwrap(),
            IdentityId(1),
            "Alice",
            other,
            0.99,
        )
        .unwrap();
        store.apply_identity(id, speaker);
        assert_eq!(store.rejected_family_mismatches(), 2);
        assert!(!store.entries().next().unwrap().embedding_received);
    }

    #[test]
    fn invalid_no_match_confidence_is_rejected_without_mutating_entry() {
        let (mut store, id, _) = setup();
        let slot = SpeakerSlot::new(0).unwrap();
        store.apply_stt(id, "pending identity".to_owned());

        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            assert!(
                store
                    .apply_identity_unresolved(id, slot, Some(invalid))
                    .is_err()
            );
            let entry = store.entries().next().unwrap();
            assert_eq!(entry.utterance.attribution, SpeakerAttribution::Unknown);
            assert!(!entry.identity_resolved);
            assert!(!entry.joined);
        }

        for valid in [None, Some(0.0), Some(1.0)] {
            assert!(store.apply_identity_unresolved(id, slot, valid).is_ok());
            let entry = store.entries().next().unwrap();
            assert!(entry.identity_resolved);
            assert!(entry.joined);
        }
    }

    #[test]
    fn overlapping_utterance_joins_with_stt_without_guessing_identity() {
        let (mut store, id, _) = setup();
        let overlap = SpeakerAttribution::overlapping(
            vec![SpeakerSlot::new(0).unwrap(), SpeakerSlot::new(1).unwrap()],
            0.8,
        )
        .unwrap();
        store.apply_attribution(id, overlap);
        store.apply_stt(id, "mixed speech".to_owned());
        let entry = store.entries().next().unwrap();
        assert!(entry.joined);
        assert!(entry.utterance.attribution.is_overlapping());
        assert_eq!(
            entry.utterance.attribution.display_label(),
            "overlap (S1+S2)"
        );
    }

    #[test]
    fn transcript_history_is_bounded() {
        let family = EncoderFamily::new("campplus-200k").unwrap();
        let mut store = TranscriptStore::new(2, Some(family));
        for index in 1..=5 {
            let id = UtteranceId(index);
            store.register_detected(
                id,
                StreamId(1),
                TimeSpan::new(index * 1_000, index * 1_000 + 200).unwrap(),
            );
            store.apply_stt(id, format!("utterance {index}"));
            store.apply_attribution(
                id,
                SpeakerAttribution::Uncertain {
                    slot: SpeakerSlot::new(0).unwrap(),
                    best_confidence: None,
                },
            );
        }
        let ids: Vec<u64> = store.entries().map(|entry| entry.utterance.id.0).collect();
        assert_eq!(ids, vec![4, 5]);
        assert!(!store.contains(UtteranceId(1)));
    }
}
