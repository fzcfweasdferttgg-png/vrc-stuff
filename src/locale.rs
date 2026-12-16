//! Supported UI locales: exactly English, Russian, and Korean.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum UiLanguage {
    #[default]
    #[serde(rename = "en")]
    English,
    #[serde(rename = "ru")]
    Russian,
    #[serde(rename = "ko")]
    Korean,
}

impl UiLanguage {
    pub const ALL: [Self; 3] = [Self::English, Self::Russian, Self::Korean];

    pub fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Russian => "ru",
            Self::Korean => "ko",
        }
    }

    /// Parse an explicit BCP-47 / POSIX locale prefix (`ru-RU`, `ko_KR`, `en-US`).
    pub fn from_locale_tag(tag: &str) -> Option<Self> {
        let primary = tag
            .split(['-', '_', '.', '@'])
            .next()
            .unwrap_or(tag)
            .trim()
            .to_ascii_lowercase();
        match primary.as_str() {
            "en" => Some(Self::English),
            "ru" => Some(Self::Russian),
            "ko" => Some(Self::Korean),
            _ => None,
        }
    }

    /// Resolve the system locale with English fallback for unsupported locales.
    pub fn system_default() -> Self {
        sys_locale::get_locale()
            .as_deref()
            .and_then(Self::from_locale_tag)
            .unwrap_or(Self::English)
    }
}

impl fmt::Display for UiLanguage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// Explicit UI language; `None` follows the system locale with English fallback.
    pub language: Option<UiLanguage>,
}

impl UiSettings {
    pub fn effective_language(&self) -> UiLanguage {
        self.language.unwrap_or_else(UiLanguage::system_default)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn locale_tags_map_only_en_ru_ko_with_english_fallback() {
        assert_eq!(
            UiLanguage::from_locale_tag("en-US"),
            Some(UiLanguage::English)
        );
        assert_eq!(
            UiLanguage::from_locale_tag("ru_RU.UTF-8"),
            Some(UiLanguage::Russian)
        );
        assert_eq!(
            UiLanguage::from_locale_tag("ko-KR"),
            Some(UiLanguage::Korean)
        );
        assert_eq!(UiLanguage::from_locale_tag("ja-JP"), None);
        assert_eq!(UiLanguage::from_locale_tag("de-DE"), None);
        let json = serde_json::to_string(&UiLanguage::Korean).unwrap();
        assert_eq!(json, "\"ko\"");
    }
}
