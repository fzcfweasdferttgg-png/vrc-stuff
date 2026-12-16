//! Complete English, Russian, and Korean UI string catalog.

use crate::app::{NoticeCode, SpeakerLabel};
use crate::domain::SpeakerSlot;
use crate::locale::UiLanguage;
use crate::settings::{ComputeBackend, ProviderSlot, VulkanPciDevice};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextKey {
    AppTitle,
    Start,
    Stop,
    StartingShort,
    StateLabel,
    BackendLabel,
    InputLabel,
    DefaultMicrophone,
    RefreshMics,
    Settings,
    Language,
    SystemDefault,
    ThemeLabel,
    LightTheme,
    DarkTheme,
    PhaseIdle,
    PhaseStarting,
    PhaseRunning,
    PhaseStopping,
    PhaseFailed,
    Speakers,
    NoSpeakerActivity,
    Slot,
    Confidence,
    UtterancesUnit,
    TranscriptHeading,
    TranscriptSubtitle,
    TranscriptEmpty,
    ColId,
    ColTime,
    ColSpeaker,
    ColSource,
    ColTranslation,
    Transcribing,
    OverlapPreserved,
    UncertainIdentity,
    LabelUnknown,
    LabelUnidentified,
    LabelUncertain,
    LabelOverlap,
    PipelineErrorPrefix,
    ActionErrorPrefix,
    NoticePrefix,
    Dismiss,
    SectionAudio,
    MicRadio,
    MicHint,
    WavFixtureLabel,
    UseFixture,
    SectionBackend,
    VulkanPciLabel,
    NoSilentFallback,
    SectionModels,
    ModelDiarization,
    ModelStt,
    ModelEmbeddings,
    ModelNotConfigured,
    SectionTranslation,
    EnableTranslation,
    SourceLanguage,
    TargetLanguage,
    Primary,
    Backup,
    NoProviderConfigured,
    ConfigureProvider,
    RemoveProvider,
    ModelLabel,
    SecretEntryLabel,
    UnsavedRenameHint,
    ApiKeyHint,
    SaveApiKey,
    ClearApiKey,
    KeySavedStatus,
    KeyMissingStatus,
    SaveSettings,
    Close,
    UnsavedSettings,
    SelectDevicePrompt,
    ExplicitCpu,
    NoVulkanDevice,
    MissingFields,
    InvalidPciShort,
    ApiKeyRequiredShort,
    ProviderMustBeSavedShort,
    ModelUseNemotron,
    ModelDownload,
    ModelDownloading,
    ModelReadyShort,
    ModelUseDefaults,
    LoopbackRadio,
    LoopbackConsentLabel,
    LoopbackDeviceHint,
}

