//! Sortformer-backed [`PipelineRuntime`] for real-time WAV or microphone
//! diarization display.
//!
//! This runtime owns only the diarization stage: it opens the audio source,
//! streams bounded PCM frames into an independent [`SortformerSession`], and
//! emits real `UtteranceDetected` + `AttributionUpdated` events carrying
//! arrival-ordered Sortformer slots and overlap metadata. It never guesses
//! registered identities and never fabricates transcript text; STT and
//! voice-detect jobs attach to the same `UtteranceId` stream separately.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::domain::{SpeakerAttribution, StreamId, UtteranceId};
use crate::paths::AppPaths;
use crate::ports::{
    AudioInputPort, AudioStream, AudioStreamConfig, CancellationToken, DiarizationConfig,
    DiarizationEvent, PCM_SAMPLE_RATE_HZ, PcmFrame, PipelineEvent, PipelineLaunchConfig,
    PipelineRuntime, PortError,
};
use crate::settings::{AudioSourceConfig, ComputeBackend};

use super::{SortformerPort, SortformerSession};

/// Chunk size pushed to Sortformer per audio callback (100 ms at 16 kHz).
pub const DEFAULT_PUSH_SAMPLES: usize = 1_600;

pub struct SortformerPipelineRuntime {
    port: SortformerPort,
    fixtures_dir: PathBuf,
    audio_input: Option<Box<dyn AudioInputPort>>,
    helper_env: Vec<(String, String)>,
    active: Option<ActiveRun>,
}

