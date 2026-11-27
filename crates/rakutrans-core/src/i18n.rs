//! Internationalization (i18n) manager backed by embedded en/ja/vi JSON catalogs.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::config::UiLanguage;
use crate::{LARGE_FILE_SIZE_BYTES, SUPPORTED_EXTENSIONS};

const EN_JSON: &str = include_str!("../locales/en.json");
const JA_JSON: &str = include_str!("../locales/ja.json");
const VI_JSON: &str = include_str!("../locales/vi.json");

struct Catalogs {
    en: HashMap<String, String>,
    ja: HashMap<String, String>,
    vi: HashMap<String, String>,
}

static CATALOGS: LazyLock<Catalogs> = LazyLock::new(|| Catalogs {
    en: serde_json::from_str(EN_JSON).expect("valid embedded en.json locale"),
    ja: serde_json::from_str(JA_JSON).expect("valid embedded ja.json locale"),
    vi: serde_json::from_str(VI_JSON).expect("valid embedded vi.json locale"),
});

/// Lightweight internationalization manager supporting `en`, `ja`, and `vi`
/// with automatic English fallback and `{key}` placeholder formatting.
#[derive(Debug, Clone)]
pub struct I18nManager {
    lang: UiLanguage,
}

impl Default for I18nManager {
    fn default() -> Self {
        Self::new(UiLanguage::En)
    }
}

impl I18nManager {
    pub fn new(lang: UiLanguage) -> Self {
        Self { lang }
    }

    pub fn language(&self) -> UiLanguage {
        self.lang
    }

    pub fn set_language(&mut self, lang: UiLanguage) {
        self.lang = lang;
    }

    fn catalog_for(lang: UiLanguage) -> &'static HashMap<String, String> {
        match lang {
            UiLanguage::En => &CATALOGS.en,
            UiLanguage::Ja => &CATALOGS.ja,
            UiLanguage::Vi => &CATALOGS.vi,
        }
    }

    /// Returns the raw localized string for `key` (falling back to English, then `key` itself).
    pub fn raw<'a>(&self, key: &'a str) -> &'a str {
        Self::catalog_for(self.lang)
            .get(key)
            .or_else(|| CATALOGS.en.get(key))
            .map(String::as_str)
            .unwrap_or(key)
    }

    /// Looks up `key` and substitutes built-in contextual placeholders (`{formats}`, `{patterns}`,
    /// `{min_size_mb}`).
    pub fn t(&self, key: &str) -> String {
        self.t_fmt(key, &[])
    }

    /// Looks up `key` and replaces `{name}` placeholders using `args` plus built-in defaults.
    pub fn t_fmt(&self, key: &str, args: &[(&str, &str)]) -> String {
        let mut out = self.raw(key).to_owned();

        for (name, val) in args {
            let token = format!("{{{name}}}");
            if out.contains(&token) {
                out = out.replace(&token, val);
            }
        }

        if out.contains("{formats}") {
            let formats = SUPPORTED_EXTENSIONS.join(", ");
            out = out.replace("{formats}", &formats);
        }
        if out.contains("{patterns}") {
            let patterns = SUPPORTED_EXTENSIONS
                .iter()
                .map(|ext| format!("*{ext}"))
                .collect::<Vec<_>>()
                .join(", ");
            out = out.replace("{patterns}", &patterns);
        }
        if out.contains("{min_size_mb}") {
            let mb = (LARGE_FILE_SIZE_BYTES / (1024 * 1024)).max(1).to_string();
            out = out.replace("{min_size_mb}", &mb);
        }

        out
    }

    /// Returns the complete key-value map for a language (useful for exposing to Tauri frontend).
    pub fn export_catalog(lang: UiLanguage) -> &'static HashMap<String, String> {
        Self::catalog_for(lang)
    }
}
