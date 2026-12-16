//! Rust `HXSD` v1 adapter for the native Sortformer (Nemotron-3-Diarization)
//! helper.
//!
//! - Explicit backend selection: CPU only when `ComputeBackend::Cpu` is
//!   selected, or an exact Vulkan PCI device with no silent CPU fallback.
//! - Verified artifact identity before launch: exact byte count and SHA-256
//!   from `var/models`. Inference never downloads implicitly; preparation is a
//!   separate explicit [`crate::ports::ModelCatalogPort::prepare`] action.
//! - Independent stream sessions with exact frame/sample metadata, bounded
//!   command/audio queues, cancellation, timeouts, and kill+reap supervision.
//! - Segments and overlaps map into [`DiarizationEvent`] timestamps only:
//!   trailing `is_final = false` segments are preserved until flush, and no
//!   per-speaker tracks or registered identities are ever produced.

pub mod mapping;
pub mod model;
pub mod process;
pub mod protocol;
pub mod runtime;

#[cfg(test)]
mod tests;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::verify::{VerifyError, verify_file};
use crate::domain::{StreamId, UtteranceId};
use crate::ports::{
    CancellationToken, DiarizationConfig, DiarizationEvent, DiarizationPort, DiarizationSession,
    PcmFrame, PortError,
};
use crate::settings::{ComputeBackend, ModelRole};

use mapping::map_segments;
use process::{Outgoing, SortformerHelperProcess, encode_stream_command};
use protocol::{
    AudioReply, ControlReply, GetSegmentsCommand, MAX_LOOKAHEAD_SAMPLES, MAX_LOOKAHEAD_SAMPLES_I32,
    MAX_SEGMENT_HISTORY_SECONDS, MAX_SLICE_SAMPLES, SortformerModelInfo,
};

pub const SORTFORMER_HELPER_EXECUTABLE: &str = "prototype-1-sortformer-helper.exe";
const MAX_TRACKED_FINAL_EVENTS: usize = 8_192;

/// How the portable Sortformer helper executable is located.
///
/// Packaged builds look under `<install>/native/sortformer/` (so its pinned
/// ggml modules never collide with voice-detect.cpp's). Development builds
/// running from `target/<profile>/` also resolve the `CMake` build tree at
/// `native/sortformer_helper/build/`.
pub fn resolve_sortformer_helper(native_dir: &Path) -> PathBuf {
    let isolated = native_dir
        .join("sortformer")
        .join(SORTFORMER_HELPER_EXECUTABLE);
    if isolated.is_file() {
        return isolated;
    }
    let packaged = native_dir.join(SORTFORMER_HELPER_EXECUTABLE);
    if packaged.is_file() {
        return packaged;
    }
    if let Some(dev) = dev_sortformer_helper() {
        return dev;
    }
    packaged
}

fn dev_sortformer_helper() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    for ancestor in executable.ancestors().skip(1) {
        if ancestor.file_name().is_some_and(|name| name == "target") {
            let candidate = ancestor
                .parent()?
                .join("native")
                .join("sortformer_helper")
                .join("build")
                .join(SORTFORMER_HELPER_EXECUTABLE);
            return candidate.is_file().then_some(candidate);
        }
    }
    None
}

/// Thresholds passed to the native `get_segments` segmentation pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentThresholds {
    pub threshold: f32,
    pub neg_threshold: f32,
    pub min_speech_ms: u32,
    pub min_silence_ms: u32,
    pub speech_pad_ms: u32,
}

impl Default for SegmentThresholds {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            neg_threshold: -1.0,
            min_speech_ms: 100,
            // 350 ms tolerates short natural sentence pauses without
            // fragmenting a turn; the assembler still owns merge policy.
            min_silence_ms: 350,
            speech_pad_ms: 0,
        }
    }
}

