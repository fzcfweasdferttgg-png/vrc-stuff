//! Final-only overlay presenter: maps completed self/peer utterances to the
//! v16 presentation snapshot with PuriPuly's window, TTL, pacing, and
//! revision semantics.
//!
//! Port of the final-update paths of PuriPuly Heart's
//! `core/overlay/presenter.py` and `core/overlay/state.py`
//! (AGPL-3.0-or-later, local reference revision
//! `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - Identity: block id == occupant key, `self:{utterance}` for self and
//!   `peer:{capture_epoch}:{utterance}` for peer (the epoch keeps hex-vrc's
//!   per-epoch utterance ids unique across capture restarts).
//! - Text roles: a self row's primary text is the source transcript and its
//!   secondary text the translation; a translated peer row's primary text is
//!   the translation and its (preference-gated) secondary the source. When
//!   peer translation is disabled the source is the primary text.
//! - Error-only translation presentation: a failed translation never becomes
//!   overlay text and never substitutes untranslated fallback as translation.
//!   The self source row stays; the peer row falls back to PuriPuly's
//!   source-only presentation (blank primary, source as secondary, hidden
//!   entirely when the peer-original preference is off). The sanitized error
//!   is returned to the caller in [`UpdateReceipt::translation_error`], never
//!   placed in a block.
//! - Blank suppression: blank source text is never publishable and blank
//!   translation text is treated as absent, so no empty row is ever rendered.
//! - Two-block window: the two most recently publishable entries stay
//!   (ordered by appearance); displaced entries are evicted and tombstoned so
//!   late updates for them are stale.
//! - TTL: a visible row expires 8 s after its last meaningful visible
//!   content change (duplicates do not refresh it); an entry that never
//!   became visible expires 5 s after it closed; a self row's translation is
//!   kept visible for at least 4 s.
//! - Peer pacing: a peer update that would displace an occupant of a full
//!   window waits for the shared 1 s replacement interval anchored at the
//!   last new occupant (any channel); filling free slots and updating an
//!   already-visible row are never delayed.
//! - Revisions bump only when the rendered block signature or calibration
//!   changes; unchanged scenes are not republished.
//!
//! Deliberate deviations and bounds:
//!
//! - Synchronous with explicit `now` timestamps instead of asyncio tasks: the
//!   caller injects time, drives [`OverlayPresenter::poll`], and forwards
//!   snapshots to the bridge. No GUI, process, or runtime dependencies.
//! - Live/partial rows (`active_self`, reserved `active_peer`), speaker
//!   diarization (peer is always `gray`), publication scopes, and the native
//!   retry projection arrive with their own increments; the presenter emits
//!   no speaker divider.
//! - Entries are capped at [`PRESENTER_ENTRY_LIMIT`] and the pending peer
//!   queue at [`PENDING_PEER_LIMIT`]; overflow is rejected, never unbounded.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::overlay_protocol::{
    OverlayBlockVariant, OverlayChannel, OverlayPresentationBlock, OverlayPresentationCalibration,
    OverlayPresentationSnapshot, SpeakerStyle,
};

/// Target number of visible caption blocks (PuriPuly
/// `VISIBLE_WINDOW_TARGET_BLOCKS`).
pub const VISIBLE_WINDOW_TARGET_BLOCKS: usize = 2;
/// How long a closed entry that never became visible is retained
/// (PuriPuly `LATE_ARRIVAL_WINDOW_SECONDS`).
pub const LATE_ARRIVAL_WINDOW_SECONDS: f64 = 5.0;
/// Visible-row time to live from the last meaningful content change
/// (PuriPuly `VISIBLE_TTL_SECONDS`).
pub const VISIBLE_TTL_SECONDS: f64 = 8.0;
/// Minimum time a self row's translation stays visible once shown
/// (PuriPuly `SELF_TRANSLATION_MIN_VISIBLE_SECONDS`).
pub const SELF_TRANSLATION_MIN_VISIBLE_SECONDS: f64 = 4.0;
/// Minimum spacing between peer admissions that displace a full window
/// (PuriPuly `PEER_REPLACEMENT_INTERVAL_SECONDS`).
pub const PEER_REPLACEMENT_INTERVAL_SECONDS: f64 = 1.0;
/// Tombstones remembered for stale-update rejection (PuriPuly
/// `CLOSED_TOMBSTONE_LIMIT`).
pub const CLOSED_TOMBSTONE_LIMIT: usize = 64;
/// Live entries cap (PuriPuly `PRESENTER_ENTRY_LIMIT`).
pub const PRESENTER_ENTRY_LIMIT: usize = 64;
/// Bound on peer updates waiting for the replacement gate.
pub const PENDING_PEER_LIMIT: usize = 64;

/// A successful translation attached to a finalized utterance.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayTranslation {
    pub text: String,
    pub target_language: String,
}

/// The translation outcome of one finalized utterance.
#[derive(Clone, Debug, PartialEq)]
pub enum TranslationOutcome {
    /// Translation was not requested for this utterance (self translation
    /// off, or peer translation not opted in).
    Disabled,
    /// Every provider produced a translation.
    Translated(OverlayTranslation),
    /// Every provider failed or timed out. `sanitized_error` must already be
    /// bounded and secret-free (the pipeline sanitizes it); it is echoed to
    /// the caller and never rendered into a block.
    Failed { sanitized_error: String },
}

/// A completed self utterance (ASR final plus its translation outcome).
#[derive(Clone, Debug, PartialEq)]
pub struct SelfFinalUpdate {
    pub utterance_id: u64,
    pub text: String,
    pub source_language: String,
    pub translation: TranslationOutcome,
}

/// A completed peer utterance. `capture_epoch` scopes the utterance id: a
/// capture restart begins a new epoch and therefore new identities.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerFinalUpdate {
    pub utterance_id: u64,
    pub capture_epoch: u64,
    pub text: String,
    pub source_language: String,
    pub translation: TranslationOutcome,
}

/// Application outcome (PuriPuly `OverlayApplicationReceipt` outcomes, plus
/// `Queued` for the synchronous replacement gate).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateOutcome {
    /// The update was applied to presenter state (the scene may or may not
    /// have changed; see [`UpdateReceipt::scene_changed`]).
    Applied,
    /// The update was refused without touching state (entry/queue limits).
    NotApplied,
    /// The turn was already evicted or expired; the update is ignored.
    Stale,
    /// The peer update waits for the replacement gate;
    /// [`OverlayPresenter::poll`] applies it once the gate opens.
    Queued,
}

/// Result of applying one update.
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateReceipt {
    pub outcome: UpdateOutcome,
    /// Whether this call published a new snapshot revision.
    pub scene_changed: bool,
    /// The sanitized translation error for error-only presentation, echoed
    /// for `Applied`/`Queued` updates; `None` otherwise. Never block text.
    pub translation_error: Option<String>,
}

/// Presenter configuration (PuriPuly `OverlayPresenter` display fields).
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayPresenterConfig {
    pub calibration: OverlayPresentationCalibration,
    /// Show self translations as secondary text.
    pub show_translation: bool,
    /// Show peer source text beside/instead of peer translations.
    pub show_peer_original: bool,
}

impl Default for OverlayPresenterConfig {
    fn default() -> Self {
        Self {
            calibration: OverlayPresentationCalibration::default(),
            show_translation: true,
            show_peer_original: true,
        }
    }
}

