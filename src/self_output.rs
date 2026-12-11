//! Shared self output owner (OSC Chatbox + optional OpenVR overlay) and the
//! manual self-text handler used by the single capture worker.
//!
//! Both manual self text and recognized self utterances flow through
//! [`SelfOutput`] and [`SelfOutputHandler`] on the existing capture worker
//! thread, including while capture is idle between runs. Peer output is never
//! routed here: [`SelfOutput::from_utterance`] selects source vs translated
//! text with [`UtteranceTranscript::chatbox_text`], so a translation failure
//! (or blank text) never sends untranslated fallback to OSC, while the overlay
//! receives the error-only [`TranslationOutcome::Failed`] presentation.
//!
//! The production adapter ([`ProductionSelfOutput`]) owns one
//! [`UdpOscSender`] + [`ChatboxPaginator`] and an optional [`OverlaySink`].
//! The overlay starts only when enabled (never spawned when disabled) and is
//! supervised by [`OverlaySink`]'s bounded restart; startup/publish/poll
//! failures are sanitized and reported once, never retried in a loop.
//! Shutdown is bounded: any still-pending OSC pages/messages are accounted for
//! and dropped, the typing indicator is cleared, and the overlay is shut down.
//! Raw text and secrets are never logged; custom `Debug` impls show counts only.

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::application::TranscriptEntry;
use crate::osc_chatbox::{
    Channel, ChatboxClock, ChatboxEvent, ChatboxPaginator, OscSender, SystemClock, UdpOscSender,
};
use crate::overlay::{OverlaySink, OverlaySinkConfig, self_final_update};
use crate::overlay_presenter::{SelfFinalUpdate, TranslationOutcome};
use crate::overlay_process::{OverlayChildFactory, RealOverlayChildFactory};
use crate::paths::AppPaths;
use crate::prompt::{InputChannel, PromptSet};
use crate::self_pipeline::{TypingCallback, UtteranceTranscript};
use crate::transcribe::TranscriptionReport;
use crate::translate::{TranslationError, Translator};
use crate::translation_history::TranslationHistory;
use crate::translation_providers::{
    LoadedTranslationProviders, OptionalProviders, build_shared_translation_stage,
    load_optional_translation_providers,
};

/// Manual submissions allocate overlay utterance ids in the upper half of the
/// `u64` range so `self:{utterance_id}` overlay blocks never collide with
/// recognized self utterances (which restart at 1 on every capture run).
pub const MANUAL_UTTERANCE_BASE: u64 = 1 << 62;

/// One validated manual self-text submission read from the published snapshot.
/// The draft itself stays GUI-local; only the submitted text crosses here.
#[derive(Clone)]
pub struct ManualTextRequest {
    pub text: String,
    pub source_language: String,
    /// `Some(target)` when translation is enabled; `None` means no provider,
    /// prompt file, or network is touched and the source text is preserved.
    pub translation_target: Option<String>,
}

impl fmt::Debug for ManualTextRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManualTextRequest")
            .field("chars", &self.text.chars().count())
            .field("source_language", &self.source_language)
            .field("translate", &self.translation_target.is_some())
            .finish()
    }
}

/// One completed self result (manual text or recognized speech) after the
/// application routing policy has been applied. The output owner never
/// re-decides routing: it sends `chatbox_text` when present and publishes
/// `translation` to the overlay, including error-only presentation.
pub struct SelfOutput {
    pub utterance_id: u64,
    pub text: String,
    pub source_language: String,
    pub chatbox_text: Option<String>,
    pub translation: TranslationOutcome,
}

impl SelfOutput {
    /// Map a completed self utterance using the exact `chatbox_text` rule and
    /// the existing overlay mapping (error-only on translation failure).
    pub fn from_utterance(utterance: &UtteranceTranscript, source_language: &str) -> Self {
        let update = self_final_update(utterance, source_language);
        Self {
            utterance_id: utterance.utterance_id,
            text: update.text,
            source_language: update.source_language,
            chatbox_text: utterance.chatbox_text().map(str::to_owned),
            translation: update.translation,
        }
    }

    pub fn overlay_update(&self) -> SelfFinalUpdate {
        SelfFinalUpdate {
            utterance_id: self.utterance_id,
            text: self.text.clone(),
            source_language: self.source_language.clone(),
            translation: self.translation.clone(),
        }
    }
}

impl fmt::Debug for SelfOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelfOutput")
            .field("utterance_id", &self.utterance_id)
            .field("source_language", &self.source_language)
            .field("chatbox_eligible", &self.chatbox_text.is_some())
            .field("translation", &self.translation)
            .finish()
    }
}

