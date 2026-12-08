//! VRChat scene presence contract: log-line parser, presence tracker, and the
//! snapshot provider port used by translation.
//!
//! Port of PuriPuly Heart's `core/vrchat_scene.py`,
//! `core/vrchat_scene_events.py`, `core/vrchat_scene_parser.py`, and
//! `core/vrchat_scene_tracker.py` (AGPL-3.0-or-later, local reference revision
//! `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - [`SceneSnapshot`] is immutable and validated by construction: a `ready`
//!   snapshot always carries a positive participant count, and no other status
//!   ever exposes one, so translation emits `People: N` only for `ready`.
//! - The parser accepts only the strict VRChat log envelope
//!   (`YYYY.MM.DD HH:MM:SS Level - [Behaviour]`) and the exact VRChat verbs;
//!   display names are discarded, and only `usr_...` ids are kept.
//! - The tracker preserves the transition / left-room / join / leave /
//!   local-init / idless-presence / degraded / quiet-settling semantics,
//!   including unknown-leave degradation and residual-leave suppression after
//!   `OnLeftRoom`.
//!
//! Deliberate deviations and bounds:
//!
//! - No user ids in `Debug` output, logs, or snapshots. Snapshots only ever
//!   carry a count; event `Debug` redacts ids (stricter than PuriPuly's repr,
//!   per hex-vrc's logging rules). Tracker `Debug` shows counts only.
//! - The envelope check accepts ASCII digits and whitespace only (Python's
//!   `\d`/`\s` are Unicode-aware). Real VRChat logs are ASCII; every PuriPuly
//!   parser test vector behaves identically.
//! - Log-file discovery and tailing live in `scene_log` (the live provider
//!   increment); that tailer feeds single lines without their terminator,
//!   as PuriPuly's scene service does.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

/// Scene synchronization status. String forms match PuriPuly's literals.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SceneStatus {
    Unavailable,
    /// A fresh tracker is syncing, exactly like PuriPuly's initial status.
    #[default]
    Syncing,
    Ready,
    Degraded,
}

impl SceneStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Syncing => "syncing",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
        }
    }
}

impl fmt::Display for SceneStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Immutable scene snapshot. The only ways to obtain one are the non-ready
/// constants, [`SceneSnapshot::ready`], and [`Default`] (unavailable), so the
/// PuriPuly invariants hold by construction: `ready` carries a positive count
/// and every other status carries none.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SceneSnapshot {
    status: SceneStatus,
    participant_count: Option<u32>,
}

impl SceneSnapshot {
    pub const UNAVAILABLE: Self = Self {
        status: SceneStatus::Unavailable,
        participant_count: None,
    };
    pub const SYNCING: Self = Self {
        status: SceneStatus::Syncing,
        participant_count: None,
    };
    pub const DEGRADED: Self = Self {
        status: SceneStatus::Degraded,
        participant_count: None,
    };

    /// A ready snapshot requires a positive participant count (PuriPuly raises
    /// on a missing or non-positive count); zero yields `None` here.
    pub fn ready(participant_count: u32) -> Option<Self> {
        (participant_count >= 1).then_some(Self {
            status: SceneStatus::Ready,
            participant_count: Some(participant_count),
        })
    }

    pub fn status(&self) -> SceneStatus {
        self.status
    }

    pub fn participant_count(&self) -> Option<u32> {
        self.participant_count
    }

    /// Participant count for translation prompts: present only for a `ready`
    /// snapshot, exactly PuriPuly's `_scene_participant_count` rule. Every
    /// other status withholds the count even though none is stored anyway.
    pub fn translation_participant_count(&self) -> Option<u32> {
        match self.status {
            SceneStatus::Ready => self.participant_count,
            _ => None,
        }
    }
}

/// PuriPuly's default-constructed snapshot is `unavailable` without a count.
impl Default for SceneSnapshot {
    fn default() -> Self {
        Self::UNAVAILABLE
    }
}

/// Parsed VRChat scene event. Construct through [`parse_vrchat_scene_line`];
/// the tracker still guards against empty ids exactly like PuriPuly's event
/// validation plus tracker re-validation.
#[derive(Clone, Eq, PartialEq)]
pub enum SceneEvent {
    InstanceTransition,
    LeftRoom,
    PlayerJoined(String),
    PlayerLeft(String),
    LocalPlayerInitialized,
    IdlessPresence,
}

