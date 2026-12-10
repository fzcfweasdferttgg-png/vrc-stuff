//! OpenVR overlay owner: the composition-root sink that owns the presenter,
//! bridge, and supervised child lifecycle behind the CLI `--overlay` opt-in.
//!
//! The owner is deliberately narrow: it wires the reviewed modules together
//! and adds no presentation, protocol, or process semantics of its own.
//!
//! - Typed publishes: completed self [`UtteranceTranscript`]s and peer
//!   [`PeerTranscript`]s are mapped into [`SelfFinalUpdate`]/[`PeerFinalUpdate`]
//!   only after final ASR and translation. Source and translation/error
//!   semantics are preserved exactly: translation disabled maps to
//!   [`TranslationOutcome::Disabled`], success to `Translated`, and a total
//!   provider failure to error-only `Failed` with a bounded, secret-free
//!   message (never overlay text).
//! - Lifecycle: [`OverlaySink::start`] brings up the authenticated bridge and
//!   the supervised child; [`OverlaySink::poll`] drives presenter expiry and
//!   pacing and observes child death; [`OverlaySink::shutdown`] flushes the
//!   scene the replacement gate admits, then closes child before bridge.
//! - Bounded restart: a child lost while connected is restarted at most
//!   [`MAX_OVERLAY_RESTARTS`] time, with the scene cleared through
//!   [`OverlayPresenter::clear_for_detach`] so revisions stay monotonic for
//!   the bridge mailbox. A second loss (or a failed restart) is terminal:
//!   further publishes are refused and no unbounded restart loop exists.
//! - Fresh status: [`OverlaySink::status`] reports connection, revision,
//!   restart use, and the sanitized terminal failure.
//!
//! Secrets and transcript text are never logged: the per-launch session token
//! stays inside the bridge/manifest types, and error strings are the modules'
//! already-sanitized vocabularies.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::overlay_bridge::{OverlayBridge, OverlayBridgeConfig, OverlayBridgeError};
use crate::overlay_presenter::{
    OverlayPresenter, OverlayPresenterConfig, OverlayTranslation, PeerFinalUpdate, SelfFinalUpdate,
    TranslationOutcome, UpdateReceipt,
};
use crate::overlay_process::{
    OverlayChild, OverlayChildFactory, OverlayChildPoll, OverlayLaunchSpec, OverlayProcessConfig,
    OverlayProcessFailure, OverlayShutdownReceipt, RealOverlayChildFactory,
};
use crate::overlay_protocol::{OverlayChildMessage, OverlayFailureReason};
use crate::peer_pipeline::PeerTranscript;
use crate::self_pipeline::{UtteranceTranscript, UtteranceTranslation};
use crate::translate::TranslationError;

/// A child lost while connected is restarted at most this many times; the
/// restart clears the scene through `clear_for_detach` and never loops.
pub const MAX_OVERLAY_RESTARTS: u32 = 1;

/// Longest sanitized error string mapped into a translation outcome; the
/// pipeline errors are already secret-free, and the bound keeps a broken
/// provider from growing presenter state without limit.
const MAX_OVERLAY_ERROR_CHARS: usize = 300;

/// Owner failure (startup, publish, or lifecycle). Never carries tokens or
/// transcript text.
#[derive(Debug)]
pub enum OverlaySinkError {
    /// The bridge could not be started, or a scene admission failed.
    Bridge(OverlayBridgeError),
    /// The child could not be launched, or failed while connected.
    Process(OverlayProcessFailure),
    /// Publishes are refused: the child was lost past the bounded restart,
    /// or the sink is already shut down. The payload is a stable reason.
    Unavailable(&'static str),
}

impl fmt::Display for OverlaySinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bridge(error) => write!(formatter, "overlay bridge failed: {error}"),
            Self::Process(error) => write!(formatter, "overlay child failed: {error}"),
            Self::Unavailable(reason) => write!(formatter, "overlay is unavailable: {reason}"),
        }
    }
}

impl std::error::Error for OverlaySinkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bridge(error) => Some(error),
            Self::Process(error) => Some(error),
            Self::Unavailable(_) => None,
        }
    }
}

impl From<OverlayBridgeError> for OverlaySinkError {
    fn from(error: OverlayBridgeError) -> Self {
        Self::Bridge(error)
    }
}

impl From<OverlayProcessFailure> for OverlaySinkError {
    fn from(error: OverlayProcessFailure) -> Self {
        Self::Process(error)
    }
}

/// Everything the owner needs to build the bridge, presenter, and per-run
/// launch manifests. Constructed only at the composition root.
#[derive(Clone)]
pub struct OverlaySinkConfig {
    /// Child startup/shutdown timeouts (production defaults; tests shrink).
    pub process: OverlayProcessConfig,
    /// Presenter display configuration (calibration, preferences).
    pub presenter: OverlayPresenterConfig,
    /// Bridge configuration; the initial snapshot is always replaced with
    /// the presenter's empty scene at start.
    pub bridge: OverlayBridgeConfig,
    /// Manifest `app_version`.
    pub app_version: String,
    /// Manifest `locale`.
    pub locale: String,
    /// Manifest `log_level`.
    pub log_level: String,
    /// Directory for per-run manifest files (portable `var/data_user`).
    pub manifest_dir: PathBuf,
    /// Child log directory (manifest `log_dir`, portable `var/logs`).
    pub log_dir: PathBuf,
    /// Extra child environment; production launches keep this empty and only
    /// test doubles (the fake overlay child) use it.
    pub extra_env: Vec<(String, String)>,
}