struct ActiveRun {
    cancelled: CancellationToken,
    shutdown_timeout: Duration,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SortformerPipelineRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SortformerPipelineRuntime")
            .field("port", &self.port)
            .field("fixtures_dir", &self.fixtures_dir)
            .field("running", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl SortformerPipelineRuntime {
    pub fn new(
        port: SortformerPort,
        paths: &AppPaths,
        audio_input: Option<Box<dyn AudioInputPort>>,
    ) -> Self {
        Self {
            port,
            fixtures_dir: paths.fixtures_dir.clone(),
            audio_input,
            helper_env: Vec::new(),
            active: None,
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_helper_env(mut self, helper_env: Vec<(String, String)>) -> Self {
        self.helper_env = helper_env;
        self
    }

    fn open_session(&self, launch: &PipelineLaunchConfig) -> Result<SortformerSession, PortError> {
        let spec = launch.settings.models.diarization.clone().ok_or_else(|| {
            PortError::InvalidConfiguration(
                "no verified Sortformer diarization model is configured".to_owned(),
            )
        })?;
        if launch.settings.native.backend == ComputeBackend::Vulkan
            && launch.settings.native.vulkan_device.is_none()
        {
            return Err(PortError::InvalidConfiguration(
                "select an exact Vulkan PCI device or explicitly choose CPU before starting"
                    .to_owned(),
            ));
        }
        self.port.open_session_with_env(
            &DiarizationConfig {
                stream_id: launch.stream_id,
                model: spec,
                backend: launch.settings.native.backend,
                vulkan_device: launch.settings.native.vulkan_device,
            },
            &CancellationToken::new(),
            &self.helper_env,
        )
    }

    fn open_audio(
        &self,
        launch: &PipelineLaunchConfig,
        cancelled: &CancellationToken,
    ) -> Result<Box<dyn AudioStream>, PortError> {
        let source = &launch.settings.audio.source;
        let fixture_path = match source {
            AudioSourceConfig::WavFixture { fixture_name } => {
                let path = self.fixtures_dir.join(fixture_name);
                if !path.is_file() {
                    return Err(PortError::InvalidConfiguration(format!(
                        "WAV fixture {fixture_name} was not found under var/fixtures"
                    )));
                }
                Some(path)
            }
            AudioSourceConfig::Microphone { .. } | AudioSourceConfig::SystemLoopback { .. } => None,
        };
        let config = AudioStreamConfig {
            stream_id: launch.stream_id,
            source: source.clone(),
            fixture_path,
            sample_rate_hz: PCM_SAMPLE_RATE_HZ,
        };
        config.validate()?;
        if let Some(audio_input) = &self.audio_input {
            return audio_input.open_stream(config, cancelled.clone());
        }
        match &config.fixture_path {
            Some(path) => Ok(Box::new(WavFixtureStream::open(
                path,
                launch.stream_id,
                cancelled.clone(),
            )?)),
            None => Err(PortError::Unavailable(
                "no microphone/loopback audio adapter is configured in this build".to_owned(),
            )),
        }
    }
}

impl PipelineRuntime for SortformerPipelineRuntime {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        if self.active.is_some() {
            return Err(PortError::InvalidConfiguration(
                "the Sortformer pipeline is already running".to_owned(),
            ));
        }
        if config.stream_id == StreamId(0) {
            return Err(PortError::InvalidConfiguration(
                "StreamId(0) is reserved for process-wide lifecycle events".to_owned(),
            ));
        }
        config
            .settings
            .validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        let cancelled = CancellationToken::new();
        // Open and verify the model + helper synchronously so startup errors
        // surface honestly before the UI transitions to Running.
        let mut session = self.open_session(&config)?;
        let mut audio = self.open_audio(&config, &cancelled)?;
        let shutdown_timeout = Duration::from_millis(config.settings.native.shutdown_timeout_ms);
        let max_events = config.settings.native.queue_capacity.max(1) * 4;
        let stream_id = config.stream_id;

        let worker_cancel = cancelled.clone();
        let worker = thread::Builder::new()
            .name("sortformer-pipeline".to_owned())
            .spawn(move || {
                run_pipeline(
                    &mut session,
                    &mut audio,
                    &events,
                    &worker_cancel,
                    max_events,
                );
                let _ = events.send(PipelineEvent::Stopped { stream_id });
            })
            .map_err(|_| PortError::Backend("could not start the Sortformer worker".to_owned()))?;

        self.active = Some(ActiveRun {
            cancelled,
            shutdown_timeout,
            worker: Some(worker),
        });
        Ok(())
    }

    /// Cancel the active run and wait up to `shutdown_timeout_ms` for the
    /// worker to finish. If an injected audio callback ignores cancellation
    /// and outlives the deadline, detach the handle rather than hanging stop
    /// or drop; late events carry the old `StreamId` and are discarded.
    fn stop(&mut self) -> Result<(), PortError> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        active.cancelled.cancel();
        if let Some(worker) = active.worker.take() {
            let deadline = Instant::now() + active.shutdown_timeout;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                drop(worker);
            }
        }
        Ok(())
    }
}

impl Drop for SortformerPipelineRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run_pipeline(
    session: &mut SortformerSession,
    audio: &mut Box<dyn AudioStream>,
    events: &mpsc::Sender<PipelineEvent>,
    cancelled: &CancellationToken,
    max_events: usize,
) {
    let stream_id = session.stream_id();
    if events.send(PipelineEvent::Started { stream_id }).is_err() {
        return;
    }
    let mut next_utterance = 1_u64;
    let mut pending: std::collections::BTreeMap<(u8, u64), UtteranceId> =
        std::collections::BTreeMap::new();
    loop {
        if cancelled.is_cancelled() {
            break;
        }
        match audio.read_frame() {
            Ok(Some(_)) if cancelled.is_cancelled() => break,
            Ok(Some(frame)) => {
                let pushed = match session.push_turns(&frame.samples) {
                    Ok(pushed) => pushed,
                    Err(error) => {
                        if !cancelled.is_cancelled() {
                            let _ = events.send(PipelineEvent::Error {
                                stream_id,
                                message: error.to_string(),
                            });
                        }
                        break;
                    }
                };
                if pushed.len() > max_events {
                    let _ = events.send(PipelineEvent::Error {
                        stream_id,
                        message: "Sortformer output exceeded the bounded event batch".to_owned(),
                    });
                    break;
                }
                emit_events(stream_id, pushed, events, &mut next_utterance, &mut pending);
            }
            Ok(None) => {
                match session.finish_turns() {
                    Ok(final_events) => {
                        emit_events(
                            stream_id,
                            final_events,
                            events,
                            &mut next_utterance,
                            &mut pending,
                        );
                    }
                    Err(error) if !cancelled.is_cancelled() => {
                        let _ = events.send(PipelineEvent::Error {
                            stream_id,
                            message: error.to_string(),
                        });
                    }
                    Err(_) => {}
                }
                break;
            }
            Err(error) => {
                if !cancelled.is_cancelled() {
                    let _ = events.send(PipelineEvent::Error {
                        stream_id,
                        message: error.to_string(),
                    });
                }
                break;
            }
        }
    }
}

fn emit_events(
    stream_id: StreamId,
    events: Vec<DiarizationEvent>,
    sender: &mpsc::Sender<PipelineEvent>,
    next_id: &mut u64,
    pending: &mut std::collections::BTreeMap<(u8, u64), UtteranceId>,
) {
    for event in events {
        let attribution = match event.attribution() {
            Ok(attribution) => attribution,
            Err(_) => SpeakerAttribution::Unknown,
        };
        let key = (
            event
                .active
                .first()
                .map_or(0, |activity| activity.slot.index()),
            event.span.start_ms,
        );
        let existing = if event.is_final {
            pending.remove(&key)
        } else {
            pending.get(&key).copied()
        };
        let id = existing.unwrap_or_else(|| {
            let id = UtteranceId(*next_id);
            *next_id = next_id.saturating_add(1);
            id
        });
        if event.span.end_ms.saturating_sub(event.span.start_ms) > 60_000 {
            continue;
        }
        let is_trailing = !event.is_final;
        if sender
            .send(PipelineEvent::UtteranceDetected {
                stream_id,
                id,
                span: event.span,
            })
            .is_err()
        {
            return;
        }
        if sender
            .send(PipelineEvent::AttributionUpdated {
                stream_id,
                id,
                attribution,
            })
            .is_err()
        {
            return;
        }
        if is_trailing {
            pending.insert(key, id);
        }
    }
}

// ---------------------------------------------------------------------------
// Canonical 16 kHz mono PCM16 RIFF/WAVE fixture stream (fallback when no
// AudioInputPort adapter is injected).
// ---------------------------------------------------------------------------

pub struct WavFixtureStream {
    reader: File,
    data_remaining: u64,
    stream_id: StreamId,
    sample_cursor: u64,
    cancelled: CancellationToken,
}

impl WavFixtureStream {
    pub fn open(
        path: &Path,
        stream_id: StreamId,
        cancelled: CancellationToken,
    ) -> Result<Self, PortError> {
        let mut reader = File::open(path)?;
        let mut riff = [0_u8; 12];
        reader.read_exact(&mut riff)?;
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err(PortError::InvalidConfiguration(
                "WAV fixture must be a RIFF/WAVE file".to_owned(),
            ));
        }
        let mut data_remaining = None;
        let mut fmt_ok = false;
        for _ in 0..64 {
            let mut chunk_header = [0_u8; 8];
            if reader.read_exact(&mut chunk_header).is_err() {
                break;
            }
            let size = u64::from(u32::from_le_bytes([
                chunk_header[4],
                chunk_header[5],
                chunk_header[6],
                chunk_header[7],
            ]));
            if &chunk_header[0..4] == b"fmt " {
                let mut fmt = [0_u8; 16];
                reader.read_exact(&mut fmt)?;
                let format = u16::from_le_bytes([fmt[0], fmt[1]]);
                let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
                let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
                if format != 1 || channels != 1 || rate != PCM_SAMPLE_RATE_HZ || bits != 16 {
                    return Err(PortError::InvalidConfiguration(
                        "WAV fixture must be 16 kHz mono 16-bit PCM".to_owned(),
                    ));
                }
                fmt_ok = true;
                if size > 16 {
                    io::copy(&mut reader.by_ref().take(size - 16), &mut io::sink())?;
                }
            } else if &chunk_header[0..4] == b"data" {
                if size == 0 || !size.is_multiple_of(2) {
                    return Err(PortError::InvalidConfiguration(
                        "WAV fixture data chunk has an invalid byte length".to_owned(),
                    ));
                }
                data_remaining = Some(size);
                break;
            } else {
                io::copy(&mut reader.by_ref().take(size), &mut io::sink())?;
            }
            if !size.is_multiple_of(2) {
                let mut pad = [0_u8; 1];
                let _ = reader.read(&mut pad);
            }
        }
        if !fmt_ok || data_remaining.is_none() {
            return Err(PortError::InvalidConfiguration(
                "WAV fixture is missing fmt or data chunks".to_owned(),
            ));
        }
        Ok(Self {
            reader,
            data_remaining: data_remaining.unwrap_or(0),
            stream_id,
            sample_cursor: 0,
            cancelled,
        })
    }
}

impl AudioStream for WavFixtureStream {
    fn read_frame(&mut self) -> Result<Option<PcmFrame>, PortError> {
        if self.cancelled.is_cancelled() {
            return Err(PortError::Cancelled);
        }
        if self.data_remaining == 0 {
            return Ok(None);
        }
        let samples = ((self.data_remaining / 2) as usize).min(DEFAULT_PUSH_SAMPLES);
        let mut bytes = vec![0_u8; samples * 2];
        self.reader.read_exact(&mut bytes)?;
        self.data_remaining -= (samples * 2) as u64;
        let mut pcm = Vec::with_capacity(samples);
        for pair in bytes.as_chunks::<2>().0 {
            pcm.push(f32::from(i16::from_le_bytes(*pair)) / 32_768.0);
        }
        let start_ms = (self.sample_cursor * 1_000) / u64::from(PCM_SAMPLE_RATE_HZ);
        self.sample_cursor += samples as u64;
        Ok(Some(PcmFrame {
            stream_id: self.stream_id,
            start_ms,
            samples: pcm,
        }))
    }

    fn cancel(&mut self) {
        self.cancelled.cancel();
    }
}
