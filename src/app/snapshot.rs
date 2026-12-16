//! Immutable, secret-free application snapshots rendered by the GUI.

use crate::app::notice::{AppNotice, NoticeCode};
use crate::domain::{SpeakerAttribution, SpeakerSlot, StreamId, TimeSpan, UtteranceId};
use crate::ports::{AudioDeviceInfo, ModelInstallState};
use crate::settings::{AppSettings, AudioSourceConfig, ModelRole, ProviderProtocol, ProviderSlot};

/// Structured speaker label so the GUI can localize every variant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpeakerLabel {
    Unknown,
    SlotOnly(SpeakerSlot),
    Uncertain(SpeakerSlot),
    Registered(String),
    Overlapping(Vec<SpeakerSlot>),
}

impl From<&SpeakerAttribution> for SpeakerLabel {
    fn from(attribution: &SpeakerAttribution) -> Self {
        match attribution {
            SpeakerAttribution::Unknown => Self::Unknown,
            SpeakerAttribution::SlotOnly { slot } => Self::SlotOnly(*slot),
            SpeakerAttribution::Uncertain { slot, .. } => Self::Uncertain(*slot),
            SpeakerAttribution::Registered(speaker) => {
                Self::Registered(speaker.display_name.clone())
            }
            SpeakerAttribution::Overlapping { active_slots, .. } => {
                Self::Overlapping(active_slots.clone())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipelinePhase {
    Idle,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl PipelinePhase {
    /// Whether background work is starting, running, or awaiting asynchronous
    /// shutdown. The GUI must keep polling and scheduling repaints throughout
    /// all three phases, including `Stopping` where `can_stop` is false.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Stopping => "Stopping",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PipelineSnapshot {
    pub phase: PipelinePhase,
    pub active_stream: Option<StreamId>,
    pub error: Option<AppNotice>,
    pub backend_label: String,
    pub can_start: bool,
    pub can_stop: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderSnapshot {
    pub slot: ProviderSlot,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub secret_name: String,
    pub secret_configured: bool,
    pub validation_error: Option<NoticeCode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelRoleInstall {
    pub role: ModelRole,
    pub install: Option<ModelInstallState>,
    pub preparing: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsSnapshot {
    pub schema_version: u32,
    pub settings: AppSettings,
    pub providers: Vec<ProviderSnapshot>,
    pub model_installs: Vec<ModelRoleInstall>,
    pub settings_writable: bool,
    pub secrets_writable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSnapshot {
    pub source: AudioSourceConfig,
    pub microphones: Vec<AudioDeviceInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerSummary {
    pub slot: SpeakerSlot,
    pub label: SpeakerLabel,
    pub last_confidence: Option<f32>,
    pub overlapping: bool,
    pub utterance_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UtteranceRow {
    pub id: UtteranceId,
    pub stream_id: StreamId,
    pub span: TimeSpan,
    pub speaker_label: SpeakerLabel,
    pub confidence: Option<f32>,
    pub overlapping: bool,
    pub uncertain: bool,
    pub source_text: String,
    pub translated_text: Option<String>,
    pub joined: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppSnapshot {
    pub revision: u64,
    pub pipeline: PipelineSnapshot,
    pub audio: AudioSnapshot,
    pub settings: SettingsSnapshot,
    pub speakers: Vec<SpeakerSummary>,
    pub utterances: Vec<UtteranceRow>,
    pub notices: Vec<AppNotice>,
}

impl AppSnapshot {
    /// Deterministic empty snapshot for GUI view-state tests.
    pub fn empty_for_test(settings: &AppSettings) -> Self {
        Self {
            revision: 0,
            pipeline: PipelineSnapshot {
                phase: PipelinePhase::Idle,
                active_stream: None,
                error: None,
                backend_label: settings.native.selected_device_label(),
                can_start: true,
                can_stop: false,
            },
            audio: AudioSnapshot {
                source: settings.audio.source.clone(),
                microphones: Vec::new(),
            },
            settings: SettingsSnapshot {
                schema_version: settings.schema_version,
                settings: settings.clone(),
                providers: Vec::new(),
                model_installs: Vec::new(),
                settings_writable: true,
                secrets_writable: true,
            },
            speakers: Vec::new(),
            utterances: Vec::new(),
            notices: Vec::new(),
        }
    }
}
