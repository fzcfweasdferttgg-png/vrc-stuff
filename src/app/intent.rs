//! Typed user intents. The GUI emits these values; it never mutates settings,
//! secrets, or pipeline state directly.

use crate::domain::UtteranceId;
use crate::locale::UiLanguage;
use crate::settings::{AppSettings, AudioSourceConfig, ModelRole, ModelSourceHost, SecretString};

#[derive(Clone, Debug, PartialEq)]
pub enum AppIntent {
    StartPipeline,
    StopPipeline,
    SelectAudioSource(AudioSourceConfig),
    RefreshAudioDevices,
    UpdateSettings(Box<AppSettings>),
    /// Select all three verified default artifact mappings (Sortformer,
    /// Whisper STT, and ECAPA-TDNN embeddings).
    SelectDefaultModels,
    /// Explicitly download and verify one role's configured model into
    /// `var/models` from the chosen mirror host.
    PrepareModel {
        role: ModelRole,
        host: ModelSourceHost,
    },
    /// Persist only the UI language over the saved settings, leaving any
    /// unsaved GUI draft and transient secret buffer untouched.
    SetUiLanguage(Option<UiLanguage>),
    SetProviderSecret {
        secret_name: String,
        value: SecretString,
    },
    ClearProviderSecret {
        secret_name: String,
    },
    DismissNotice(usize),
    /// Retained for future explicit utterance actions (e.g. retry translation).
    RetryTranslation(UtteranceId),
}