/// User ids never appear in diagnostics: events redact them, snapshots and
/// tracker `Debug` expose counts only.
impl fmt::Debug for SceneEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InstanceTransition => formatter.write_str("InstanceTransition"),
            Self::LeftRoom => formatter.write_str("LeftRoom"),
            Self::PlayerJoined(_) => formatter.write_str("PlayerJoined(<redacted>)"),
            Self::PlayerLeft(_) => formatter.write_str("PlayerLeft(<redacted>)"),
            Self::LocalPlayerInitialized => formatter.write_str("LocalPlayerInitialized"),
            Self::IdlessPresence => formatter.write_str("IdlessPresence"),
        }
    }
}

const BEHAVIOUR_TAG: &[u8] = b"[Behaviour]";
const LEVELS: [&[u8]; 4] = [b"Log", b"Warning", b"Error", b"Debug"];

const JOINED_VERB: &str = "OnPlayerJoined ";
const LEFT_VERB: &str = "OnPlayerLeft ";
const LEFT_ROOM_VERB: &str = "OnLeftRoom";
const LEFT_ROOM_NOTICE_VERB: &str = "OnPlayerLeftRoom";
const ENTERING_VERB: &str = "Entering Room:";
const JOINING_WORLD_VERB: &str = "Joining wrld_";
const INITIALIZED_PREFIX: &str = "Initialized PlayerAPI \"";
const IS_LOCAL_SUFFIX: &str = "\" is local";

/// Parse one VRChat log line (without its terminator) into a scene event.
/// Returns `None` for anything that is not an exact scene verb inside the
/// strict `[Behaviour]` envelope, mirroring `parse_vrchat_scene_line`.
pub fn parse_vrchat_scene_line(line: &str) -> Option<SceneEvent> {
    if line.is_empty() {
        return None;
    }
    let payload = &line[envelope_end(line)?..];
    if payload.starts_with(ENTERING_VERB) || payload.starts_with(JOINING_WORLD_VERB) {
        return Some(SceneEvent::InstanceTransition);
    }
    if payload == LEFT_ROOM_VERB {
        return Some(SceneEvent::LeftRoom);
    }
    if payload == LEFT_ROOM_NOTICE_VERB {
        return None;
    }
    if payload.starts_with(LEFT_ROOM_NOTICE_VERB) {
        return Some(SceneEvent::IdlessPresence);
    }
    if let Some(remainder) = payload.strip_prefix(JOINED_VERB) {
        return Some(match user_id_after(remainder) {
            Some(user_id) => SceneEvent::PlayerJoined(user_id.to_owned()),
            None => SceneEvent::IdlessPresence,
        });
    }
    if let Some(remainder) = payload.strip_prefix(LEFT_VERB) {
        return Some(match user_id_after(remainder) {
            Some(user_id) => SceneEvent::PlayerLeft(user_id.to_owned()),
            None => SceneEvent::IdlessPresence,
        });
    }
    if payload.starts_with(INITIALIZED_PREFIX) && payload.ends_with(IS_LOCAL_SUFFIX) {
        return Some(SceneEvent::LocalPlayerInitialized);
    }
    None
}

/// End offset of the `YYYY.MM.DD HH:MM:SS Level\s+-\s+[Behaviour] ?` envelope,
/// or `None` when the line does not start with it.
fn envelope_end(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut position = digits(bytes, 0, 4)?;
    position = expect(bytes, position, b'.')?;
    position = digits(bytes, position, 2)?;
    position = expect(bytes, position, b'.')?;
    position = digits(bytes, position, 2)?;
    position = expect(bytes, position, b' ')?;
    position = digits(bytes, position, 2)?;
    position = expect(bytes, position, b':')?;
    position = digits(bytes, position, 2)?;
    position = expect(bytes, position, b':')?;
    position = digits(bytes, position, 2)?;
    position = expect(bytes, position, b' ')?;
    position = LEVELS.iter().find_map(|level| {
        bytes[position..]
            .starts_with(level)
            .then_some(position + level.len())
    })?;
    position = whitespace(bytes, position)?;
    position = expect(bytes, position, b'-')?;
    position = whitespace(bytes, position)?;
    if !bytes[position..].starts_with(BEHAVIOUR_TAG) {
        return None;
    }
    position += BEHAVIOUR_TAG.len();
    // The envelope consumes at most one space after the tag, like the
    // PuriPuly regex's trailing ` ?`.
    if bytes.get(position) == Some(&b' ') {
        position += 1;
    }
    Some(position)
}

fn digits(bytes: &[u8], mut position: usize, count: usize) -> Option<usize> {
    for _ in 0..count {
        if !bytes.get(position)?.is_ascii_digit() {
            return None;
        }
        position += 1;
    }
    Some(position)
}