impl TextKey {
    pub const COUNT: usize = 92;
    pub const ALL: [Self; Self::COUNT] = [
        Self::AppTitle,
        Self::Start,
        Self::Stop,
        Self::StartingShort,
        Self::StateLabel,
        Self::BackendLabel,
        Self::InputLabel,
        Self::DefaultMicrophone,
        Self::RefreshMics,
        Self::Settings,
        Self::Language,
        Self::SystemDefault,
        Self::ThemeLabel,
        Self::LightTheme,
        Self::DarkTheme,
        Self::PhaseIdle,
        Self::PhaseStarting,
        Self::PhaseRunning,
        Self::PhaseStopping,
        Self::PhaseFailed,
        Self::Speakers,
        Self::NoSpeakerActivity,
        Self::Slot,
        Self::Confidence,
        Self::UtterancesUnit,
        Self::TranscriptHeading,
        Self::TranscriptSubtitle,
        Self::TranscriptEmpty,
        Self::ColId,
        Self::ColTime,
        Self::ColSpeaker,
        Self::ColSource,
        Self::ColTranslation,
        Self::Transcribing,
        Self::OverlapPreserved,
        Self::UncertainIdentity,
        Self::LabelUnknown,
        Self::LabelUnidentified,
        Self::LabelUncertain,
        Self::LabelOverlap,
        Self::PipelineErrorPrefix,
        Self::ActionErrorPrefix,
        Self::NoticePrefix,
        Self::Dismiss,
        Self::SectionAudio,
        Self::MicRadio,
        Self::MicHint,
        Self::WavFixtureLabel,
        Self::UseFixture,
        Self::SectionBackend,
        Self::VulkanPciLabel,
        Self::NoSilentFallback,
        Self::SectionModels,
        Self::ModelDiarization,
        Self::ModelStt,
        Self::ModelEmbeddings,
        Self::ModelNotConfigured,
        Self::SectionTranslation,
        Self::EnableTranslation,
        Self::SourceLanguage,
        Self::TargetLanguage,
        Self::Primary,
        Self::Backup,
        Self::NoProviderConfigured,
        Self::ConfigureProvider,
        Self::RemoveProvider,
        Self::ModelLabel,
        Self::SecretEntryLabel,
        Self::UnsavedRenameHint,
        Self::ApiKeyHint,
        Self::SaveApiKey,
        Self::ClearApiKey,
        Self::KeySavedStatus,
        Self::KeyMissingStatus,
        Self::SaveSettings,
        Self::Close,
        Self::UnsavedSettings,
        Self::SelectDevicePrompt,
        Self::ExplicitCpu,
        Self::NoVulkanDevice,
        Self::MissingFields,
        Self::InvalidPciShort,
        Self::ApiKeyRequiredShort,
        Self::ProviderMustBeSavedShort,
        Self::ModelUseNemotron,
        Self::ModelDownload,
        Self::ModelDownloading,
        Self::ModelReadyShort,
        Self::ModelUseDefaults,
        Self::LoopbackRadio,
        Self::LoopbackConsentLabel,
        Self::LoopbackDeviceHint,
    ];
}

pub fn tr(language: UiLanguage, key: TextKey) -> &'static str {
    let table = match language {
        UiLanguage::English => EN,
        UiLanguage::Russian => RU,
        UiLanguage::Korean => KO,
    };
    table[key as usize]
}

const EN: [&str; TextKey::COUNT] = [
    "prototype-1 - speaker-attributed translation",
    "Start",
    "Stop",
    "Starting...",
    "State",
    "Backend",
    "Input",
    "Default microphone",
    "Refresh mics",
    "Settings",
    "Language",
    "System default",
    "Theme",
    "Light",
    "Dark",
    "Idle",
    "Starting",
    "Running",
    "Stopping",
    "Failed",
    "Speakers",
    "No speaker activity yet.",
    "Slot",
    "Confidence",
    "utterances",
    "Speaker-attributed transcript",
    "Mixed 16 kHz mono audio; timestamps and overlap metadata only.",
    "No utterances yet. Configure models and a backend in Settings, then press Start.",
    "ID",
    "Time (ms)",
    "Speaker",
    "Source text",
    "Translation",
    "(transcribing...)",
    "overlap preserved",
    "uncertain identity",
    "unknown",
    "unidentified",
    "uncertain",
    "overlap",
    "Pipeline error",
    "Action error",
    "Notice",
    "Dismiss",
    "Audio source",
    "Microphone (default or selected device)",
    "Microphone device name (blank = system default)",
    "WAV fixture (var/fixtures/*.wav):",
    "Use fixture",
    "Native backend and device",
    "Vulkan PCI device (DDDD:BB:DD.F):",
    "No silent CPU fallback: Vulkan requires an exact device selection.",
    "Verified models (var/models)",
    "Diarization (Sortformer)",
    "Speech-to-text (transcribe.cpp)",
    "Embeddings (voice-detect.cpp)",
    "not configured (no bundled models)",
    "Translation provider (opt-in)",
    "Enable translation",
    "Source language:",
    "Target language:",
    "Primary",
    "Backup",
    "No provider configured.",
    "Configure provider",
    "Remove provider",
    "Model:",
    "Secret entry:",
    "Draft secret entry is unsaved; API key actions target saved entry:",
    "API key (plaintext JSON, redacted in logs)",
    "Save API key",
    "Clear API key",
    "Status: API key saved in var/config/secrets.json",
    "Status: no API key saved",
    "Save settings",
    "Close",
    "Unsaved settings",
    "Select Vulkan device",
    "CPU (explicit)",
    "no device selected",
    "Fill in required fields",
    "Invalid Vulkan PCI address",
    "API key must not be empty",
    "Configure and save this provider before managing its API key",
    "Use verified Nemotron-3-Diarization Q8_0",
    "Download / verify model",
    "Downloading verified model...",
    "verified and ready in var/models",
    "Use verified default models (all three)",
    "System loopback",
    "I acknowledge that whole-device loopback captures all system playback and can cause self-echo; use headphones",
    "Default output device (or friendly name)",
];