/// One finalized logical turn (PuriPuly `OverlayLogicalTurnEntry`, final-only
/// subset: no live/preview payload, no caption staging).
#[derive(Clone, Debug)]
struct PresenterEntry {
    channel: OverlayChannel,
    block_id: String,
    occupant_key: String,
    first_input_seq: u64,
    last_updated_seq: u64,
    publishable_seq: Option<u64>,
    appearance_seq: Option<u64>,
    original_text: String,
    original_language: Option<String>,
    translation_text: String,
    translation_language: Option<String>,
    /// Whether translation was requested for this turn. Peer publishability
    /// and text roles depend on it (PuriPuly's `translation_enabled`).
    translation_enabled: bool,
    visible_since: Option<f64>,
    last_meaningful_visible_at: Option<f64>,
    translation_visible_since: Option<f64>,
    /// Final-only turns are closed on arrival; a turn that never became
    /// visible expires one late-arrival window later.
    closed_at: f64,
}

impl PresenterEntry {
    fn new(channel: OverlayChannel, block_id: &str, seq: u64, now: f64) -> Self {
        Self {
            channel,
            block_id: block_id.to_string(),
            occupant_key: block_id.to_string(),
            first_input_seq: seq,
            last_updated_seq: seq,
            publishable_seq: None,
            appearance_seq: None,
            original_text: String::new(),
            original_language: None,
            translation_text: String::new(),
            translation_language: None,
            translation_enabled: false,
            visible_since: None,
            last_meaningful_visible_at: None,
            translation_visible_since: None,
            closed_at: now,
        }
    }
}

/// The final-only overlay presenter. Owns presentation state only: no tasks,
/// no I/O, no clock. The caller supplies `now` (monotonic seconds), forwards
/// [`OverlayPresenter::snapshot`] to the bridge after calls that report a
/// scene change, and calls [`OverlayPresenter::poll`] no later than
/// [`OverlayPresenter::next_deadline`].
pub struct OverlayPresenter {
    config: OverlayPresenterConfig,
    entries: HashMap<String, PresenterEntry>,
    tombstones: VecDeque<String>,
    pending_peer: VecDeque<PeerFinalUpdate>,
    snapshot: OverlayPresentationSnapshot,
    revision: u64,
    update_seq: u64,
    last_new_occupant_at: Option<f64>,
}

impl OverlayPresenter {
    pub fn new(config: OverlayPresenterConfig) -> Self {
        let snapshot = OverlayPresentationSnapshot {
            calibration: config.calibration.clone(),
            ..OverlayPresentationSnapshot::default()
        };
        Self {
            config,
            entries: HashMap::new(),
            tombstones: VecDeque::new(),
            pending_peer: VecDeque::new(),
            snapshot,
            revision: 0,
            update_seq: 0,
            last_new_occupant_at: None,
        }
    }

    /// The current presentation snapshot (revision 0 and empty after
    /// construction or [`Self::reset_scene`]).
    pub fn snapshot(&self) -> &OverlayPresentationSnapshot {
        &self.snapshot
    }

    pub fn config(&self) -> &OverlayPresenterConfig {
        &self.config
    }

    /// Number of peer updates waiting for the replacement gate.
    pub fn pending_peer_count(&self) -> usize {
        self.pending_peer.len()
    }

    /// The earliest time [`Self::poll`] must run: the next entry expiration
    /// or the open of the peer replacement gate. `None` when no timer is
    /// needed.
    pub fn next_deadline(&self) -> Option<f64> {
        let expiration = self
            .entries
            .values()
            .filter_map(|entry| entry_expiration_deadline(&self.config, entry));
        let pacing = if self.pending_peer.is_empty() {
            None
        } else {
            self.last_new_occupant_at
                .map(|anchor| anchor + PEER_REPLACEMENT_INTERVAL_SECONDS)
        };
        expiration.chain(pacing).reduce(f64::min)
    }

    /// Clear the scene, tombstones, and pacing state and republish an empty
    /// revision-0 snapshot (PuriPuly `reset_scene`).
    pub fn reset_scene(&mut self) {
        self.entries.clear();
        self.tombstones.clear();
        self.pending_peer.clear();
        self.revision = 0;
        self.update_seq = 0;
        self.last_new_occupant_at = None;
        self.snapshot = OverlayPresentationSnapshot {
            calibration: self.config.calibration.clone(),
            ..OverlayPresentationSnapshot::default()
        };
    }

    /// Clear the scene for a detached child while keeping revisions strictly
    /// increasing (PuriPuly `clear_for_runtime_detach`). Unlike
    /// [`Self::reset_scene`], the revision keeps rising, so the bridge mailbox
    /// (which rejects non-increasing revisions) admits the empty scene for a
    /// live or reconnecting child. Entries, tombstones, queued peer updates,
    /// and the pacing anchor are cleared; the appearance sequence keeps
    /// counting, matching PuriPuly leaving `_appearance_seq` untouched.
    /// Always publishes (PuriPuly bumps the revision unconditionally).
    pub fn clear_for_detach(&mut self) -> bool {
        self.entries.clear();
        self.tombstones.clear();
        self.pending_peer.clear();
        self.last_new_occupant_at = None;
        self.revision += 1;
        self.snapshot = OverlayPresentationSnapshot {
            revision: self.revision,
            calibration: self.config.calibration.clone(),
            ..OverlayPresentationSnapshot::default()
        };
        true
    }

    /// Apply a completed self utterance.
    pub fn apply_self_final(&mut self, update: SelfFinalUpdate, now: f64) -> UpdateReceipt {
        let block_id = Self::self_block_id(update.utterance_id);
        self.apply_final(
            OverlayChannel::SelfChannel,
            &block_id,
            update.text,
            update.source_language,
            update.translation,
            now,
        )
    }

    /// Apply a completed peer utterance, or queue it while the replacement
    /// gate is closed (PuriPuly `emit_peer_when_admissible`).
    pub fn apply_peer_final(&mut self, update: PeerFinalUpdate, now: f64) -> UpdateReceipt {
        self.expire_entries(now);
        let block_id = Self::peer_block_id(update.capture_epoch, update.utterance_id);
        if self.is_tombstoned(&block_id) {
            return UpdateReceipt {
                outcome: UpdateOutcome::Stale,
                scene_changed: false,
                translation_error: None,
            };
        }
        // Overload is refused before pacing (PuriPuly `presenter_overload`).
        if !self.entries.contains_key(&block_id) && self.entries.len() >= PRESENTER_ENTRY_LIMIT {
            return UpdateReceipt {
                outcome: UpdateOutcome::NotApplied,
                scene_changed: false,
                translation_error: None,
            };
        }
        if self.peer_replacement_delay(&block_id, now) > 0.0 {
            if self.pending_peer.len() >= PENDING_PEER_LIMIT {
                return UpdateReceipt {
                    outcome: UpdateOutcome::NotApplied,
                    scene_changed: false,
                    translation_error: None,
                };
            }
            let translation_error = echo_translation_error(&update.translation);
            // A newer final for the same turn replaces the queued one in
            // place so the queue stays bounded by distinct turns.
            if let Some(pending) = self.pending_peer.iter_mut().find(|pending| {
                Self::peer_block_id(pending.capture_epoch, pending.utterance_id) == block_id
            }) {
                *pending = update;
            } else {
                self.pending_peer.push_back(update);
            }
            return UpdateReceipt {
                outcome: UpdateOutcome::Queued,
                scene_changed: false,
                translation_error,
            };
        }
        self.apply_final(
            OverlayChannel::Peer,
            &block_id,
            update.text,
            update.source_language,
            update.translation,
            now,
        )
    }

    /// Advance time: expire entries past their deadlines and admit queued
    /// peer updates whose replacement gate opened. Returns whether a new
    /// snapshot revision was published.
    pub fn poll(&mut self, now: f64) -> bool {
        let revision_before = self.revision;
        self.expire_entries(now);
        self.publish_if_changed(now);
        while let Some(pending) = self.pending_peer.front() {
            let block_id = Self::peer_block_id(pending.capture_epoch, pending.utterance_id);
            if self.is_tombstoned(&block_id) {
                self.pending_peer.pop_front();
                continue;
            }
            if self.peer_replacement_delay(&block_id, now) > 0.0 {
                // FIFO: a closed gate holds every later admission, matching
                // PuriPuly's per-event waiters on the shared anchor.
                break;
            }
            let Some(pending) = self.pending_peer.pop_front() else {
                break;
            };
            self.apply_final(
                OverlayChannel::Peer,
                &block_id,
                pending.text,
                pending.source_language,
                pending.translation,
                now,
            );
        }
        self.revision != revision_before
    }

