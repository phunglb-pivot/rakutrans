//! Core configuration, i18n, structured error diagnostics, keyring secret management,
//! paths, and text utilities for RakuTrans AI v2.

pub mod config;
pub mod error;
pub mod i18n;
pub mod languages;
pub mod paths;
pub mod secrets;
pub mod text;

pub const APP_NAME: &str = "RakuTrans AI";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_IDENTIFIER: &str = "com.rakutrans.desktop";
pub const GITHUB_REPO: &str = "phunglb-pivot/rakutrans";

pub const LARGE_FILE_SIZE_BYTES: u64 = 10 * 1024 * 1024;
pub const HIGH_REQUEST_WARNING_THRESHOLD: u32 = 250;
pub const LARGE_FILE_REQUEST_FALLBACK_THRESHOLD: u32 = 100;

pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    ".pdf", ".docx", ".xlsx", ".pptx", ".md", ".csv", ".tsv", ".json", ".txt",
];

pub use config::{AppConfig, Provider, RateLimitPreset, ThemeMode, TranslationOptions, UiLanguage};
pub use error::{
    DiagnosticCategory, DiagnosticInfo, RakuTransError, Result, classify_provider_http_error,
    diagnose_error,
};
pub use i18n::I18nManager;
pub use languages::{
    ALL_LANGUAGES, DEFAULT_TARGET_CODE, DEFAULT_TARGET_LANGUAGE, LanguageInfo, get_all_languages,
    get_target_lang_code, normalize_language_name,
};
pub use paths::{
    get_app_config_dir, get_app_data_dir, get_smart_output_path, get_unique_output_path,
    safe_save_file,
};
pub use secrets::{KEYRING_SERVICE_NAME, MemorySecretStore, OsKeyringStore, SecretStore};
pub use text::{
    DetectedEncoding, build_inline_tagged_text, contains_literal_inline_tags,
    count_words_multilingual, detect_bytes_encoding, detect_file_encoding,
    parse_inline_tagged_text, read_text_file_auto_encoding, should_translate_text,
    strip_inline_tags,
};