fn expect(bytes: &[u8], position: usize, expected: u8) -> Option<usize> {
    (bytes.get(position) == Some(&expected)).then_some(position + 1)
}

fn whitespace(bytes: &[u8], mut position: usize) -> Option<usize> {
    let start = position;
    while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
        position += 1;
    }
    (position > start).then_some(position)
}

/// Extract the id from the ` (usr_...)` group at the end of a join/leave
/// payload. The display name (which may itself contain parentheses or marker
/// text) is discarded.
fn user_id_after(remainder: &str) -> Option<&str> {
    let inner = remainder.strip_suffix(')')?;
    let start = inner.rfind(" (")?;
    let user_id = &inner[start + 2..];
    is_user_id(user_id).then_some(user_id)
}

/// PuriPuly's `^usr_[A-Za-z0-9\-]+$`, restricted to ASCII.
fn is_user_id(value: &str) -> bool {
    let Some(suffix) = value.strip_prefix("usr_") else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Presence tracker over parsed scene events. Preserves PuriPuly's
/// `VrchatScenePresenceTracker` semantics: transitions resync, `OnLeftRoom`
/// clears to unavailable and suppresses residual leaves, joins after
/// left-room start a new syncing roster, unknown leaves and idless presence
/// degrade stickily, and [`ScenePresenceTracker::settle_if_quiet`] promotes a
/// syncing roster to ready only once it is non-empty and the local player has
/// initialized. Member storage is a `BTreeSet` for determinism; only its
/// count is ever exposed.
#[derive(Default)]
pub struct ScenePresenceTracker {
    members: BTreeSet<String>,
    status: SceneStatus,
    local_initialized: bool,
    leaves_suppressed: bool,
}

impl ScenePresenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(&self) -> SceneStatus {
        self.status
    }

    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    pub fn local_initialized(&self) -> bool {
        self.local_initialized
    }

    pub fn reset(&mut self) {
        self.members.clear();
        self.status = SceneStatus::Syncing;
        self.local_initialized = false;
        self.leaves_suppressed = false;
    }

    pub fn on_event(&mut self, event: &SceneEvent) {
        match event {
            SceneEvent::InstanceTransition => self.on_transition(),
            SceneEvent::LeftRoom => self.on_left_room(),
            SceneEvent::PlayerJoined(user_id) => self.on_join(user_id),
            SceneEvent::PlayerLeft(user_id) => self.on_leave(user_id),
            SceneEvent::LocalPlayerInitialized => self.on_local_initialized(),
            SceneEvent::IdlessPresence => self.on_idless_presence(),
        }
    }

    pub fn on_transition(&mut self) {
        self.members.clear();
        self.status = SceneStatus::Syncing;
        self.local_initialized = false;
        self.leaves_suppressed = false;
    }

    pub fn on_left_room(&mut self) {
        self.members.clear();
        self.status = SceneStatus::Unavailable;
        self.local_initialized = false;
        self.leaves_suppressed = true;
    }

    pub fn on_join(&mut self, user_id: &str) {
        if user_id.is_empty() {
            self.on_idless_presence();
            return;
        }
        if self.status == SceneStatus::Unavailable || self.leaves_suppressed {
            self.members.clear();
            self.local_initialized = false;
            self.leaves_suppressed = false;
            self.status = SceneStatus::Syncing;
        }
        if self.status == SceneStatus::Degraded {
            return;
        }
        self.members.insert(user_id.to_owned());
    }

    pub fn on_leave(&mut self, user_id: &str) {
        if user_id.is_empty() {
            self.on_idless_presence();
            return;
        }
        if self.leaves_suppressed || self.status == SceneStatus::Unavailable {
            return;
        }
        if self.status == SceneStatus::Degraded {
            return;
        }
        if !self.members.contains(user_id) {
            self.status = SceneStatus::Degraded;
            return;
        }
        self.members.remove(user_id);
        if self.members.is_empty() {
            self.status = SceneStatus::Degraded;
        }
    }

    pub fn on_local_initialized(&mut self) {
        if self.leaves_suppressed || self.status == SceneStatus::Unavailable {
            self.leaves_suppressed = false;
            self.status = SceneStatus::Syncing;
        }
        if self.status == SceneStatus::Degraded {
            return;
        }
        self.local_initialized = true;
    }

    pub fn on_idless_presence(&mut self) {
        if self.leaves_suppressed || self.status == SceneStatus::Unavailable {
            return;
        }
        if self.status == SceneStatus::Degraded {
            return;
        }
        self.status = SceneStatus::Degraded;
    }

    pub fn on_file_failure(&mut self) {
        if self.status == SceneStatus::Unavailable {
            return;
        }
        self.status = SceneStatus::Degraded;
    }

    /// The VRChat process (the log source) is gone or currently
    /// unobservable: publish `unavailable` and drop the roster, like
    /// PuriPuly's scene service publishing its unavailable snapshot when no
    /// VRChat process exists. Unlike [`Self::on_left_room`] no leave
    /// suppression is armed: no further log lines arrive until a lifecycle
    /// rebuild replays the log from the start.
    pub fn mark_unavailable(&mut self) {
        self.members.clear();
        self.status = SceneStatus::Unavailable;
        self.local_initialized = false;
        self.leaves_suppressed = false;
    }

    /// Promote a syncing roster to ready only when it is non-empty and the
    /// local player has initialized; every other state is left untouched.
    pub fn settle_if_quiet(&mut self) {
        if self.status != SceneStatus::Syncing {
            return;
        }
        if self.members.is_empty() || !self.local_initialized {
            return;
        }
        self.status = SceneStatus::Ready;
    }

    pub fn snapshot(&self) -> SceneSnapshot {
        match self.status {
            SceneStatus::Ready => u32::try_from(self.members.len())
                .ok()
                .and_then(SceneSnapshot::ready)
                .unwrap_or(SceneSnapshot::DEGRADED),
            SceneStatus::Syncing => SceneSnapshot::SYNCING,
            SceneStatus::Degraded => SceneSnapshot::DEGRADED,
            SceneStatus::Unavailable => SceneSnapshot::UNAVAILABLE,
        }
    }
}