impl OverlaySinkConfig {
    pub fn new(manifest_dir: PathBuf, log_dir: PathBuf) -> Self {
        Self {
            process: OverlayProcessConfig::default(),
            presenter: OverlayPresenterConfig::default(),
            bridge: OverlayBridgeConfig::default(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            locale: "en".to_string(),
            log_level: "info".to_string(),
            manifest_dir,
            log_dir,
            extra_env: Vec::new(),
        }
    }
}

/// Point-in-time owner status (metadata only).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlaySinkStatus {
    /// A supervised child is connected and no terminal failure is recorded.
    pub connected: bool,
    /// Current presentation snapshot revision.
    pub revision: u64,
    /// The single bounded restart was already consumed.
    pub restart_used: bool,
    /// Stable sanitized reason of the terminal failure, if any.
    pub failure: Option<&'static str>,
}

/// Shutdown outcome: the child receipt plus any flush/bridge errors. Every
/// string is sanitized (the modules' failure vocabularies, never text).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlaySinkShutdown {
    /// The supervised child's shutdown receipt; `None` when no child was
    /// running at shutdown (for example after a terminal loss).
    pub child: Option<OverlayShutdownReceipt>,
    /// The final flush could not publish the last scene.
    pub publish_error: Option<String>,
    /// The bridge did not stop cleanly.
    pub bridge_error: Option<String>,
}

impl OverlaySinkShutdown {
    pub fn is_clean(&self) -> bool {
        self.publish_error.is_none()
            && self.bridge_error.is_none()
            && self
                .child
                .as_ref()
                .is_none_or(|receipt| receipt.cleanup_succeeded)
    }

    /// Sanitized error summaries for the CLI envelope; empty when clean.
    pub fn errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if let Some(error) = &self.publish_error {
            errors.push(format!("overlay publish failed: {error}"));
        }
        if let Some(receipt) = &self.child
            && !receipt.cleanup_succeeded
        {
            let cause = receipt
                .terminal_cause
                .as_ref()
                .map_or("unknown", OverlayProcessFailure::as_str);
            errors.push(format!("overlay child shutdown failed: {cause}"));
        }
        if let Some(error) = &self.bridge_error {
            errors.push(format!("overlay bridge stop failed: {error}"));
        }
        errors
    }
}

/// The overlay owner. Owns the presenter, bridge, and child; the caller
/// drives typed publishes, [`Self::poll`], and [`Self::shutdown`]. All
/// blocking waits stay inside the reviewed modules' bounded timeouts.
pub struct OverlaySink<F = RealOverlayChildFactory>
where
    F: OverlayChildFactory,
{
    factory: F,
    config: OverlaySinkConfig,
    bridge: OverlayBridge,
    presenter: OverlayPresenter,
    child: Option<OverlayChild>,
    /// Monotonic seconds for presenter time injection; production anchors at
    /// sink start, tests inject a controllable clock.
    clock: Box<dyn FnMut() -> f64 + Send>,
    restart_used: bool,
    /// Terminal child failure (restart exhausted or restart failed).
    failure: Option<OverlayProcessFailure>,
    shutdown: Option<OverlaySinkShutdown>,
}

