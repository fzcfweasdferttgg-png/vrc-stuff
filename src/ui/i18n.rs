//! GUI presentation strings for exactly the five supported locales.
//!
//! Only presentation is localized here; language registries, transcript text,
//! and diagnostic messages stay as the application published them. Unsupported
//! system locales never reach this table: `UiLanguage::from_locale` falls back
//! to English first.

use crate::locale::UiLanguage;

/// Every label the two verification windows draw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Strings {
    pub tab_control: &'static str,
    pub tab_diagnostics: &'static str,
    pub open_window: &'static str,
    pub quit: &'static str,
    pub state: &'static str,
    pub state_running: &'static str,
    pub state_stopped: &'static str,
    pub start: &'static str,
    pub stop: &'static str,
    pub self_channel: &'static str,
    pub peer_channel: &'static str,
    pub tag_self: &'static str,
    pub tag_peer: &'static str,
    pub enabled: &'static str,
    pub source_language: &'static str,
    pub target_language: &'static str,
    pub translation: &'static str,
    pub overlay: &'static str,
    pub transcripts: &'static str,
    pub no_transcripts: &'static str,
    pub errors: &'static str,
    pub no_errors: &'static str,
    pub clear: &'static str,
    pub not_selected: &'static str,
    pub probe: &'static str,
    pub run_probe: &'static str,
    pub probe_idle: &'static str,
    pub probe_running: &'static str,
    pub probe_completed: &'static str,
    pub probe_failed: &'static str,
    pub probe_system: &'static str,
    pub probe_capture: &'static str,
    pub report: &'static str,
    pub logs: &'static str,
    pub no_logs: &'static str,
}

const ENGLISH: Strings = Strings {
    tab_control: "Control",
    tab_diagnostics: "Diagnostics",
    open_window: "Open Hex VRC",
    quit: "Quit",
    state: "State",
    state_running: "Running",
    state_stopped: "Stopped",
    start: "Start",
    stop: "Stop",
    self_channel: "Self (microphone)",
    peer_channel: "Peer (VRChat audio)",
    tag_self: "Self",
    tag_peer: "Peer",
    enabled: "Enabled",
    source_language: "Source language",
    target_language: "Target language",
    translation: "Translation",
    overlay: "Overlay",
    transcripts: "Transcripts",
    no_transcripts: "No transcripts yet.",
    errors: "Errors",
    no_errors: "No errors.",
    clear: "Clear",
    not_selected: "Not selected",
    probe: "Probe",
    run_probe: "Run probe",
    probe_idle: "Idle",
    probe_running: "Running…",
    probe_completed: "Completed",
    probe_failed: "Failed",
    probe_system: "System",
    probe_capture: "Capture",
    report: "Report",
    logs: "Logs",
    no_logs: "No log lines yet.",
};

const KOREAN: Strings = Strings {
    tab_control: "제어",
    tab_diagnostics: "진단",
    open_window: "Hex VRC 열기",
    quit: "종료",
    state: "상태",
    state_running: "실행 중",
    state_stopped: "중지됨",
    start: "시작",
    stop: "중지",
    self_channel: "내 마이크",
    peer_channel: "상대방 (VRChat 오디오)",
    tag_self: "나",
    tag_peer: "상대",
    enabled: "사용",
    source_language: "소스 언어",
    target_language: "대상 언어",
    translation: "번역",
    overlay: "오버레이",
    transcripts: "인식 결과",
    no_transcripts: "아직 인식된 텍스트가 없습니다.",
    errors: "오류",
    no_errors: "오류가 없습니다.",
    clear: "지우기",
    not_selected: "선택 안 됨",
    probe: "프로브",
    run_probe: "프로브 실행",
    probe_idle: "대기",
    probe_running: "실행 중…",
    probe_completed: "완료됨",
    probe_failed: "실패함",
    probe_system: "시스템",
    probe_capture: "캡처",
    report: "보고서",
    logs: "로그",
    no_logs: "아직 로그가 없습니다.",
};

const JAPANESE: Strings = Strings {
    tab_control: "コントロール",
    tab_diagnostics: "診断",
    open_window: "Hex VRCを開く",
    quit: "終了",
    state: "状態",
    state_running: "実行中",
    state_stopped: "停止中",
    start: "開始",
    stop: "停止",
    self_channel: "自分（マイク）",
    peer_channel: "相手（VRChat音声）",
    tag_self: "自分",
    tag_peer: "相手",
    enabled: "有効",
    source_language: "ソース言語",
    target_language: "ターゲット言語",
    translation: "翻訳",
    overlay: "オーバーレイ",
    transcripts: "認識結果",
    no_transcripts: "まだ認識結果がありません。",
    errors: "エラー",
    no_errors: "エラーはありません。",
    clear: "クリア",
    not_selected: "未選択",
    probe: "プローブ",
    run_probe: "プローブを実行",
    probe_idle: "待機中",
    probe_running: "実行中…",
    probe_completed: "完了",
    probe_failed: "失敗",
    probe_system: "システム",
    probe_capture: "キャプチャ",
    report: "レポート",
    logs: "ログ",
    no_logs: "まだログがありません。",
};

