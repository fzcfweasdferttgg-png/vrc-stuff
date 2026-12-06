//! GUI locale policy and language-dependent default target directions.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum UiLanguage {
    #[default]
    #[serde(rename = "en")]
    English,
    #[serde(rename = "ko")]
    Korean,
    #[serde(rename = "ja")]
    Japanese,
    #[serde(rename = "zh-CN")]
    SimplifiedChinese,
    #[serde(rename = "ru")]
    Russian,
}

impl UiLanguage {
    pub fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Korean => "ko",
            Self::Japanese => "ja",
            Self::SimplifiedChinese => "zh-CN",
            Self::Russian => "ru",
        }
    }

    pub fn from_locale(locale: &str) -> Self {
        let normalized = locale.trim().replace('_', "-").to_ascii_lowercase();
        if normalized.starts_with("ko") {
            Self::Korean
        } else if normalized.starts_with("ja") {
            Self::Japanese
        } else if normalized.starts_with("ru") {
            Self::Russian
        } else if normalized.starts_with("zh")
            && !["tw", "hk", "mo", "hant", "traditional"]
                .iter()
                .any(|marker| normalized.contains(marker))
        {
            Self::SimplifiedChinese
        } else {
            Self::English
        }
    }

    pub fn system() -> Self {
        sys_locale::get_locale()
            .as_deref()
            .map_or(Self::English, Self::from_locale)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultTargets {
    pub self_target: String,
    pub peer_target: String,
}

impl DefaultTargets {
    pub fn for_ui(language: UiLanguage) -> Self {
        Self {
            self_target: "en".into(),
            peer_target: language.code().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_supports_exactly_the_five_chosen_languages() {
        assert_eq!(UiLanguage::from_locale("ru-RU"), UiLanguage::Russian);
        assert_eq!(UiLanguage::from_locale("ko_KR"), UiLanguage::Korean);
        assert_eq!(UiLanguage::from_locale("ja-JP"), UiLanguage::Japanese);
        assert_eq!(
            UiLanguage::from_locale("zh-Hans-CN"),
            UiLanguage::SimplifiedChinese
        );
        assert_eq!(UiLanguage::from_locale("zh-TW"), UiLanguage::English);
        assert_eq!(UiLanguage::from_locale("fr-FR"), UiLanguage::English);
    }

    #[test]
    fn peer_defaults_to_the_system_language_and_self_to_english() {
        assert_eq!(
            DefaultTargets::for_ui(UiLanguage::Russian),
            DefaultTargets {
                self_target: "en".into(),
                peer_target: "ru".into(),
            }
        );
        assert_eq!(DefaultTargets::for_ui(UiLanguage::Korean).peer_target, "ko");
        assert_eq!(
            DefaultTargets::for_ui(UiLanguage::English).peer_target,
            "en"
        );
    }
}