impl<F> OverlaySink<F>
where
    F: OverlayChildFactory,
{
    /// Start the bridge and child with the production clock (monotonic
    /// seconds since sink start).
    pub fn start(factory: F, config: OverlaySinkConfig) -> Result<Self, OverlaySinkError> {
        let started = Instant::now();
        Self::start_with_clock(
            factory,
            config,
            Box::new(move || started.elapsed().as_secs_f64()),
        )
    }

    /// Start with an injected presenter clock (tests drive pacing and TTL
    /// without sleeping).
    pub fn start_with_clock(
        factory: F,
        config: OverlaySinkConfig,
        clock: Box<dyn FnMut() -> f64 + Send>,
    ) -> Result<Self, OverlaySinkError> {
        let presenter = OverlayPresenter::new(config.presenter.clone());
        let bridge_config = OverlayBridgeConfig {
            initial_snapshot: presenter.snapshot().clone(),
            ..config.bridge.clone()
        };
        let bridge = OverlayBridge::start(bridge_config)?;
        let mut sink = Self {
            factory,
            config,
            bridge,
            presenter,
            child: None,
            clock,
            restart_used: false,
            failure: None,
            shutdown: None,
        };
        match sink.launch_child() {
            Ok(child) => {
                sink.child = Some(child);
                Ok(sink)
            }
            Err(error) => {
                let _ = sink.bridge.stop();
                Err(error)
            }
        }
    }

    /// Publish a completed self utterance. The receipt echoes the presenter's
    /// outcome (including a sanitized translation error for error-only
    /// presentation); a scene change is forwarded to the bridge.
    pub fn publish_self(
        &mut self,
        update: SelfFinalUpdate,
    ) -> Result<UpdateReceipt, OverlaySinkError> {
        self.ensure_available()?;
        let now = (self.clock)();
        let receipt = self.presenter.apply_self_final(update, now);
        if receipt.scene_changed {
            self.publish_snapshot()?;
        }
        Ok(receipt)
    }

    /// Publish a completed peer utterance (see [`Self::publish_self`]).
    pub fn publish_peer(
        &mut self,
        update: PeerFinalUpdate,
    ) -> Result<UpdateReceipt, OverlaySinkError> {
        self.ensure_available()?;
        let now = (self.clock)();
        let receipt = self.presenter.apply_peer_final(update, now);
        if receipt.scene_changed {
            self.publish_snapshot()?;
        }
        Ok(receipt)
    }

    /// Map a completed self transcript and publish it.
    pub fn publish_self_transcript(
        &mut self,
        utterance: &UtteranceTranscript,
        source_language: &str,
    ) -> Result<UpdateReceipt, OverlaySinkError> {
        self.publish_self(self_final_update(utterance, source_language))
    }

    /// Map a completed peer transcript and publish it.
    pub fn publish_peer_transcript(
        &mut self,
        transcript: &PeerTranscript,
        source_language: &str,
    ) -> Result<UpdateReceipt, OverlaySinkError> {
        self.publish_peer(peer_final_update(transcript, source_language))
    }

    /// One owner step: advance presenter time (expiry, replacement gate) and
    /// observe the child. A child lost while connected triggers the single
    /// bounded restart. After a terminal failure this is a no-op.
    pub fn poll(&mut self) -> Result<(), OverlaySinkError> {
        if self.failure.is_some() || self.shutdown.is_some() {
            return Ok(());
        }
        let now = (self.clock)();
        if self.presenter.poll(now) {
            self.publish_snapshot()?;
        }
        self.service_child()
    }

    /// Fresh owner status (metadata only).
    pub fn status(&self) -> OverlaySinkStatus {
        OverlaySinkStatus {
            connected: self.child.is_some() && self.failure.is_none(),
            revision: self.presenter.snapshot().revision,
            restart_used: self.restart_used,
            failure: self.failure.as_ref().map(OverlayProcessFailure::as_str),
        }
    }

    /// Flush and stop: drive the presenter once at the current time (the
    /// replacement gate admits what it can), publish the last scene, close
    /// the child (graceful bridge shutdown, then bounded kill/reap), and
    /// stop the bridge. Idempotent: later calls return the cached outcome.
    pub fn shutdown(&mut self) -> OverlaySinkShutdown {
        if let Some(outcome) = &self.shutdown {
            return outcome.clone();
        }
        let mut outcome = OverlaySinkShutdown::default();
        let now = (self.clock)();
        if self.presenter.poll(now)
            && let Err(error) = self.publish_snapshot()
        {
            outcome.publish_error = Some(error.to_string());
        }
        if let Some(mut child) = self.child.take() {
            let bridge = &self.bridge;
            let mut graceful = || {
                bridge
                    .broadcast_shutdown()
                    .map_err(|error| error.to_string())
            };
            outcome.child = Some(child.shutdown(Some(&mut graceful)));
        }
        if let Err(error) = self.bridge.stop() {
            outcome.bridge_error = Some(error.to_string());
        }
        self.shutdown = Some(outcome.clone());
        outcome
    }

    /// Refuse publishes once the owner is terminal or stopped.
    fn ensure_available(&self) -> Result<(), OverlaySinkError> {
        if self.shutdown.is_some() {
            return Err(OverlaySinkError::Unavailable("sink_shutdown"));
        }
        if self.failure.is_some() {
            return Err(OverlaySinkError::Unavailable("child_lost"));
        }
        Ok(())
    }

    /// Forward the current presenter scene to the bridge. Block expirations
    /// stay empty: the presenter owns TTL and republishes on expiry, so no
    /// send-time pruning is needed.
    fn publish_snapshot(&self) -> Result<(), OverlaySinkError> {
        self.bridge
            .replace_snapshot(self.presenter.snapshot().clone(), &HashMap::new())?;
        Ok(())
    }

    /// Launch and connect one supervised child with the per-run manifest.
    fn launch_child(&self) -> Result<OverlayChild, OverlaySinkError> {
        let spec = OverlayLaunchSpec {
            bridge_url: self.bridge.url().to_string(),
            session_token: self.bridge.session_token().clone(),
            overlay_instance_id: self.bridge.overlay_instance_id().to_string(),
            runtime_generation: self.bridge.runtime_generation(),
            app_version: self.config.app_version.clone(),
            locale: self.config.locale.clone(),
            log_dir: self.config.log_dir.clone(),
            log_level: self.config.log_level.clone(),
            manifest_dir: self.config.manifest_dir.clone(),
            extra_env: self.config.extra_env.clone(),
        };
        let mut child = OverlayChild::launch(&self.factory, self.config.process, &spec)?;
        let bridge = &self.bridge;
        let mut graceful = || {
            bridge
                .broadcast_shutdown()
                .map_err(|error| error.to_string())
        };
        child.wait_ready(Some(&mut graceful))?;
        Ok(child)
    }

    /// Observe one child step; terminal events and exits lose the child.
    fn service_child(&mut self) -> Result<(), OverlaySinkError> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        match child.poll(Duration::ZERO) {
            OverlayChildPoll::Idle => Ok(()),
            OverlayChildPoll::Event(message) => match message {
                OverlayChildMessage::StartupError(failure)
                | OverlayChildMessage::RuntimeError(failure) => {
                    let reason = failure
                        .failure_reason
                        .as_deref()
                        .and_then(OverlayFailureReason::from_reason_str)
                        .unwrap_or(OverlayFailureReason::Unknown);
                    self.lose_child(OverlayProcessFailure::ChildReported(reason))
                }
                // Readiness was consumed at startup; owner status and
                // shutdown controls carry no owner-level meaning here.
                _ => Ok(()),
            },
            OverlayChildPoll::Exited(_code) => {
                self.lose_child(OverlayProcessFailure::RuntimeCrashed)
            }
        }
    }

    /// The connected child is gone: tear it down, clear the scene for the
    /// detach with a strictly increasing revision, and spend the single
    /// bounded restart. A second loss is terminal.
    fn lose_child(&mut self, failure: OverlayProcessFailure) -> Result<(), OverlaySinkError> {
        if let Some(mut child) = self.child.take() {
            let bridge = &self.bridge;
            let mut graceful = || {
                bridge
                    .broadcast_shutdown()
                    .map_err(|error| error.to_string())
            };
            child.fail(failure.clone(), Some(&mut graceful));
        }
        self.presenter.clear_for_detach();
        if let Err(error) = self.publish_snapshot() {
            self.failure = Some(failure);
            return Err(error);
        }
        if self.restart_used {
            self.failure = Some(failure.clone());
            return Err(OverlaySinkError::Process(failure));
        }
        self.restart_used = true;
        match self.launch_child() {
            Ok(child) => {
                self.child = Some(child);
                Ok(())
            }
            Err(error) => {
                self.failure = Some(failure);
                Err(error)
            }
        }
    }
}

