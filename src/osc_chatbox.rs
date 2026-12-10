//! Self-only VRChat OSC Chatbox output.
//! Derived from PuriPuly Heart (AGPL-3.0-or-later); see assets/prompts/LICENSE-PuriPuly-Heart.
//!
//! Behavioral port of PuriPuly Heart's `core/osc/chatbox_paginator.py` and the
//! self-Chatbox parts of `core/runtime/output.py`, reduced to the final-only
//! self-translation sink:
//!
//! - pages carry at most [`MAX_PAGE_CHARS`] characters;
//! - consecutive pages of one message wait [`PAGE_INTERVAL`] so each page
//!   remains readable instead of being overwritten immediately; the first page
//!   is sent immediately on publish;
//! - a typing indicator is active while translation is in flight
//!   ([`TYPING_REASON_TRANSLATION`]);
//! - peer output is never Chatbox-eligible: [`ChatboxPaginator::publish`]
//!   denies it before anything is queued or sent.
//!
//! The paginator is synchronous and single-threaded; the composition root owns
//! it and calls [`ChatboxPaginator::process_due`] from its flush loop (PuriPuly
//! used a 100 ms loop). No avatar parameters, mute sync, partial revisions, or
//! system disclosures are implemented here.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rosc::{OscMessage, OscPacket, OscType};

/// Maximum characters on one Chatbox page (VRChat limit), counted as Unicode
/// scalar values like PuriPuly's Python `len`.
pub const MAX_PAGE_CHARS: usize = 144;
/// Default display delay between Chatbox pages. This is product pacing for
/// readability, not a VRChat protocol limit: VRChat 2026.2.1 exempts automatic
/// messages from its 5-manual-messages-per-5-seconds rate limiter. Without
/// display pacing, each new page immediately overwrites the previous one.
/// Official change: https://docs.vrchat.com/docs/vrchat-202621
pub const PAGE_INTERVAL: Duration = Duration::from_secs(3);
/// Default OSC destination of a local VRChat client.
pub const DEFAULT_DESTINATION: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9000));
/// OSC address VRChat listens on for Chatbox text.
pub const CHATBOX_INPUT_ADDRESS: &str = "/chatbox/input";
/// OSC address VRChat listens on for the Chatbox typing indicator.
pub const CHATBOX_TYPING_ADDRESS: &str = "/chatbox/typing";
/// Typing reason raised while a self translation is in flight.
pub const TYPING_REASON_TRANSLATION: &str = "self_translation_pending";
/// Default bound on queued self messages waiting for pagination.
pub const DEFAULT_PENDING_CAPACITY: usize = 8;
/// Default maximum wait of a queued message before it is dropped as stale.
pub const DEFAULT_PENDING_TTL: Duration = Duration::from_secs(12);

/// Speech channel an output publication belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
    /// The user's own microphone. Only this channel is Chatbox-eligible.
    SelfUser,
    /// Other VRChat participants. Never Chatbox-eligible.
    Peer,
}

/// Outcome of handing a publication to the Chatbox sink.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationStatus {
    /// Queued for pagination; the first page was sent immediately when no
    /// other message was paginating.
    Accepted,
    /// Empty after trimming; nothing was queued or sent.
    RejectedEmpty,
    /// Peer output is never sent to the Chatbox (product constraint).
    DeniedPeer,
}

/// Terminal or notable paginator transitions. Events carry metadata only,
/// never dictated text, so observers may forward them to diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChatboxEvent {
    /// First page of a message was handed to the OS socket successfully.
    FirstPageSent {
        publication_id: u64,
        page_count: usize,
    },
    /// All pages of a message were sent (or attempted) and the message left
    /// the paginator.
    Completed { publication_id: u64 },
    /// A queued message was evicted because the pending queue was full.
    EvictedOverload { publication_id: u64 },
    /// A queued message waited longer than the pending TTL and was dropped.
    Expired { publication_id: u64 },
    /// A queued or paginating message was discarded by
    /// [`ChatboxPaginator::drop_pending`].
    Dropped { publication_id: u64 },
    /// A Chatbox page send failed at the OS socket. Pagination continues;
    /// UDP delivery is unacknowledged by design.
    PageSendFailed {
        publication_id: u64,
        page_index: usize,
    },
    /// A typing-indicator send failed at the OS socket. The next state change
    /// retries the update.
    TypingSendFailed,
}

/// Count of pages still held inside the paginator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BacklogSnapshot {
    /// Unsent pages of the message currently paginating.
    pub active_remaining_pages: usize,
    /// Whole messages waiting for the active message to finish.
    pub pending_messages: usize,
}

/// Tunables of one [`ChatboxPaginator`]; defaults match PuriPuly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaginatorConfig {
    pub max_chars: usize,
    pub page_interval: Duration,
    pub pending_capacity: usize,
    pub pending_ttl: Duration,
}