const RU: [&str; TextKey::COUNT] = [
    "prototype-1 - перевод с атрибуцией спикеров",
    "Старт",
    "Стоп",
    "Запуск...",
    "Состояние",
    "Бэкенд",
    "Вход",
    "Микрофон по умолчанию",
    "Обновить микрофоны",
    "Настройки",
    "Язык",
    "Системный",
    "Тема",
    "Светлая",
    "Тёмная",
    "Ожидание",
    "Запуск",
    "Работает",
    "Остановка",
    "Ошибка",
    "Спикеры",
    "Пока нет активности спикеров.",
    "Слот",
    "Уверенность",
    "реплик",
    "Транскрипт с атрибуцией спикеров",
    "Смешанный монозвук 16 кГц; только метки времени и перекрытия.",
    "Пока нет реплик. Настройте модели и бэкенд в настройках, затем нажмите «Старт».",
    "ID",
    "Время (мс)",
    "Спикер",
    "Исходный текст",
    "Перевод",
    "(распознавание...)",
    "перекрытие сохранено",
    "неопределённый спикер",
    "неизвестно",
    "без идентификации",
    "неопределён",
    "перекрытие",
    "Ошибка конвейера",
    "Ошибка действия",
    "Уведомление",
    "Скрыть",
    "Источник звука",
    "Микрофон (по умолчанию или выбранное устройство)",
    "Имя микрофона (пусто = по умолчанию)",
    "WAV-фикстура (var/fixtures/*.wav):",
    "Использовать",
    "Нативный бэкенд и устройство",
    "PCI-устройство Vulkan (DDDD:BB:DD.F):",
    "Без скрытого отката на ЦП: для Vulkan нужно точно выбрать устройство.",
    "Проверенные модели (var/models)",
    "Диаризация (Sortformer)",
    "Распознавание речи (transcribe.cpp)",
    "Эмбеддинги (voice-detect.cpp)",
    "не настроена (модели не встроены)",
    "Провайдер перевода (опционально)",
    "Включить перевод",
    "Исходный язык:",
    "Язык перевода:",
    "Основной",
    "Резервный",
    "Провайдер не настроен.",
    "Настроить провайдера",
    "Удалить провайдера",
    "Модель:",
    "Запись ключа:",
    "Имя ключа в черновике не сохранено; действия применяются к сохранённой записи:",
    "API-ключ (JSON в открытом виде, скрыт в логах)",
    "Сохранить ключ",
    "Удалить ключ",
    "Статус: API-ключ сохранён в var/config/secrets.json",
    "Статус: API-ключ не сохранён",
    "Сохранить настройки",
    "Закрыть",
    "Есть несохранённые изменения",
    "Выбрать устройство Vulkan",
    "ЦП (явно)",
    "устройство не выбрано",
    "Заполните обязательные поля",
    "Неверный адрес Vulkan PCI",
    "API-ключ не должен быть пустым",
    "Сначала настройте и сохраните провайдера, затем управляйте его API-ключом",
    "Выбрать Nemotron-3-Diarization Q8_0",
    "Скачать / проверить модель",
    "Загрузка проверенной модели...",
    "проверена и готова в var/models",
    "Выбрать проверенные модели по умолчанию (все три)",
    "Системный loopback",
    "Я понимаю, что loopback захватывает всё воспроизведение системы и может вызвать самоэхо; используйте наушники",
    "Устройство вывода по умолчанию (или имя)",
];