    /// Replace the calibration; publishes only when it actually changed
    /// (PuriPuly `update_calibration`).
    pub fn update_calibration(
        &mut self,
        calibration: OverlayPresentationCalibration,
        now: f64,
    ) -> bool {
        if calibration == self.config.calibration {
            return false;
        }
        self.config.calibration = calibration;
        self.publish_if_changed(now)
    }

    /// Replace the display preferences; publishes only when they changed
    /// (PuriPuly `update_display_preferences`).
    pub fn update_display_preferences(
        &mut self,
        show_translation: bool,
        show_peer_original: bool,
        now: f64,
    ) -> bool {
        if show_translation == self.config.show_translation
            && show_peer_original == self.config.show_peer_original
        {
            return false;
        }
        self.config.show_translation = show_translation;
        self.config.show_peer_original = show_peer_original;
        self.publish_if_changed(now)
    }

    fn self_block_id(utterance_id: u64) -> String {
        format!("self:{utterance_id}")
    }

    fn peer_block_id(capture_epoch: u64, utterance_id: u64) -> String {
        format!("peer:{capture_epoch}:{utterance_id}")
    }

    /// Shared final-update application (PuriPuly
    /// `apply_self_finalized_update`/`apply_peer_finalized_update` plus the
    /// translation-update reducers, fused because the final-only pipeline
    /// delivers source and translation outcome together).
    fn apply_final(
        &mut self,
        channel: OverlayChannel,
        block_id: &str,
        text: String,
        source_language: String,
        translation: TranslationOutcome,
        now: f64,
    ) -> UpdateReceipt {
        self.expire_entries(now);
        if self.is_tombstoned(block_id) {
            return UpdateReceipt {
                outcome: UpdateOutcome::Stale,
                scene_changed: false,
                translation_error: None,
            };
        }
        if !self.entries.contains_key(block_id) && self.entries.len() >= PRESENTER_ENTRY_LIMIT {
            return UpdateReceipt {
                outcome: UpdateOutcome::NotApplied,
                scene_changed: false,
                translation_error: None,
            };
        }
        let translation_error = echo_translation_error(&translation);
        self.update_seq += 1;
        let seq = self.update_seq;
        let entry = self
            .entries
            .entry(block_id.to_string())
            .or_insert_with(|| PresenterEntry::new(channel, block_id, seq, now));
        let previous_rendered_translation = entry.translation_text.trim().to_string();
        entry.original_text = text;
        entry.original_language = content_language(&source_language);
        match &translation {
            TranslationOutcome::Disabled => {
                entry.translation_enabled = false;
                entry.translation_text = String::new();
                entry.translation_language = None;
            }
            TranslationOutcome::Translated(translated) => {
                entry.translation_enabled = true;
                entry.translation_text = translated.text.clone();
                entry.translation_language = content_language(&translated.target_language);
            }
            TranslationOutcome::Failed { .. } => {
                // Error-only presentation: no translation text is retained,
                // so nothing untranslated is ever substituted for it.
                entry.translation_enabled = true;
                entry.translation_text = String::new();
                entry.translation_language = None;
            }
        }
        entry.last_updated_seq = seq;
        if channel == OverlayChannel::SelfChannel {
            update_self_translation_visibility(
                &self.config,
                entry,
                previous_rendered_translation,
                now,
            );
        }
        if entry_is_publishable(&self.config, entry) {
            ensure_visibility_metadata(entry, seq);
            if entry.visible_since.is_none() {
                entry.visible_since = Some(now);
            }
        }
        let scene_changed = self.publish_if_changed(now);
        UpdateReceipt {
            outcome: UpdateOutcome::Applied,
            scene_changed,
            translation_error,
        }
    }

    /// Remove every entry whose deadline passed (PuriPuly `expire_entries`).
    fn expire_entries(&mut self, now: f64) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry_expiration_deadline(&self.config, entry)
                    .is_some_and(|deadline| now >= deadline)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.remove_entry(&key);
        }
    }

    /// Every removal tombstones the turn: final-only entries are always
    /// closed, and PuriPuly tombstones closed seqs on every removal path, so
    /// late updates for expired or evicted turns are stale.
    fn remove_entry(&mut self, key: &str) {
        if self.entries.remove(key).is_none() {
            return;
        }
        self.tombstones.retain(|tombstone| tombstone != key);
        self.tombstones.push_back(key.to_string());
        while self.tombstones.len() > CLOSED_TOMBSTONE_LIMIT {
            self.tombstones.pop_front();
        }
    }

    fn is_tombstoned(&self, key: &str) -> bool {
        self.tombstones.iter().any(|tombstone| tombstone == key)
    }

    /// PuriPuly `_peer_replacement_delay` without live/protected rows: 0 when
    /// the turn is already visible or a window slot is free, otherwise the
    /// remainder of the shared replacement interval.
    fn peer_replacement_delay(&self, block_id: &str, now: f64) -> f64 {
        let selected: HashSet<&str> = self
            .snapshot
            .blocks
            .iter()
            .map(|block| block.id.as_str())
            .collect();
        if selected.contains(block_id) {
            return 0.0;
        }
        if selected.len() < VISIBLE_WINDOW_TARGET_BLOCKS {
            return 0.0;
        }
        match self.last_new_occupant_at {
            None => 0.0,
            Some(anchor) => (anchor + PEER_REPLACEMENT_INTERVAL_SECONDS - now).max(0.0),
        }
    }

    /// PuriPuly `visible_block_selection` without live rows: pick the two
    /// most recently publishable entries, displayed in appearance order, and
    /// report the displaced remainder.
    fn select_visible(&self) -> (Vec<String>, Vec<String>) {
        let mut candidates: Vec<(u64, u64, &str, &str)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry_is_publishable(&self.config, entry))
            .map(|(key, entry)| {
                (
                    entry.publishable_seq.unwrap_or(entry.last_updated_seq),
                    entry.appearance_seq.unwrap_or(entry.first_input_seq),
                    entry.occupant_key.as_str(),
                    key.as_str(),
                )
            })
            .collect();
        let mut display_order = candidates.clone();
        display_order.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| left.2.cmp(right.2))
                .then_with(|| left.3.cmp(right.3))
        });
        candidates.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.cmp(right.2))
                .then_with(|| left.3.cmp(right.3))
        });
        let selected: HashSet<&str> = candidates
            .iter()
            .rev()
            .take(VISIBLE_WINDOW_TARGET_BLOCKS)
            .map(|candidate| candidate.3)
            .collect();
        let mut selected_keys = Vec::new();
        let mut displaced_keys = Vec::new();
        for candidate in display_order {
            if selected.contains(candidate.3) {
                selected_keys.push(candidate.3.to_string());
            } else {
                displaced_keys.push(candidate.3.to_string());
            }
        }
        (selected_keys, displaced_keys)
    }

    /// PuriPuly `_publish_if_changed`: select the window, evict displaced
    /// turns, refresh meaningful-visibility deadlines, and republish only
    /// when the rendered signature or calibration changed.
    fn publish_if_changed(&mut self, now: f64) -> bool {
        self.expire_entries(now);
        let (selected_keys, displaced_keys) = self.select_visible();
        for key in &displaced_keys {
            self.remove_entry(key);
        }
        let previous_blocks = self.snapshot.blocks.clone();
        let previous_content: HashMap<String, ContentSignature> = previous_blocks
            .iter()
            .map(|block| (block.id.clone(), content_signature(block)))
            .collect();
        let mut rendered: Vec<OverlayPresentationBlock> = Vec::new();
        for key in &selected_keys {
            let Some(entry) = self.entries.get(key) else {
                continue;
            };
            let Some(block) = build_block(&self.config, entry) else {
                continue;
            };
            let content_changed =
                previous_content.get(&block.id) != Some(&content_signature(&block));
            let Some(entry) = self.entries.get_mut(key) else {
                continue;
            };
            if content_changed {
                if entry.visible_since.is_none() {
                    entry.visible_since = Some(now);
                }
                entry.last_meaningful_visible_at = Some(now);
            }
            rendered.push(block);
        }
        rendered.sort_by(|left, right| {
            left.appearance_seq
                .cmp(&right.appearance_seq)
                .then_with(|| left.occupant_key.cmp(&right.occupant_key))
        });
        let calibration_changed = self.snapshot.calibration != self.config.calibration;
        if blocks_signature(&rendered) == blocks_signature(&previous_blocks) && !calibration_changed
        {
            return false;
        }
        let previous_ids: HashSet<&str> = previous_blocks
            .iter()
            .map(|block| block.id.as_str())
            .collect();
        if rendered
            .iter()
            .any(|block| !previous_ids.contains(block.id.as_str()))
        {
            self.last_new_occupant_at = Some(now);
        }
        self.revision += 1;
        self.snapshot = OverlayPresentationSnapshot {
            revision: self.revision,
            calibration: self.config.calibration.clone(),
            blocks: rendered,
            ..OverlayPresentationSnapshot::default()
        };
        true
    }
}