impl Default for PaginatorConfig {
    fn default() -> Self {
        Self {
            max_chars: MAX_PAGE_CHARS,
            page_interval: PAGE_INTERVAL,
            pending_capacity: DEFAULT_PENDING_CAPACITY,
            pending_ttl: DEFAULT_PENDING_TTL,
        }
    }
}

/// Rejected [`PaginatorConfig`] values, mirroring PuriPuly's constructor
/// validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaginatorConfigError {
    ZeroMaxChars,
    ZeroPageInterval,
    ZeroPendingCapacity,
    ZeroPendingTtl,
}

impl fmt::Display for PaginatorConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::ZeroMaxChars => "max_chars must be > 0",
            Self::ZeroPageInterval => "page_interval must be > 0",
            Self::ZeroPendingCapacity => "pending_capacity must be > 0",
            Self::ZeroPendingTtl => "pending_ttl must be > 0",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for PaginatorConfigError {}

/// A typing reason must be non-empty after trimming.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmptyTypingReason;

impl fmt::Display for EmptyTypingReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("typing reason must be non-empty")
    }
}

impl std::error::Error for EmptyTypingReason {}

/// Narrow output port the paginator sends through. Implemented by
/// [`UdpOscSender`] in production and by fakes in core tests.
pub trait OscSender {
    /// Show `text` in the VRChat Chatbox immediately.
    fn send_chatbox(&self, text: &str) -> io::Result<()>;
    /// Set the VRChat Chatbox typing indicator.
    fn send_typing(&self, typing: bool) -> io::Result<()>;
}

/// Shared ownership lets the paginator and a synchronous translation-activity
/// callback drive the same underlying OSC socket.
impl<T: OscSender + ?Sized> OscSender for Arc<T> {
    fn send_chatbox(&self, text: &str) -> io::Result<()> {
        (**self).send_chatbox(text)
    }

    fn send_typing(&self, typing: bool) -> io::Result<()> {
        (**self).send_typing(typing)
    }
}

/// Clock port so pagination timing is deterministic in tests.
pub trait ChatboxClock {
    fn now(&self) -> Instant;
}

/// Monotonic system clock used in production.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl ChatboxClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// UDP/OSC adapter encoding Chatbox packets with the `rosc` crate.
///
/// Packets match PuriPuly's `VrchatOscUdpSender`: `/chatbox/input` carries
/// `(text, send=true, clear=false)` and `/chatbox/typing` carries one boolean.
pub struct UdpOscSender {
    socket: UdpSocket,
    destination: SocketAddr,
}

impl UdpOscSender {
    /// Bind an ephemeral local UDP socket aimed at `destination`. The bind
    /// family matches the destination: IPv6 destinations need an IPv6 socket.
    pub fn new(destination: SocketAddr) -> io::Result<Self> {
        let bind_address = match destination {
            SocketAddr::V4(_) => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
        };
        let socket = UdpSocket::bind(bind_address)?;
        Ok(Self {
            socket,
            destination,
        })
    }

    /// Sender aimed at the default local VRChat client (127.0.0.1:9000).
    pub fn vrchat_default() -> io::Result<Self> {
        Self::new(DEFAULT_DESTINATION)
    }

    pub fn destination(&self) -> SocketAddr {
        self.destination
    }

    pub fn set_destination(&mut self, destination: SocketAddr) {
        self.destination = destination;
    }

    fn send(&self, address: &str, args: Vec<OscType>) -> io::Result<()> {
        let packet = OscPacket::Message(OscMessage {
            addr: address.to_string(),
            args,
        });
        let bytes = rosc::encoder::encode(&packet)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        self.socket.send_to(&bytes, self.destination)?;
        Ok(())
    }
}

impl OscSender for UdpOscSender {
    fn send_chatbox(&self, text: &str) -> io::Result<()> {
        self.send(
            CHATBOX_INPUT_ADDRESS,
            vec![
                OscType::String(text.to_string()),
                OscType::Bool(true),
                OscType::Bool(false),
            ],
        )
    }

    fn send_typing(&self, typing: bool) -> io::Result<()> {
        self.send(CHATBOX_TYPING_ADDRESS, vec![OscType::Bool(typing)])
    }
}

/// Split `text` into pages of at most `max_chars` characters, using
/// PuriPuly's `textwrap.wrap(break_long_words=True, break_on_hyphens=False)`
/// wrapping: whitespace separates words and collapses into single spaces,
/// words longer than a page are hard-broken, and a page break never falls
/// inside a multi-byte character. Unlike PuriPuly, which returned text that
/// fit on one page unchanged, normalization applies to every nonempty input
/// so short messages never carry raw newlines or runs of spaces either.
/// Returns no pages for empty or all-whitespace input; `max_chars` of 0
/// yields no pages.
pub fn paginate(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let mut pages = Vec::new();
    let mut current = String::new();
    let mut current_len = 0_usize;
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if word_len > max_chars {
            if !current.is_empty() {
                pages.push(std::mem::take(&mut current));
                current_len = 0;
            }
            for character in word.chars() {
                if current_len == max_chars {
                    pages.push(std::mem::take(&mut current));
                    current_len = 0;
                }
                current.push(character);
                current_len += 1;
            }
        } else if current.is_empty() {
            current.push_str(word);
            current_len = word_len;
        } else if current_len + 1 + word_len <= max_chars {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
        } else {
            pages.push(std::mem::take(&mut current));
            current.push_str(word);
            current_len = word_len;
        }
    }
    if !current.is_empty() {
        pages.push(current);
    }
    pages
}