const KO: [&str; TextKey::COUNT] = [
    "prototype-1 - 화자별 번역",
    "시작",
    "중지",
    "시작 중...",
    "상태",
    "백엔드",
    "입력",
    "기본 마이크",
    "마이크 새로고침",
    "설정",
    "언어",
    "시스템 기본값",
    "테마",
    "라이트",
    "다크",
    "대기",
    "시작 중",
    "실행 중",
    "중지 중",
    "오류",
    "화자",
    "아직 화자 활동이 없습니다.",
    "슬롯",
    "신뢰도",
    "발화",
    "화자별 전사",
    "혼합 16 kHz 모노 오디오; 타임스탬프 및 겹침 메타데이터만 사용합니다.",
    "아직 발화가 없습니다. 설정에서 모델과 백엔드를 구성한 후 시작을 누르세요.",
    "ID",
    "시간 (ms)",
    "화자",
    "원본 텍스트",
    "번역",
    "(전사 중...)",
    "겹침 유지됨",
    "불확실한 화자",
    "알 수 없음",
    "미확인",
    "불확실",
    "겹침",
    "파이프라인 오류",
    "작업 오류",
    "알림",
    "닫기",
    "오디오 소스",
    "마이크 (기본값 또는 선택한 장치)",
    "마이크 장치 이름 (비우면 시스템 기본값)",
    "WAV 픽스처 (var/fixtures/*.wav):",
    "사용",
    "네이티브 백엔드 및 장치",
    "Vulkan PCI 장치 (DDDD:BB:DD.F):",
    "자동 CPU 대체 없음: Vulkan은 정확한 장치 선택이 필요합니다.",
    "검증된 모델 (var/models)",
    "화자 분리 (Sortformer)",
    "음성-텍스트 (transcribe.cpp)",
    "임베딩 (voice-detect.cpp)",
    "구성되지 않음 (번들 모델 없음)",
    "번역 제공자 (선택 사항)",
    "번역 활성화",
    "원본 언어:",
    "대상 언어:",
    "기본",
    "백업",
    "구성된 제공자가 없습니다.",
    "제공자 구성",
    "제공자 제거",
    "모델:",
    "비밀 키 항목:",
    "초안 비밀 키 이름이 저장되지 않았습니다. API 키 작업은 저장된 항목을 대상으로 합니다:",
    "API 키 (평문 JSON, 로그에서 마스킹됨)",
    "API 키 저장",
    "API 키 삭제",
    "상태: API 키가 var/config/secrets.json에 저장됨",
    "상태: 저장된 API 키 없음",
    "설정 저장",
    "닫기",
    "저장되지 않은 설정",
    "Vulkan 장치 선택",
    "CPU (명시적)",
    "장치가 선택되지 않음",
    "필수 항목을 입력하세요",
    "잘못된 Vulkan PCI 주소",
    "API 키를 입력해야 합니다",
    "API 키를 관리하려면 먼저 이 제공자를 구성하고 저장하세요",
    "검증된 Nemotron-3-Diarization Q8_0 사용",
    "모델 다운로드 / 검증",
    "검증된 모델 다운로드 중...",
    "var/models에서 검증 완료 및 사용 준비됨",
    "검증된 기본 모델 사용 (3개 모두)",
    "시스템 루프백",
    "전체 시스템 재생 오디오를 캡처하며 자기 에코가 발생할 수 있음을 확인합니다. 헤드폰을 사용하세요",
    "기본 출력 장치 (또는 친숙한 이름)",
];

pub fn phase_text(language: UiLanguage, phase: crate::app::PipelinePhase) -> &'static str {
    use crate::app::PipelinePhase;
    tr(
        language,
        match phase {
            PipelinePhase::Idle => TextKey::PhaseIdle,
            PipelinePhase::Starting => TextKey::PhaseStarting,
            PipelinePhase::Running => TextKey::PhaseRunning,
            PipelinePhase::Stopping => TextKey::PhaseStopping,
            PipelinePhase::Failed => TextKey::PhaseFailed,
        },
    )
}

pub fn slot_list(slots: &[SpeakerSlot]) -> String {
    slots
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("+")
}

