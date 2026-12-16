//! Bundled SIL OFL 1.1 Noto Sans CJK Korean font for Hangul, Cyrillic, and
//! Latin glyph coverage without relying on machine-installed fonts.

use std::sync::Arc;

use eframe::egui;

pub const NOTO_SANS_CJK_FONT_NAME: &str = "NotoSansCJKkr-Regular";
pub const NOTO_SANS_CJK_BYTES: &[u8] =
    include_bytes!("../../assets/fonts/NotoSansCJKkr-Regular.otf");
pub const NOTO_SANS_CJK_SHA256: &str =
    "6bcb2a0703aa137e874fc2dffa85f6c21ba9a67fa329e81b8c801663af7e992a";

/// Append Noto Sans CJK after egui's default Latin faces so Cyrillic, Hangul,
/// and CJK punctuation always resolve even on a clean Windows installation.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        NOTO_SANS_CJK_FONT_NAME.to_owned(),
        Arc::new(egui::FontData::from_static(NOTO_SANS_CJK_BYTES)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        let entry = fonts.families.entry(family).or_default();
        if !entry.iter().any(|name| name == NOTO_SANS_CJK_FONT_NAME) {
            entry.push(NOTO_SANS_CJK_FONT_NAME.to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn bundled_font_matches_pinned_sha256_and_opentype_magic() {
        assert_eq!(NOTO_SANS_CJK_BYTES.len(), 16_433_112);
        assert_eq!(&NOTO_SANS_CJK_BYTES[..4], b"OTTO");
        assert_eq!(
            format!("{:x}", Sha256::digest(NOTO_SANS_CJK_BYTES)),
            NOTO_SANS_CJK_SHA256
        );
    }
}
