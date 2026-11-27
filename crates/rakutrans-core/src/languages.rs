//! World language catalogue and canonical normalization utilities.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Represents a supported translation language with ISO code, English name, and native name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LanguageInfo {
    pub code: &'static str,
    pub name: &'static str,
    pub native_name: &'static str,
}

impl LanguageInfo {
    pub const fn new(code: &'static str, name: &'static str, native_name: &'static str) -> Self {
        Self {
            code,
            name,
            native_name,
        }
    }

    /// Canonical display string: `Native (English)`, e.g. `"Tiếng Việt (Vietnamese)"`.
    pub fn display_name(&self) -> String {
        format!("{} ({})", self.native_name, self.name)
    }
}

/// Comprehensive world languages catalogue sorted alphabetically by English name.
pub static ALL_LANGUAGES: LazyLock<Vec<LanguageInfo>> = LazyLock::new(|| {
    let mut langs = vec![
        LanguageInfo::new("af", "Afrikaans", "Afrikaans"),
        LanguageInfo::new("sq", "Albanian", "Shqip"),
        LanguageInfo::new("ar", "Arabic", "العربية"),
        LanguageInfo::new("hy", "Armenian", "Հայերեն"),
        LanguageInfo::new("az", "Azerbaijani", "Azərbaycan"),
        LanguageInfo::new("eu", "Basque", "Euskara"),
        LanguageInfo::new("be", "Belarusian", "Беларуская"),
        LanguageInfo::new("bn", "Bengali", "বাংলা"),
        LanguageInfo::new("bs", "Bosnian", "Bosanski"),
        LanguageInfo::new("bg", "Bulgarian", "Български"),
        LanguageInfo::new("my", "Burmese", "မြန်မာ"),
        LanguageInfo::new("ca", "Catalan", "Català"),
        LanguageInfo::new("zh-CN", "Chinese (Simplified)", "简体中文"),
        LanguageInfo::new("zh-TW", "Chinese (Traditional)", "繁體中文"),
        LanguageInfo::new("hr", "Croatian", "Hrvatski"),
        LanguageInfo::new("cs", "Czech", "Čeština"),
        LanguageInfo::new("da", "Danish", "Dansk"),
        LanguageInfo::new("nl", "Dutch", "Nederlands"),
        LanguageInfo::new("en", "English", "English"),
        LanguageInfo::new("et", "Estonian", "Eesti"),
        LanguageInfo::new("fi", "Finnish", "Suomi"),
        LanguageInfo::new("fr", "French", "Français"),
        LanguageInfo::new("gl", "Galician", "Galego"),
        LanguageInfo::new("ka", "Georgian", "ქართული"),
        LanguageInfo::new("de", "German", "Deutsch"),
        LanguageInfo::new("el", "Greek", "Ελληνικά"),
        LanguageInfo::new("gu", "Gujarati", "ગુજરાતી"),
        LanguageInfo::new("he", "Hebrew", "עברית"),
        LanguageInfo::new("hi", "Hindi", "हिन्दी"),
        LanguageInfo::new("hu", "Hungarian", "Magyar"),
        LanguageInfo::new("is", "Icelandic", "Íslenska"),
        LanguageInfo::new("id", "Indonesian", "Bahasa Indonesia"),
        LanguageInfo::new("ga", "Irish", "Gaeilge"),
        LanguageInfo::new("it", "Italian", "Italiano"),
        LanguageInfo::new("ja", "Japanese", "日本語"),
        LanguageInfo::new("kn", "Kannada", "ಕನ್ನಡ"),
        LanguageInfo::new("kk", "Kazakh", "Қазақша"),
        LanguageInfo::new("km", "Khmer", "ភាសាខ្មែរ"),
        LanguageInfo::new("ko", "Korean", "한국어"),
        LanguageInfo::new("lo", "Lao", "ລາວ"),
        LanguageInfo::new("lv", "Latvian", "Latviešu"),
        LanguageInfo::new("lt", "Lithuanian", "Lietuvių"),
        LanguageInfo::new("mk", "Macedonian", "Македонски"),
        LanguageInfo::new("ms", "Malay", "Bahasa Melayu"),
        LanguageInfo::new("ml", "Malayalam", "മലയാളം"),
        LanguageInfo::new("mr", "Marathi", "मराठी"),
        LanguageInfo::new("mn", "Mongolian", "Монгол"),
        LanguageInfo::new("ne", "Nepali", "नेपाली"),
        LanguageInfo::new("no", "Norwegian", "Norsk"),
        LanguageInfo::new("fa", "Persian", "فارسی"),
        LanguageInfo::new("pl", "Polish", "Polski"),
        LanguageInfo::new("pt", "Portuguese", "Português"),
        LanguageInfo::new("pa", "Punjabi", "ਪੰਜਾਬੀ"),
        LanguageInfo::new("ro", "Romanian", "Română"),
        LanguageInfo::new("ru", "Russian", "Русский"),
        LanguageInfo::new("sr", "Serbian", "Српски"),
        LanguageInfo::new("sk", "Slovak", "Slovenčina"),
        LanguageInfo::new("sl", "Slovenian", "Slovenščina"),
        LanguageInfo::new("es", "Spanish", "Español"),
        LanguageInfo::new("sw", "Swahili", "Kiswahili"),
        LanguageInfo::new("sv", "Swedish", "Svenska"),
        LanguageInfo::new("tl", "Tagalog / Filipino", "Tagalog"),
        LanguageInfo::new("ta", "Tamil", "தமிழ்"),
        LanguageInfo::new("te", "Telugu", "తెలుగు"),
        LanguageInfo::new("th", "Thai", "ไทย"),
        LanguageInfo::new("tr", "Turkish", "Türkçe"),
        LanguageInfo::new("uk", "Ukrainian", "Українська"),
        LanguageInfo::new("ur", "Urdu", "اردو"),
        LanguageInfo::new("uz", "Uzbek", "Oʻzbekcha"),
        LanguageInfo::new("vi", "Vietnamese", "Tiếng Việt"),
        LanguageInfo::new("cy", "Welsh", "Cymraeg"),
    ];
    langs.sort_by_key(|a| a.name.to_lowercase());
    langs
});