struct ActivePublication {
    id: u64,
    pages: VecDeque<String>,
    page_index: usize,
    next_page_at: Instant,
}

struct PendingPublication {
    id: u64,
    text: String,
    enqueued_at: Instant,
}

/// Self-only Chatbox paginator. Routing is decided by the caller; this sink
/// still denies peer publications itself as a hard product constraint.
pub struct ChatboxPaginator<S: OscSender, C: ChatboxClock> {
    sender: S,
    clock: C,
    config: PaginatorConfig,
    active: Option<ActivePublication>,
    pending: VecDeque<PendingPublication>,
    typing_reasons: BTreeSet<String>,
    typing_sent: bool,
    observer: Option<Box<dyn FnMut(ChatboxEvent) + Send>>,
}

impl<S: OscSender, C: ChatboxClock> ChatboxPaginator<S, C> {
    pub fn new(sender: S, clock: C) -> Self {
        Self {
            sender,
            clock,
            config: PaginatorConfig::default(),
            active: None,
            pending: VecDeque::new(),
            typing_reasons: BTreeSet::new(),
            typing_sent: false,
            observer: None,
        }
    }

    pub fn with_config(
        sender: S,
        clock: C,
        config: PaginatorConfig,
    ) -> Result<Self, PaginatorConfigError> {
        if config.max_chars == 0 {
            return Err(PaginatorConfigError::ZeroMaxChars);
        }
        if config.page_interval.is_zero() {
            return Err(PaginatorConfigError::ZeroPageInterval);
        }
        if config.pending_capacity == 0 {
            return Err(PaginatorConfigError::ZeroPendingCapacity);
        }
        if config.pending_ttl.is_zero() {
            return Err(PaginatorConfigError::ZeroPendingTtl);
        }
        Ok(Self {
            sender,
            clock,
            config,
            active: None,
            pending: VecDeque::new(),
            typing_reasons: BTreeSet::new(),
            typing_sent: false,
            observer: None,
        })
    }

    /// Subscribe to paginator transitions; one observer at a time.
    pub fn set_observer(&mut self, observer: impl FnMut(ChatboxEvent) + Send + 'static) {
        self.observer = Some(Box::new(observer));
    }

    /// Hand a finished self translation (or any self text) to the Chatbox.
    /// Peer publications are denied without touching the queue, the socket,
    /// or the typing state.
    pub fn publish(
        &mut self,
        channel: Channel,
        publication_id: u64,
        text: &str,
    ) -> PublicationStatus {
        if channel == Channel::Peer {
            return PublicationStatus::DeniedPeer;
        }
        let text = text.trim();
        if text.is_empty() {
            // No page is sent, but a finished or failed translation must
            // never leave the typing indicator stuck on.
            let _ = self.set_typing_reason(TYPING_REASON_TRANSLATION, false);
            return PublicationStatus::RejectedEmpty;
        }
        let now = self.clock.now();
        if self.active.is_some() {
            while self.pending.len() >= self.config.pending_capacity {
                if let Some(evicted) = self.pending.pop_front() {
                    self.emit(ChatboxEvent::EvictedOverload {
                        publication_id: evicted.id,
                    });
                }
            }
            self.pending.push_back(PendingPublication {
                id: publication_id,
                text: text.to_string(),
                enqueued_at: now,
            });
        } else {
            self.start(publication_id, text, now);
        }
        // A delivered translation ends the in-flight typing reason, like
        // PuriPuly clearing the typing flag right after enqueue.
        let _ = self.set_typing_reason(TYPING_REASON_TRANSLATION, false);
        PublicationStatus::Accepted
    }

    /// Drive pagination. Called from the composition root's flush loop.
    pub fn process_due(&mut self) {
        let now = self.clock.now();
        let due = match self.active.as_ref() {
            None => {
                self.drain_pending(now);
                return;
            }
            Some(active) => now >= active.next_page_at,
        };
        if !due {
            return;
        }
        let Some(mut active) = self.active.take() else {
            return;
        };
        if let Some(page) = active.pages.pop_front() {
            active.page_index += 1;
            if self.sender.send_chatbox(&page).is_err() {
                self.emit(ChatboxEvent::PageSendFailed {
                    publication_id: active.id,
                    page_index: active.page_index,
                });
            }
        }
        if active.pages.is_empty() {
            self.emit(ChatboxEvent::Completed {
                publication_id: active.id,
            });
            self.drain_pending(now);
        } else {
            active.next_page_at = now + self.config.page_interval;
            self.active = Some(active);
        }
    }