pub fn speaker_label(language: UiLanguage, label: &SpeakerLabel) -> String {
    match label {
        SpeakerLabel::Unknown => tr(language, TextKey::LabelUnknown).to_owned(),
        SpeakerLabel::SlotOnly(slot) => {
            format!("{slot} ({})", tr(language, TextKey::LabelUnidentified))
        }
        SpeakerLabel::Uncertain(slot) => {
            format!("{slot} ({})", tr(language, TextKey::LabelUncertain))
        }
        SpeakerLabel::Registered(name) => name.clone(),
        SpeakerLabel::Overlapping(slots) => {
            format!(
                "{} ({})",
                tr(language, TextKey::LabelOverlap),
                slot_list(slots)
            )
        }
    }
}

pub fn provider_slot_label(language: UiLanguage, slot: ProviderSlot) -> &'static str {
    tr(
        language,
        match slot {
            ProviderSlot::Primary => TextKey::Primary,
            ProviderSlot::Backup => TextKey::Backup,
        },
    )
}

pub fn backend_summary(
    language: UiLanguage,
    backend: ComputeBackend,
    device: Option<VulkanPciDevice>,
) -> String {
    match backend {
        ComputeBackend::Cpu => tr(language, TextKey::ExplicitCpu).to_owned(),
        ComputeBackend::Vulkan => match device {
            Some(pci) => format!("Vulkan {pci}"),
            None => format!("Vulkan ({})", tr(language, TextKey::NoVulkanDevice)),
        },
    }
}