pub const DEFAULT_TARGET_LANGUAGE: &str = "English (English)";
pub const DEFAULT_TARGET_CODE: &str = "en";
pub const MAX_RECENT_TARGET_LANGUAGES: usize = 3;

static PAREN_INNER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\((.+)\)").expect("valid regex"));
static OUTER_INNER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)\s*\((.*)\)$").expect("valid regex"));

/// Returns all supported languages sorted alphabetically by English name.
pub fn get_all_languages() -> &'static [LanguageInfo] {
    &ALL_LANGUAGES
}

/// Returns the default MRU target language list (`vi`, `en`, `ja`).
pub fn default_recent_target_languages() -> Vec<String> {
    ["vi", "en", "ja"]
        .into_iter()
        .filter_map(|code| {
            ALL_LANGUAGES
                .iter()
                .find(|l| l.code.eq_ignore_ascii_case(code))
                .map(LanguageInfo::display_name)
        })
        .take(MAX_RECENT_TARGET_LANGUAGES)
        .collect()
}

/// Normalizes any language string or ISO code (e.g. `"vi"`, `"Vietnamese"`, `"Tiếng Việt"`,
/// `"Tiếng Việt (Vietnamese)"`) into its canonical `"Native (English)"` form.
pub fn normalize_language_name(lang_name_or_code: Option<&str>) -> String {
    let Some(raw) = lang_name_or_code else {
        return DEFAULT_TARGET_LANGUAGE.to_owned();
    };
    let query = raw.trim();
    if query.is_empty() {
        return DEFAULT_TARGET_LANGUAGE.to_owned();
    }
    let query_lower = query.to_lowercase();

    for lang in ALL_LANGUAGES.iter() {
        if query_lower == lang.display_name().to_lowercase()
            || query_lower == lang.code.to_lowercase()
            || query_lower == lang.name.to_lowercase()
            || query_lower == lang.native_name.to_lowercase()
        {
            return lang.display_name();
        }
    }

    if let Some(caps) = PAREN_INNER_RE.captures(query)
        && let Some(m) = caps.get(1)
    {
        let inner = m.as_str().trim().to_lowercase();
        for lang in ALL_LANGUAGES.iter() {
            if inner == lang.name.to_lowercase() || inner == lang.code.to_lowercase() {
                return lang.display_name();
            }
        }
    }

    query.to_owned()
}

/// Derives a lowercase ISO language code (e.g. `"vi"`, `"en"`, `"ja"`, `"zh-cn"`) from a
/// language name, code, or canonical display string.
pub fn get_target_lang_code(lang_str: Option<&str>) -> String {
    let Some(raw) = lang_str else {
        return DEFAULT_TARGET_CODE.to_owned();
    };
    let query = raw.trim().to_lowercase();
    if query.is_empty() {
        return DEFAULT_TARGET_CODE.to_owned();
    }

    for lang in ALL_LANGUAGES.iter() {
        if query == lang.code.to_lowercase() {
            return lang.code.to_lowercase();
        }
    }

    for lang in ALL_LANGUAGES.iter() {
        if query == lang.display_name().to_lowercase()
            || query == lang.name.to_lowercase()
            || query == lang.native_name.to_lowercase()
        {
            return lang.code.to_lowercase();
        }
    }

    if let Some(caps) = OUTER_INNER_RE.captures(&query) {
        let outside = caps.get(1).map_or("", |m| m.as_str()).trim();
        let inside = caps.get(2).map_or("", |m| m.as_str()).trim();
        for lang in ALL_LANGUAGES.iter() {
            if inside == lang.name.to_lowercase()
                || inside == lang.code.to_lowercase()
                || outside == lang.native_name.to_lowercase()
                || outside == lang.name.to_lowercase()
            {
                return lang.code.to_lowercase();
            }
        }
    }

    let cleaned: String = query
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if cleaned.len() >= 2 {
        return cleaned.chars().take(3).collect();
    }

    DEFAULT_TARGET_CODE.to_owned()
}
