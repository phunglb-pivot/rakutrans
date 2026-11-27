//! Multilingual word counting, translatability filters, inline `<sN>` style-tag parsing,
//! and deterministic text encoding detection (`chardetng` + `encoding_rs`).

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{EUC_JP, Encoding, GBK, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use regex::Regex;

const ENCODING_SNIFF_BYTES: usize = 65_536;

static NUMERIC_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[+-]?\s*(?:[$€£¥₫₩₹]\s*)?(?:\d{1,3}(?:,\d{3})+|\d{1,3}(?:\.\d{3})+|\d+)(?:[.,]\d+)?\s*(?:[$€£¥₫₩₹]|%)?$",
    )
    .expect("valid numeric regex")
});

static NON_TRANSLATABLE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:https?://\S+|mailto:\S+|#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})|\d{4}[-/]\d{2}[-/]\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?|\d{1,2}:\d{2}(?::\d{2})?)$",
    )
    .expect("valid non-translatable token regex")
});

static CJK_CHAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\u{3040}-\u{309f}\u{30a0}-\u{30ff}\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}\u{ac00}-\u{d7af}]")
        .expect("valid cjk regex")
});

static NON_CJK_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[^\s\u{3040}-\u{309f}\u{30a0}-\u{30ff}\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}\u{ac00}-\u{d7af}]+")
        .expect("valid non-cjk regex")
});

static INLINE_TAG_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?s\d+>").expect("valid inline tag regex"));

static INLINE_SPAN_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?s)<s(\d+)>(.*?)</s\1>").expect("valid fancy inline span regex")
});

/// Counts words accurately for both space-delimited scripts (Latin, Cyrillic, Vietnamese)
/// and unspaced CJK / Kana / Hangul characters.
pub fn count_words_multilingual(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let cjk = CJK_CHAR_RE.find_iter(text).count();
    let non_cjk = NON_CJK_TOKEN_RE.find_iter(text).count();
    cjk + non_cjk
}

/// Determines whether a string contains translatable human language content.
/// Skips empty text, Excel formulas (when `ignore_formulas = true`), numbers/currency,
/// URLs, mailto links, hex colors, ISO dates/times, and punctuation-only strings.
pub fn should_translate_text(text: &str, ignore_formulas: bool) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if ignore_formulas && trimmed.starts_with('=') {
        return false;
    }
    if NUMERIC_PATTERN.is_match(trimmed) {
        return false;
    }
    if NON_TRANSLATABLE_TOKEN_RE.is_match(trimmed) {
        return false;
    }
    trimmed.chars().any(char::is_alphanumeric)
}

/// Returns `true` if text already contains literal `<sN>` or `</sN>` markup.
pub fn contains_literal_inline_tags(text: &str) -> bool {
    INLINE_TAG_TOKEN_RE.is_match(text)
}

/// Removes synthetic `<sN>` / `</sN>` inline style markers from text.
pub fn strip_inline_tags(text: &str) -> String {
    INLINE_TAG_TOKEN_RE.replace_all(text, "").into_owned()
}

/// Formats style-grouped segments into deterministic `<s0>...</s0><s1>...</s1>` markup.
pub fn build_inline_tagged_text<T, S: AsRef<str>>(groups: &[(T, S)]) -> String {
    let mut out = String::new();
    for (idx, (_, seg_text)) in groups.iter().enumerate() {
        out.push_str(&format!("<s{idx}>{}</s{idx}>", seg_text.as_ref()));
    }
    out
}