impl SegmentThresholds {
    fn validate(&self) -> Result<(), SortformerError> {
        if !(0.01..=0.99).contains(&self.threshold)
            || !self.threshold.is_finite()
            || !(-1.0..=0.99).contains(&self.neg_threshold)
            || !self.neg_threshold.is_finite()
            || self.min_speech_ms > 60_000
            || self.min_silence_ms > 60_000
            || self.speech_pad_ms > 5_000
        {
            return Err(SortformerError::InvalidConfiguration(
                "Sortformer segment thresholds are outside the supported bounds".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Sortformer streaming slice/lookahead preset and segment-query parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct SortformerStreamConfig {
    /// 0 selects the model default (9 encoder frames = 720 ms); otherwise
    /// 1..=435,200 samples rounded up to 1,280-sample (80 ms) frames.
    pub slice_samples: u32,
    /// -1 selects the recommended lookahead for the slice; otherwise
    /// 0..=51,200 samples (0..=3,200 ms) rounded up to 1,280-sample frames.
    pub lookahead_samples: i32,
    /// Rolling per-stream probability history retained for `get_segments`.
    pub segment_history_seconds: u32,
    pub segmentation: SegmentThresholds,
}

impl Default for SortformerStreamConfig {
    fn default() -> Self {
        Self {
            slice_samples: 0,
            lookahead_samples: -1,
            segment_history_seconds: 600,
            segmentation: SegmentThresholds::default(),
        }
    }
}

impl SortformerStreamConfig {
    pub fn validate(&self) -> Result<(), SortformerError> {
        if self.slice_samples > MAX_SLICE_SAMPLES {
            return Err(SortformerError::InvalidConfiguration(format!(
                "slice_samples must be 0 or within 1..={MAX_SLICE_SAMPLES}"
            )));
        }
        if !(-1..=MAX_LOOKAHEAD_SAMPLES_I32).contains(&self.lookahead_samples) {
            return Err(SortformerError::InvalidConfiguration(format!(
                "lookahead_samples must be -1 or within 0..={MAX_LOOKAHEAD_SAMPLES}"
            )));
        }
        if !(1..=MAX_SEGMENT_HISTORY_SECONDS).contains(&self.segment_history_seconds) {
            return Err(SortformerError::InvalidConfiguration(
                "segment_history_seconds must be within 1..=3600".to_owned(),
            ));
        }
        self.segmentation.validate()
    }
}

/// Sanitized failures from the Sortformer adapter. Never carries raw audio,
/// transcript text, or native stderr content.
#[derive(Debug, thiserror::Error)]
pub enum SortformerError {
    #[error("Sortformer helper unavailable: {0}")]
    Unavailable(String),
    #[error("Sortformer operation cancelled")]
    Cancelled,
    #[error("Sortformer operation timed out: {0}")]
    Timeout(&'static str),
    #[error("Sortformer invalid configuration: {0}")]
    InvalidConfiguration(String),
    #[error("Sortformer helper {kind} ({code}): {message}", kind = if *.fatal { "fatal error" } else { "error" })]
    Rejected {
        code: String,
        message: String,
        fatal: bool,
    },
    #[error("Sortformer protocol failure: {0}")]
    Protocol(String),
}

impl SortformerError {
    pub const fn is_transport_fatal(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_)
                | Self::Protocol(_)
                | Self::Cancelled
                | Self::Rejected { fatal: true, .. }
        )
    }
}

impl From<SortformerError> for PortError {
    fn from(error: SortformerError) -> Self {
        match error {
            SortformerError::Unavailable(message) => PortError::Unavailable(message),
            SortformerError::Cancelled => PortError::Cancelled,
            SortformerError::Timeout(stage) => PortError::Timeout(stage.to_owned()),
            SortformerError::InvalidConfiguration(message) => {
                PortError::InvalidConfiguration(message)
            }
            SortformerError::Rejected { message, .. } | SortformerError::Protocol(message) => {
                PortError::Backend(message)
            }
        }
    }
}

impl From<PortError> for SortformerError {
    fn from(error: PortError) -> Self {
        match error {
            PortError::Cancelled => Self::Cancelled,
            PortError::InvalidConfiguration(message) => Self::InvalidConfiguration(message),
            PortError::Timeout(message) => {
                Self::Protocol(format!("operation timed out: {message}"))
            }
            PortError::Unavailable(message)
            | PortError::Backend(message)
            | PortError::Io(message) => Self::Protocol(message),
        }
    }
}

/// Shared Sortformer adapter implementing [`DiarizationPort`].
///
/// Each [`DiarizationPort::create_session`] verifies the configured model and
/// opens an independent stream inside one supervised native helper process.
pub struct SortformerPort {
    helper_exe: PathBuf,
    models_dir: PathBuf,
    helper_config: process::SortformerHelperConfig,
    stream_config: SortformerStreamConfig,
}

impl fmt::Debug for SortformerPort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SortformerPort")
            .field("helper_exe", &self.helper_exe)
            .field("models_dir", &self.models_dir)
            .field("helper_config", &self.helper_config)
            .field("stream_config", &self.stream_config)
            .finish()
    }
}

impl SortformerPort {
    pub fn new(
        helper_exe: impl Into<PathBuf>,
        models_dir: impl Into<PathBuf>,
        helper_config: process::SortformerHelperConfig,
        stream_config: SortformerStreamConfig,
    ) -> Result<Self, SortformerError> {
        helper_config.validate()?;
        stream_config.validate()?;
        Ok(Self {
            helper_exe: helper_exe.into(),
            models_dir: models_dir.into(),
            helper_config,
            stream_config,
        })
    }

    /// Portable constructor resolving the helper beside the installation root.
    pub fn portable(
        native_dir: &Path,
        models_dir: impl Into<PathBuf>,
    ) -> Result<Self, SortformerError> {
        Self::new(
            resolve_sortformer_helper(native_dir),
            models_dir,
            process::SortformerHelperConfig::default(),
            SortformerStreamConfig::default(),
        )
    }

    pub fn stream_config(&self) -> &SortformerStreamConfig {
        &self.stream_config
    }

    /// Open a concrete Sortformer session for callers that also want raw
    /// per-frame probabilities alongside the [`DiarizationSession`] timeline.
    pub fn open_session(
        &self,
        config: &DiarizationConfig,
        cancellation: &CancellationToken,
    ) -> Result<SortformerSession, PortError> {
        self.open_session_with_env(config, cancellation, &[])
    }

    #[doc(hidden)]
    pub fn open_session_with_env(
        &self,
        config: &DiarizationConfig,
        cancellation: &CancellationToken,
        extra_env: &[(String, String)],
    ) -> Result<SortformerSession, PortError> {
        if config.model.role != ModelRole::Diarization {
            return Err(PortError::InvalidConfiguration(
                "the model artifact is not configured for diarization".to_owned(),
            ));
        }
        config
            .model
            .validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        if matches!(config.backend, ComputeBackend::Vulkan) && config.vulkan_device.is_none() {
            return Err(PortError::InvalidConfiguration(
                "Vulkan diarization requires an exact PCI device selection".to_owned(),
            ));
        }
        cancellation.check()?;
        let model_path = self.models_dir.join(&config.model.local_filename);
        verify_file(&model_path, &config.model, &|| cancellation.is_cancelled()).map_err(
            |error| match error {
                VerifyError::Cancelled => PortError::Cancelled,
                VerifyError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    PortError::Unavailable(
                        "the diarization model is not prepared under var/models yet; download it explicitly first"
                            .to_owned(),
                    )
                }
                other => PortError::Backend(format!("diarization artifact verification failed: {other}")),
            },
        )?;

        let process = SortformerHelperProcess::launch_with_env(
            &self.helper_exe,
            &model_path,
            (config.backend, config.vulkan_device),
            &self.stream_config,
            &self.helper_config,
            cancellation,
            extra_env,
        )
        .map_err(PortError::from)?;
        let process = Arc::new(process);
        let native_stream_id = process.allocate_stream_id(&[]).map_err(PortError::from)?;
        match process.request(
            Outgoing::Control(
                encode_stream_command("create_stream", native_stream_id)
                    .map_err(PortError::from)?,
            ),
            Some(cancellation),
        ) {
            Ok(process::HelperReply::Control(ControlReply::StreamCreated(id)))
                if id == native_stream_id => {}
            Ok(_) => {
                return Err(PortError::Backend(
                    "unexpected reply to create_stream".to_owned(),
                ));
            }
            Err(error) => return Err(PortError::from(error)),
        }

        let info = process.info().clone();
        Ok(SortformerSession {
            process,
            stream_id: config.stream_id,
            native_stream_id,
            output_count: info.output_count,
            segmentation: self.stream_config.segmentation,
            next_frame: 0,
            emitted_final: std::collections::BTreeSet::new(),
            flushed: false,
            closed: false,
            info,
        })
    }
}

impl DiarizationPort for SortformerPort {
    fn create_session(
        &self,
        config: DiarizationConfig,
        cancellation: CancellationToken,
    ) -> Result<Box<dyn DiarizationSession>, PortError> {
        self.open_session(&config, &cancellation)
            .map(|session| Box::new(session) as Box<dyn DiarizationSession>)
    }
}

/// One independent Sortformer stream inside a supervised helper process.
pub struct SortformerSession {
    process: Arc<SortformerHelperProcess>,
    stream_id: StreamId,
    native_stream_id: u32,
    output_count: u32,
    segmentation: SegmentThresholds,
    next_frame: u64,
    emitted_final: std::collections::BTreeSet<(u8, u64, u64)>,
    flushed: bool,
    closed: bool,
    info: SortformerModelInfo,
}

impl fmt::Debug for SortformerSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SortformerSession")
            .field("stream_id", &self.stream_id)
            .field("native_stream_id", &self.native_stream_id)
            .field("next_frame", &self.next_frame)
            .field("flushed", &self.flushed)
            .finish_non_exhaustive()
    }
}