impl<F> Drop for OverlaySink<F>
where
    F: OverlayChildFactory,
{
    fn drop(&mut self) {
        // No graceful wait beyond the bounded child shutdown in Drop.
        self.shutdown();
    }
}

/// Map a completed self transcript into a presenter update, preserving the
/// source text and the translation outcome exactly.
pub fn self_final_update(
    utterance: &UtteranceTranscript,
    source_language: &str,
) -> SelfFinalUpdate {
    SelfFinalUpdate {
        utterance_id: utterance.utterance_id,
        text: utterance.report.text.clone(),
        source_language: source_language.to_string(),
        translation: translation_outcome(&utterance.translation),
    }
}

/// Map a completed peer transcript into a presenter update; the capture
/// epoch scopes the utterance identity across capture restarts.
pub fn peer_final_update(transcript: &PeerTranscript, source_language: &str) -> PeerFinalUpdate {
    PeerFinalUpdate {
        utterance_id: transcript.utterance_id,
        capture_epoch: transcript.capture_epoch,
        text: transcript.report.text.clone(),
        source_language: source_language.to_string(),
        translation: translation_outcome(&transcript.translation),
    }
}

/// Translation outcome mapping: disabled stays disabled, success keeps the
/// translated text and target language, and a total provider failure becomes
/// error-only presentation with a bounded sanitized message.
fn translation_outcome(
    translation: &Option<Result<UtteranceTranslation, TranslationError>>,
) -> TranslationOutcome {
    match translation {
        None => TranslationOutcome::Disabled,
        Some(Ok(translation)) => TranslationOutcome::Translated(OverlayTranslation {
            text: translation.text.clone(),
            target_language: translation.target_language.clone(),
        }),
        Some(Err(error)) => TranslationOutcome::Failed {
            sanitized_error: sanitize_overlay_error(&error.to_string()),
        },
    }
}

