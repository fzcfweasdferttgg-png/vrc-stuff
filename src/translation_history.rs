//! Bounded in-memory self/peer source-text history for translation prompts.
//!
//! Port of PuriPuly Heart's integrated translation context
//! (`core/orchestrator/context.py` and `channel_runtime.py`), reduced to what
//! the current pipeline needs:
//!
//! - Entries are the original recognized source text, trimmed. Text shorter
//!   than two characters is never stored (PuriPuly's minimum, which subsumes
//!   the blank-text rule). Nothing here is persisted or logged, and the
//!   `Debug` impl never discloses entry text.
//! - One shared store serves both channels, so append order under the mutex
//!   is the deterministic chronological order. PuriPuly merges its two
//!   per-channel histories by timestamp; a single ordered log is the same
//!   sequence without a clock.
//! - Formatting matches PuriPuly: one `- [self] "text"` / `- [peer] "text"`
//!   line per entry, oldest first, fed into the existing `<context>` seam of
//!   [`crate::prompt::build_user_message`].
//! - Retention is bounded two ways: at most `max_entries` entries (default 5,
//!   PuriPuly's `integrated_context_max_entries`) and at most
//!   `max_total_chars` stored characters (a hex-vrc memory bound PuriPuly
//!   does not have). The oldest entries are evicted first; a single entry too
//!   large to ever fit is not stored at all.
//! - The translation stage records at admission, before the provider call, so
//!   a failed translation still leaves its source in history. PuriPuly admits
//!   context the same way, and only for requests that can actually reach a
//!   provider.
//!
//! Deliberate simplifications: entries carry no language pair (each stage's
//! languages are fixed for its lifetime, so a settings change builds a new
//! stage) and there is no time window (the count and character bounds are the
//! whole retention policy).

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::prompt::InputChannel;

/// Default entry bound: PuriPuly Heart's `integrated_context_max_entries`.
pub const DEFAULT_MAX_ENTRIES: usize = 5;

/// Default total-character bound across all stored entries. PuriPuly has no
/// character bound; this is the hex-vrc memory bound.
pub const DEFAULT_MAX_TOTAL_CHARS: usize = 2_000;

/// PuriPuly stores no entry shorter than two characters after trimming.
const MIN_ENTRY_CHARS: usize = 2;

/// Cloneable handle to one shared bounded history. Clones share the same
/// store, so the future composition root can hand one handle to the self and
/// peer translation stages. The lock is held only while appending or
/// formatting entries, never across a provider call.
#[derive(Clone)]
pub struct TranslationHistory {
    state: Arc<Mutex<HistoryState>>,
}

struct HistoryState {
    entries: VecDeque<HistoryEntry>,
    total_chars: usize,
    max_entries: usize,
    max_total_chars: usize,
}

struct HistoryEntry {
    channel: InputChannel,
    text: String,
    chars: usize,
}