impl SortformerSession {
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    pub fn info(&self) -> &SortformerModelInfo {
        &self.info
    }

    pub fn next_frame(&self) -> u64 {
        self.next_frame
    }

    pub fn is_flushed(&self) -> bool {
        self.flushed
    }

    /// Push arbitrary-sized PCM and return the raw frame-major probabilities
    /// with exact frame/sample metadata, validating contiguous frame indices.
    pub fn push_samples(&mut self, samples: &[f32]) -> Result<AudioReply, SortformerError> {
        if self.flushed {
            return Err(SortformerError::Protocol(
                "stream was flushed; reset before pushing more audio".to_owned(),
            ));
        }
        let reply = match self.process.request(
            Outgoing::Push {
                stream_id: self.native_stream_id,
                samples: samples.to_vec(),
            },
            None,
        ) {
            Ok(process::HelperReply::Audio(reply)) => reply,
            Ok(_) => {
                self.process.abort();
                return Err(SortformerError::Protocol(
                    "unexpected control reply to audio push".to_owned(),
                ));
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = self.validate_reply(&reply) {
            self.resync_after_fault();
            return Err(error);
        }
        self.next_frame = self.next_frame.saturating_add(u64::from(reply.frame_count));
        Ok(reply)
    }

    /// Push PCM and return 1-to-1 native speaker turns plus explicit overlap
    /// intervals (newly finalized turns and still-growing trailing turns).
    pub fn push_turns(&mut self, samples: &[f32]) -> Result<Vec<DiarizationEvent>, PortError> {
        self.push_samples(samples).map_err(PortError::from)?;
        let segments = self.get_segments_reply().map_err(PortError::from)?;
        let events =
            mapping::map_native_turns(self.stream_id, &segments).map_err(PortError::from)?;
        Ok(self.drain_delta(events))
    }

    fn flush_native(&mut self) -> Result<(), PortError> {
        if self.flushed {
            return Ok(());
        }
        let reply = match self.process.request(
            Outgoing::Control(
                encode_stream_command("flush_stream", self.native_stream_id)
                    .map_err(PortError::from)?,
            ),
            None,
        ) {
            Ok(process::HelperReply::Audio(reply)) => reply,
            Ok(_) => {
                self.process.abort();
                return Err(PortError::Backend(
                    "unexpected control reply to flush_stream".to_owned(),
                ));
            }
            Err(error) => return Err(PortError::from(error)),
        };
        self.validate_reply(&reply).map_err(|error| {
            self.resync_after_fault();
            PortError::from(error)
        })?;
        if reply.output_count != self.output_count {
            self.resync_after_fault();
            return Err(PortError::Backend(
                "Sortformer flush changed the output channel count".to_owned(),
            ));
        }
        self.next_frame = self.next_frame.saturating_add(u64::from(reply.frame_count));
        self.flushed = true;
        Ok(())
    }

    /// Flush the zero-lookahead tail and return the newly finalized 1-to-1
    /// native turns and overlap intervals.
    pub fn flush_turns(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        self.flush_native()?;
        let segments = self.get_segments_reply().map_err(PortError::from)?;
        let events =
            mapping::map_native_turns(self.stream_id, &segments).map_err(PortError::from)?;
        Ok(self.drain_delta(events))
    }

    /// Flush, close the native stream, and return the final native turns.
    pub fn finish_turns(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        let events = self.flush_turns()?;
        self.close_native()?;
        Ok(events)
    }

    fn validate_reply(&self, reply: &AudioReply) -> Result<(), SortformerError> {
        if reply.stream_id != self.native_stream_id
            || reply.first_frame != self.next_frame
            || reply.output_count != self.output_count
        {
            return Err(SortformerError::Protocol(format!(
                "Sortformer frame gap or stream mismatch: expected frame {} on stream {}, got frame {} on stream {}",
                self.next_frame, self.native_stream_id, reply.first_frame, reply.stream_id
            )));
        }
        Ok(())
    }

    fn resync_after_fault(&mut self) {
        self.next_frame = 0;
        self.emitted_final.clear();
        self.flushed = false;
        if !self.closed && !self.process.is_aborted() {
            let reset = encode_stream_command("reset_stream", self.native_stream_id)
                .map_err(|_| ())
                .and_then(
                    |bytes| match self.process.request(Outgoing::Control(bytes), None) {
                        Ok(process::HelperReply::Control(ControlReply::StreamReset(id)))
                            if id == self.native_stream_id =>
                        {
                            Ok(())
                        }
                        _ => Err(()),
                    },
                );
            if reset.is_err() {
                self.process.abort();
            }
        }
    }

    /// Query the native segment/overlap response (including exact sample
    /// timestamps, mean/peak probabilities, and the trailing `final` flag).
    pub fn get_segments_reply(&self) -> Result<protocol::SegmentsReply, SortformerError> {
        let command = GetSegmentsCommand {
            kind: "get_segments",
            stream_id: self.native_stream_id,
            threshold: self.segmentation.threshold,
            neg_threshold: self.segmentation.neg_threshold,
            min_speech_ms: self.segmentation.min_speech_ms,
            min_silence_ms: self.segmentation.min_silence_ms,
            speech_pad_ms: self.segmentation.speech_pad_ms,
            max_segments: 256,
            clear: false,
        };
        let bytes = protocol::encode_json(&command)?;
        match self.process.request(Outgoing::Control(bytes), None)? {
            process::HelperReply::Control(ControlReply::Segments(segments)) => Ok(segments),
            _ => Err(SortformerError::Protocol(
                "unexpected reply to get_segments".to_owned(),
            )),
        }
    }

    fn query_events(&self) -> Result<Vec<DiarizationEvent>, PortError> {
        let segments = self.get_segments_reply().map_err(PortError::from)?;
        if segments.segments_truncated || segments.overlaps_truncated {
            return Err(PortError::Backend(
                "Sortformer segment history was truncated; narrow the history window".to_owned(),
            ));
        }
        map_segments(self.stream_id, &segments).map_err(PortError::from)
    }

    /// Emit newly finalized events plus any still-growing trailing events.
    /// Finalized events are tracked by `(slot, start_ms, end_ms)` so a
    /// still-growing earlier segment preceding a shorter finalized overlap
    /// segment is never re-emitted as a duplicate turn.
    fn drain_delta(&mut self, events: Vec<DiarizationEvent>) -> Vec<DiarizationEvent> {
        events
            .into_iter()
            .filter(|event| {
                if !event.is_final {
                    return true;
                }
                let slot = event
                    .active
                    .first()
                    .map_or(0, |activity| activity.slot.index());
                let key = (slot, event.span.start_ms, event.span.end_ms);
                if self.emitted_final.len() >= MAX_TRACKED_FINAL_EVENTS {
                    self.emitted_final.clear();
                }
                self.emitted_final.insert(key)
            })
            .collect()
    }

    fn close_native(&mut self) -> Result<(), PortError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let bytes = encode_stream_command("close_stream", self.native_stream_id)
            .map_err(PortError::from)?;
        match self.process.request(Outgoing::Control(bytes), None) {
            Ok(process::HelperReply::Control(ControlReply::StreamClosed(id)))
                if id == self.native_stream_id =>
            {
                Ok(())
            }
            Ok(_) => Err(PortError::Backend(
                "unexpected reply to close_stream".to_owned(),
            )),
            Err(error) => Err(PortError::from(error)),
        }
    }

    /// Utterance ID helper for pipeline adapters joining by monotonic IDs.
    pub fn utterance_id(&self, sequence: u64) -> UtteranceId {
        UtteranceId(sequence)
    }
}

impl DiarizationSession for SortformerSession {
    fn push_audio(&mut self, frame: PcmFrame) -> Result<Vec<DiarizationEvent>, PortError> {
        frame.validate()?;
        if frame.stream_id != self.stream_id {
            return Err(PortError::InvalidConfiguration(
                "PCM frame stream_id does not match the diarization session".to_owned(),
            ));
        }
        self.push_samples(&frame.samples).map_err(PortError::from)?;
        let events = self.query_events()?;
        Ok(self.drain_delta(events))
    }