/// Bound one diagnostic string for overlay error echo; truncation is marked
/// so a shortened message is never mistaken for the complete one.
pub fn sanitize_overlay_error(message: &str) -> String {
    let mut chars = message.chars();
    let bounded: String = chars.by_ref().take(MAX_OVERLAY_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{bounded}…")
    } else {
        bounded
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::VecDeque;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    use crate::overlay_presenter::UpdateOutcome;
    use crate::overlay_process::{OverlayChildCounters, OverlayChildHandle, OverlaySpawn};
    use crate::overlay_protocol::{OverlayCapabilities, OverlayChannel, OverlayManifest};
    use crate::self_pipeline::UtteranceTranslation;
    use crate::transcribe::TranscriptionReport;
    use crate::translate::ProviderSlot;

    use super::*;

    // --- scripted child fakes ---------------------------------------------

    #[derive(Clone, Debug)]
    enum FakeExit {
        /// Exits once every queued event has been consumed.
        AfterEvents(i32),
        /// Exits only after `terminate`.
        OnTerminate(i32),
        /// Already exited.
        Exited(i32),
    }

    #[derive(Default)]
    struct FakeChildState {
        events: VecDeque<OverlayChildMessage>,
        exit: Option<FakeExit>,
        terminate_calls: u32,
    }

    /// A scripted child handle; the test drives its events and exit.
    #[derive(Clone, Default)]
    struct FakeChildHandle {
        shared: Arc<Mutex<FakeChildState>>,
    }

    impl FakeChildHandle {
        fn new(events: Vec<OverlayChildMessage>, exit: FakeExit) -> Self {
            let handle = Self::default();
            {
                let mut state = handle.lock();
                state.events = events.into();
                state.exit = Some(exit);
            }
            handle
        }

        fn lock(&self) -> MutexGuard<'_, FakeChildState> {
            self.shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn terminate_calls(&self) -> u32 {
            self.lock().terminate_calls
        }
    }

    impl OverlayChildHandle for FakeChildHandle {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }

        fn next_event(&mut self, timeout: Duration) -> Option<OverlayChildMessage> {
            let mut state = self.lock();
            if state.events.is_empty() {
                // Throttle the supervisor's poll loop like a blocking wait.
                drop(state);
                std::thread::sleep(timeout.min(Duration::from_millis(1)));
                return None;
            }
            state.events.pop_front()
        }

        fn drain_events(&mut self) -> Vec<OverlayChildMessage> {
            self.lock().events.drain(..).collect()
        }

        fn try_exit(&mut self) -> Option<i32> {
            let state = self.lock();
            match state.exit {
                Some(FakeExit::Exited(code)) => Some(code),
                Some(FakeExit::AfterEvents(code)) if state.events.is_empty() => Some(code),
                _ => None,
            }
        }

        fn terminate(&mut self) -> io::Result<()> {
            let mut state = self.lock();
            state.terminate_calls += 1;
            if let Some(FakeExit::OnTerminate(code)) = state.exit {
                state.exit = Some(FakeExit::Exited(code));
            }
            Ok(())
        }

        fn wait_exit(&mut self, _timeout: Duration) -> Option<i32> {
            self.try_exit()
        }

        fn finish_readers(&mut self) -> Result<(), OverlayProcessFailure> {
            Ok(())
        }

        fn counters(&self) -> OverlayChildCounters {
            OverlayChildCounters::default()
        }
    }

    /// A factory that vends scripted handles in order and counts spawns, so
    /// the restart bound is observable. Cloning shares the probe state.
    #[derive(Clone)]
    struct ScriptedFactory {
        handles: Arc<Mutex<VecDeque<FakeChildHandle>>>,
        spawns: Arc<AtomicU32>,
    }

    impl ScriptedFactory {
        fn new(handles: Vec<FakeChildHandle>) -> Self {
            Self {
                handles: Arc::new(Mutex::new(handles.into())),
                spawns: Arc::new(AtomicU32::new(0)),
            }
        }

        fn spawns(&self) -> u32 {
            self.spawns.load(Ordering::Relaxed)
        }
    }

    impl OverlayChildFactory for ScriptedFactory {
        fn prepare(&self, _manifest: &OverlayManifest) -> Result<PathBuf, OverlayProcessFailure> {
            Ok(PathBuf::from("fake-overlay.exe"))
        }

        fn spawn(
            &self,
            _request: &OverlaySpawn,
        ) -> Result<Box<dyn OverlayChildHandle + Send>, OverlayProcessFailure> {
            self.spawns.fetch_add(1, Ordering::Relaxed);
            self.handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .map(|handle| Box::new(handle) as Box<dyn OverlayChildHandle + Send>)
                .ok_or_else(|| OverlayProcessFailure::SpawnFailed("no scripted handle".into()))
        }
    }

    // --- helpers ----------------------------------------------------------

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hex-vrc-overlay-owner-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    const TEST_INSTANCE: &str = "overlay-test";

    fn test_config(dir: &Path) -> OverlaySinkConfig {
        OverlaySinkConfig {
            process: OverlayProcessConfig {
                startup_timeout: Duration::from_millis(300),
                graceful_shutdown_timeout: Duration::from_millis(120),
                kill_exit_timeout: Duration::from_millis(120),
            },
            presenter: OverlayPresenterConfig::default(),
            bridge: OverlayBridgeConfig {
                overlay_instance_id: Some(TEST_INSTANCE.to_string()),
                read_tick: Duration::from_millis(5),
                auth_timeout: Duration::from_secs(2),
                heartbeat_tick: Duration::from_millis(10),
                challenge_interval: Duration::from_millis(50),
                owner_health_timeout: Duration::from_millis(1500),
                acceptance_timeout: Duration::from_millis(500),
                ..OverlayBridgeConfig::default()
            },
            app_version: "0.1.0".to_string(),
            locale: "en".to_string(),
            log_level: "info".to_string(),
            manifest_dir: dir.join("data_user"),
            log_dir: dir.join("logs"),
            extra_env: Vec::new(),
        }
    }

    fn ready_event() -> OverlayChildMessage {
        OverlayChildMessage::OverlayReady {
            overlay_instance_id: TEST_INSTANCE.to_string(),
            runtime_generation: 1,
            capabilities: OverlayCapabilities::v16(),
        }
    }

    fn self_update(id: u64, text: &str, translation: TranslationOutcome) -> SelfFinalUpdate {
        SelfFinalUpdate {
            utterance_id: id,
            text: text.to_string(),
            source_language: "ko".to_string(),
            translation,
        }
    }

    fn peer_update(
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

    // --- mapping ----------------------------------------------------------

    fn transcript(
        id: u64,
        text: &str,
        translation: Option<Result<UtteranceTranslation, TranslationError>>,
    ) -> UtteranceTranscript {
        UtteranceTranscript {
            utterance_id: id,
            report: TranscriptionReport {
                text: text.into(),
                detected_language: Some("ko".into()),
                audio_seconds: 1.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            },
            translation,
        }
    }

    #[test]
    fn self_mapping_preserves_source_and_translation_roles() {
        let utterance = transcript(
            7,
            "안녕하세요",
            Some(Ok(UtteranceTranslation {
                text: "hello".into(),
                provider: ProviderSlot::Primary,
                target_language: "English".into(),
            })),
        );
        let update = self_final_update(&utterance, "ko");
        assert_eq!(update.utterance_id, 7);
        assert_eq!(update.text, "안녕하세요");
        assert_eq!(update.source_language, "ko");
        assert_eq!(
            update.translation,
            TranslationOutcome::Translated(OverlayTranslation {
                text: "hello".into(),
                target_language: "English".into(),
            })
        );

        let disabled = self_final_update(&transcript(8, "원문", None), "ko");
        assert_eq!(disabled.translation, TranslationOutcome::Disabled);
    }

    #[test]
    fn translation_failure_maps_to_bounded_error_only_presentation() {
        let utterance = transcript(
            1,
            "source",
            Some(Err(TranslationError::AllProvidersFailed {
                failures: Vec::new(),
            })),
        );
        let update = self_final_update(&utterance, "ko");
        let TranslationOutcome::Failed { sanitized_error } = update.translation else {
            panic!("expected error-only presentation");
        };
        assert!(sanitized_error.contains("all translation providers failed"));
        assert!(!sanitized_error.contains("source"));

        let long = sanitize_overlay_error(&"x".repeat(MAX_OVERLAY_ERROR_CHARS * 3));
        assert_eq!(long.chars().count(), MAX_OVERLAY_ERROR_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn peer_mapping_preserves_the_capture_epoch() {
        let peer = PeerTranscript {
            utterance_id: 9,
            capture_epoch: 3,
            report: TranscriptionReport {
                text: "peer source".into(),
                detected_language: Some("en".into()),
                audio_seconds: 1.0,
                decode_seconds: 0.0,
                real_time_factor: 0.0,
            },
            translation: Some(Ok(UtteranceTranslation {
                text: "번역".into(),
                provider: ProviderSlot::Backup,
                target_language: "Korean".into(),
            })),
        };
        let update = peer_final_update(&peer, "en");
        assert_eq!(update.utterance_id, 9);
        assert_eq!(update.capture_epoch, 3);
        assert_eq!(update.text, "peer source");
        assert_eq!(
            update.translation,
            TranslationOutcome::Translated(OverlayTranslation {
                text: "번역".into(),
                target_language: "Korean".into(),
            })
        );
    }

    // --- lifecycle --------------------------------------------------------

    #[test]
    fn startup_failure_stops_the_bridge_and_reports_the_reason() {
        let dir = test_dir("startup-failure");
        // The child exits 20 (OpenVR startup family) before any event.
        let handle = FakeChildHandle::new(vec![], FakeExit::Exited(20));
        let factory = ScriptedFactory::new(vec![handle]);
        let error = OverlaySink::start(factory, test_config(&dir))
            .err()
            .expect("must fail");
        assert!(
            matches!(error, OverlaySinkError::Process(_)),
            "unexpected: {error:?}"
        );
        assert!(error.to_string().contains("openvr"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publishes_map_into_the_bridge_scene() {
        let dir = test_dir("publish-mapping");
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(0));
        let factory = ScriptedFactory::new(vec![handle]);
        let mut sink = OverlaySink::start(factory, test_config(&dir)).expect("start");
        assert!(sink.status().connected);
        assert_eq!(sink.status().revision, 0);

        let receipt = sink
            .publish_self_transcript(
                &transcript(
                    7,
                    "안녕하세요",
                    Some(Ok(UtteranceTranslation {
                        text: "hello".into(),
                        provider: ProviderSlot::Primary,
                        target_language: "English".into(),
                    })),
                ),
                "ko",
            )
            .expect("publish self");
        assert_eq!(receipt.outcome, UpdateOutcome::Applied);
        assert!(receipt.scene_changed);

        sink.publish_peer(peer_update(9, 2, "peer source", translated("번역", "ko")))
            .expect("publish peer");

        let snapshot = sink.bridge.snapshot();
        assert_eq!(snapshot.revision, 2);
        assert_eq!(snapshot.blocks.len(), 2);
        let self_block = snapshot
            .blocks
            .iter()
            .find(|block| block.channel == OverlayChannel::SelfChannel)
            .expect("self block");
        assert_eq!(self_block.id, "self:7");
        assert_eq!(self_block.primary_text, "안녕하세요");
        assert_eq!(self_block.secondary_text, "hello");
        let peer_block = snapshot
            .blocks
            .iter()
            .find(|block| block.channel == OverlayChannel::Peer)
            .expect("peer block");
        assert_eq!(peer_block.id, "peer:2:9");
        assert_eq!(peer_block.primary_text, "번역");
        assert_eq!(peer_block.secondary_text, "peer source");

        let outcome = sink.shutdown();
        let receipt = outcome.child.as_ref().expect("child receipt");
        // The scripted child never answers the bridge shutdown, so the
        // bounded kill is expected here; the clean path is covered by the
        // real fake-child lifecycle test.
        assert!(receipt.exit_confirmed, "{receipt:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_pacing_admits_queued_updates_as_the_clock_advances() {
        let dir = test_dir("pacing");
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(0));
        let factory = ScriptedFactory::new(vec![handle]);
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let mut sink = OverlaySink::start_with_clock(
            factory,
            test_config(&dir),
            Box::new(move || clock_now.load(Ordering::Relaxed) as f64),
        )
        .expect("start");

        sink.publish_peer(peer_update(1, 0, "peer 1", TranslationOutcome::Disabled))
            .expect("peer 1");
        sink.publish_peer(peer_update(2, 0, "peer 2", TranslationOutcome::Disabled))
            .expect("peer 2");
        // The window is full and the shared anchor is t=0: the third peer
        // waits one replacement interval.
        let queued = sink
            .publish_peer(peer_update(3, 0, "peer 3", TranslationOutcome::Disabled))
            .expect("peer 3");
        assert_eq!(queued.outcome, UpdateOutcome::Queued);
        assert_eq!(sink.bridge.snapshot().blocks.len(), 2);

        now.store(2, Ordering::Relaxed);
        sink.poll().expect("poll");
        let snapshot = sink.bridge.snapshot();
        assert_eq!(snapshot.blocks.len(), 2);
        assert_eq!(snapshot.blocks[0].id, "peer:0:2");
        assert_eq!(snapshot.blocks[1].id, "peer:0:3");
        sink.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_death_restarts_once_and_never_loops() {
        let dir = test_dir("restart-bound");
        // Both children connect and then crash once their ready is consumed.
        let first = FakeChildHandle::new(vec![ready_event()], FakeExit::AfterEvents(1));
        let second = FakeChildHandle::new(vec![ready_event()], FakeExit::AfterEvents(1));
        let factory = ScriptedFactory::new(vec![first, second]);
        let probe = factory.clone();
        let mut sink = OverlaySink::start(factory, test_config(&dir)).expect("start");
        sink.publish_self(self_update(1, "one", TranslationOutcome::Disabled))
            .expect("publish");
        let revision_before = sink.status().revision;

        // First loss: the scene is cleared with a strictly increasing
        // revision and the single bounded restart connects a new child.
        sink.poll().expect("first loss restarts");
        assert_eq!(probe.spawns(), 2, "the bounded restart spawned once");
        assert!(sink.status().connected);
        assert!(sink.status().restart_used);
        assert_eq!(sink.status().failure, None);
        assert!(sink.status().revision > revision_before);
        assert!(sink.bridge.snapshot().blocks.is_empty());

        // Second loss: terminal, no third spawn, publishes are refused.
        let error = sink.poll().expect_err("second loss is terminal");
        assert!(
            matches!(error, OverlaySinkError::Process(_)),
            "unexpected: {error:?}"
        );
        assert_eq!(probe.spawns(), 2, "no third child is ever spawned");
        assert_eq!(sink.status().failure, Some("runtime_crashed"));
        assert!(!sink.status().connected);
        let publish_error = sink
            .publish_self(self_update(2, "two", TranslationOutcome::Disabled))
            .expect_err("publishes are refused");
        assert!(
            matches!(publish_error, OverlaySinkError::Unavailable("child_lost")),
            "unexpected: {publish_error:?}"
        );
        // No unbounded restart loop: further polls spawn nothing.
        sink.poll().expect("terminal poll is a no-op");
        sink.poll().expect("terminal poll is a no-op");
        assert_eq!(probe.spawns(), 2);
        let outcome = sink.shutdown();
        assert!(outcome.child.is_none(), "{outcome:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_restart_is_terminal() {
        let dir = test_dir("restart-fails");
        let first = FakeChildHandle::new(vec![ready_event()], FakeExit::AfterEvents(1));
        // The restart child exits 20 before readiness.
        let second = FakeChildHandle::new(vec![], FakeExit::Exited(20));
        let factory = ScriptedFactory::new(vec![first, second]);
        let mut sink = OverlaySink::start(factory, test_config(&dir)).expect("start");
        let error = sink.poll().expect_err("failed restart is terminal");
        assert!(
            matches!(error, OverlaySinkError::Process(_)),
            "unexpected: {error:?}"
        );
        assert_eq!(sink.status().failure, Some("runtime_crashed"));
        assert!(!sink.status().connected);
        sink.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_orders_the_child_before_the_bridge_and_is_idempotent() {
        let dir = test_dir("shutdown-order");
        let handle = FakeChildHandle::new(vec![ready_event()], FakeExit::OnTerminate(1));
        let probe = handle.clone();
        let factory = ScriptedFactory::new(vec![handle]);
        let mut sink = OverlaySink::start(factory, test_config(&dir)).expect("start");
        sink.publish_self(self_update(1, "one", TranslationOutcome::Disabled))
            .expect("publish");
        let manifest_path = sink
            .child
            .as_ref()
            .and_then(|child| child.manifest_path().map(Path::to_path_buf))
            .expect("manifest path");

        let outcome = sink.shutdown();
        let receipt = outcome.child.as_ref().expect("child receipt");
        // The graceful broadcast was issued while the bridge was still
        // accepting controls, so the child close preceded the bridge stop.
        assert_eq!(
            receipt.graceful_request,
            crate::overlay_process::GracefulRequestOutcome::Sent
        );
        // The scripted child never answers, so the bounded kill follows.
        assert!(receipt.forced, "{receipt:?}");
        assert_eq!(probe.terminate_calls(), 1);
        assert!(receipt.exit_confirmed);
        assert!(!manifest_path.exists(), "manifest removed at shutdown");
        // The bridge is stopped only after the child is reaped.
        assert!(sink.bridge.broadcast_shutdown().is_err());
        assert!(!outcome.is_clean(), "{outcome:?}");
        assert_eq!(outcome.errors().len(), 1);
        assert!(outcome.errors()[0].contains("shutdown_forced"));

        // Idempotent: a second shutdown returns the cached outcome, and
        // publishes after shutdown are refused.
        assert_eq!(sink.shutdown(), outcome);
        let error = sink
            .publish_self(self_update(2, "two", TranslationOutcome::Disabled))
            .expect_err("publishes after shutdown are refused");
        assert!(
            matches!(publish_error_reason(&error), Some("sink_shutdown")),
            "unexpected: {error:?}"
        );
        sink.poll().expect("poll after shutdown is a no-op");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn publish_error_reason(error: &OverlaySinkError) -> Option<&'static str> {
        match error {
            OverlaySinkError::Unavailable(reason) => Some(reason),
            _ => None,
        }
    }

    // --- real fake child through the packaged-shaped factory ---------------

    const ENV_FAKE_OVERLAY: &str = "HEX_VRC_FAKE_OVERLAY_CHILD";

    /// The fake-overlay-child example binary, built by `cargo test` alongside
    /// the test binaries (same discovery as `overlay_process` tests).
    fn fake_overlay_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("fake_overlay_child{}", std::env::consts::EXE_SUFFIX);
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("examples").join(&name);
            if candidate.exists() {
                return candidate;
            }
        }
        panic!(
            "the fake overlay example is not built; run the full `cargo test` (not --lib) so examples are built (test binary: {})",
            exe.display()
        );
    }

    #[test]
    fn real_fake_child_enabled_lifecycle_round_trip() {
        let _guard = crate::overlay_process::test_support::real_child_lock();
        let dir = test_dir("real-lifecycle");
        let mut config = test_config(&dir);
        config.process = OverlayProcessConfig {
            startup_timeout: Duration::from_secs(5),
            graceful_shutdown_timeout: Duration::from_secs(1),
            kill_exit_timeout: Duration::from_secs(1),
        };
        // The fake child reports the initial revision in its owner status;
        // keep the acceptance deadline out of this short test's way.
        config.bridge.acceptance_timeout = Duration::from_secs(30);
        config.extra_env = vec![(ENV_FAKE_OVERLAY.to_string(), "ready".to_string())];
        let factory = RealOverlayChildFactory::new(fake_overlay_exe());
        let mut sink = OverlaySink::start(factory, config).expect("start");
        assert!(sink.status().connected, "{:?}", sink.status());

        sink.publish_self(self_update(1, "안녕", translated("hello", "en")))
            .expect("publish self");
        sink.publish_peer(peer_update(
            2,
            1,
            "peer source",
            TranslationOutcome::Disabled,
        ))
        .expect("publish peer");
        sink.poll().expect("poll");
        let snapshot = sink.bridge.snapshot();
        assert_eq!(snapshot.blocks.len(), 2);
        assert_eq!(snapshot.blocks[0].primary_text, "안녕");
        assert_eq!(snapshot.blocks[0].secondary_text, "hello");
        assert_eq!(snapshot.blocks[1].primary_text, "peer source");

        let outcome = sink.shutdown();
        assert!(outcome.is_clean(), "{outcome:?}");
        let receipt = outcome.child.as_ref().expect("child receipt");
        assert!(receipt.graceful_completed, "{receipt:?}");
        assert_eq!(receipt.exit_code, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
