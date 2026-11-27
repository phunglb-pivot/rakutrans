//! Script-aware Unicode font selection and cached glyph metric pre-measurement for MuPDF.
//!
//! Uses a compact Latin/Vietnamese/Cyrillic font (~600–750 KB) whenever it covers all glyphs
//! in a translated text block, falling back to a wide CJK/Unicode font only when needed.
//! Pre-measures line-wrapped height using cached `mupdf::Font::advance_glyph` calls so
//! `Shape::insert_textbox` is invoked once instead of 28× per block.

use std::collections::HashMap;
use std::path::PathBuf;

use mupdf::Font;
use unicode_linebreak::linebreaks;

use crate::{PdfError, PdfTranslateConfig, Result};

/// Returns `true` if `ch` belongs to CJK / Kana / Hangul / fullwidth ranges.
pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0xAC00..=0xD7AF
    )
}

/// Inserts break opportunities for CJK/no-space text so MuPDF's space-based wrapper breaks cleanly.
pub fn prepare_wrappable_text(text: &str) -> String {
    if !text.chars().any(is_cjk_char) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev = 0;
    for (idx, _) in linebreaks(text) {
        let seg = &text[prev..idx];
        if !seg.is_empty() {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
            out.push_str(seg);
        }
        prev = idx;
    }
    out
}

/// Discovers compact Latin/Vietnamese/Cyrillic regular & bold TrueType fonts on the host OS.
/// Prefers fonts whose `0x20` (space) and `0xA0` (NBSP) map to distinct glyphs so PDF text
/// extraction preserves standard ASCII spaces cleanly.
pub fn find_compact_unicode_fonts() -> Option<(PathBuf, Option<PathBuf>)> {
    let regular_candidates = [
        // macOS (Geneva.ttf is 719 KB sans-serif with full Vietnamese & distinct space/NBSP glyphs)
        "/System/Library/Fonts/Supplemental/NotoSans-Regular.ttf",
        "/System/Library/Fonts/Geneva.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/Library/Fonts/Arial.ttf",
        // Windows
        r"C:\Windows\Fonts\NotoSans-Regular.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        // Linux
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ];
    let bold_candidates = [
        "/System/Library/Fonts/Supplemental/NotoSans-Bold.ttf",
        r"C:\Windows\Fonts\NotoSans-Bold.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        "/Library/Fonts/Arial Bold.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
    ];

    let has_distinct_space = |p: &PathBuf| -> bool {
        std::fs::read(p)
            .ok()
            .and_then(|b| Font::from_bytes("probe", &b).ok())
            .is_some_and(|f| {
                let sp = f.encode_character(0x20).unwrap_or(0);
                let nbsp = f.encode_character(0xA0).unwrap_or(0);
                sp > 0 && sp != nbsp
            })
    };

    let regular = regular_candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file() && has_distinct_space(p))
        .or_else(|| {
            regular_candidates
                .iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })?;
    let bold = bold_candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file() && has_distinct_space(p));
    Some((regular, bold))
}