/// Localize every structured notice/error category. Dynamic English detail is
/// only shown as a parenthetical suffix for categories that carry an exact
/// identifier (such as a fixture name or timeout duration), never for secrets.
impl NoticeCode {
    pub const COUNT: usize = 29;
    const fn index(self) -> usize {
        match self {
            Self::PipelineUnavailable => 0,
            Self::VulkanDeviceRequired => 1,
            Self::ModelsMissing => 2,
            Self::FixtureMissing => 3,
            Self::AlreadyActive => 4,
            Self::NotRunning => 5,
            Self::StopBeforeSourceChange => 6,
            Self::AudioAdapterUnavailable => 7,
            Self::TranslationAdapterUnavailable => 8,
            Self::ShutdownTimeout => 9,
            Self::InvalidIdentityConfidence => 10,
            Self::SettingsRecovered => 11,
            Self::SettingsReadOnly => 12,
            Self::SecretsReadOnly => 13,
            Self::SecretsInvalid => 14,
            Self::SecretEmpty => 15,
            Self::SecretNameInvalid => 16,
            Self::ProviderUrlInvalid => 17,
            Self::ProviderModelInvalid => 18,
            Self::ProviderTimeoutInvalid => 19,
            Self::ProviderTokensInvalid => 20,
            Self::PciDeviceInvalid => 21,
            Self::FixtureNameInvalid => 22,
            Self::MicrophoneNameInvalid => 23,
            Self::SettingsLimitInvalid => 24,
            Self::SettingsInvalid => 25,
            Self::LoopbackConsentRequired => 26,
            Self::OperationFailed => 27,
            Self::RuntimeFailed => 28,
        }
    }
}
const NOTICE_TABLE: [(&str, &str, &str); NoticeCode::COUNT] = [
    // PipelineUnavailable
    (
        "Native diarization, embedding, and STT helpers are not integrated in this build yet.",
        "Нативные модули диаризации, эмбеддингов и распознавания ещё не интегрированы в этой сборке.",
        "네이티브 화자 분리, 임베딩 및 STT 도우미가 아직 이 빌드에 통합되지 않았습니다.",
    ),
    // VulkanDeviceRequired
    (
        "Select an exact Vulkan PCI device or explicitly choose CPU before starting.",
        "Перед запуском выберите точное PCI-устройство Vulkan или явно укажите ЦП.",
        "시작하기 전에 정확한 Vulkan PCI 장치를 선택하거나 CPU를 명시적으로 선택하세요.",
    ),
    // ModelsMissing
    (
        "No verified model is configured for one or more required stages (diarization, STT, embeddings).",
        "Для одного или нескольких этапов (диаризация, STT, эмбеддинги) не задана проверенная модель.",
        "필수 단계(화자 분리, STT, 임베딩) 중 하나 이상에 검증된 모델이 구성되지 않았습니다.",
    ),
    // FixtureMissing
    (
        "The selected WAV fixture was not found under var/fixtures.",
        "Выбранная WAV-фикстура не найдена в var/fixtures.",
        "선택한 WAV 픽스처를 var/fixtures에서 찾을 수 없습니다.",
    ),
    // AlreadyActive
    (
        "The pipeline is already starting, running, or stopping.",
        "Конвейер уже запускается, работает или останавливается.",
        "파이프라인이 이미 시작 중, 실행 중 또는 중지 중입니다.",
    ),
    // NotRunning
    (
        "The pipeline is not currently running.",
        "Конвейер сейчас не запущен.",
        "파이프라인이 현재 실행 중이 아닙니다.",
    ),
    // StopBeforeSourceChange
    (
        "Stop the pipeline before changing the audio source.",
        "Остановите конвейер перед сменой источника звука.",
        "오디오 소스를 변경하기 전에 파이프라인을 중지하세요.",
    ),
    // AudioAdapterUnavailable
    (
        "Native microphone enumeration (CPAL adapter) is not integrated in this build yet.",
        "Нативный перечень микрофонов (адаптер CPAL) ещё не интегрирован в этой сборке.",
        "네이티브 마이크 열거(CPAL 어댑터)가 아직 이 빌드에 통합되지 않았습니다.",
    ),
    // TranslationAdapterUnavailable
    (
        "The translation provider adapter is not integrated in this build yet.",
        "Адаптер провайдера перевода ещё не интегрирован в этой сборке.",
        "번역 제공자 어댑터가 아직 이 빌드에 통합되지 않았습니다.",
    ),
    // ShutdownTimeout
    (
        "Pipeline shutdown timed out before the native worker confirmed Stopped.",
        "Время остановки конвейера истекло до подтверждения Stopped от нативного процесса.",
        "네이티브 작업자가 Stopped를 확인하기 전에 파이프라인 중지 시간이 초과되었습니다.",
    ),
    // InvalidIdentityConfidence
    (
        "An identity result with an invalid confidence value was discarded.",
        "Результат идентификации с недопустимой уверенностью отклонён.",
        "신뢰도 값이 잘못된 화자 식별 결과가 무시되었습니다.",
    ),
    // SettingsRecovered
    (
        "Invalid settings were backed up and replaced with recovered defaults.",
        "Повреждённые настройки сохранены в резервную копию и заменены значениями по умолчанию.",
        "손상된 설정이 백업되고 복구된 기본값으로 대천되었습니다.",
    ),
    // SettingsReadOnly
    (
        "Settings could not be read or recovered and are read-only.",
        "Настройки не удалось прочитать или восстановить; они доступны только для чтения.",
        "설정을 읽거나 복구할 수 없어 읽기 전용입니다.",
    ),
    // SecretsReadOnly
    (
        "The secrets file could not be read and is read-only to avoid overwriting keys.",
        "Файл секретов не удалось прочитать; запись запрещена во избежание потери ключей.",
        "비밀 키 파일을 읽을 수 없어 키 덮어쓰기를 방지하기 위해 읽기 전용입니다.",
    ),
    // SecretsInvalid
    (
        "The secrets file is invalid or unsupported; refusing to overwrite it.",
        "Файл секретов повреждён или имеет неподдерживаемую версию; перезапись запрещена.",
        "비밀 키 파일이 손상되었거나 지원되지 않는 버전입니다. 덮어쓰기가 거부되었습니다.",
    ),
    // SecretEmpty
    (
        "The API key must not be empty.",
        "API-ключ не должен быть пустым.",
        "API 키는 비어 있을 수 없습니다.",
    ),
    // SecretNameInvalid
    (
        "The secret entry name is invalid.",
        "Недопустимое имя записи секрета.",
        "비밀 키 항목 이름이 잘못되었습니다.",
    ),
    // ProviderUrlInvalid
    (
        "The provider base URL must use HTTPS (or HTTP on loopback only) without surrounding spaces.",
        "URL провайдера должен использовать HTTPS (или HTTP только на loopback) без пробелов по краям.",
        "제공자 기본 URL은 앞뒤 공백 없이 HTTPS(또는 loopback에서만 HTTP)를 사용해야 합니다.",
    ),
    // ProviderModelInvalid
    (
        "The provider model name is empty or has surrounding whitespace.",
        "Имя модели провайдера пустое или содержит пробелы по краям.",
        "제공자 모델 이름이 비어 있거나 앞뒤에 공백이 있습니다.",
    ),
    // ProviderTimeoutInvalid
    (
        "The provider timeout is outside the allowed range (100..=120000 ms).",
        "Тайм-аут провайдера вне допустимого диапазона (100..=120000 мс).",
        "제공자 시간 제한이 허용 범위(100..=120000ms)를 벗어났습니다.",
    ),
    // ProviderTokensInvalid
    (
        "Provider max_tokens is outside the allowed range (1..=65536).",
        "max_tokens провайдера вне допустимого диапазона (1..=65536).",
        "제공자 max_tokens가 허용 범위(1..=65536)를 벗어났습니다.",
    ),
    // PciDeviceInvalid
    (
        "The Vulkan PCI device address must be in DDDD:BB:DD.F form (for example 0000:03:00.0).",
        "Адрес PCI-устройства Vulkan должен быть в формате DDDD:BB:DD.F (например, 0000:03:00.0).",
        "Vulkan PCI 장치 주소는 DDDD:BB:DD.F 형식(예: 0000:03:00.0)이어야 합니다.",
    ),
    // FixtureNameInvalid
    (
        "A WAV fixture must be a plain .wav file name under var/fixtures.",
        "WAV-фикстура должна быть простым именем файла .wav в var/fixtures.",
        "WAV 픽스처는 var/fixtures 아래의 일반 .wav 파일 이름이어야 합니다.",
    ),
    // MicrophoneNameInvalid
    (
        "The microphone device name must not be blank or contain control characters.",
        "Имя микрофона не должно быть пустым или содержать управляющие символы.",
        "마이크 장치 이름은 비어 있거나 제어 문자를 포함할 수 없습니다.",
    ),
    // SettingsLimitInvalid
    (
        "One or more settings values are outside their allowed bounds.",
        "Одно или несколько значений настроек выходят за допустимые границы.",
        "하나 이상의 설정 값이 허용 범위를 벗어났습니다.",
    ),
    // SettingsInvalid
    (
        "The settings file contains invalid data.",
        "Файл настроек содержит некорректные данные.",
        "설정 파일에 잘못된 데이터가 포함되어 있습니다.",
    ),
    // OperationFailed
    (
        "The operation could not be completed.",
        "Не удалось выполнить операцию.",
        "작업을 완료할 수 없습니다.",
    ),
    // RuntimeFailed
    (
        "The native runtime reported an error.",
        "Нативная среда выполнения сообщила об ошибке.",
        "네이티브 런타임에서 오류가 보고되었습니다.",
    ),
    // LoopbackConsentRequired
    (
        "System loopback requires explicit acknowledgement of whole-device capture and self-echo risk.",
        "Для системного loopback требуется явное подтверждение захвата всего аудио и риска самоэха.",
        "시스템 루프백을 사용하려면 전체 장치 캡처 및 자기 에코 위험에 대한 명시적 동의가 필요합니다.",
    ),
];

pub fn notice_text(language: UiLanguage, code: NoticeCode, detail: &str) -> String {
    let (en, ru, ko) = NOTICE_TABLE[code.index()];
    let localized = match language {
        UiLanguage::English => en,
        UiLanguage::Russian => ru,
        UiLanguage::Korean => ko,
    };
    if matches!(
        code,
        NoticeCode::FixtureMissing | NoticeCode::ShutdownTimeout
    ) && !detail.is_empty()
    {
        format!("{localized} ({detail})")
    } else {
        localized.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_and_notice_has_nonempty_text_for_all_locales() {
        for language in UiLanguage::ALL {
            for key in TextKey::ALL {
                assert!(!tr(language, key).trim().is_empty(), "empty key {key:?}");
            }
            for code in NoticeCode::ALL {
                assert_ne!(notice_text(language, code, "").trim(), "");
            }
        }
    }
}