/// Parses translated `<sN>...</sN>` output into an ordered list of `(group_idx, text)` pairs.
/// Attaches leading text outside tags to the first tag and inter-tag/trailing text to the
/// preceding tag. Returns `None` if tags are missing, out of range, or incomplete.
pub fn parse_inline_tagged_text(
    translated: &str,
    group_count: usize,
) -> Option<Vec<(usize, String)>> {
    if group_count == 0 {
        return None;
    }

    let mut ordered: Vec<(usize, String)> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut last_end = 0usize;

    for cap_res in INLINE_SPAN_RE.captures_iter(translated) {
        let caps = cap_res.ok()?;
        let whole = caps.get(0)?;
        let idx: usize = caps.get(1)?.as_str().parse().ok()?;
        if idx >= group_count {
            return None;
        }
        let inner = caps.get(2)?.as_str();
        let gap = &translated[last_end..whole.start()];

        if ordered.is_empty() {
            let mut combined = String::with_capacity(gap.len() + inner.len());
            combined.push_str(gap);
            combined.push_str(inner);
            ordered.push((idx, combined));
        } else {
            if !gap.is_empty()
                && let Some((_, prev_text)) = ordered.last_mut()
            {
                prev_text.push_str(gap);
            }
            ordered.push((idx, inner.to_owned()));
        }

        seen.insert(idx);
        last_end = whole.end();
    }

    if ordered.is_empty() {
        return None;
    }

    let tail = &translated[last_end..];
    if !tail.is_empty()
        && let Some((_, prev_text)) = ordered.last_mut()
    {
        prev_text.push_str(tail);
    }

    if seen.len() != group_count {
        return None;
    }
    for i in 0..group_count {
        if !seen.contains(&i) {
            return None;
        }
    }

    Some(ordered)
}

/// Detected text encoding paired with whether a leading BOM was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectedEncoding {
    pub encoding: &'static Encoding,
    pub has_bom: bool,
}

impl DetectedEncoding {
    pub fn label(self) -> &'static str {
        if self.has_bom && self.encoding == UTF_8 {
            "utf-8-sig"
        } else {
            self.encoding.name()
        }
    }
}

/// Deterministically detects text encoding from raw bytes:
/// 1. BOM checks (`UTF-8`, `UTF-16LE`, `UTF-16BE`)
/// 2. Strict UTF-8 validation
/// 3. `chardetng` statistical detector + strict legacy verification (`Shift_JIS`, `EUC-JP`, `GBK`, `Windows-1252`)
pub fn detect_bytes_encoding(raw: &[u8]) -> DetectedEncoding {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return DetectedEncoding {
            encoding: UTF_8,
            has_bom: true,
        };
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        return DetectedEncoding {
            encoding: UTF_16LE,
            has_bom: true,
        };
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        return DetectedEncoding {
            encoding: UTF_16BE,
            has_bom: true,
        };
    }

    if std::str::from_utf8(raw).is_ok() {
        return DetectedEncoding {
            encoding: UTF_8,
            has_bom: false,
        };
    }

    let sample = &raw[..raw.len().min(ENCODING_SNIFF_BYTES)];
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Allow);
    detector.feed(sample, true);
    let guessed = detector.guess(None, Utf8Detection::Deny);

    let (_, had_errors) = guessed.decode_without_bom_handling(sample);
    if !had_errors {
        return DetectedEncoding {
            encoding: guessed,
            has_bom: false,
        };
    }

    for fallback in [SHIFT_JIS, EUC_JP, GBK, WINDOWS_1252] {
        let (_, errors) = fallback.decode_without_bom_handling(sample);
        if !errors {
            return DetectedEncoding {
                encoding: fallback,
                has_bom: false,
            };
        }
    }

    DetectedEncoding {
        encoding: guessed,
        has_bom: false,
    }
}

/// Detects the encoding of a text file on disk (reading up to 64 KiB).
pub fn detect_file_encoding(path: &Path) -> std::io::Result<DetectedEncoding> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; ENCODING_SNIFF_BYTES];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(detect_bytes_encoding(&buf))
}

/// Reads an entire text file and decodes it to UTF-8 using [`detect_bytes_encoding`],
/// stripping any leading BOM.
pub fn read_text_file_auto_encoding(path: &Path) -> std::io::Result<(String, DetectedEncoding)> {
    let raw = std::fs::read(path)?;
    let detected = detect_bytes_encoding(&raw);
    let payload = if detected.has_bom {
        if detected.encoding == UTF_8 && raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
            &raw[3..]
        } else if (detected.encoding == UTF_16LE || detected.encoding == UTF_16BE) && raw.len() >= 2
        {
            &raw[2..]
        } else {
            &raw
        }
    } else {
        &raw
    };
    let (decoded, _) = detected.encoding.decode_without_bom_handling(payload);
    Ok((decoded.into_owned(), detected))
}
