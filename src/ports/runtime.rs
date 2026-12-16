use std::sync::mpsc;

use crate::domain::{
    RegisteredSpeaker, SpeakerAttribution, SpeakerSlot, StreamId, TimeSpan, UtteranceId,
};
use crate::settings::AppSettings;

use super::{PortError, VoiceEmbedding};

#[derive(Clone, Debug, PartialEq)]
pub struct PipelineLaunchConfig {
    /// Monotonically increasing run generation (`StreamId(1)`, `StreamId(2)`, …).
    /// Every event from this run must carry this ID so stale events from an
    /// earlier stopped run can be discarded after a restart.
    pub stream_id: StreamId,
    pub settings: AppSettings,
}

/// Events emitted by the pipeline runtime owner back to the application model.
///
/// Every run-scoped variant carries the run's [`StreamId`] generation. Results
/// join strictly by monotonic [`UtteranceId`]. `StreamId(0)` is reserved for
/// process-wide lifecycle events (`Error`/`Stopped`) that are not tied to one
/// input stream.
#[derive(Clone, Debug, PartialEq)]
pub enum PipelineEvent {
    Started {
        stream_id: StreamId,
    },
    UtteranceDetected {
        stream_id: StreamId,
        id: UtteranceId,
        span: TimeSpan,
    },
    /// Diarization or pre-decision speaker metadata. `Uncertain` here is not an
    /// explicit identity resolution and never joins an utterance on its own.
    AttributionUpdated {
        stream_id: StreamId,
        id: UtteranceId,
        attribution: SpeakerAttribution,
    },
    SttCompleted {
        stream_id: StreamId,
        id: UtteranceId,
        text: String,
    },
    EmbeddingCompleted {
        stream_id: StreamId,
        embedding: VoiceEmbedding,
    },
    IdentityMatched {
        stream_id: StreamId,
        id: UtteranceId,
        speaker: RegisteredSpeaker,
    },
    /// Explicit post-embedding decision that no registered identity matched
    /// above threshold. Resolves identity as uncertain without guessing.
    IdentityUnresolved {
        stream_id: StreamId,
        id: UtteranceId,
        slot: SpeakerSlot,
        best_confidence: Option<f32>,
    },
    TranslationCompleted {
        stream_id: StreamId,
        id: UtteranceId,
        text: String,
    },
    Error {
        stream_id: StreamId,
        message: String,
    },
    Stopped {
        stream_id: StreamId,
    },
}

/// Runtime boundary used by [`crate::app::AppCore`] to start and stop a
/// bounded pipeline session without owning native helpers inside the GUI.
pub trait PipelineRuntime: Send {
    fn start(
        &mut self,
        config: PipelineLaunchConfig,
        events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError>;

    /// Begin bounded shutdown of the active run. The runtime must emit
    /// `PipelineEvent::Stopped` carrying the run's exact `stream_id` once
    /// shutdown completes, either synchronously before returning `Ok(())` or
    /// asynchronously; `AppCore` keeps the run active while `Stopping` until
    /// that matching event arrives.
    fn stop(&mut self) -> Result<(), PortError>;
}

/// Honest foundation-build adapter: native Sortformer/STT/embedding helpers
/// are not linked or spawned yet, so starting reports a real error instead of
/// pretending diarization works.
#[derive(Debug, Default)]
pub struct UnavailablePipelineRuntime;

impl PipelineRuntime for UnavailablePipelineRuntime {
    fn start(
        &mut self,
        _config: PipelineLaunchConfig,
        _events: mpsc::Sender<PipelineEvent>,
    ) -> Result<(), PortError> {
        Err(PortError::Unavailable(
            "native Sortformer, voice-detect.cpp, and transcribe.cpp helper adapters are not integrated in this foundation build yet"
                .to_owned(),
        ))
    }

    fn stop(&mut self) -> Result<(), PortError> {
        Ok(())
    }
}