    fn get_segments(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        self.query_events()
    }

    fn flush(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        self.flush_native()?;
        let events = self.query_events()?;
        Ok(self.drain_delta(events))
    }

    fn reset(&mut self) -> Result<(), PortError> {
        let bytes = encode_stream_command("reset_stream", self.native_stream_id)
            .map_err(PortError::from)?;
        match self.process.request(Outgoing::Control(bytes), None) {
            Ok(process::HelperReply::Control(ControlReply::StreamReset(id)))
                if id == self.native_stream_id =>
            {
                self.next_frame = 0;
                self.emitted_final.clear();
                self.flushed = false;
                Ok(())
            }
            Ok(_) => {
                self.process.abort();
                Err(PortError::Backend(
                    "unexpected reply to reset_stream".to_owned(),
                ))
            }
            Err(error) => {
                if !error.is_transport_fatal() {
                    self.resync_after_fault();
                }
                Err(PortError::from(error))
            }
        }
    }

    fn finish(&mut self) -> Result<Vec<DiarizationEvent>, PortError> {
        let events = self.flush()?;
        self.close_native()?;
        Ok(events)
    }
}

impl Drop for SortformerSession {
    fn drop(&mut self) {
        if !self.closed && !self.process.is_aborted() {
            let _ = self.close_native();
        }
    }
}