    /// Raise or clear one typing reason. Typing is on while at least one
    /// reason is active; redundant OSC updates are suppressed.
    pub fn set_typing_reason(
        &mut self,
        reason: &str,
        active: bool,
    ) -> Result<(), EmptyTypingReason> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(EmptyTypingReason);
        }
        let was = self.typing_active();
        if active {
            self.typing_reasons.insert(reason.to_string());
        } else {
            self.typing_reasons.remove(reason);
        }
        self.apply_typing(was);
        Ok(())
    }

    /// Clear every typing reason; used on output shutdown.
    pub fn clear_typing_reasons(&mut self) {
        if self.typing_reasons.is_empty() && !self.typing_sent {
            return;
        }
        let was = self.typing_active();
        self.typing_reasons.clear();
        self.apply_typing(was);
    }

    /// Whether the typing indicator is currently requested.
    pub fn is_typing(&self) -> bool {
        self.typing_active()
    }

    /// Drop the active message and all queued messages (output shutdown).
    /// Returns how many messages were discarded.
    pub fn drop_pending(&mut self) -> usize {
        let mut dropped = 0;
        if let Some(active) = self.active.take() {
            dropped += 1;
            self.emit(ChatboxEvent::Dropped {
                publication_id: active.id,
            });
        }
        while let Some(pending) = self.pending.pop_front() {
            dropped += 1;
            self.emit(ChatboxEvent::Dropped {
                publication_id: pending.id,
            });
        }
        dropped
    }

    pub fn backlog(&self) -> BacklogSnapshot {
        BacklogSnapshot {
            active_remaining_pages: self.active.as_ref().map_or(0, |active| active.pages.len()),
            pending_messages: self.pending.len(),
        }
    }

    fn start(&mut self, id: u64, text: &str, now: Instant) {
        let mut pages: VecDeque<String> = paginate(text, self.config.max_chars).into();
        let page_count = pages.len();
        let Some(head) = pages.pop_front() else {
            return;
        };
        match self.sender.send_chatbox(&head) {
            Ok(()) => self.emit(ChatboxEvent::FirstPageSent {
                publication_id: id,
                page_count,
            }),
            Err(_) => self.emit(ChatboxEvent::PageSendFailed {
                publication_id: id,
                page_index: 0,
            }),
        }
        if pages.is_empty() {
            self.emit(ChatboxEvent::Completed { publication_id: id });
            return;
        }
        self.active = Some(ActivePublication {
            id,
            pages,
            page_index: 0,
            next_page_at: now + self.config.page_interval,
        });
    }

    fn drain_pending(&mut self, now: Instant) {
        while self.active.is_none() {
            let Some(next) = self.pending.pop_front() else {
                break;
            };
            let age = now
                .checked_duration_since(next.enqueued_at)
                .unwrap_or(Duration::ZERO);
            if age > self.config.pending_ttl {
                self.emit(ChatboxEvent::Expired {
                    publication_id: next.id,
                });
                continue;
            }
            self.start(next.id, &next.text, now);
        }
    }

    fn typing_active(&self) -> bool {
        !self.typing_reasons.is_empty()
    }

    fn apply_typing(&mut self, was: bool) {
        let is = self.typing_active();
        if is == was && is == self.typing_sent {
            return;
        }
        match self.sender.send_typing(is) {
            Ok(()) => self.typing_sent = is,
            Err(_) => self.emit(ChatboxEvent::TypingSendFailed),
        }
    }

    fn emit(&mut self, event: ChatboxEvent) {
        if let Some(observer) = self.observer.as_mut() {
            observer(event);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        Chatbox(String),
        Typing(bool),
    }

    #[derive(Clone, Default)]
    struct RecordingSender {
        sent: Rc<RefCell<Vec<Sent>>>,
        fail: Rc<Cell<bool>>,
    }

    impl RecordingSender {
        fn chatbox_pages(&self) -> Vec<String> {
            self.sent
                .borrow()
                .iter()
                .filter_map(|sent| match sent {
                    Sent::Chatbox(text) => Some(text.clone()),
                    Sent::Typing(_) => None,
                })
                .collect()
        }
    }

    impl OscSender for RecordingSender {
        fn send_chatbox(&self, text: &str) -> io::Result<()> {
            if self.fail.get() {
                return Err(io::Error::other("simulated send failure"));
            }
            self.sent.borrow_mut().push(Sent::Chatbox(text.to_string()));
            Ok(())
        }

        fn send_typing(&self, typing: bool) -> io::Result<()> {
            if self.fail.get() {
                return Err(io::Error::other("simulated send failure"));
            }
            self.sent.borrow_mut().push(Sent::Typing(typing));
            Ok(())
        }
    }

    #[derive(Clone)]
    struct ManualClock {
        base: Instant,
        elapsed: Rc<Cell<Duration>>,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed: Rc::new(Cell::new(Duration::ZERO)),
            }
        }

        fn advance(&self, by: Duration) {
            self.elapsed.set(self.elapsed.get() + by);
        }
    }

    impl ChatboxClock for ManualClock {
        fn now(&self) -> Instant {
            self.base + self.elapsed.get()
        }
    }

    type TestPaginator = ChatboxPaginator<RecordingSender, ManualClock>;

    fn paginator() -> (TestPaginator, RecordingSender, ManualClock) {
        let sender = RecordingSender::default();
        let clock = ManualClock::new();
        let paginator = ChatboxPaginator::new(sender.clone(), clock.clone());
        (paginator, sender, clock)
    }

    fn observe(paginator: &mut TestPaginator) -> Arc<Mutex<Vec<ChatboxEvent>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        paginator.set_observer(move |event| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
        });
        events
    }

    fn observed(
        events: &Arc<Mutex<Vec<ChatboxEvent>>>,
    ) -> std::sync::MutexGuard<'_, Vec<ChatboxEvent>> {
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn ascii_word(len: usize) -> String {
        "x".repeat(len)
    }

    #[test]
    fn short_self_message_sends_one_page_immediately() {
        let (mut paginator, sender, _clock) = paginator();
        let events = observe(&mut paginator);
        let status = paginator.publish(Channel::SelfUser, 1, "Hello VRChat");
        assert_eq!(status, PublicationStatus::Accepted);
        assert_eq!(
            sender.sent.borrow().as_slice(),
            &[Sent::Chatbox("Hello VRChat".to_string())]
        );
        assert_eq!(
            observed(&events).as_slice(),
            &[
                ChatboxEvent::FirstPageSent {
                    publication_id: 1,
                    page_count: 1
                },
                ChatboxEvent::Completed { publication_id: 1 },
            ]
        );
        assert_eq!(
            paginator.backlog(),
            BacklogSnapshot {
                active_remaining_pages: 0,
                pending_messages: 0
            }
        );
    }

    #[test]
    fn empty_text_is_rejected_without_sending() {
        let (mut paginator, sender, _clock) = paginator();
        assert_eq!(
            paginator.publish(Channel::SelfUser, 1, "   "),
            PublicationStatus::RejectedEmpty
        );
        assert!(sender.sent.borrow().is_empty());
    }

    #[test]
    fn peer_publication_is_denied_and_sends_nothing() {
        let (mut paginator, sender, _clock) = paginator();
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        let long = ascii_word(500);
        assert_eq!(
            paginator.publish(Channel::Peer, 9, &long),
            PublicationStatus::DeniedPeer
        );
        paginator.process_due();
        // Only the earlier typing update may have been sent; no Chatbox page,
        // no typing change, and nothing queued.
        assert_eq!(sender.sent.borrow().as_slice(), &[Sent::Typing(true)]);
        assert_eq!(
            paginator.backlog(),
            BacklogSnapshot {
                active_remaining_pages: 0,
                pending_messages: 0
            }
        );
        assert!(paginator.is_typing());
    }

    #[test]
    fn long_message_pages_wait_three_seconds_each() {
        let (mut paginator, sender, clock) = paginator();
        let events = observe(&mut paginator);
        let text = ascii_word(MAX_PAGE_CHARS * 2 + 50);
        paginator.publish(Channel::SelfUser, 5, &text);

        let expected_pages = vec![
            ascii_word(MAX_PAGE_CHARS),
            ascii_word(MAX_PAGE_CHARS),
            ascii_word(50),
        ];
        assert_eq!(sender.chatbox_pages(), &expected_pages[..1]);
        assert_eq!(paginator.backlog().active_remaining_pages, 2);

        // Just before the interval nothing more is sent.
        clock.advance(PAGE_INTERVAL - Duration::from_millis(1));
        paginator.process_due();
        assert_eq!(sender.chatbox_pages().len(), 1);

        clock.advance(Duration::from_millis(1));
        paginator.process_due();
        assert_eq!(sender.chatbox_pages(), &expected_pages[..2]);

        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        assert_eq!(sender.chatbox_pages(), expected_pages);
        assert_eq!(paginator.backlog().active_remaining_pages, 0);

        // Extra ticks send nothing more.
        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        assert_eq!(sender.chatbox_pages().len(), 3);
        assert_eq!(
            observed(&events).last(),
            Some(&ChatboxEvent::Completed { publication_id: 5 })
        );
    }

    #[test]
    fn queued_message_starts_after_active_message_finishes() {
        let (mut paginator, sender, clock) = paginator();
        paginator.publish(Channel::SelfUser, 1, &ascii_word(MAX_PAGE_CHARS + 10));
        paginator.publish(Channel::SelfUser, 2, "second message");
        assert_eq!(paginator.backlog().pending_messages, 1);

        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        let pages = sender.chatbox_pages();
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[2], "second message");
        assert_eq!(paginator.backlog().pending_messages, 0);
    }

    #[test]
    fn pages_never_split_multibyte_characters() {
        // 200 CJK characters, no whitespace: hard-break path.
        let text: String = "漢".repeat(200);
        let pages = paginate(&text, MAX_PAGE_CHARS);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].chars().count(), MAX_PAGE_CHARS);
        assert_eq!(pages[1].chars().count(), 56);
        assert_eq!(pages.concat(), text);
        // 144 CJK characters are 432 UTF-8 bytes: a byte-based splitter would
        // have cut a codepoint; every page must remain valid owned UTF-8.
        assert_eq!(pages[0].len(), MAX_PAGE_CHARS * 3);

        // Mixed emoji and words: every page stays within the character budget
        // and all non-whitespace characters survive.
        let mixed = format!("{} {}", "😀".repeat(100), "word ".repeat(60));
        let pages = paginate(&mixed, MAX_PAGE_CHARS);
        assert!(pages.len() > 1);
        for page in &pages {
            assert!(page.chars().count() <= MAX_PAGE_CHARS, "page too long");
        }
        let stripped: String = pages
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let original: String = mixed.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(stripped, original);
    }

    #[test]
    fn paginate_normalizes_whitespace_on_every_input() {
        // Even text that fits on one page is normalized: no raw newlines,
        // tabs, or runs of spaces reach the Chatbox.
        assert_eq!(
            paginate("one\n\n two\tthree   four", MAX_PAGE_CHARS),
            vec!["one two three four".to_string()]
        );
        // Overflowing text is wrapped with the same normalization.
        let long = format!("one\n\n two {}", ascii_word(MAX_PAGE_CHARS));
        let pages = paginate(&long, MAX_PAGE_CHARS);
        assert!(pages.len() > 1);
        for page in &pages {
            assert!(!page.contains('\n'));
            assert!(!page.contains("  "));
        }
        assert!(paginate("   ", MAX_PAGE_CHARS).is_empty());
        assert_eq!(paginate("exact", 5), vec!["exact".to_string()]);
        assert!(paginate("anything", 0).is_empty());
    }

    #[test]
    fn empty_self_publication_clears_typing_reason() {
        let (mut paginator, sender, _clock) = paginator();
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        assert_eq!(
            paginator.publish(Channel::SelfUser, 3, "   "),
            PublicationStatus::RejectedEmpty
        );
        // No page was sent, but the finished translation turned typing off.
        assert!(!paginator.is_typing());
        assert_eq!(
            sender.sent.borrow().as_slice(),
            &[Sent::Typing(true), Sent::Typing(false)]
        );
    }

    #[test]
    fn pending_queue_evicts_oldest_when_full() {
        let config = PaginatorConfig {
            pending_capacity: 2,
            ..PaginatorConfig::default()
        };
        let sender = RecordingSender::default();
        let clock = ManualClock::new();
        let mut paginator = ChatboxPaginator::with_config(sender.clone(), clock.clone(), config)
            .expect("valid config");
        let events = observe(&mut paginator);

        paginator.publish(Channel::SelfUser, 1, &ascii_word(MAX_PAGE_CHARS + 1));
        paginator.publish(Channel::SelfUser, 2, "second");
        paginator.publish(Channel::SelfUser, 3, "third");
        paginator.publish(Channel::SelfUser, 4, "fourth");

        assert_eq!(paginator.backlog().pending_messages, 2);
        assert_eq!(
            observed(&events).as_slice(),
            &[
                ChatboxEvent::FirstPageSent {
                    publication_id: 1,
                    page_count: 2
                },
                ChatboxEvent::EvictedOverload { publication_id: 2 },
            ]
        );

        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        let pages = sender.chatbox_pages();
        assert!(pages.contains(&"third".to_string()));
        assert!(pages.contains(&"fourth".to_string()));
        assert!(!pages.contains(&"second".to_string()));
    }

    #[test]
    fn pending_message_older_than_ttl_is_expired() {
        let config = PaginatorConfig {
            pending_ttl: Duration::from_secs(8),
            ..PaginatorConfig::default()
        };
        let sender = RecordingSender::default();
        let clock = ManualClock::new();
        let mut paginator = ChatboxPaginator::with_config(sender.clone(), clock.clone(), config)
            .expect("valid config");
        let events = observe(&mut paginator);

        // Active message: 3 pages, sent at t=0, t=7 (late tick), t=10.
        paginator.publish(Channel::SelfUser, 1, &ascii_word(MAX_PAGE_CHARS * 2 + 1));
        paginator.publish(Channel::SelfUser, 2, "stale message");
        clock.advance(Duration::from_secs(4));
        paginator.publish(Channel::SelfUser, 3, "fresh message");

        clock.advance(PAGE_INTERVAL); // t = 7s
        paginator.process_due();
        assert_eq!(sender.chatbox_pages().len(), 2);

        // t = 10s: active done; the t=0 message (age 10s > 8s TTL) expires
        // while the t=4s message (age 6s) still starts.
        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        paginator.process_due();
        let pages = sender.chatbox_pages();
        assert!(!pages.contains(&"stale message".to_string()));
        assert!(pages.contains(&"fresh message".to_string()));
        assert!(
            events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&ChatboxEvent::Expired { publication_id: 2 })
        );
    }

    #[test]
    fn typing_indicator_tracks_translation_in_flight() {
        let (mut paginator, sender, _clock) = paginator();
        assert!(!paginator.is_typing());

        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        assert!(paginator.is_typing());
        assert_eq!(sender.sent.borrow().as_slice(), &[Sent::Typing(true)]);

        // Re-raising the same reason sends no duplicate OSC update.
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        assert_eq!(sender.sent.borrow().len(), 1);

        // A second overlapping reason keeps the indicator on.
        paginator
            .set_typing_reason("self_asr_running", true)
            .unwrap();
        paginator
            .set_typing_reason("self_asr_running", false)
            .unwrap();
        assert!(paginator.is_typing());
        assert_eq!(sender.sent.borrow().len(), 1);

        // Publishing the finished translation sends the page first, then the
        // typing-off update, matching PuriPuly's adapter order.
        paginator.publish(Channel::SelfUser, 1, "translated text");
        assert!(!paginator.is_typing());
        assert_eq!(
            sender.sent.borrow().as_slice(),
            &[
                Sent::Typing(true),
                Sent::Chatbox("translated text".to_string()),
                Sent::Typing(false),
            ]
        );

        // Empty reasons are rejected like in PuriPuly.
        assert_eq!(
            paginator.set_typing_reason("  ", true),
            Err(EmptyTypingReason)
        );
    }

    #[test]
    fn clear_typing_reasons_turns_indicator_off_once() {
        let (mut paginator, sender, _clock) = paginator();
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        paginator.clear_typing_reasons();
        paginator.clear_typing_reasons();
        assert_eq!(
            sender.sent.borrow().as_slice(),
            &[Sent::Typing(true), Sent::Typing(false)]
        );
    }

    #[test]
    fn failed_first_page_reports_event_and_pagination_continues() {
        let (mut paginator, sender, clock) = paginator();
        let events = observe(&mut paginator);
        sender.fail.set(true);
        paginator.publish(Channel::SelfUser, 7, &ascii_word(MAX_PAGE_CHARS + 5));
        assert_eq!(
            observed(&events).as_slice(),
            &[ChatboxEvent::PageSendFailed {
                publication_id: 7,
                page_index: 0
            }]
        );

        sender.fail.set(false);
        clock.advance(PAGE_INTERVAL);
        paginator.process_due();
        assert_eq!(sender.chatbox_pages(), vec![ascii_word(5)]);
        assert!(observed(&events).contains(&ChatboxEvent::Completed { publication_id: 7 }));
    }

    #[test]
    fn failed_typing_send_is_retried_on_next_change() {
        let (mut paginator, sender, _clock) = paginator();
        let events = observe(&mut paginator);
        sender.fail.set(true);
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        assert_eq!(
            observed(&events).as_slice(),
            &[ChatboxEvent::TypingSendFailed]
        );

        sender.fail.set(false);
        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, false)
            .unwrap();
        assert_eq!(sender.sent.borrow().as_slice(), &[Sent::Typing(false)]);
    }

    #[test]
    fn drop_pending_discards_active_and_queued_messages() {
        let (mut paginator, sender, clock) = paginator();
        let events = observe(&mut paginator);
        paginator.publish(Channel::SelfUser, 1, &ascii_word(MAX_PAGE_CHARS + 1));
        paginator.publish(Channel::SelfUser, 2, "queued one");
        paginator.publish(Channel::SelfUser, 3, "queued two");

        assert_eq!(paginator.drop_pending(), 3);
        assert_eq!(
            paginator.backlog(),
            BacklogSnapshot {
                active_remaining_pages: 0,
                pending_messages: 0
            }
        );
        clock.advance(PAGE_INTERVAL * 10);
        paginator.process_due();
        assert_eq!(sender.chatbox_pages().len(), 1); // only the first page
        let dropped: Vec<u64> = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|event| match event {
                ChatboxEvent::Dropped { publication_id } => Some(*publication_id),
                _ => None,
            })
            .collect();
        assert_eq!(dropped, vec![1, 2, 3]);
    }

    #[test]
    fn invalid_config_is_rejected() {
        let sender = RecordingSender::default();
        let clock = ManualClock::new();
        let invalid = PaginatorConfig {
            max_chars: 0,
            ..PaginatorConfig::default()
        };
        assert!(matches!(
            ChatboxPaginator::with_config(sender, clock, invalid),
            Err(PaginatorConfigError::ZeroMaxChars)
        ));
    }

    fn loopback_receiver() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .expect("bind loopback receiver");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        let address = socket.local_addr().expect("receiver address");
        (socket, address)
    }

    fn receive_message(socket: &UdpSocket) -> OscMessage {
        let mut buffer = [0_u8; 4096];
        let (size, _) = socket.recv_from(&mut buffer).expect("receive OSC packet");
        let (_, packet) = rosc::decoder::decode_udp(&buffer[..size]).expect("decode OSC packet");
        match packet {
            OscPacket::Message(message) => message,
            OscPacket::Bundle(_) => panic!("expected an OSC message, got a bundle"),
        }
    }

    #[test]
    fn udp_loopback_delivers_vrchat_chatbox_and_typing_packets() {
        let (receiver, address) = loopback_receiver();
        let sender = UdpOscSender::new(address).expect("create UDP sender");
        let mut paginator = ChatboxPaginator::new(sender, SystemClock);

        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        let typing = receive_message(&receiver);
        assert_eq!(typing.addr, CHATBOX_TYPING_ADDRESS);
        assert_eq!(typing.args, vec![OscType::Bool(true)]);

        let status = paginator.publish(Channel::SelfUser, 42, "こんにちは VRChat");
        assert_eq!(status, PublicationStatus::Accepted);

        let page = receive_message(&receiver);
        assert_eq!(page.addr, CHATBOX_INPUT_ADDRESS);
        assert_eq!(
            page.args,
            vec![
                OscType::String("こんにちは VRChat".to_string()),
                OscType::Bool(true),
                OscType::Bool(false),
            ]
        );

        let typing_off = receive_message(&receiver);
        assert_eq!(typing_off.addr, CHATBOX_TYPING_ADDRESS);
        assert_eq!(typing_off.args, vec![OscType::Bool(false)]);

        // Peer text never reaches the socket.
        assert_eq!(
            paginator.publish(Channel::Peer, 43, "peer must never appear"),
            PublicationStatus::DeniedPeer
        );
        receiver
            .set_read_timeout(Some(Duration::from_millis(150)))
            .expect("shorten read timeout");
        let mut buffer = [0_u8; 64];
        assert!(receiver.recv_from(&mut buffer).is_err());
    }

    #[test]
    fn udp_ipv6_loopback_delivers_chatbox_and_typing_packets() {
        // Skip gracefully on hosts without an IPv6 loopback interface.
        let receiver = match UdpSocket::bind(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            0,
            0,
            0,
        ))) {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("IPv6 loopback unavailable ({error}); skipping");
                return;
            }
        };
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        let address = receiver.local_addr().expect("receiver address");
        let sender = UdpOscSender::new(address).expect("create IPv6 UDP sender");
        let mut paginator = ChatboxPaginator::new(sender, SystemClock);

        paginator
            .set_typing_reason(TYPING_REASON_TRANSLATION, true)
            .unwrap();
        let typing = receive_message(&receiver);
        assert_eq!(typing.addr, CHATBOX_TYPING_ADDRESS);
        assert_eq!(typing.args, vec![OscType::Bool(true)]);

        let status = paginator.publish(Channel::SelfUser, 11, "IPv6 Chatbox page");
        assert_eq!(status, PublicationStatus::Accepted);
        let page = receive_message(&receiver);
        assert_eq!(page.addr, CHATBOX_INPUT_ADDRESS);
        assert_eq!(
            page.args,
            vec![
                OscType::String("IPv6 Chatbox page".to_string()),
                OscType::Bool(true),
                OscType::Bool(false),
            ]
        );
    }

    #[test]
    fn udp_loopback_second_page_waits_for_page_interval() {
        let (receiver, address) = loopback_receiver();
        let sender = UdpOscSender::new(address).expect("create UDP sender");
        let config = PaginatorConfig {
            page_interval: Duration::from_millis(120),
            ..PaginatorConfig::default()
        };
        let mut paginator =
            ChatboxPaginator::with_config(sender, SystemClock, config).expect("valid config");

        let text = ascii_word(MAX_PAGE_CHARS + 30);
        let started = Instant::now();
        paginator.publish(Channel::SelfUser, 1, &text);

        let first = receive_message(&receiver);
        assert_eq!(first.addr, CHATBOX_INPUT_ADDRESS);
        assert_eq!(
            first.args,
            vec![
                OscType::String(ascii_word(MAX_PAGE_CHARS)),
                OscType::Bool(true),
                OscType::Bool(false),
            ]
        );

        loop {
            paginator.process_due();
            if paginator.backlog().active_remaining_pages == 0 {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "second page was never sent"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let second = receive_message(&receiver);
        let elapsed = started.elapsed();
        assert_eq!(
            second.args,
            vec![
                OscType::String(ascii_word(30)),
                OscType::Bool(true),
                OscType::Bool(false),
            ]
        );
        assert!(
            elapsed >= Duration::from_millis(95),
            "second page arrived after {elapsed:?}, before the 120 ms interval"
        );
    }
}