const SIMPLIFIED_CHINESE: Strings = Strings {
    tab_control: "控制",
    tab_diagnostics: "诊断",
    open_window: "打开 Hex VRC",
    quit: "退出",
    state: "状态",
    state_running: "运行中",
    state_stopped: "已停止",
    start: "开始",
    stop: "停止",
    self_channel: "自己（麦克风）",
    peer_channel: "对方（VRChat 音频）",
    tag_self: "自己",
    tag_peer: "对方",
    enabled: "启用",
    source_language: "源语言",
    target_language: "目标语言",
    translation: "翻译",
    overlay: "悬浮层",
    transcripts: "识别结果",
    no_transcripts: "暂无识别结果。",
    errors: "错误",
    no_errors: "没有错误。",
    clear: "清除",
    not_selected: "未选择",
    probe: "探测",
    run_probe: "运行探测",
    probe_idle: "空闲",
    probe_running: "运行中…",
    probe_completed: "已完成",
    probe_failed: "失败",
    probe_system: "系统",
    probe_capture: "采集",
    report: "报告",
    logs: "日志",
    no_logs: "暂无日志。",
};

const RUSSIAN: Strings = Strings {
    tab_control: "Управление",
    tab_diagnostics: "Диагностика",
    open_window: "Открыть Hex VRC",
    quit: "Выход",
    state: "Состояние",
    state_running: "Работает",
    state_stopped: "Остановлен",
    start: "Старт",
    stop: "Стоп",
    self_channel: "Свой (микрофон)",
    peer_channel: "Собеседники (аудио VRChat)",
    tag_self: "Свой",
    tag_peer: "Собеседники",
    enabled: "Включено",
    source_language: "Исходный язык",
    target_language: "Язык перевода",
    translation: "Перевод",
    overlay: "Оверлей",
    transcripts: "Распознанные фразы",
    no_transcripts: "Пока нет распознанных фраз.",
    errors: "Ошибки",
    no_errors: "Ошибок нет.",
    clear: "Очистить",
    not_selected: "Не выбрано",
    probe: "Пробник",
    run_probe: "Запустить пробник",
    probe_idle: "Ожидание",
    probe_running: "Выполняется…",
    probe_completed: "Завершено",
    probe_failed: "Ошибка",
    probe_system: "Система",
    probe_capture: "Захват",
    report: "Отчёт",
    logs: "Журнал",
    no_logs: "Пока нет записей.",
};

/// The string table for one GUI locale.
pub fn strings(language: UiLanguage) -> &'static Strings {
    match language {
        UiLanguage::English => &ENGLISH,
        UiLanguage::Korean => &KOREAN,
        UiLanguage::Japanese => &JAPANESE,
        UiLanguage::SimplifiedChinese => &SIMPLIFIED_CHINESE,
        UiLanguage::Russian => &RUSSIAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_locale_has_every_string() {
        for language in [
            UiLanguage::English,
            UiLanguage::Korean,
            UiLanguage::Japanese,
            UiLanguage::SimplifiedChinese,
            UiLanguage::Russian,
        ] {
            let strings = strings(language);
            for (name, value) in [
                ("tab_control", strings.tab_control),
                ("tab_diagnostics", strings.tab_diagnostics),
                ("open_window", strings.open_window),
                ("quit", strings.quit),
                ("state", strings.state),
                ("state_running", strings.state_running),
                ("state_stopped", strings.state_stopped),
                ("start", strings.start),
                ("stop", strings.stop),
                ("self_channel", strings.self_channel),
                ("peer_channel", strings.peer_channel),
                ("tag_self", strings.tag_self),
                ("tag_peer", strings.tag_peer),
                ("enabled", strings.enabled),
                ("source_language", strings.source_language),
                ("target_language", strings.target_language),
                ("translation", strings.translation),
                ("overlay", strings.overlay),
                ("transcripts", strings.transcripts),
                ("no_transcripts", strings.no_transcripts),
                ("errors", strings.errors),
                ("no_errors", strings.no_errors),
                ("clear", strings.clear),
                ("not_selected", strings.not_selected),
                ("probe", strings.probe),
                ("run_probe", strings.run_probe),
                ("probe_idle", strings.probe_idle),
                ("probe_running", strings.probe_running),
                ("probe_completed", strings.probe_completed),
                ("probe_failed", strings.probe_failed),
                ("probe_system", strings.probe_system),
                ("probe_capture", strings.probe_capture),
                ("report", strings.report),
                ("logs", strings.logs),
                ("no_logs", strings.no_logs),
            ] {
                assert!(!value.trim().is_empty(), "{language:?} is missing {name}");
            }
        }
    }

    #[test]
    fn non_english_locales_are_actually_translated() {
        let english = strings(UiLanguage::English);
        for language in [
            UiLanguage::Korean,
            UiLanguage::Japanese,
            UiLanguage::SimplifiedChinese,
            UiLanguage::Russian,
        ] {
            let localized = strings(language);
            assert_ne!(localized.start, english.start, "{language:?} start");
            assert_ne!(
                localized.tab_control, english.tab_control,
                "{language:?} control"
            );
            assert_ne!(
                localized.transcripts, english.transcripts,
                "{language:?} transcripts"
            );
        }
    }
}