/// Narrow output port driven exclusively by the single capture worker. Every
/// returned string is a sanitized diagnostic (never text, URLs, or secrets).
pub trait SelfOutputHandler: Send {
    /// Reconcile the overlay opt-in and current UI locale from the published
    /// snapshot. The locale is stored before every `OverlaySink::start` (and
    /// therefore applies to bounded restarts); an already-running child is
    /// never restarted just to relabel it. When disabled no child is spawned.
    fn configure(&mut self, overlay_enabled: bool, locale: &str) -> Vec<String>;
    /// Optional synchronous self-translation activity callback used to raise
    /// and clear the OSC typing indicator immediately around provider calls.
    fn typing_callback(&self) -> Option<TypingCallback> {
        None
    }
    /// Publish one completed self result to OSC and, when running, overlay.
    fn publish(&mut self, output: &SelfOutput) -> Vec<String>;
    /// Drive OSC pagination and overlay expiry/supervision from the worker
    /// loop (both while idle and while capture is running).
    fn poll(&mut self) -> Vec<String>;
    /// Bounded shutdown: account for and drop remaining OSC pages, force-clear
    /// typing, and shut down the overlay child before its bridge.
    fn shutdown(&mut self) -> Vec<String>;
}

/// Default output port for existing tests and headless runtimes that do not
/// wire OSC or an overlay.
#[derive(Debug, Default)]
pub struct NoopSelfOutput;

impl SelfOutputHandler for NoopSelfOutput {
    fn configure(&mut self, _overlay_enabled: bool, _locale: &str) -> Vec<String> {
        Vec::new()
    }

    fn publish(&mut self, _output: &SelfOutput) -> Vec<String> {
        Vec::new()
    }