/// PuriPuly `entry_is_publishable`, final-only.
fn entry_is_publishable(config: &OverlayPresenterConfig, entry: &PresenterEntry) -> bool {
    match entry.channel {
        OverlayChannel::SelfChannel => !entry.original_text.trim().is_empty(),
        OverlayChannel::Peer => {
            if !entry.translation_enabled {
                return !entry.original_text.trim().is_empty();
            }
            !entry.translation_text.trim().is_empty()
                || (config.show_peer_original && !entry.original_text.trim().is_empty())
        }
    }
}

/// The entry's expiration deadline (PuriPuly `entry_expiration_components`,
/// without the staged/hidden terms the final-only presenter never sets).
fn entry_expiration_deadline(
    config: &OverlayPresenterConfig,
    entry: &PresenterEntry,
) -> Option<f64> {
    let visible_anchor = entry.last_meaningful_visible_at.or(entry.visible_since);
    let mut visible_deadline = match visible_anchor {
        Some(anchor) => Some(anchor + VISIBLE_TTL_SECONDS),
        None => Some(entry.closed_at + LATE_ARRIVAL_WINDOW_SECONDS),
    };
    let translation_deadline =
        if entry.channel == OverlayChannel::SelfChannel && config.show_translation {
            entry
                .translation_visible_since
                .map(|since| since + SELF_TRANSLATION_MIN_VISIBLE_SECONDS)
        } else {
            None
        };
    if let Some(translation_deadline) = translation_deadline {
        visible_deadline = Some(match visible_deadline {
            Some(deadline) => deadline.max(translation_deadline),
            None => translation_deadline,
        });
    }
    visible_deadline
}

/// PuriPuly `_build_presentation_block`, final-only. `None` suppresses the
/// row (blank text, or peer source hidden by preference).
fn build_block(
    config: &OverlayPresenterConfig,
    entry: &PresenterEntry,
) -> Option<OverlayPresentationBlock> {
    let appearance_seq = entry.appearance_seq.unwrap_or(entry.first_input_seq);
    let original_text = entry.original_text.trim();
    let block = |primary: &str,
                 secondary: &str,
                 secondary_enabled: bool,
                 primary_language: Option<String>,
                 secondary_language: Option<String>| {
        OverlayPresentationBlock {
            id: entry.block_id.clone(),
            occupant_key: entry.occupant_key.clone(),
            appearance_seq,
            channel: entry.channel,
            block_variant: OverlayBlockVariant::Finalized,
            primary_text: primary.to_string(),
            secondary_text: secondary.to_string(),
            secondary_enabled,
            primary_language,
            secondary_language,
            update_id: None,
            origin_wall_clock_ms: None,
            session_scope: None,
            source_text_hash: None,
            source_text_len: None,
            logical_turn_key: None,
            publication_scope: None,
            publication_generation: None,
            publication_order: None,
            publication_index: None,
            speaker_style: (entry.channel == OverlayChannel::Peer).then_some(SpeakerStyle::Gray),
        }
    };
    match entry.channel {
        OverlayChannel::SelfChannel => {
            if original_text.is_empty() {
                return None;
            }
            let secondary_text = entry.translation_text.trim();
            Some(block(
                original_text,
                secondary_text,
                config.show_translation,
                line_language(entry.original_language.as_deref(), original_text, true),
                line_language(
                    entry.translation_language.as_deref(),
                    secondary_text,
                    config.show_translation,
                ),
            ))
        }
        OverlayChannel::Peer => {
            if !entry.translation_enabled {
                // Translation disabled: the source is the primary line and
                // the secondary preference does not apply.
                if original_text.is_empty() {
                    return None;
                }
                return Some(block(
                    original_text,
                    "",
                    false,
                    line_language(entry.original_language.as_deref(), original_text, true),
                    None,
                ));
            }
            let translated_text = entry.translation_text.trim();
            if !translated_text.is_empty() {
                return Some(block(
                    translated_text,
                    original_text,
                    config.show_peer_original && !original_text.is_empty(),
                    line_language(entry.translation_language.as_deref(), translated_text, true),
                    line_language(
                        entry.original_language.as_deref(),
                        original_text,
                        config.show_peer_original,
                    ),
                ));
            }
            // Source-only presentation (translation failed or produced no
            // text): blank primary, source as secondary. Hidden entirely
            // when the peer-original preference is off.
            if original_text.is_empty() || !config.show_peer_original {
                return None;
            }
            Some(block(
                "",
                original_text,
                true,
                None,
                line_language(entry.original_language.as_deref(), original_text, true),
            ))
        }
    }
}

/// PuriPuly `_update_self_translation_visibility`: track when the rendered
/// self translation last changed so its minimum visible window can extend the
/// row's deadline.
fn update_self_translation_visibility(
    config: &OverlayPresenterConfig,
    entry: &mut PresenterEntry,
    previous_rendered_text: String,
    now: f64,
) {
    if !config.show_translation {
        return;
    }
    let next_clean = entry.translation_text.trim();
    entry.translation_visible_since = if next_clean.is_empty() {
        None
    } else if previous_rendered_text != next_clean {
        Some(now)
    } else {
        entry.translation_visible_since
    };
}

/// PuriPuly `_ensure_entry_visibility_metadata`, final-only: the first input
/// seq anchors appearance; the first publishable seq anchors recency.
fn ensure_visibility_metadata(entry: &mut PresenterEntry, publishable_seq: u64) {
    if entry.appearance_seq.is_none() {
        entry.appearance_seq = Some(entry.first_input_seq);
    }
    if entry.publishable_seq.is_none() {
        entry.publishable_seq = Some(publishable_seq);
    }
}

/// PuriPuly `_content_language_or_none`: blank languages carry no content.
fn content_language(language: &str) -> Option<String> {
    let normalized = language.trim();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized.to_string())
    }
}

/// PuriPuly `_line_language`: a line's language exists only when the line is
/// enabled and has text.
fn line_language(language: Option<&str>, text: &str, enabled: bool) -> Option<String> {
    if !enabled || text.trim().is_empty() {
        return None;
    }
    language.and_then(content_language)
}