/// Member ids never appear in diagnostics, mirroring PuriPuly's `repr=False`.
impl fmt::Debug for ScenePresenceTracker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScenePresenceTracker")
            .field("status", &self.status)
            .field("member_count", &self.members.len())
            .field("local_initialized", &self.local_initialized)
            .field("leaves_suppressed", &self.leaves_suppressed)
            .finish()
    }
}

/// Narrow thread-safe port through which consumers (today: the translation
/// stage) read the current scene. Implementations must be cheap and must not
/// block on I/O; the log tailer (`scene_log`) publishes into a
/// [`SharedSceneTracker`].
pub trait SceneSnapshotProvider: Send + Sync {
    fn snapshot(&self) -> SceneSnapshot;
}

/// A fixed snapshot is its own provider (PuriPuly's static test provider).
impl SceneSnapshotProvider for SceneSnapshot {
    fn snapshot(&self) -> SceneSnapshot {
        *self
    }
}

impl SceneSnapshotProvider for ScenePresenceTracker {
    fn snapshot(&self) -> SceneSnapshot {
        ScenePresenceTracker::snapshot(self)
    }
}

/// Thread-safe shared tracker: the log tailer (`scene_log`) drives the event
/// methods from its thread while translation reads snapshots from another.
/// Clones share one tracker.
#[derive(Clone, Default)]
pub struct SharedSceneTracker {
    tracker: Arc<Mutex<ScenePresenceTracker>>,
}

impl SharedSceneTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_event(&self, event: &SceneEvent) {
        self.lock().on_event(event);
    }

    pub fn on_transition(&self) {
        self.lock().on_transition();
    }

    pub fn on_left_room(&self) {
        self.lock().on_left_room();
    }

    pub fn on_join(&self, user_id: &str) {
        self.lock().on_join(user_id);
    }

    pub fn on_leave(&self, user_id: &str) {
        self.lock().on_leave(user_id);
    }

    pub fn on_local_initialized(&self) {
        self.lock().on_local_initialized();
    }

    pub fn on_idless_presence(&self) {
        self.lock().on_idless_presence();
    }

    pub fn on_file_failure(&self) {
        self.lock().on_file_failure();
    }

    pub fn mark_unavailable(&self) {
        self.lock().mark_unavailable();
    }

    pub fn settle_if_quiet(&self) {
        self.lock().settle_if_quiet();
    }

    pub fn reset(&self) {
        self.lock().reset();
    }

    fn lock(&self) -> MutexGuard<'_, ScenePresenceTracker> {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SceneSnapshotProvider for SharedSceneTracker {
    fn snapshot(&self) -> SceneSnapshot {
        self.lock().snapshot()
    }
}