    fn poll(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn shutdown(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// Provider/prompt loader for manual translation; no network is touched by
/// loading itself (the HTTP call happens only inside `stage.translate`).
pub type ProviderLoader = Box<dyn FnMut() -> Result<LoadedTranslationProviders, String> + Send>;

/// Turns a validated manual self-text request into the same
/// [`UtteranceTranscript`] / [`TranscriptEntry`] / [`SelfOutput`] triple used
/// by recognized self speech, sharing one [`TranslationHistory`] with the
/// active capture factory.
pub struct ManualTextProcessor {
    history: TranslationHistory,
    load_providers: ProviderLoader,
    typing: Option<TypingCallback>,
    next_utterance_id: u64,
}

impl ManualTextProcessor {
    /// Production manual handler over the portable settings/secrets and
    /// prompt resources under `paths`.
    pub fn portable(paths: AppPaths, history: TranslationHistory) -> Self {
        Self::with_loader(
            Box::new(move || match load_optional_translation_providers(&paths)? {
                OptionalProviders::Ready(loaded) => Ok(*loaded),
                OptionalProviders::NotConfigured => Err(
                    "translation is enabled but no providers are configured under \
                     translation.providers in settings.json"
                        .to_owned(),
                ),
                OptionalProviders::Unusable(problems) => Err(format!(
                    "translation is enabled but no usable translation provider exists: {}",
                    problems.join("; ")
                )),
            }),
            history,
        )
    }

    /// Manual handler with no provider loader (used by `CaptureRuntime::new`
    /// when no composition root is wired). Untranslated manual text still
    /// works without touching providers or the network.
    pub fn offline() -> Self {
        Self::with_loader(
            Box::new(|| Err("translation providers are not wired in this runtime".to_owned())),
            TranslationHistory::new(),
        )
    }

    /// Inject a deterministic provider loader; tests use loopback fakes or
    /// scripted provider/prompt bundles with zero network access.
    pub fn with_loader(load_providers: ProviderLoader, history: TranslationHistory) -> Self {
        Self {
            history,
            load_providers,
            typing: None,
            next_utterance_id: MANUAL_UTTERANCE_BASE,
        }
    }

    pub fn history(&self) -> &TranslationHistory {
        &self.history
    }

    /// Attach the shared output owner's typing callback so manual translation
    /// raises and clears the self OSC typing indicator around provider calls.
    pub fn set_typing_callback(&mut self, callback: Option<TypingCallback>) {
        self.typing = callback;
    }

    /// Process one validated manual submission. Provider-load or translation
    /// failure preserves the source entry with a sanitized error, never sends
    /// untranslated OSC fallback, and maps to error-only overlay presentation.
    pub fn handle(&mut self, request: &ManualTextRequest) -> (TranscriptEntry, SelfOutput) {
        let text = request.text.trim().to_owned();
        let utterance_id = self.next_utterance_id;
        self.next_utterance_id = self.next_utterance_id.saturating_add(1);
        let translation = match &request.translation_target {
            None => None,
            Some(_) if text.is_empty() => None,
            Some(target) => match (self.load_providers)() {
                Ok(loaded) => {
                    for problem in &loaded.problems {
                        log::warn!("ignoring translation provider ({problem})");
                    }
                    let mut stage = build_shared_translation_stage(
                        Arc::new(loaded.translator) as Arc<Translator>,
                        Arc::new(loaded.prompts) as Arc<PromptSet>,
                        &request.source_language,
                        target,
                        InputChannel::SelfUser,
                    )
                    .with_history(self.history.clone());
                    if let Some(callback) = &self.typing {
                        stage = stage.with_typing_callback(Arc::clone(callback));
                    }
                    Some(stage.translate(&text))
                }
                Err(reason) => Some(Err(TranslationError::Configuration(reason))),
            },
        };
        let utterance = UtteranceTranscript {
            utterance_id,
            report: TranscriptionReport {
                text,
                detected_language: Some(request.source_language.clone()),
                audio_seconds: 0.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            },
            translation,
        };
        let entry = crate::capture_runtime::self_transcript_entry(&utterance);
        let output = SelfOutput::from_utterance(&utterance, &request.source_language);
        (entry, output)
    }
}

/// Production self output owner: one UDP/OSC paginator plus an optional
/// OpenVR overlay sink, all driven from the capture worker thread.
///
/// Generic over the OSC sender, clock, and child factory so hardware-free
/// tests exercise the exact production state machine with fakes.
const MAX_OUTPUT_EVENTS: usize = 64;

fn push_output_event(events: &Arc<Mutex<Vec<ChatboxEvent>>>, event: ChatboxEvent) {
    let mut events = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if events.len() < MAX_OUTPUT_EVENTS {
        events.push(event);
    }
}

pub struct ProductionSelfOutput<
    S: OscSender + Send + Sync + 'static,
    C: ChatboxClock,
    F: OverlayChildFactory + Clone,
> {
    paginator: ChatboxPaginator<Arc<S>, C>,
    sender: Arc<S>,
    typing: TypingCallback,
    typing_requested: Arc<AtomicBool>,
    typing_sent: Arc<AtomicBool>,
    overlay_factory: F,
    overlay_config: OverlaySinkConfig,
    overlay: Option<OverlaySink<F>>,
    overlay_failed: bool,
    osc_failed: bool,
    events: Arc<Mutex<Vec<ChatboxEvent>>>,
    stopped: bool,
}

impl<S: OscSender + Send + Sync + 'static, C: ChatboxClock, F: OverlayChildFactory + Clone>
    ProductionSelfOutput<S, C, F>
{
    pub fn new(sender: S, clock: C, overlay_factory: F, overlay_config: OverlaySinkConfig) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sender = Arc::new(sender);
        let mut paginator = ChatboxPaginator::new(Arc::clone(&sender), clock);
        paginator.set_observer({
            let events = Arc::clone(&events);
            move |event| push_output_event(&events, event)
        });
        // One shared socket drives both paginator pages and the synchronous
        // self-translation typing callback. Redundant transitions are skipped;
        // send failures go into the same bounded metadata-only buffer.
        let typing_requested = Arc::new(AtomicBool::new(false));
        let typing_sent = Arc::new(AtomicBool::new(false));
        let typing: TypingCallback = Arc::new({
            let sender = Arc::clone(&sender);
            let typing_requested = Arc::clone(&typing_requested);
            let typing_sent = Arc::clone(&typing_sent);
            let events = Arc::clone(&events);
            move |active: bool| {
                if active {
                    typing_requested.store(true, Ordering::SeqCst);
                }
                if typing_sent.load(Ordering::SeqCst) == active {
                    return;
                }
                match sender.send_typing(active) {
                    Ok(()) => typing_sent.store(active, Ordering::SeqCst),
                    Err(_) => push_output_event(&events, ChatboxEvent::TypingSendFailed),
                }
            }
        });
        Self {
            paginator,
            sender,
            typing,
            typing_requested,
            typing_sent,
            overlay_factory,
            overlay_config,
            overlay: None,
            overlay_failed: false,
            osc_failed: false,
            events,
            stopped: false,
        }
    }

    pub fn overlay_running(&self) -> bool {
        self.overlay.is_some() && !self.overlay_failed
    }

    /// Drain paginator transitions into deduplicated, metadata-only errors.
    /// A broken UDP socket reports once until a page succeeds again rather
    /// than flooding the UI error list on every page tick.
    fn drain_osc_events(&mut self) -> Vec<String> {
        let drained: Vec<ChatboxEvent> = {
            let mut events = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *events)
        };
        let mut errors = Vec::new();
        for event in drained {
            let failure = match event {
                ChatboxEvent::FirstPageSent { .. } | ChatboxEvent::Completed { .. } => {
                    self.osc_failed = false;
                    None
                }
                ChatboxEvent::EvictedOverload { .. } => {
                    Some("OSC Chatbox message was evicted by overload".to_owned())
                }
                ChatboxEvent::Expired { .. } => {
                    Some("OSC Chatbox message expired before delivery".to_owned())
                }
                // Explicit drops are accounted for at shutdown, not errors.
                ChatboxEvent::Dropped { .. } => None,
                ChatboxEvent::PageSendFailed { .. } => {
                    Some("OSC Chatbox page could not be sent".to_owned())
                }
                ChatboxEvent::TypingSendFailed => {
                    Some("OSC Chatbox typing indicator could not be sent".to_owned())
                }
            };
            if let Some(failure) = failure {
                let repeated_send = self.osc_failed && failure.contains("could not be sent");
                if !repeated_send {
                    self.osc_failed = true;
                    errors.push(failure);
                }
            }
        }
        errors
    }
}

impl ProductionSelfOutput<UdpOscSender, SystemClock, RealOverlayChildFactory> {
    /// Wire the real VRChat OSC destination (127.0.0.1:9000) and the packaged
    /// OpenVR child from the portable [`AppPaths`]. Binding the ephemeral UDP
    /// socket performs no network I/O; the overlay child is only spawned when
    /// [`SelfOutputHandler::configure`] is called with `true`.
    pub fn vrchat(paths: &AppPaths, locale: &str) -> io::Result<Self> {
        let sender = UdpOscSender::vrchat_default()?;
        let mut config = OverlaySinkConfig::new(
            paths.portable_root.join("data_user"),
            paths.logs_dir.clone(),
        );
        config.locale = locale.to_owned();
        Ok(Self::new(
            sender,
            SystemClock,
            RealOverlayChildFactory::packaged(&paths.overlay_dir),
            config,
        ))
    }
}

impl<S, C, F> SelfOutputHandler for ProductionSelfOutput<S, C, F>
where
    S: OscSender + Send + Sync + 'static,
    C: ChatboxClock + Send,
    F: OverlayChildFactory + Clone + Send,
{
    fn configure(&mut self, overlay_enabled: bool, locale: &str) -> Vec<String> {
        // Keep the launch config current for every future start (including a
        // bounded child restart) without restarting a running child merely
        // to relabel its manifest locale.
        self.overlay_config.locale = locale.to_owned();
        if !overlay_enabled {
            self.overlay_failed = false;
            if let Some(mut overlay) = self.overlay.take() {
                return overlay
                    .shutdown()
                    .errors()
                    .into_iter()
                    .map(|error| format!("overlay shutdown failed: {error}"))
                    .collect();
            }
            return Vec::new();
        }
        if self.overlay.is_none() && !self.overlay_failed {
            match OverlaySink::start(self.overlay_factory.clone(), self.overlay_config.clone()) {
                Ok(overlay) => self.overlay = Some(overlay),
                Err(error) => {
                    self.overlay_failed = true;
                    return vec![format!("overlay could not start: {error}")];
                }
            }
        }
        Vec::new()
    }

    fn typing_callback(&self) -> Option<TypingCallback> {
        Some(Arc::clone(&self.typing))
    }

    fn publish(&mut self, output: &SelfOutput) -> Vec<String> {
        if self.stopped {
            return Vec::new();
        }
        let mut errors = Vec::new();
        if let Some(text) = &output.chatbox_text {
            self.paginator
                .publish(Channel::SelfUser, output.utterance_id, text);
            errors.extend(self.drain_osc_events());
        }
        if !self.overlay_failed
            && let Some(overlay) = &mut self.overlay
            && let Err(error) = overlay.publish_self(output.overlay_update())
        {
            // Terminal child loss or shutdown refusal: report once, never loop.
            self.overlay_failed = true;
            errors.push(format!("overlay publish failed: {error}"));
        }
        errors
    }

    fn poll(&mut self) -> Vec<String> {
        if self.stopped {
            return Vec::new();
        }
        self.paginator.process_due();
        let mut errors = self.drain_osc_events();
        if !self.overlay_failed
            && let Some(overlay) = &mut self.overlay
            && let Err(error) = overlay.poll()
        {
            self.overlay_failed = true;
            errors.push(format!("overlay poll failed: {error}"));
        }
        errors
    }

    fn shutdown(&mut self) -> Vec<String> {
        if self.stopped {
            return Vec::new();
        }
        self.stopped = true;
        // Flush anything already due without waiting out the page interval.
        self.paginator.process_due();
        let backlog = self.paginator.backlog();
        let dropped_messages = self.paginator.drop_pending();
        self.paginator.clear_typing_reasons();
        // Force-clear the Chatbox typing indicator even if a prior send
        // failed, so a translation in flight at exit never leaves it stuck.
        if self.typing_requested.swap(false, Ordering::SeqCst)
            || self.typing_sent.load(Ordering::SeqCst)
        {
            match self.sender.send_typing(false) {
                Ok(()) => self.typing_sent.store(false, Ordering::SeqCst),
                Err(_) => push_output_event(&self.events, ChatboxEvent::TypingSendFailed),
            }
        }
        let mut errors = self.drain_osc_events();
        if dropped_messages > 0 {
            // Metadata only: counts, never text.
            log::info!(
                "dropped {dropped_messages} pending OSC Chatbox message(s) and {} unsent active page(s) at shutdown",
                backlog.active_remaining_pages
            );
        }
        if let Some(mut overlay) = self.overlay.take() {
            errors.extend(
                overlay
                    .shutdown()
                    .errors()
                    .into_iter()
                    .map(|error| format!("overlay shutdown failed: {error}")),
            );
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::osc_chatbox::{MAX_PAGE_CHARS, PAGE_INTERVAL};
    use crate::overlay_process::{
        OverlayChildCounters, OverlayChildHandle, OverlayProcessFailure, OverlaySpawn,
    };
    use crate::overlay_protocol::{OverlayCapabilities, OverlayChildMessage};
    use crate::self_pipeline::UtteranceTranslation;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const TEST_INSTANCE: &str = "self-output-test";

    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        Chatbox(String),
        Typing(bool),
    }

    #[derive(Clone, Default)]
    struct FakeSender {
        sent: Arc<Mutex<Vec<Sent>>>,
        fail: Arc<AtomicBool>,
    }

    impl FakeSender {
        fn pages(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter_map(|sent| match sent {
                    Sent::Chatbox(text) => Some(text.clone()),
                    Sent::Typing(_) => None,
                })
                .collect()
        }
    }

    impl OscSender for FakeSender {
        fn send_chatbox(&self, text: &str) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(io::Error::other("scripted send failure"));
            }
            self.sent
                .lock()
                .unwrap()
                .push(Sent::Chatbox(text.to_owned()));
            Ok(())
        }

        fn send_typing(&self, typing: bool) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(io::Error::other("scripted send failure"));
            }
            self.sent.lock().unwrap().push(Sent::Typing(typing));
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FakeClock {
        base: Instant,
        elapsed: Arc<AtomicU64>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed: Arc::new(AtomicU64::new(0)),
            }
        }

        fn advance(&self, by: Duration) {
            self.elapsed
                .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl ChatboxClock for FakeClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed.load(Ordering::SeqCst))
        }
    }

    struct FakeOverlayState {
        events: VecDeque<OverlayChildMessage>,
        exited: bool,
    }

    #[derive(Clone)]
    struct FakeOverlayHandle {
        state: Arc<Mutex<FakeOverlayState>>,
    }

    impl OverlayChildHandle for FakeOverlayHandle {
        fn pid(&self) -> Option<u32> {
            Some(1234)
        }

        fn next_event(&mut self, timeout: Duration) -> Option<OverlayChildMessage> {
            let mut state = self.state.lock().unwrap();
            let next = state.events.pop_front();
            if next.is_none() && !state.exited {
                drop(state);
                std::thread::sleep(timeout.min(Duration::from_millis(1)));
            }
            next
        }

        fn drain_events(&mut self) -> Vec<OverlayChildMessage> {
            self.state.lock().unwrap().events.drain(..).collect()
        }

        fn try_exit(&mut self) -> Option<i32> {
            self.state.lock().unwrap().exited.then_some(0)
        }

        fn terminate(&mut self) -> io::Result<()> {
            self.state.lock().unwrap().exited = true;
            Ok(())
        }

        fn wait_exit(&mut self, _timeout: Duration) -> Option<i32> {
            self.state.lock().unwrap().exited = true;
            Some(0)
        }

        fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure> {
            Ok(())
        }

        fn counters(&self) -> OverlayChildCounters {
            OverlayChildCounters::default()
        }
    }

    #[derive(Clone)]
    struct FakeOverlayFactory {
        spawns: Arc<AtomicUsize>,
        fail_prepare: bool,
    }

    impl OverlayChildFactory for FakeOverlayFactory {
        fn prepare(
            &self,
            _manifest: &crate::overlay_protocol::OverlayManifest,
        ) -> Result<PathBuf, OverlayProcessFailure> {
            if self.fail_prepare {
                return Err(OverlayProcessFailure::SpawnFailed(
                    "scripted startup failure".into(),
                ));
            }
            Ok(PathBuf::from("fake-overlay.exe"))
        }

        fn spawn(
            &self,
            _request: &OverlaySpawn,
        ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeOverlayHandle {
                state: Arc::new(Mutex::new(FakeOverlayState {
                    events: VecDeque::from([OverlayChildMessage::OverlayReady {
                        overlay_instance_id: TEST_INSTANCE.to_owned(),
                        runtime_generation: 1,
                        capabilities: OverlayCapabilities::v16(),
                    }]),
                    exited: false,
                })),
            }))
        }
    }

    fn test_output(
        sender: FakeSender,
        clock: FakeClock,
        factory: FakeOverlayFactory,
    ) -> ProductionSelfOutput<FakeSender, FakeClock, FakeOverlayFactory> {
        let unique = std::process::id();
        let mut config = OverlaySinkConfig::new(
            std::env::temp_dir().join(format!("hex-vrc-self-output-test-data-{unique}")),
            std::env::temp_dir().join(format!("hex-vrc-self-output-test-logs-{unique}")),
        );
        config.bridge.overlay_instance_id = Some(TEST_INSTANCE.to_owned());
        config.process.startup_timeout = Duration::from_millis(300);
        config.process.graceful_shutdown_timeout = Duration::from_millis(50);
        config.process.kill_exit_timeout = Duration::from_millis(50);
        config.bridge.acceptance_timeout = Duration::from_secs(2);
        ProductionSelfOutput::new(sender, clock, factory, config)
    }

    fn factory(fail_prepare: bool) -> FakeOverlayFactory {
        FakeOverlayFactory {
            spawns: Arc::new(AtomicUsize::new(0)),
            fail_prepare,
        }
    }

    fn utterance(
        id: u64,
        text: &str,
        translation: Option<Result<UtteranceTranslation, TranslationError>>,
    ) -> UtteranceTranscript {
        UtteranceTranscript {
            utterance_id: id,
            report: TranscriptionReport {
                text: text.to_owned(),
                detected_language: Some("en".into()),
                audio_seconds: 0.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            },
            translation,
        }
    }

    #[test]
    fn manual_disabled_translation_preserves_source_without_loading_providers() {
        let history = TranslationHistory::new();
        let mut processor = ManualTextProcessor::with_loader(
            Box::new(|| panic!("provider loader must not run when translation is disabled")),
            history,
        );
        let (entry, output) = processor.handle(&ManualTextRequest {
            text: "  hello world\n".to_owned(),
            source_language: "en".to_owned(),
            translation_target: None,
        });
        assert_eq!(entry.source, crate::domain::AudioSource::SelfSource);
        assert_eq!(entry.text, "hello world");
        assert_eq!(entry.translation, None);
        assert_eq!(entry.error, None);
        assert_eq!(output.chatbox_text.as_deref(), Some("hello world"));
        assert_eq!(output.translation, TranslationOutcome::Disabled);
        assert!(output.utterance_id >= MANUAL_UTTERANCE_BASE);
    }

    #[test]
    fn provider_load_failure_preserves_source_and_sends_no_osc_fallback() {
        let history = TranslationHistory::new();
        let mut processor = ManualTextProcessor::with_loader(
            Box::new(|| Err("no usable translation provider".to_owned())),
            history,
        );
        let (entry, output) = processor.handle(&ManualTextRequest {
            text: "must not reach osc".to_owned(),
            source_language: "en".to_owned(),
            translation_target: Some("ko".to_owned()),
        });
        assert_eq!(entry.text, "must not reach osc");
        assert_eq!(entry.translation, None);
        assert!(
            entry
                .error
                .unwrap()
                .contains("no usable translation provider")
        );
        assert_eq!(output.chatbox_text, None);
        assert!(matches!(
            output.translation,
            TranslationOutcome::Failed { .. }
        ));
    }

    #[test]
    fn production_output_pages_osc_and_accounts_for_pending_on_shutdown() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let factory = factory(false);
        let spawns = Arc::clone(&factory.spawns);
        let mut output = test_output(sender.clone(), clock.clone(), factory);

        // Overlay disabled: publishing never spawns the child.
        let long = "word ".repeat(MAX_PAGE_CHARS / 5 + 20);
        let out = SelfOutput::from_utterance(&utterance(1, &long, None), "en");
        assert!(output.publish(&out).is_empty());
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert_eq!(sender.pages().len(), 1);

        // Second page waits for PAGE_INTERVAL via poll().
        assert!(output.poll().is_empty());
        assert_eq!(sender.pages().len(), 1);
        clock.advance(PAGE_INTERVAL);
        assert!(output.poll().is_empty());
        assert_eq!(sender.pages().len(), 2);

        // Queue another multi-page message and shut down: shutdown is
        // immediate and leaves no backlog.
        let out2 = SelfOutput::from_utterance(&utterance(2, &long, None), "en");
        assert!(output.publish(&out2).is_empty());
        assert!(output.shutdown().is_empty());
        assert_eq!(output.paginator.backlog().active_remaining_pages, 0);
        assert_eq!(output.paginator.backlog().pending_messages, 0);
    }

    #[test]
    fn osc_send_failure_is_sanitized_and_deduplicated() {
        let sender = FakeSender::default();
        sender.fail.store(true, Ordering::SeqCst);
        let clock = FakeClock::new();
        let mut output = test_output(sender.clone(), clock.clone(), factory(false));
        let long = "word ".repeat(MAX_PAGE_CHARS / 5 + 20);
        let errors = output.publish(&SelfOutput::from_utterance(
            &utterance(1, &long, None),
            "en",
        ));
        assert_eq!(errors.len(), 1);
        assert!(!errors[0].contains("word"));
        clock.advance(PAGE_INTERVAL);
        assert!(
            output.poll().is_empty(),
            "repeated page failures are deduplicated until a send succeeds"
        );
        sender.fail.store(false, Ordering::SeqCst);
        assert!(output.poll().is_empty());
        let third = "word ".repeat(MAX_PAGE_CHARS / 5 + 20);
        sender.fail.store(true, Ordering::SeqCst);
        let recovered = output.publish(&SelfOutput::from_utterance(
            &utterance(2, &third, None),
            "en",
        ));
        assert_eq!(
            recovered.len(),
            1,
            "a failure after a successful send is reported again"
        );
        clock.advance(PAGE_INTERVAL);
        assert!(output.poll().is_empty());
        output.shutdown();
    }

    #[test]
    fn error_only_translation_maps_to_failed_overlay_and_no_osc() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let mut output = test_output(sender.clone(), clock, factory(false));
        assert!(output.configure(true, "en").is_empty());
        assert!(output.overlay_running());
        let failed = utterance(
            1,
            "private source",
            Some(Err(TranslationError::AllProvidersFailed {
                failures: Vec::new(),
            })),
        );
        let out = SelfOutput::from_utterance(&failed, "en");
        assert_eq!(out.chatbox_text, None);
        assert!(matches!(out.translation, TranslationOutcome::Failed { .. }));
        assert!(output.publish(&out).is_empty());
        assert!(sender.pages().is_empty());
        // The error-only update was applied to the overlay scene (revision 1)
        // without producing any OSC fallback.
        assert_eq!(output.overlay.as_ref().unwrap().status().revision, 1);
        // The scripted child does not answer the bridge shutdown broadcast, so
        // the bounded kill diagnostic is expected; it must never leak text.
        let shutdown_errors = output.shutdown();
        assert!(
            shutdown_errors
                .iter()
                .all(|e| !e.contains("private source"))
        );
    }

    #[test]
    fn terminal_overlay_failure_is_not_republished_for_each_self_result() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let mut output = test_output(sender, clock, factory(false));
        assert!(output.configure(true, "en").is_empty());
        // Force the existing sink into its terminal shutdown state. The first
        // publish reports the refusal; subsequent self results must not call
        // publish_self again and repeat the same terminal error.
        output.overlay.as_mut().unwrap().shutdown();
        let first = output.publish(&SelfOutput::from_utterance(
            &utterance(1, "one", None),
            "en",
        ));
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("overlay publish failed"));
        assert!(!output.overlay_running());
        let second = output.publish(&SelfOutput::from_utterance(
            &utterance(2, "two", None),
            "en",
        ));
        assert!(second.is_empty(), "terminal overlay stayed suppressed");
    }

    #[test]
    fn overlay_startup_failure_is_reported_once_without_respawning() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let factory = factory(true);
        let spawns = Arc::clone(&factory.spawns);
        let mut output = test_output(sender, clock, factory);
        let errors = output.configure(true, "en");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("overlay could not start"));
        assert!(output.configure(true, "en").is_empty());
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn shared_typing_callback_skips_redundant_updates_and_force_clears_on_shutdown() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let mut output = test_output(sender.clone(), clock, factory(false));
        let callback = output
            .typing_callback()
            .expect("production typing callback");

        callback(true);
        callback(true);
        callback(false);
        callback(false);
        assert_eq!(
            sender.sent.lock().unwrap().as_slice(),
            &[Sent::Typing(true), Sent::Typing(false)],
            "redundant typing transitions are skipped"
        );

        // A failed typing-on send leaves the indicator unsent and pushes a
        // sanitized TypingSendFailed event into the bounded buffer.
        sender.fail.store(true, Ordering::SeqCst);
        callback(true);
        let errors = output.poll();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("typing indicator"));
        assert!(output.poll().is_empty(), "repeated poll does not duplicate");
        callback(false);
        sender.fail.store(false, Ordering::SeqCst);
        assert!(output.shutdown().is_empty());
        let sent = sender.sent.lock().unwrap();
        assert_eq!(
            sent.last(),
            Some(&Sent::Typing(false)),
            "shutdown force-clears typing even after a failed send"
        );
    }

    #[test]
    fn locale_change_updates_launch_config_without_restarting_a_running_child() {
        let sender = FakeSender::default();
        let clock = FakeClock::new();
        let factory = factory(false);
        let spawns = Arc::clone(&factory.spawns);
        let mut output = test_output(sender, clock, factory);

        assert!(output.configure(true, "en").is_empty());
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_eq!(output.overlay_config.locale, "en");

        // Locale-only change while running: config is updated for any future
        // start/restart, but the running child is not restarted.
        assert!(output.configure(true, "ru").is_empty());
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_eq!(output.overlay_config.locale, "ru");
        assert!(output.overlay_running());

        let stop_errors = output.configure(false, "ru");
        assert!(stop_errors.iter().all(|e| !e.contains("source")));
        assert!(!output.overlay_running());
        assert!(output.configure(false, "ko").is_empty());
        assert_eq!(output.overlay_config.locale, "ko");
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn portable_manual_processor_reloads_edited_settings_and_secrets() {
        use crate::application::{UiIntent, UiSession};
        use crate::domain::ProviderSlot;
        use crate::paths::AppPaths;
        use crate::secret::{SecretString, SecretsStore};
        use crate::settings::{ProviderSettings, SettingsStore};
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::path::Path;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hex-vrc-manual-next-load-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = AppPaths::under_root(root.join("var"));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/prompts");
        std::fs::create_dir_all(&paths.prompts_dir).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), paths.prompts_dir.join(entry.file_name())).unwrap();
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    bytes.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                let length: usize = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse().ok())
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let read = stream.read(&mut buffer).unwrap();
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let body =
                    r#"{"choices":[{"finish_reason":"stop","message":{"content":"translated"}}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
                requests.push((
                    headers,
                    String::from_utf8(bytes[header_end..].to_vec()).unwrap(),
                ));
            }
            requests
        });

        let mut session = UiSession::new(SettingsStore::load(&paths.settings_file))
            .with_secrets_store(SecretsStore::load(&paths.secrets_file));
        let save = |session: &mut UiSession, model: &str, key: &str| {
            session.apply(UiIntent::SaveProviderConfig {
                slot: ProviderSlot::Primary,
                config: ProviderSettings {
                    base_url: base_url.clone(),
                    model: model.to_owned(),
                    secret: "translation_primary".into(),
                    ..ProviderSettings::default()
                },
            });
            session.apply(UiIntent::SetProviderSecret {
                slot: ProviderSlot::Primary,
                secret_name: "translation_primary".into(),
                api_key: SecretString::new(key),
            });
        };
        save(&mut session, "manual-model-v1", "sk-manual-v1");
        let mut processor = ManualTextProcessor::portable(paths, TranslationHistory::new());
        let (first, _) = processor.handle(&ManualTextRequest {
            text: "first".into(),
            source_language: "ko".into(),
            translation_target: Some("en".into()),
        });
        assert_eq!(first.translation.as_deref(), Some("translated"));

        // Editing settings and secrets through the boundary is picked up by
        // the very next manual submission without restarting the processor.
        save(&mut session, "manual-model-v2", "sk-manual-v2");
        let (second, _) = processor.handle(&ManualTextRequest {
            text: "second".into(),
            source_language: "ko".into(),
            translation_target: Some("en".into()),
        });
        assert_eq!(second.translation.as_deref(), Some("translated"));

        let requests = server.join().unwrap();
        assert!(
            requests[0]
                .0
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-manual-v1")
        );
        assert!(requests[0].1.contains("manual-model-v1"));
        assert!(
            requests[1]
                .0
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-manual-v2")
        );
        assert!(requests[1].1.contains("manual-model-v2"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