impl TranslationHistory {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_ENTRIES, DEFAULT_MAX_TOTAL_CHARS)
    }

    /// Explicit bounds, primarily for deterministic tests and future tuning.
    /// Limits are clamped to at least one so memory stays bounded.
    pub fn with_limits(max_entries: usize, max_total_chars: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(HistoryState {
                entries: VecDeque::new(),
                total_chars: 0,
                max_entries: max_entries.max(1),
                max_total_chars: max_total_chars.max(1),
            })),
        }
    }

    /// Record one recognized source text for `channel`. Blank and
    /// shorter-than-two-character text is never stored (PuriPuly's rule).
    pub fn record(&self, channel: InputChannel, text: &str) {
        let text = text.trim();
        let chars = text.chars().count();
        if chars < MIN_ENTRY_CHARS {
            return;
        }
        let mut state = self.lock();
        if chars > state.max_total_chars {
            // One entry can never fit; storing it would break the bound.
            return;
        }
        while !state.entries.is_empty()
            && (state.entries.len() >= state.max_entries
                || state.total_chars + chars > state.max_total_chars)
        {
            if let Some(evicted) = state.entries.pop_front() {
                state.total_chars -= evicted.chars;
            }
        }
        state.total_chars += chars;
        state.entries.push_back(HistoryEntry {
            channel,
            text: text.to_owned(),
            chars,
        });
    }

    /// Format the stored entries for the `<context>` seam, oldest first: one
    /// `- [self] "text"` / `- [peer] "text"` line per entry (PuriPuly's
    /// labels and order). An empty history yields an empty string, so
    /// `build_user_message` emits no `<context>` block.
    pub fn context(&self) -> String {
        let state = self.lock();
        state
            .entries
            .iter()
            .map(|entry| format!("- [{}] \"{}\"", entry.channel.as_str(), entry.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn lock(&self) -> MutexGuard<'_, HistoryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for TranslationHistory {
    fn default() -> Self {
        Self::new()
    }
}

/// Recognized speech must never leak into diagnostics: only counts are shown.
impl fmt::Debug for TranslationHistory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        formatter
            .debug_struct("TranslationHistory")
            .field("entries", &state.entries.len())
            .field("total_chars", &state.total_chars)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn entries_are_labeled_by_channel_and_ordered_oldest_first() {
        let history = TranslationHistory::new();
        history.record(InputChannel::SelfUser, "first self line");
        history.record(InputChannel::Peer, "first peer line");
        history.record(InputChannel::SelfUser, "second self line");
        assert_eq!(
            history.context(),
            "- [self] \"first self line\"\n- [peer] \"first peer line\"\n- [self] \"second self line\""
        );
    }

    #[test]
    fn blank_and_tiny_text_is_never_stored() {
        let history = TranslationHistory::new();
        history.record(InputChannel::SelfUser, "");
        history.record(InputChannel::SelfUser, "   ");
        history.record(InputChannel::Peer, " \n\t ");
        history.record(InputChannel::Peer, "a");
        assert_eq!(history.context(), "");
        // Two characters after trimming is PuriPuly's minimum storable entry.
        history.record(InputChannel::SelfUser, "  ok  ");
        assert_eq!(history.context(), "- [self] \"ok\"");
    }

    #[test]
    fn the_entry_count_bound_evicts_the_oldest_first() {
        let history = TranslationHistory::with_limits(3, 1_000);
        for index in 1..=5 {
            history.record(InputChannel::SelfUser, &format!("entry {index}"));
        }
        assert_eq!(
            history.context(),
            "- [self] \"entry 3\"\n- [self] \"entry 4\"\n- [self] \"entry 5\""
        );
    }

    #[test]
    fn the_character_bound_evicts_the_oldest_first() {
        let history = TranslationHistory::with_limits(100, 10);
        history.record(InputChannel::SelfUser, "aaaa"); // 4
        history.record(InputChannel::Peer, "bbbb"); // 8
        history.record(InputChannel::SelfUser, "cc"); // exactly 10
        assert_eq!(
            history.context(),
            "- [self] \"aaaa\"\n- [peer] \"bbbb\"\n- [self] \"cc\""
        );
        // Two more characters evict the oldest entry to stay within 10.
        history.record(InputChannel::Peer, "dd");
        assert_eq!(
            history.context(),
            "- [peer] \"bbbb\"\n- [self] \"cc\"\n- [peer] \"dd\""
        );
    }

    #[test]
    fn an_entry_that_can_never_fit_is_skipped() {
        let history = TranslationHistory::with_limits(5, 4);
        history.record(InputChannel::SelfUser, "abcde");
        assert_eq!(history.context(), "");
        history.record(InputChannel::SelfUser, "abcd");
        assert_eq!(history.context(), "- [self] \"abcd\"");
    }

    #[test]
    fn clones_share_one_store() {
        let history = TranslationHistory::new();
        let shared = history.clone();
        history.record(InputChannel::SelfUser, "shared text");
        assert_eq!(shared.context(), "- [self] \"shared text\"");
        shared.record(InputChannel::Peer, "peer reply");
        assert_eq!(
            history.context(),
            "- [self] \"shared text\"\n- [peer] \"peer reply\""
        );
    }

    #[test]
    fn debug_never_discloses_entry_text() {
        let history = TranslationHistory::new();
        history.record(InputChannel::SelfUser, "private speech");
        let rendered = format!("{history:?}");
        assert!(rendered.contains("entries: 1"));
        assert!(!rendered.contains("private speech"));
    }
}