impl fmt::Debug for SharedSceneTracker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        formatter
            .debug_struct("SharedSceneTracker")
            .field("status", &snapshot.status())
            .field("participant_count", &snapshot.participant_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn line(payload: &str, level: &str) -> String {
        format!("2026.09.07 01:48:58 {level}      -  [Behaviour] {payload}")
    }

    fn debug_line(payload: &str) -> String {
        line(payload, "Debug")
    }

    fn join(name: &str, user_id: &str) -> String {
        debug_line(&format!("OnPlayerJoined {name} ({user_id})"))
    }

    fn leave(name: &str, user_id: &str) -> String {
        debug_line(&format!("OnPlayerLeft {name} ({user_id})"))
    }

    // Parser parity with PuriPuly's test_vrchat_scene_parser.py.

    #[test]
    fn joined_event_keeps_id_and_discards_name() {
        let event = parse_vrchat_scene_line(&join(
            "Some Player",
            "usr_11111111-2222-4333-8444-555555555555",
        ));
        assert_eq!(
            event,
            Some(SceneEvent::PlayerJoined(
                "usr_11111111-2222-4333-8444-555555555555".into()
            ))
        );
        // Stricter than PuriPuly's repr: neither name nor id is debuggable.
        let rendered = format!("{event:?}");
        assert!(!rendered.contains("Some Player"));
        assert!(!rendered.contains("usr_11111111"));
    }

    #[test]
    fn left_event_keeps_id_and_discards_name() {
        let event = parse_vrchat_scene_line(&leave(
            "Some Player",
            "usr_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        ));
        assert_eq!(
            event,
            Some(SceneEvent::PlayerLeft(
                "usr_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into()
            ))
        );
    }

    #[test]
    fn name_with_parentheses_parses_last_id_group() {
        let event = parse_vrchat_scene_line(&join(
            "Foo (bar)",
            "usr_12345678-1234-4234-8234-123456789012",
        ));
        assert_eq!(
            event,
            Some(SceneEvent::PlayerJoined(
                "usr_12345678-1234-4234-8234-123456789012".into()
            ))
        );
    }

    #[test]
    fn envelope_accepts_unity_levels() {
        for level in ["Log", "Warning", "Error", "Debug"] {
            let event = parse_vrchat_scene_line(&line("OnPlayerJoined N (usr_abc-def)", level));
            assert_eq!(
                event,
                Some(SceneEvent::PlayerJoined("usr_abc-def".into())),
                "level {level}"
            );
        }
    }

    #[test]
    fn stack_trace_without_envelope_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line("  at Game.OnLeftRoom () [0x00000] in <0>:0 "),
            None
        );
    }

    #[test]
    fn non_behaviour_tag_is_ignored() {
        let line = "2026.09.07 01:48:58 Debug      -  [NetworkManager] OnPlayerJoined N (usr_abc)";
        assert_eq!(parse_vrchat_scene_line(line), None);
    }

    #[test]
    fn colon_join_variant_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerJoined:Unnamed")),
            None
        );
    }

    #[test]
    fn player_left_room_is_not_a_leave() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerLeftRoom")),
            None
        );
    }

    #[test]
    fn player_left_room_notice_with_suffix_is_degraded_signal() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerLeftRoomExtra")),
            Some(SceneEvent::IdlessPresence)
        );
    }

    #[test]
    fn colon_left_variant_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerLeft:Someone (usr_abc)")),
            None
        );
    }

    #[test]
    fn exact_left_room_matches() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnLeftRoom")),
            Some(SceneEvent::LeftRoom)
        );
    }

    #[test]
    fn left_room_with_suffix_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnLeftRoomExtra")),
            None
        );
    }

    #[test]
    fn entering_room_is_transition() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Entering Room: VRChat Home")),
            Some(SceneEvent::InstanceTransition)
        );
    }

    #[test]
    fn joining_world_is_transition() {
        let line =
            debug_line("Joining wrld_4432ea9b-729c-46e3-8eaf-846aa0a37fdd:67646~private(usr_abc)");
        assert_eq!(
            parse_vrchat_scene_line(&line),
            Some(SceneEvent::InstanceTransition)
        );
    }

    #[test]
    fn joining_or_creating_room_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Joining or Creating Room: VRChat Home")),
            None
        );
    }

    #[test]
    fn joining_friend_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Joining friend: somewhere")),
            None
        );
    }

    #[test]
    fn local_player_init_is_evidence_without_identity() {
        let event = parse_vrchat_scene_line(&debug_line(
            "Initialized PlayerAPI \"Some Player\" is local",
        ));
        assert_eq!(event, Some(SceneEvent::LocalPlayerInitialized));
        assert!(!format!("{event:?}").contains("Some Player"));
    }

    #[test]
    fn remote_player_init_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line(
                "Initialized PlayerAPI \"Some Player\" is remote"
            )),
            None
        );
    }

    #[test]
    fn idless_join_is_degraded_signal_not_join() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerJoined LonelyPlayer")),
            Some(SceneEvent::IdlessPresence)
        );
    }

    #[test]
    fn idless_leave_is_degraded_signal_not_leave() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerLeft LonelyPlayer")),
            Some(SceneEvent::IdlessPresence)
        );
    }

    #[test]
    fn malformed_user_id_is_degraded_signal() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerJoined N (not-a-user)")),
            Some(SceneEvent::IdlessPresence)
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("OnPlayerJoined N (usr_)")),
            Some(SceneEvent::IdlessPresence)
        );
    }

    #[test]
    fn unrelated_behaviour_lines_are_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Registering Avatar Interaction")),
            None
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Destination fetching: wrld_4432ea9b-729c")),
            None
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Successfully left room")),
            None
        );
    }

    #[test]
    fn empty_input_is_ignored() {
        assert_eq!(parse_vrchat_scene_line(""), None);
    }

    #[test]
    fn udon_evil_photon_prefix_does_not_parse_as_leave() {
        let line = debug_line(
            "Udon log: ] OnPlayerLeft Victim (usr_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee)",
        );
        assert_eq!(parse_vrchat_scene_line(&line), None);
    }

    #[test]
    fn world_echo_transition_prefix_does_not_reset_roster() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("[World] Entering Room: Fake")),
            None
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Echo ] Joining wrld_deadbeef:1")),
            None
        );
    }

    #[test]
    fn join_name_containing_markers_parses_as_single_join() {
        let event = parse_vrchat_scene_line(&join(
            "Trick ] Entering Room: Fake",
            "usr_11111111-2222-4333-8444-555555555555",
        ));
        assert_eq!(
            event,
            Some(SceneEvent::PlayerJoined(
                "usr_11111111-2222-4333-8444-555555555555".into()
            ))
        );
    }

    #[test]
    fn join_name_containing_joining_friend_is_not_suppressed() {
        let event = parse_vrchat_scene_line(&join(
            "Trick ] Joining friend: Nope",
            "usr_11111111-2222-4333-8444-555555555555",
        ));
        assert_eq!(
            event,
            Some(SceneEvent::PlayerJoined(
                "usr_11111111-2222-4333-8444-555555555555".into()
            ))
        );
    }

    #[test]
    fn fake_local_init_prefix_is_ignored() {
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Fake Initialized PlayerAPI \"X\" is local")),
            None
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Initialized PlayerAPI \"X\" is local now")),
            None
        );
        assert_eq!(
            parse_vrchat_scene_line(&debug_line("Initialized PlayerAPI X is local")),
            None
        );
    }

    // Snapshot contract parity with PuriPuly's test_vrchat_scene_contract.py.

    #[test]
    fn default_snapshot_is_unavailable_without_count() {
        let snapshot = SceneSnapshot::default();
        assert_eq!(snapshot.status(), SceneStatus::Unavailable);
        assert_eq!(snapshot.status().as_str(), "unavailable");
        assert_eq!(snapshot.participant_count(), None);
    }

    #[test]
    fn ready_snapshot_requires_positive_count() {
        let one = SceneSnapshot::ready(1).unwrap();
        assert_eq!(one.status(), SceneStatus::Ready);
        assert_eq!(one.participant_count(), Some(1));
        assert_eq!(
            SceneSnapshot::ready(15).unwrap().participant_count(),
            Some(15)
        );
        assert_eq!(SceneSnapshot::ready(0), None);
    }

    #[test]
    fn non_ready_snapshots_never_carry_a_count() {
        for snapshot in [
            SceneSnapshot::UNAVAILABLE,
            SceneSnapshot::SYNCING,
            SceneSnapshot::DEGRADED,
        ] {
            assert_ne!(snapshot.status(), SceneStatus::Ready);
            assert_eq!(snapshot.participant_count(), None);
        }
        assert_eq!(SceneStatus::Syncing.as_str(), "syncing");
        assert_eq!(SceneStatus::Ready.as_str(), "ready");
        assert_eq!(SceneStatus::Degraded.as_str(), "degraded");
    }

    #[test]
    fn translation_participant_count_exists_only_for_ready() {
        assert_eq!(
            SceneSnapshot::ready(3)
                .unwrap()
                .translation_participant_count(),
            Some(3)
        );
        for snapshot in [
            SceneSnapshot::UNAVAILABLE,
            SceneSnapshot::SYNCING,
            SceneSnapshot::DEGRADED,
        ] {
            assert_eq!(snapshot.translation_participant_count(), None);
        }
    }

    // Tracker parity with PuriPuly's test_vrchat_scene_tracker.py.

    fn burst(tracker: &mut ScenePresenceTracker, user_ids: &[&str], local: &str) {
        tracker.on_transition();
        for user_id in user_ids {
            tracker.on_join(user_id);
        }
        tracker.on_local_initialized();
        assert!(user_ids.contains(&local));
    }

    #[test]
    fn initial_burst_including_self_settles_ready() {
        let mut tracker = ScenePresenceTracker::new();
        assert_eq!(tracker.snapshot().status(), SceneStatus::Syncing);

        burst(&mut tracker, &["usr_self", "usr_b", "usr_c"], "usr_self");
        assert_eq!(tracker.snapshot().participant_count(), None);

        tracker.settle_if_quiet();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(3));
    }

    #[test]
    fn duplicate_join_does_not_drift_count() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();

        tracker.on_join("usr_b");
        tracker.on_join("usr_self");

        assert_eq!(tracker.snapshot().participant_count(), Some(2));
    }

    #[test]
    fn live_join_and_leave_update_ready_count() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();

        tracker.on_join("usr_c");
        assert_eq!(tracker.snapshot().participant_count(), Some(3));

        tracker.on_leave("usr_b");
        assert_eq!(tracker.snapshot().participant_count(), Some(2));
    }

    #[test]
    fn redundant_leave_notice_keeps_ready_count_until_real_leave() {
        let mut tracker = ScenePresenceTracker::new();
        burst(
            &mut tracker,
            &["usr_self", "usr_leaver", "usr_c"],
            "usr_self",
        );
        tracker.settle_if_quiet();

        let notice = parse_vrchat_scene_line(
            "2026.09.08 23:15:21 Debug      -  [Behaviour] OnPlayerLeftRoom",
        );
        assert_eq!(notice, None);

        let leave = parse_vrchat_scene_line(
            "2026.09.08 23:15:21 Debug      -  [Behaviour] OnPlayerLeft SomeName (usr_leaver)",
        )
        .unwrap();
        tracker.on_event(&leave);

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(2));
    }

    #[test]
    fn unknown_leave_degrades_and_stays_sticky() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();

        tracker.on_leave("usr_ghost");

        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);
        assert_eq!(tracker.snapshot().participant_count(), None);

        tracker.on_join("usr_c");
        tracker.on_leave("usr_b");
        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);
    }

    #[test]
    fn transition_heals_degraded_and_clears_members() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();
        tracker.on_leave("usr_ghost");
        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);

        tracker.on_transition();
        assert_eq!(tracker.snapshot().status(), SceneStatus::Syncing);

        tracker.on_join("usr_self");
        tracker.on_local_initialized();
        tracker.settle_if_quiet();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn empty_roster_never_becomes_ready() {
        let mut tracker = ScenePresenceTracker::new();
        tracker.on_transition();
        tracker.on_local_initialized();
        tracker.settle_if_quiet();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Syncing);
        assert_eq!(snapshot.participant_count(), None);
    }

    #[test]
    fn missing_local_evidence_never_becomes_ready() {
        let mut tracker = ScenePresenceTracker::new();
        tracker.on_transition();
        tracker.on_join("usr_a");
        tracker.on_join("usr_b");
        tracker.settle_if_quiet();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Syncing);
        assert_eq!(snapshot.participant_count(), None);
    }

    #[test]
    fn left_room_clears_immediately_and_suppresses_residual_leaves() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();

        tracker.on_left_room();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Unavailable);
        assert_eq!(snapshot.participant_count(), None);

        tracker.on_leave("usr_self");
        tracker.on_leave("usr_b");
        assert_eq!(tracker.snapshot().status(), SceneStatus::Unavailable);

        tracker.on_idless_presence();
        assert_eq!(tracker.snapshot().status(), SceneStatus::Unavailable);
    }

    #[test]
    fn join_after_left_room_starts_new_syncing_roster() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();
        tracker.on_left_room();

        tracker.on_join("usr_self");
        tracker.on_local_initialized();
        tracker.settle_if_quiet();

        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn idless_presence_degrades_syncing_roster() {
        let mut tracker = ScenePresenceTracker::new();
        tracker.on_transition();
        tracker.on_join("usr_self");

        tracker.on_idless_presence();

        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);
        assert_eq!(tracker.snapshot().participant_count(), None);
    }

    #[test]
    fn file_failure_withholds_count_without_clearing_to_zero() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();

        tracker.on_file_failure();

        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);
        assert_eq!(tracker.snapshot().participant_count(), None);
    }

    #[test]
    fn removing_last_member_degrades_instead_of_zero() {
        let mut tracker = ScenePresenceTracker::new();
        tracker.on_transition();
        tracker.on_join("usr_self");
        tracker.on_local_initialized();
        tracker.settle_if_quiet();
        assert_eq!(tracker.snapshot().participant_count(), Some(1));

        tracker.on_leave("usr_self");

        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);
        assert_eq!(tracker.snapshot().participant_count(), None);
    }

    #[test]
    fn event_dispatch_routes_typed_events() {
        let mut tracker = ScenePresenceTracker::new();
        tracker.on_event(&SceneEvent::InstanceTransition);
        tracker.on_event(&SceneEvent::PlayerJoined("usr_self".into()));
        tracker.on_event(&SceneEvent::LocalPlayerInitialized);
        tracker.settle_if_quiet();
        assert_eq!(tracker.snapshot().participant_count(), Some(1));

        tracker.on_event(&SceneEvent::PlayerLeft("usr_ghost".into()));
        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);

        tracker.on_event(&SceneEvent::InstanceTransition);
        tracker.on_event(&SceneEvent::PlayerJoined("usr_self".into()));
        tracker.on_event(&SceneEvent::LocalPlayerInitialized);
        tracker.settle_if_quiet();
        assert_eq!(tracker.snapshot().participant_count(), Some(1));

        tracker.on_event(&SceneEvent::IdlessPresence);
        assert_eq!(tracker.snapshot().status(), SceneStatus::Degraded);

        tracker.on_event(&SceneEvent::LeftRoom);
        assert_eq!(tracker.snapshot().status(), SceneStatus::Unavailable);
    }

    #[test]
    fn mark_unavailable_publishes_unavailable_without_leave_suppression() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();
        assert_eq!(tracker.snapshot().status(), SceneStatus::Ready);

        tracker.mark_unavailable();

        assert_eq!(tracker.snapshot(), SceneSnapshot::UNAVAILABLE);
        assert_eq!(tracker.member_count(), 0);
        assert!(!tracker.local_initialized());
        // No leave suppression: a fresh roster starts syncing on the next
        // join, exactly like after a reset.
        tracker.on_join("usr_self");
        assert_eq!(tracker.status(), SceneStatus::Syncing);
        assert_eq!(tracker.member_count(), 1);
    }

    #[test]
    fn reset_restores_the_initial_syncing_state() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_b"], "usr_self");
        tracker.settle_if_quiet();
        assert_eq!(tracker.snapshot().status(), SceneStatus::Ready);

        tracker.reset();

        assert_eq!(tracker.status(), SceneStatus::Syncing);
        assert_eq!(tracker.member_count(), 0);
        assert!(!tracker.local_initialized());
        assert_eq!(tracker.snapshot(), SceneSnapshot::SYNCING);
    }

    #[test]
    fn debug_output_never_discloses_user_ids() {
        let mut tracker = ScenePresenceTracker::new();
        burst(&mut tracker, &["usr_self", "usr_secret_member"], "usr_self");
        tracker.settle_if_quiet();
        let rendered = format!("{tracker:?}");
        assert!(rendered.contains("member_count: 2"));
        assert!(!rendered.contains("usr_self"));
        assert!(!rendered.contains("usr_secret_member"));
    }

    #[test]
    fn shared_tracker_drives_and_serves_snapshots_across_clones() {
        let tracker = SharedSceneTracker::new();
        let reader = tracker.clone();
        tracker.on_event(&SceneEvent::InstanceTransition);
        tracker.on_event(&SceneEvent::PlayerJoined("usr_self".into()));
        tracker.on_event(&SceneEvent::PlayerJoined("usr_b".into()));
        tracker.on_event(&SceneEvent::LocalPlayerInitialized);
        tracker.settle_if_quiet();

        let snapshot = SceneSnapshotProvider::snapshot(&reader);
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(2));

        // The future tailer side: a leave is visible to later reads.
        tracker.on_event(&SceneEvent::PlayerLeft("usr_b".into()));
        assert_eq!(
            SceneSnapshotProvider::snapshot(&reader).participant_count(),
            Some(1)
        );
        let rendered = format!("{tracker:?}");
        assert!(rendered.contains("participant_count: Some(1)"));
        assert!(!rendered.contains("usr_self"));
    }
}