/// Discovers a broad CJK + Unicode fallback font on the host OS (used when text has CJK/wide chars).
pub fn find_wide_unicode_font() -> Option<PathBuf> {
    let candidates = [
        "/Library/Fonts/Arial Unicode.ttf",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        r"C:\Windows\Fonts\arialuni.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\meiryo.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// Backwards-compatible system Unicode font discovery returning `(regular, optional_bold)`.
pub fn find_system_unicode_fonts() -> Option<(PathBuf, Option<PathBuf>)> {
    if let Some(pair) = find_compact_unicode_fonts() {
        return Some(pair);
    }
    find_wide_unicode_font().map(|p| (p, None))
}

pub struct CachedFont {
    pub name: &'static str,
    pub bytes: Vec<u8>,
    font: Font,
    advance_cache: HashMap<char, f32>,
    coverage_cache: HashMap<char, bool>,
}

impl CachedFont {
    pub fn from_bytes(name: &'static str, bytes: Vec<u8>) -> Result<Self> {
        let font = Font::from_bytes(name, &bytes)?;
        Ok(Self {
            name,
            bytes,
            font,
            advance_cache: HashMap::new(),
            coverage_cache: HashMap::new(),
        })
    }

    pub fn covers_text(&mut self, text: &str) -> bool {
        for ch in text.chars() {
            if ch.is_whitespace() || ch.is_control() {
                continue;
            }
            let covered = *self.coverage_cache.entry(ch).or_insert_with(|| {
                self.font
                    .encode_character(ch as i32)
                    .map(|g| g > 0)
                    .unwrap_or(false)
            });
            if !covered {
                return false;
            }
        }
        true
    }

    /// Returns unit-scale advance width (multiply by `fontsize` for points).
    pub fn char_advance(&mut self, ch: char) -> f32 {
        *self.advance_cache.entry(ch).or_insert_with(|| {
            if let Ok(gid) = self.font.encode_character(ch as i32)
                && gid > 0
                && let Ok(adv) = self.font.advance_glyph(gid)
                && adv > 0.0
            {
                return adv;
            }
            if is_cjk_char(ch) { 1.0 } else { 0.55 }
        })
    }

    pub fn measure_word_width(&mut self, word: &str, fontsize: f32) -> f32 {
        let mut units = 0.0_f32;
        for ch in word.chars() {
            units += self.char_advance(ch);
        }
        units * fontsize
    }

    /// Estimates how many wrapped lines `wrappable_text` occupies inside `box_width` at `fontsize`.
    pub fn estimate_wrapped_lines(
        &mut self,
        wrappable_text: &str,
        box_width: f32,
        fontsize: f32,
    ) -> usize {
        let usable_w = box_width.max(fontsize);
        let space_w = self.char_advance(' ') * fontsize;
        let mut total_lines = 0usize;

        for para in wrappable_text.split('\n') {
            let trimmed = para.trim();
            if trimmed.is_empty() {
                total_lines += 1;
                continue;
            }
            let mut line_w = 0.0_f32;
            let mut lines_in_para = 1usize;
            for word in trimmed.split_whitespace() {
                let w = self.measure_word_width(word, fontsize);
                if line_w == 0.0 {
                    if w > usable_w {
                        let extra = (w / usable_w).ceil() as usize;
                        lines_in_para += extra.saturating_sub(1);
                        line_w = w % usable_w;
                    } else {
                        line_w = w;
                    }
                } else if line_w + space_w + w <= usable_w {
                    line_w += space_w + w;
                } else {
                    lines_in_para += 1;
                    if w > usable_w {
                        let extra = (w / usable_w).ceil() as usize;
                        lines_in_para += extra.saturating_sub(1);
                        line_w = w % usable_w;
                    } else {
                        line_w = w;
                    }
                }
            }
            total_lines += lines_in_para;
        }

        total_lines.max(1)
    }

    /// Computes an initial `(fontsize, lineheight)` estimate that fits `(box_width, box_height)`.
    pub fn estimate_fitting_size(
        &mut self,
        wrappable_text: &str,
        box_width: f32,
        box_height: f32,
        orig_size: f32,
        min_size: f32,
    ) -> Option<(f32, f32)> {
        let lineheights = [1.18_f32, 1.08_f32];
        let steps = 14usize;

        for step in 0..=steps {
            let ratio = 1.0 - (step as f32 / steps as f32) * (1.0 - min_size / orig_size);
            let fontsize = (orig_size * ratio).max(min_size);
            for &lh in &lineheights {
                let n_lines = self.estimate_wrapped_lines(wrappable_text, box_width, fontsize);
                // Add a 4% safety margin for MuPDF ascender/descender padding
                let required_h = (n_lines as f32) * fontsize * lh * 1.04;
                if required_h <= box_height {
                    return Some((fontsize, lh));
                }
            }
        }
        None
    }
}

/// Manages compact Latin/Vietnamese fonts and lazy wide CJK/Unicode fallback font.
pub struct FontPool {
    compact_regular: CachedFont,
    compact_bold: Option<CachedFont>,
    wide_fallback: Option<CachedFont>,
    wide_fallback_path: Option<PathBuf>,
    wide_loaded: bool,
}

impl FontPool {
    pub fn from_config(config: &PdfTranslateConfig) -> Result<Self> {
        if let Some(reg_bytes) = &config.regular_font_bytes {
            let compact_regular = CachedFont::from_bytes("RakuTransRegular", reg_bytes.clone())?;
            let compact_bold = match &config.bold_font_bytes {
                Some(b) => CachedFont::from_bytes("RakuTransBold", b.clone()).ok(),
                None => None,
            };
            return Ok(Self {
                compact_regular,
                compact_bold,
                wide_fallback: None,
                wide_fallback_path: find_wide_unicode_font(),
                wide_loaded: false,
            });
        }

        if let Some((reg_path, bold_path)) = find_compact_unicode_fonts() {
            let reg_bytes = std::fs::read(&reg_path)?;
            let compact_regular = CachedFont::from_bytes("RakuTransLatin", reg_bytes)?;
            let compact_bold = bold_path
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| CachedFont::from_bytes("RakuTransLatinBold", b).ok());
            return Ok(Self {
                compact_regular,
                compact_bold,
                wide_fallback: None,
                wide_fallback_path: find_wide_unicode_font(),
                wide_loaded: false,
            });
        }

        let wide_path = find_wide_unicode_font().ok_or(PdfError::FontNotFound)?;
        let wide_bytes = std::fs::read(&wide_path)?;
        let wide_font = CachedFont::from_bytes("RakuTransUnicode", wide_bytes)?;
        Ok(Self {
            compact_regular: wide_font,
            compact_bold: None,
            wide_fallback: None,
            wide_fallback_path: None,
            wide_loaded: true,
        })
    }

    fn ensure_wide_loaded(&mut self) {
        if self.wide_loaded {
            return;
        }
        self.wide_loaded = true;
        if let Some(path) = &self.wide_fallback_path
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = CachedFont::from_bytes("RakuTransUnicode", bytes)
        {
            self.wide_fallback = Some(font);
        }
    }

    /// Selects the smallest cached font that covers all glyphs in `text`, honoring `prefer_bold`.
    pub fn select_font_for_text(&mut self, text: &str, prefer_bold: bool) -> &mut CachedFont {
        if prefer_bold
            && let Some(bold) = self.compact_bold.as_mut()
            && bold.covers_text(text)
        {
            return self.compact_bold.as_mut().expect("checked");
        }
        if self.compact_regular.covers_text(text) {
            return &mut self.compact_regular;
        }
        self.ensure_wide_loaded();
        if let Some(wide) = self.wide_fallback.as_mut() {
            return wide;
        }
        &mut self.compact_regular
    }
}