fn echo_translation_error(translation: &TranslationOutcome) -> Option<String> {
    match translation {
        TranslationOutcome::Failed { sanitized_error } => Some(sanitized_error.clone()),
        _ => None,
    }
}

/// The rendered-content tuple PuriPuly compares to decide whether a visible
/// row changed meaningfully (`visible_block_content_signature`).
#[derive(PartialEq)]
struct ContentSignature {
    block_variant: OverlayBlockVariant,
    primary_text: String,
    secondary_text: String,
    secondary_enabled: bool,
}

fn content_signature(block: &OverlayPresentationBlock) -> ContentSignature {
    ContentSignature {
        block_variant: block.block_variant,
        primary_text: block.primary_text.clone(),
        secondary_text: if block.secondary_enabled {
            block.secondary_text.clone()
        } else {
            String::new()
        },
        secondary_enabled: block.secondary_enabled,
    }
}

/// PuriPuly `rendered_block_signature` reduced to the fields the final-only
/// presenter emits (its update metadata is always absent, so the
/// translation-metadata gating cannot change the outcome).
type BlockSignature = (
    String,
    String,
    u64,
    &'static str,
    OverlayBlockVariant,
    String,
    String,
    bool,
    Option<String>,
    Option<String>,
    Option<SpeakerStyle>,
);

fn block_signature(block: &OverlayPresentationBlock) -> BlockSignature {
    (
        block.id.clone(),
        block.occupant_key.clone(),
        block.appearance_seq,
        block.channel.as_str(),
        block.block_variant,
        block.primary_text.clone(),
        if block.secondary_enabled {
            block.secondary_text.clone()
        } else {
            String::new()
        },
        block.secondary_enabled,
        block.primary_language.clone(),
        if block.secondary_enabled {
            block.secondary_language.clone()
        } else {
            None
        },
        block.speaker_style,
    )
}

fn blocks_signature(blocks: &[OverlayPresentationBlock]) -> Vec<BlockSignature> {
    blocks.iter().map(block_signature).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

    use super::*;

    fn presenter() -> OverlayPresenter {
        OverlayPresenter::new(OverlayPresenterConfig::default())
    }

    fn self_final(id: u64, text: &str, translation: TranslationOutcome) -> SelfFinalUpdate {
        SelfFinalUpdate {
            utterance_id: id,
            text: text.to_string(),
            source_language: "ko".to_string(),
            translation,
        }
    }

    fn peer_final(
        id: u64,
        epoch: u64,
        text: &str,
        translation: TranslationOutcome,
    ) -> PeerFinalUpdate {
        PeerFinalUpdate {
            utterance_id: id,
            capture_epoch: epoch,
            text: text.to_string(),
            source_language: "en".to_string(),
            translation,
        }
    }

    fn translated(text: &str, target: &str) -> TranslationOutcome {
        TranslationOutcome::Translated(OverlayTranslation {
            text: text.to_string(),
            target_language: target.to_string(),
        })
    }

    fn failed() -> TranslationOutcome {
        TranslationOutcome::Failed {
            sanitized_error: "all translation providers failed; primary timeout".to_string(),
        }
    }

    fn block_ids(presenter: &OverlayPresenter) -> Vec<String> {
        presenter
            .snapshot()
            .blocks
            .iter()
            .map(|block| block.id.clone())
            .collect()
    }

    #[test]
    fn self_final_without_translation_shows_the_source_row() {
        let mut presenter = presenter();
        let receipt = presenter.apply_self_final(
            self_final(7, "안녕하세요", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(receipt.scene_changed);
        assert_eq!(receipt.translation_error, None);

        let snapshot = presenter.snapshot();
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.blocks.len(), 1);
        let block = &snapshot.blocks[0];
        assert_eq!(block.id, "self:7");
        assert_eq!(block.occupant_key, "self:7");
        assert_eq!(block.appearance_seq, 1);
        assert_eq!(block.channel, OverlayChannel::SelfChannel);
        assert_eq!(block.block_variant, OverlayBlockVariant::Finalized);
        assert_eq!(block.primary_text, "안녕하세요");
        assert_eq!(block.secondary_text, "");
        assert!(block.secondary_enabled);
        assert_eq!(block.primary_language.as_deref(), Some("ko"));
        assert_eq!(block.secondary_language, None);
        assert_eq!(block.speaker_style, None);
        assert!(!snapshot.speaker_divider);
    }

    #[test]
    fn self_final_with_translation_keeps_source_primary() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "안녕", translated("hello", "en")), 10.0);
        let block = &presenter.snapshot().blocks[0];
        assert_eq!(block.primary_text, "안녕");
        assert_eq!(block.secondary_text, "hello");
        assert!(block.secondary_enabled);
        assert_eq!(block.primary_language.as_deref(), Some("ko"));
        assert_eq!(block.secondary_language.as_deref(), Some("en"));

        let mut hidden = OverlayPresenter::new(OverlayPresenterConfig {
            show_translation: false,
            ..OverlayPresenterConfig::default()
        });
        hidden.apply_self_final(self_final(1, "안녕", translated("hello", "en")), 10.0);
        let block = &hidden.snapshot().blocks[0];
        assert_eq!(block.secondary_text, "hello");
        assert!(!block.secondary_enabled);
        assert_eq!(block.secondary_language, None);
    }

    #[test]
    fn self_translation_failure_is_error_only_presentation() {
        let mut presenter = presenter();
        let receipt = presenter.apply_self_final(self_final(1, "안녕", failed()), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert_eq!(
            receipt.translation_error.as_deref(),
            Some("all translation providers failed; primary timeout")
        );
        let block = &presenter.snapshot().blocks[0];
        // The source row stays; the error never becomes overlay text and no
        // untranslated fallback is substituted as translation.
        assert_eq!(block.primary_text, "안녕");
        assert_eq!(block.secondary_text, "");
        for block in &presenter.snapshot().blocks {
            assert!(!block.primary_text.contains("providers"));
            assert!(!block.secondary_text.contains("providers"));
        }
    }

    #[test]
    fn peer_final_with_translation_uses_translation_primary_and_gray_style() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(9, 2, "peer source", translated("번역", "ko")),
            10.0,
        );
        let block = &presenter.snapshot().blocks[0];
        assert_eq!(block.id, "peer:2:9");
        assert_eq!(block.occupant_key, "peer:2:9");
        assert_eq!(block.channel, OverlayChannel::Peer);
        assert_eq!(block.block_variant, OverlayBlockVariant::Finalized);
        assert_eq!(block.primary_text, "번역");
        assert_eq!(block.secondary_text, "peer source");
        assert!(block.secondary_enabled);
        assert_eq!(block.primary_language.as_deref(), Some("ko"));
        assert_eq!(block.secondary_language.as_deref(), Some("en"));
        assert_eq!(block.speaker_style, Some(SpeakerStyle::Gray));
    }

    #[test]
    fn peer_original_preference_disables_the_secondary_line_only() {
        let mut presenter = OverlayPresenter::new(OverlayPresenterConfig {
            show_peer_original: false,
            ..OverlayPresenterConfig::default()
        });
        presenter.apply_peer_final(
            peer_final(1, 0, "peer source", translated("번역", "ko")),
            10.0,
        );
        let block = &presenter.snapshot().blocks[0];
        assert_eq!(block.primary_text, "번역");
        assert_eq!(block.secondary_text, "peer source");
        assert!(!block.secondary_enabled);
        assert_eq!(block.secondary_language, None);
    }

    #[test]
    fn peer_without_translation_promotes_source_to_primary() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(4, 1, "peer source", TranslationOutcome::Disabled),
            10.0,
        );
        let block = &presenter.snapshot().blocks[0];
        assert_eq!(block.block_variant, OverlayBlockVariant::Finalized);
        assert_eq!(block.primary_text, "peer source");
        assert_eq!(block.secondary_text, "");
        assert!(!block.secondary_enabled);
        assert_eq!(block.primary_language.as_deref(), Some("en"));
        assert_eq!(block.speaker_style, Some(SpeakerStyle::Gray));

        // The secondary preference does not hide translation-disabled rows.
        let mut hidden = OverlayPresenter::new(OverlayPresenterConfig {
            show_peer_original: false,
            ..OverlayPresenterConfig::default()
        });
        hidden.apply_peer_final(
            peer_final(4, 1, "peer source", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(hidden.snapshot().blocks[0].primary_text, "peer source");
    }

    #[test]
    fn peer_translation_failure_presents_source_only_without_error_text() {
        let mut presenter = presenter();
        let receipt = presenter.apply_peer_final(peer_final(5, 1, "peer source", failed()), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert_eq!(
            receipt.translation_error.as_deref(),
            Some("all translation providers failed; primary timeout")
        );
        let block = &presenter.snapshot().blocks[0];
        // PuriPuly's source-only presentation: blank primary, source as the
        // secondary line, no error text anywhere.
        assert_eq!(block.primary_text, "");
        assert_eq!(block.secondary_text, "peer source");
        assert!(block.secondary_enabled);
        assert_eq!(block.primary_language, None);
        assert_eq!(block.secondary_language.as_deref(), Some("en"));
        assert_eq!(block.speaker_style, Some(SpeakerStyle::Gray));
    }

    #[test]
    fn peer_translation_failure_is_hidden_when_peer_original_is_off() {
        let mut presenter = OverlayPresenter::new(OverlayPresenterConfig {
            show_peer_original: false,
            ..OverlayPresenterConfig::default()
        });
        let receipt = presenter.apply_peer_final(peer_final(5, 1, "peer source", failed()), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(!receipt.scene_changed);
        assert!(presenter.snapshot().blocks.is_empty());
        // The hidden entry still ages out through the late-arrival window;
        // its removal changes no visible content, so no revision is spent.
        assert_eq!(presenter.next_deadline(), Some(15.0));
        assert!(!presenter.poll(14.9));
        assert!(!presenter.poll(15.0));
        assert!(presenter.entries.is_empty());
    }

    #[test]
    fn blank_text_is_never_publishable() {
        let mut presenter = presenter();
        let receipt =
            presenter.apply_self_final(self_final(1, "   ", TranslationOutcome::Disabled), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(!receipt.scene_changed);
        assert!(presenter.snapshot().blocks.is_empty());
        assert_eq!(presenter.next_deadline(), Some(15.0));

        let receipt =
            presenter.apply_peer_final(peer_final(2, 0, " ", TranslationOutcome::Disabled), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(presenter.snapshot().blocks.is_empty());

        // Blank translation text is treated as absent: the peer row falls
        // back to source-only presentation instead of a blank primary.
        let receipt =
            presenter.apply_peer_final(peer_final(3, 0, "source", translated("   ", "ko")), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        let block = presenter
            .snapshot()
            .blocks
            .iter()
            .find(|block| block.id == "peer:0:3")
            .expect("block");
        assert_eq!(block.primary_text, "");
        assert_eq!(block.secondary_text, "source");
    }

    #[test]
    fn peer_identity_includes_the_capture_epoch() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(7, 1, "first run", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_peer_final(
            peer_final(7, 2, "second run", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(block_ids(&presenter), vec!["peer:1:7", "peer:2:7"]);
    }

    #[test]
    fn window_keeps_the_two_newest_turns_and_tombstones_the_evicted() {
        let mut presenter = presenter();
        for id in 1..=3u64 {
            presenter.apply_self_final(
                self_final(id, &format!("original {id}"), TranslationOutcome::Disabled),
                10.0 + id as f64,
            );
        }
        assert_eq!(block_ids(&presenter), vec!["self:2", "self:3"]);
        assert_eq!(
            presenter
                .snapshot()
                .blocks
                .iter()
                .map(|block| block.primary_text.as_str())
                .collect::<Vec<_>>(),
            vec!["original 2", "original 3"]
        );

        // A late update for the evicted turn is stale and changes nothing.
        let revision = presenter.snapshot().revision;
        let receipt =
            presenter.apply_self_final(self_final(1, "late", TranslationOutcome::Disabled), 19.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Stale);
        assert_eq!(presenter.snapshot().revision, revision);
        assert_eq!(block_ids(&presenter), vec!["self:2", "self:3"]);
    }

    #[test]
    fn visible_rows_expire_after_eight_seconds() {
        let mut presenter = presenter();
        presenter.apply_self_final(
            self_final(1, "hello now", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(presenter.next_deadline(), Some(18.0));
        assert!(!presenter.poll(17.999));
        assert_eq!(block_ids(&presenter), vec!["self:1"]);
        assert!(presenter.poll(18.0));
        assert!(presenter.snapshot().blocks.is_empty());
        assert_eq!(presenter.snapshot().revision, 2);
        // Expired turns are tombstoned.
        let receipt =
            presenter.apply_self_final(self_final(1, "again", TranslationOutcome::Disabled), 19.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Stale);
    }

    #[test]
    fn meaningful_updates_refresh_the_deadline_but_duplicates_do_not() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "first", TranslationOutcome::Disabled), 10.0);
        // A content change at t=16 moves the deadline to 24.
        let receipt =
            presenter.apply_self_final(self_final(1, "second", TranslationOutcome::Disabled), 16.0);
        assert!(receipt.scene_changed);
        assert_eq!(presenter.next_deadline(), Some(24.0));
        // An identical duplicate at t=20 neither bumps the revision nor
        // refreshes the deadline.
        let revision = presenter.snapshot().revision;
        let receipt =
            presenter.apply_self_final(self_final(1, "second", TranslationOutcome::Disabled), 20.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(!receipt.scene_changed);
        assert_eq!(presenter.snapshot().revision, revision);
        assert_eq!(presenter.next_deadline(), Some(24.0));
        assert!(presenter.poll(24.0));
        assert!(presenter.snapshot().blocks.is_empty());
    }

    #[test]
    fn a_late_translation_extends_the_row_through_the_meaningful_change() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "source", TranslationOutcome::Disabled), 10.0);
        // The translation-only update changes the rendered secondary line,
        // so the visible anchor moves to t=16.
        let receipt =
            presenter.apply_self_final(self_final(1, "source", translated("target", "en")), 16.0);
        assert!(receipt.scene_changed);
        let block = &presenter.snapshot().blocks[0];
        assert_eq!(block.secondary_text, "target");
        assert_eq!(presenter.next_deadline(), Some(24.0));
        assert!(!presenter.poll(23.9));
        assert!(presenter.poll(24.0));
    }

    #[test]
    fn self_translation_minimum_visibility_is_tracked() {
        // White-box check of the 4 s minimum: with a translation visible
        // since t=10 the translation deadline is 14, and the row deadline is
        // the later of it and the 8 s visible TTL.
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "source", translated("target", "en")), 10.0);
        let entry = presenter.entries.get("self:1").expect("entry");
        assert_eq!(entry.translation_visible_since, Some(10.0));
        assert_eq!(
            entry_expiration_deadline(&presenter.config, entry),
            Some(18.0)
        );
        // Removing the translation clears the tracking.
        presenter.apply_self_final(self_final(1, "source", TranslationOutcome::Disabled), 11.0);
        let entry = presenter.entries.get("self:1").expect("entry");
        assert_eq!(entry.translation_visible_since, None);
    }

    #[test]
    fn peer_admission_fills_free_slots_then_waits_for_the_shared_interval() {
        let mut presenter = presenter();
        let first = presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(first.outcome, UpdateOutcome::Applied);
        let second = presenter.apply_peer_final(
            peer_final(2, 0, "peer 2", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(second.outcome, UpdateOutcome::Applied);
        // The window is full and the shared anchor is t=10: the third peer
        // waits one replacement interval.
        let third = presenter.apply_peer_final(
            peer_final(3, 0, "peer 3", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(third.outcome, UpdateOutcome::Queued);
        assert_eq!(presenter.pending_peer_count(), 1);
        assert_eq!(presenter.next_deadline(), Some(11.0));
        assert!(!presenter.poll(10.5));
        assert_eq!(block_ids(&presenter), vec!["peer:0:1", "peer:0:2"]);
        assert!(presenter.poll(11.0));
        assert_eq!(block_ids(&presenter), vec!["peer:0:2", "peer:0:3"]);
        assert_eq!(presenter.pending_peer_count(), 0);
    }

    #[test]
    fn updates_to_visible_peer_rows_are_never_paced() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_peer_final(
            peer_final(2, 0, "peer 2", TranslationOutcome::Disabled),
            10.0,
        );
        let update = presenter.apply_peer_final(
            peer_final(2, 0, "peer 2 updated", TranslationOutcome::Disabled),
            10.2,
        );
        assert_eq!(update.outcome, UpdateOutcome::Applied);
        assert!(update.scene_changed);
        assert_eq!(
            presenter.snapshot().blocks[1].primary_text,
            "peer 2 updated"
        );
    }

    #[test]
    fn self_occupants_anchor_the_shared_peer_replacement_interval() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            20.0,
        );
        presenter.apply_self_final(self_final(2, "self", TranslationOutcome::Disabled), 20.0);
        assert_eq!(block_ids(&presenter), vec!["peer:0:1", "self:2"]);
        let queued = presenter.apply_peer_final(
            peer_final(3, 0, "peer 3", TranslationOutcome::Disabled),
            20.0,
        );
        assert_eq!(queued.outcome, UpdateOutcome::Queued);
        assert!(presenter.poll(21.0));
        assert_eq!(block_ids(&presenter), vec!["self:2", "peer:0:3"]);
    }

    #[test]
    fn a_queued_update_echoes_its_sanitized_translation_error() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_peer_final(
            peer_final(2, 0, "peer 2", TranslationOutcome::Disabled),
            10.0,
        );
        let queued = presenter.apply_peer_final(peer_final(3, 0, "peer 3", failed()), 10.0);
        assert_eq!(queued.outcome, UpdateOutcome::Queued);
        assert_eq!(
            queued.translation_error.as_deref(),
            Some("all translation providers failed; primary timeout")
        );
    }

    #[test]
    fn a_queued_update_for_a_turn_that_expires_while_waiting_is_dropped() {
        let mut presenter = OverlayPresenter::new(OverlayPresenterConfig {
            show_peer_original: false,
            ..OverlayPresenterConfig::default()
        });
        // A hidden source-only peer entry (never publishable), two visible
        // self rows filling the window, then a translated final for the same
        // peer turn that must wait for the replacement gate.
        presenter.apply_peer_final(peer_final(1, 0, "source", failed()), 10.0);
        presenter.apply_self_final(
            self_final(2, "self two", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_self_final(
            self_final(3, "self three", TranslationOutcome::Disabled),
            10.0,
        );
        let queued =
            presenter.apply_peer_final(peer_final(1, 0, "source", translated("번역", "ko")), 10.5);
        assert_eq!(queued.outcome, UpdateOutcome::Queued);
        // The caller stalls past the hidden entry's late-arrival expiry: the
        // queued update's turn is tombstoned and dropped, never resurrected.
        assert!(!presenter.poll(15.0));
        assert_eq!(presenter.pending_peer_count(), 0);
        assert_eq!(block_ids(&presenter), vec!["self:2", "self:3"]);
        assert!(!presenter.entries.contains_key("peer:0:1"));
    }

    #[test]
    fn queued_peer_updates_are_replaced_in_place_and_admitted_fifo() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_peer_final(
            peer_final(2, 0, "peer 2", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(
            presenter
                .apply_peer_final(
                    peer_final(3, 0, "peer 3", TranslationOutcome::Disabled),
                    10.0
                )
                .outcome,
            UpdateOutcome::Queued
        );
        // A newer final for the same queued turn replaces it in place.
        assert_eq!(
            presenter
                .apply_peer_final(
                    peer_final(3, 0, "peer 3 v2", TranslationOutcome::Disabled),
                    10.2
                )
                .outcome,
            UpdateOutcome::Queued
        );
        assert_eq!(presenter.pending_peer_count(), 1);
        assert!(presenter.poll(11.0));
        assert_eq!(block_ids(&presenter), vec!["peer:0:2", "peer:0:3"]);
        assert_eq!(presenter.snapshot().blocks[1].primary_text, "peer 3 v2");
    }

    #[test]
    fn expiry_wakes_a_queued_peer_before_the_replacement_deadline() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_self_final(self_final(2, "self", TranslationOutcome::Disabled), 17.5);
        assert_eq!(
            presenter
                .apply_peer_final(
                    peer_final(3, 0, "peer 3", TranslationOutcome::Disabled),
                    17.6
                )
                .outcome,
            UpdateOutcome::Queued
        );
        // The gate opens at 18.5 (anchor 17.5 + 1 s), but the first peer row
        // expires at 18.0 and frees its slot: the queued peer enters then.
        assert_eq!(presenter.next_deadline(), Some(18.0));
        assert!(presenter.poll(18.0));
        assert_eq!(block_ids(&presenter), vec!["self:2", "peer:0:3"]);
        assert_eq!(presenter.pending_peer_count(), 0);
    }

    #[test]
    fn revision_bumps_only_on_signature_or_calibration_changes() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "hello", translated("hi", "en")), 10.0);
        assert_eq!(presenter.snapshot().revision, 1);
        // Identical duplicate: no bump.
        presenter.apply_self_final(self_final(1, "hello", translated("hi", "en")), 10.5);
        assert_eq!(presenter.snapshot().revision, 1);
        // A real change: bump.
        presenter.apply_self_final(self_final(1, "hello", translated("hi there", "en")), 11.0);
        assert_eq!(presenter.snapshot().revision, 2);
        // Calibration change: bump even with identical blocks.
        let calibration = OverlayPresentationCalibration {
            text_scale: 1.5,
            ..OverlayPresentationCalibration::default()
        };
        assert!(presenter.update_calibration(calibration.clone(), 12.0));
        assert_eq!(presenter.snapshot().revision, 3);
        assert_eq!(presenter.snapshot().calibration, calibration);
        assert!(!presenter.update_calibration(calibration, 13.0));
        assert_eq!(presenter.snapshot().revision, 3);
    }

    #[test]
    fn display_preference_updates_republish_visible_rows() {
        let mut presenter = presenter();
        presenter.apply_peer_final(peer_final(1, 0, "source", translated("번역", "ko")), 10.0);
        assert_eq!(presenter.snapshot().revision, 1);
        assert!(presenter.update_display_preferences(true, false, 11.0));
        assert_eq!(presenter.snapshot().revision, 2);
        let block = &presenter.snapshot().blocks[0];
        assert!(!block.secondary_enabled);
        assert_eq!(block.secondary_language, None);
        // No-op updates do not republish.
        assert!(!presenter.update_display_preferences(true, false, 12.0));
        assert_eq!(presenter.snapshot().revision, 2);
        // A failed translation is not publishable while the peer original is
        // hidden, so the visible scene stays untouched.
        presenter.apply_peer_final(peer_final(2, 0, "source two", failed()), 13.0);
        assert_eq!(block_ids(&presenter), vec!["peer:0:1"]);
    }

    #[test]
    fn clear_for_detach_keeps_revisions_monotonic_for_the_bridge() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "one", TranslationOutcome::Disabled), 10.0);
        presenter.apply_self_final(self_final(2, "two", TranslationOutcome::Disabled), 11.0);
        assert_eq!(presenter.snapshot().revision, 2);

        // A live-child clear must not reuse revision 0: the bridge mailbox
        // rejects non-increasing revisions, so a revision-0 reset would never
        // reach the child. `clear_for_detach` bumps the revision instead.
        assert!(presenter.clear_for_detach());
        assert_eq!(presenter.snapshot().revision, 3);
        assert!(presenter.snapshot().blocks.is_empty());
        assert_eq!(
            presenter.snapshot().calibration,
            OverlayPresentationCalibration::default()
        );
        assert!(presenter.tombstones.is_empty());
        assert_eq!(presenter.next_deadline(), None);

        // Appearance sequence keeps counting (PuriPuly leaves
        // `_appearance_seq` untouched), so a post-clear turn is newer than
        // every pre-clear turn.
        let receipt =
            presenter.apply_self_final(self_final(1, "back", TranslationOutcome::Disabled), 20.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert_eq!(presenter.snapshot().revision, 4);
        assert_eq!(presenter.snapshot().blocks[0].appearance_seq, 3);

        // Clearing an already-empty scene still republishes (PuriPuly bumps
        // unconditionally) so a reconnecting child observes the clear.
        assert!(presenter.clear_for_detach());
        assert_eq!(presenter.snapshot().revision, 5);
        assert!(presenter.snapshot().blocks.is_empty());
    }

    #[test]
    fn reset_scene_clears_entries_tombstones_and_revision() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "one", TranslationOutcome::Disabled), 10.0);
        presenter.apply_self_final(self_final(2, "two", TranslationOutcome::Disabled), 11.0);
        presenter.apply_self_final(self_final(3, "three", TranslationOutcome::Disabled), 12.0);
        assert!(!presenter.tombstones.is_empty());
        presenter.reset_scene();
        assert_eq!(presenter.snapshot().revision, 0);
        assert!(presenter.snapshot().blocks.is_empty());
        assert_eq!(
            presenter.snapshot().calibration,
            OverlayPresentationCalibration::default()
        );
        assert!(presenter.tombstones.is_empty());
        assert_eq!(presenter.next_deadline(), None);
        // Turn 1 is no longer tombstoned after the reset.
        let receipt =
            presenter.apply_self_final(self_final(1, "back", TranslationOutcome::Disabled), 20.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert_eq!(presenter.snapshot().blocks[0].appearance_seq, 1);
    }

    #[test]
    fn tombstones_are_bounded_and_oldest_are_forgotten() {
        let mut presenter = presenter();
        // 70 turns: 68 evictions, so the earliest tombstones rotate out of
        // the 64-entry cap (PuriPuly CLOSED_TOMBSTONE_LIMIT).
        for id in 1..=70u64 {
            presenter.apply_self_final(
                self_final(id, &format!("turn {id}"), TranslationOutcome::Disabled),
                10.0,
            );
        }
        assert_eq!(presenter.tombstones.len(), CLOSED_TOMBSTONE_LIMIT);
        assert_eq!(block_ids(&presenter), vec!["self:69", "self:70"]);
        assert!(!presenter.is_tombstoned("self:70"));
        assert!(presenter.is_tombstoned("self:68"));
        assert!(!presenter.is_tombstoned("self:1"));
    }

    #[test]
    fn never_publishable_entries_hit_the_entry_limit() {
        // Failed-translation peer rows hidden by preference are never
        // publishable, so they accumulate until the entry cap rejects new
        // turns (PuriPuly `presenter_overload`).
        let mut presenter = OverlayPresenter::new(OverlayPresenterConfig {
            show_peer_original: false,
            ..OverlayPresenterConfig::default()
        });
        for id in 1..=PRESENTER_ENTRY_LIMIT as u64 {
            let receipt = presenter.apply_peer_final(peer_final(id, 0, "hidden", failed()), 10.0);
            assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        }
        assert_eq!(presenter.entries.len(), PRESENTER_ENTRY_LIMIT);
        let receipt =
            presenter.apply_peer_final(peer_final(999, 0, "one too many", failed()), 10.0);
        assert_eq!(receipt.outcome, UpdateOutcome::NotApplied);
        assert!(presenter.snapshot().blocks.is_empty());
    }

    #[test]
    fn the_pending_peer_queue_is_bounded() {
        let mut presenter = presenter();
        presenter.apply_peer_final(
            peer_final(1, 0, "peer 1", TranslationOutcome::Disabled),
            10.0,
        );
        presenter.apply_peer_final(
            peer_final(2, 0, "peer 2", TranslationOutcome::Disabled),
            10.0,
        );
        for id in 3..3 + PENDING_PEER_LIMIT as u64 {
            let receipt = presenter.apply_peer_final(
                peer_final(id, 0, "waiting", TranslationOutcome::Disabled),
                10.0,
            );
            assert_eq!(receipt.outcome, UpdateOutcome::Queued);
        }
        assert_eq!(presenter.pending_peer_count(), PENDING_PEER_LIMIT);
        let receipt = presenter.apply_peer_final(
            peer_final(999, 0, "one too many", TranslationOutcome::Disabled),
            10.0,
        );
        assert_eq!(receipt.outcome, UpdateOutcome::NotApplied);
    }

    #[test]
    fn snapshot_wire_shape_matches_the_python_dict() {
        let mut presenter = presenter();
        presenter.apply_peer_final(peer_final(9, 2, "source", translated("번역", "ko")), 10.0);
        // Compare at the wire form: `serde_json::to_value` widens the `f32`
        // calibration fields to their exact `f64`, while the bridge writes
        // the shortest `f32` representation.
        let wire = serde_json::from_str::<serde_json::Value>(
            &presenter.snapshot().to_json().expect("encode"),
        )
        .expect("reparse");
        assert_eq!(
            wire,
            json!({
                "revision": 1,
                "calibration": {
                    "anchor": "head_locked",
                    "offset_x": 0.0,
                    "offset_y": -0.45,
                    "distance": 1.1,
                    "text_scale": 1.0,
                    "background_alpha": 0.24
                },
                "blocks": [{
                    "id": "peer:2:9",
                    "occupant_key": "peer:2:9",
                    "appearance_seq": 1,
                    "channel": "peer",
                    "block_variant": "finalized",
                    "primary_text": "번역",
                    "secondary_text": "source",
                    "secondary_enabled": true,
                    "primary_language": "ko",
                    "secondary_language": "en",
                    "speaker_style": "gray"
                }]
            })
        );
    }

    #[test]
    fn stale_rejections_do_not_echo_translation_errors() {
        let mut presenter = presenter();
        presenter.apply_self_final(self_final(1, "one", TranslationOutcome::Disabled), 10.0);
        presenter.apply_self_final(self_final(2, "two", TranslationOutcome::Disabled), 11.0);
        presenter.apply_self_final(self_final(3, "three", TranslationOutcome::Disabled), 12.0);
        let receipt = presenter.apply_self_final(self_final(1, "late", failed()), 13.0);
        assert_eq!(receipt.outcome, UpdateOutcome::Stale);
        assert_eq!(receipt.translation_error, None);
    }

    #[test]
    fn channel_language_metadata_normalizes_like_puripuly() {
        let mut presenter = presenter();
        presenter.apply_self_final(
            SelfFinalUpdate {
                utterance_id: 1,
                text: " padded ".to_string(),
                source_language: "  ".to_string(),
                translation: translated("out", " en "),
            },
            10.0,
        );
        let block = &presenter.snapshot().blocks[0];
        // Text is trimmed for presentation; blank languages become absent.
        assert_eq!(block.primary_text, "padded");
        assert_eq!(block.primary_language, None);
        assert_eq!(block.secondary_language.as_deref(), Some("en"));
    }
}
