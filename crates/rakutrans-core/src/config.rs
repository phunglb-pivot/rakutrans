//! Application configuration (v2) with OS-standard storage, atomic writes, clamping,
//! rate-limit presets, and Keychain-backed API key management.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::{RakuTransError, Result};
use crate::languages::{
    DEFAULT_TARGET_LANGUAGE, MAX_RECENT_TARGET_LANGUAGES, default_recent_target_languages,
    normalize_language_name,
};
use crate::paths::get_app_config_dir;
use crate::secrets::SecretStore;

pub const CONFIG_FILE_NAME: &str = "config.json";
pub const CONFIG_SCHEMA_VERSION: u32 = 2;

/// Supported LLM providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Provider {
    Gemini,
    #[serde(rename = "OpenAI")]
    OpenAi,
    Claude,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Gemini, Provider::OpenAi, Provider::Claude];

    pub const fn id(self) -> &'static str {
        match self {
            Provider::Gemini => "Gemini",
            Provider::OpenAi => "OpenAI",
            Provider::Claude => "Claude",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Provider::Gemini => "Google Gemini",
            Provider::OpenAi => "OpenAI (GPT)",
            Provider::Claude => "Anthropic Claude",
        }
    }

    pub const fn api_key_env_var(self) -> &'static str {
        match self {
            Provider::Gemini => "GEMINI_API_KEY",
            Provider::OpenAi => "OPENAI_API_KEY",
            Provider::Claude => "ANTHROPIC_API_KEY",
        }
    }

    pub const fn base_url_env_var(self) -> &'static str {
        match self {
            Provider::Gemini => "GEMINI_BASE_URL",
            Provider::OpenAi => "OPENAI_BASE_URL",
            Provider::Claude => "ANTHROPIC_BASE_URL",
        }
    }

    pub const fn keyring_account(self) -> &'static str {
        match self {
            Provider::Gemini => "api_key:gemini",
            Provider::OpenAi => "api_key:openai",
            Provider::Claude => "api_key:claude",
        }
    }

    pub const fn api_guide_url(self) -> &'static str {
        match self {
            Provider::Gemini => "https://aistudio.google.com/app/apikey",
            Provider::OpenAi => "https://platform.openai.com/api-keys",
            Provider::Claude => "https://console.anthropic.com/settings/keys",
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gemini" | "google" | "google gemini" => Some(Provider::Gemini),
            "openai" | "gpt" | "openai (gpt)" => Some(Provider::OpenAi),
            "claude" | "anthropic" | "anthropic claude" => Some(Provider::Claude),
            _ => None,
        }
    }
}

/// Supported UI languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguage {
    #[default]
    En,
    Ja,
    Vi,
}

impl UiLanguage {
    pub const fn code(self) -> &'static str {
        match self {
            UiLanguage::En => "en",
            UiLanguage::Ja => "ja",
            UiLanguage::Vi => "vi",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            UiLanguage::En => "English",
            UiLanguage::Ja => "日本語",
            UiLanguage::Vi => "Tiếng Việt",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" => Some(UiLanguage::En),
            "ja" => Some(UiLanguage::Ja),
            "vi" => Some(UiLanguage::Vi),
            _ => None,
        }
    }
}

/// Desktop theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// Named throughput / rate-limit preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitPreset {
    SafeFree,
    #[default]
    Balanced,
    FastPaid,
    Custom,
}

/// Concrete preset values for rate limiting and batching.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PresetValues {
    pub max_concurrent_requests: u32,
    pub min_request_interval: f64,
    pub rpm_limit: u32,
    pub tpm_limit: u32,
    pub batch_size: u32,
    pub batch_max_chars: u32,
    pub section_max_chars: u32,
    pub max_retries_rate_limit: u32,
}

impl RateLimitPreset {
    pub const fn values(self) -> Option<PresetValues> {
        match self {
            RateLimitPreset::SafeFree => Some(PresetValues {
                max_concurrent_requests: 1,
                min_request_interval: 4.0,
                rpm_limit: 12,
                tpm_limit: 100_000,
                batch_size: 100,
                batch_max_chars: 12_000,
                section_max_chars: 12_000,
                max_retries_rate_limit: 8,
            }),
            RateLimitPreset::Balanced => Some(PresetValues {
                max_concurrent_requests: 2,
                min_request_interval: 0.5,
                rpm_limit: 45,
                tpm_limit: 0,
                batch_size: 100,
                batch_max_chars: 12_000,
                section_max_chars: 12_000,
                max_retries_rate_limit: 5,
            }),
            RateLimitPreset::FastPaid => Some(PresetValues {
                max_concurrent_requests: 4,
                min_request_interval: 0.2,
                rpm_limit: 0,
                tpm_limit: 0,
                batch_size: 100,
                batch_max_chars: 12_000,
                section_max_chars: 12_000,
                max_retries_rate_limit: 5,
            }),
            RateLimitPreset::Custom => None,
        }
    }
}

/// Options that affect how prompts are formed and how output documents are exported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslationOptions {
    pub keep_it_terms: bool,
    pub append_original_words: bool,
    pub custom_context: String,
    pub bilingual_mode: bool,
}

impl Default for TranslationOptions {
    fn default() -> Self {
        Self {
            keep_it_terms: true,
            append_original_words: false,
            custom_context: String::new(),
            bilingual_mode: false,
        }
    }
}

/// Numeric setting bounds (single source of truth matching v1 behavior).
pub mod bounds {
    pub const TEMPERATURE_MIN: f64 = 0.0;
    pub const TEMPERATURE_MAX: f64 = 2.0;

    pub const REQUEST_TIMEOUT_DEFAULT: f64 = 120.0;
    pub const REQUEST_TIMEOUT_MIN: f64 = 5.0;
    pub const REQUEST_TIMEOUT_MAX: f64 = 600.0;

    pub const MODEL_FETCH_TIMEOUT_DEFAULT: f64 = 30.0;
    pub const MODEL_FETCH_TIMEOUT_MIN: f64 = 3.0;
    pub const MODEL_FETCH_TIMEOUT_MAX: f64 = 120.0;

    pub const BATCH_SIZE_MIN: u32 = 1;
    pub const BATCH_SIZE_MAX: u32 = 500;

    pub const BATCH_MAX_CHARS_MIN: u32 = 200;
    pub const BATCH_MAX_CHARS_MAX: u32 = 100_000;

    pub const SECTION_MAX_CHARS_MIN: u32 = 200;
    pub const SECTION_MAX_CHARS_MAX: u32 = 100_000;

    pub const MAX_CONCURRENT_MIN: u32 = 1;
    pub const MAX_CONCURRENT_MAX: u32 = 20;

    pub const MIN_INTERVAL_MIN: f64 = 0.0;
    pub const MIN_INTERVAL_MAX: f64 = 60.0;

    pub const RPM_LIMIT_MAX: u32 = 10_000;
    pub const TPM_LIMIT_MAX: u32 = 10_000_000;

    pub const RETRIES_GENERAL_DEFAULT: u32 = 3;
    pub const RETRIES_GENERAL_MIN: u32 = 1;
    pub const RETRIES_GENERAL_MAX: u32 = 10;

    pub const RETRIES_RATE_LIMIT_MIN: u32 = 1;
    pub const RETRIES_RATE_LIMIT_MAX: u32 = 15;

    pub const RETRIES_FORMAT_DEFAULT: u32 = 2;
    pub const RETRIES_FORMAT_MIN: u32 = 1;
    pub const RETRIES_FORMAT_MAX: u32 = 10;
}

fn default_provider_map() -> BTreeMap<Provider, String> {
    Provider::ALL
        .into_iter()
        .map(|p| (p, String::new()))
        .collect()
}

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

fn default_request_timeout() -> f64 {
    bounds::REQUEST_TIMEOUT_DEFAULT
}

fn default_model_fetch_timeout() -> f64 {
    bounds::MODEL_FETCH_TIMEOUT_DEFAULT
}

fn default_target_language() -> String {
    DEFAULT_TARGET_LANGUAGE.to_owned()
}

fn default_batch_size() -> u32 {
    RateLimitPreset::Balanced.values().unwrap().batch_size
}

fn default_batch_max_chars() -> u32 {
    RateLimitPreset::Balanced.values().unwrap().batch_max_chars
}

fn default_section_max_chars() -> u32 {
    RateLimitPreset::Balanced
        .values()
        .unwrap()
        .section_max_chars
}

fn default_max_concurrent_requests() -> u32 {
    RateLimitPreset::Balanced
        .values()
        .unwrap()
        .max_concurrent_requests
}

fn default_min_request_interval() -> f64 {
    RateLimitPreset::Balanced
        .values()
        .unwrap()
        .min_request_interval
}

fn default_rpm_limit() -> u32 {
    RateLimitPreset::Balanced.values().unwrap().rpm_limit
}

fn default_tpm_limit() -> u32 {
    RateLimitPreset::Balanced.values().unwrap().tpm_limit
}

fn default_max_retries_general() -> u32 {
    bounds::RETRIES_GENERAL_DEFAULT
}

fn default_max_retries_rate_limit() -> u32 {
    RateLimitPreset::Balanced
        .values()
        .unwrap()
        .max_retries_rate_limit
}

fn default_max_retries_format() -> u32 {
    bounds::RETRIES_FORMAT_DEFAULT
}

/// RakuTrans AI v2 application configuration.
///
/// Note: API keys are intentionally NOT stored in `config.json`. They are persisted
/// in the native OS credential store via [`SecretStore`] with environment variable fallback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub ui_language: UiLanguage,
    pub theme_mode: ThemeMode,
    pub active_provider: Provider,
    #[serde(default = "default_provider_map")]
    pub base_urls: BTreeMap<Provider, String>,
    #[serde(default = "default_provider_map")]
    pub selected_models: BTreeMap<Provider, String>,
    pub temperature: Option<f64>,
    #[serde(default = "default_true")]
    pub strict_json_mode: bool,
    #[serde(default = "default_request_timeout")]
    pub request_timeout: f64,
    #[serde(default = "default_model_fetch_timeout")]
    pub model_fetch_timeout: f64,
    pub rate_limit_preset: RateLimitPreset,
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,
    #[serde(default = "default_batch_max_chars")]
    pub batch_max_chars: u32,
    #[serde(default = "default_section_max_chars")]
    pub section_max_chars: u32,
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: u32,
    #[serde(default = "default_min_request_interval")]
    pub min_request_interval: f64,
    #[serde(default = "default_rpm_limit")]
    pub rpm_limit: u32,
    #[serde(default = "default_tpm_limit")]
    pub tpm_limit: u32,
    #[serde(default = "default_max_retries_general")]
    pub max_retries_general: u32,
    #[serde(default = "default_max_retries_rate_limit")]
    pub max_retries_rate_limit: u32,
    #[serde(default = "default_max_retries_format")]
    pub max_retries_format: u32,
    #[serde(default = "default_target_language")]
    pub target_language: String,
    #[serde(default = "default_recent_target_languages")]
    pub recent_target_languages: Vec<String>,
    pub source_language: Option<String>,
    pub translation_options: TranslationOptions,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    pub skipped_update_version: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let balanced = RateLimitPreset::Balanced.values().unwrap();
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            ui_language: UiLanguage::En,
            theme_mode: ThemeMode::Dark,
            active_provider: Provider::Gemini,
            base_urls: default_provider_map(),
            selected_models: default_provider_map(),
            temperature: None,
            strict_json_mode: true,
            request_timeout: bounds::REQUEST_TIMEOUT_DEFAULT,
            model_fetch_timeout: bounds::MODEL_FETCH_TIMEOUT_DEFAULT,
            rate_limit_preset: RateLimitPreset::Balanced,
            batch_size: balanced.batch_size,
            batch_max_chars: balanced.batch_max_chars,
            section_max_chars: balanced.section_max_chars,
            max_concurrent_requests: balanced.max_concurrent_requests,
            min_request_interval: balanced.min_request_interval,
            rpm_limit: balanced.rpm_limit,
            tpm_limit: balanced.tpm_limit,
            max_retries_general: bounds::RETRIES_GENERAL_DEFAULT,
            max_retries_rate_limit: balanced.max_retries_rate_limit,
            max_retries_format: bounds::RETRIES_FORMAT_DEFAULT,
            target_language: DEFAULT_TARGET_LANGUAGE.to_owned(),
            recent_target_languages: default_recent_target_languages(),
            source_language: None,
            translation_options: TranslationOptions::default(),
            auto_check_updates: true,
            skipped_update_version: String::new(),
        }
    }
}

impl AppConfig {
    /// Returns the default path to `config.json`.
    pub fn default_config_path() -> PathBuf {
        get_app_config_dir().join(CONFIG_FILE_NAME)
    }

    /// Clamps all numeric fields, normalizes languages/maps, and synchronizes `rate_limit_preset`.
    pub fn normalize(&mut self) {
        self.schema_version = CONFIG_SCHEMA_VERSION;
        for prov in Provider::ALL {
            self.base_urls
                .entry(prov)
                .and_modify(|v| *v = v.trim().to_owned())
                .or_default();
            self.selected_models
                .entry(prov)
                .and_modify(|v| *v = v.trim().to_owned())
                .or_default();
        }

        self.temperature = self.temperature.and_then(|t| {
            if t.is_nan() {
                None
            } else {
                Some(t.clamp(bounds::TEMPERATURE_MIN, bounds::TEMPERATURE_MAX))
            }
        });
        self.request_timeout = if self.request_timeout.is_nan() {
            bounds::REQUEST_TIMEOUT_DEFAULT
        } else {
            self.request_timeout
                .clamp(bounds::REQUEST_TIMEOUT_MIN, bounds::REQUEST_TIMEOUT_MAX)
        };
        self.model_fetch_timeout = if self.model_fetch_timeout.is_nan() {
            bounds::MODEL_FETCH_TIMEOUT_DEFAULT
        } else {
            self.model_fetch_timeout.clamp(
                bounds::MODEL_FETCH_TIMEOUT_MIN,
                bounds::MODEL_FETCH_TIMEOUT_MAX,
            )
        };
        self.batch_size = self
            .batch_size
            .clamp(bounds::BATCH_SIZE_MIN, bounds::BATCH_SIZE_MAX);
        self.batch_max_chars = self
            .batch_max_chars
            .clamp(bounds::BATCH_MAX_CHARS_MIN, bounds::BATCH_MAX_CHARS_MAX);
        self.section_max_chars = self
            .section_max_chars
            .clamp(bounds::SECTION_MAX_CHARS_MIN, bounds::SECTION_MAX_CHARS_MAX);
        self.max_concurrent_requests = self
            .max_concurrent_requests
            .clamp(bounds::MAX_CONCURRENT_MIN, bounds::MAX_CONCURRENT_MAX);
        self.min_request_interval = if self.min_request_interval.is_nan() {
            default_min_request_interval()
        } else {
            self.min_request_interval
                .clamp(bounds::MIN_INTERVAL_MIN, bounds::MIN_INTERVAL_MAX)
        };
        self.rpm_limit = self.rpm_limit.min(bounds::RPM_LIMIT_MAX);
        self.tpm_limit = self.tpm_limit.min(bounds::TPM_LIMIT_MAX);
        self.max_retries_general = self
            .max_retries_general
            .clamp(bounds::RETRIES_GENERAL_MIN, bounds::RETRIES_GENERAL_MAX);
        self.max_retries_rate_limit = self.max_retries_rate_limit.clamp(
            bounds::RETRIES_RATE_LIMIT_MIN,
            bounds::RETRIES_RATE_LIMIT_MAX,
        );
        self.max_retries_format = self
            .max_retries_format
            .clamp(bounds::RETRIES_FORMAT_MIN, bounds::RETRIES_FORMAT_MAX);

        self.target_language = normalize_language_name(Some(&self.target_language));

        let mut deduped = Vec::with_capacity(MAX_RECENT_TARGET_LANGUAGES);
        for lang in &self.recent_target_languages {
            let norm = normalize_language_name(Some(lang));
            if !deduped.contains(&norm) {
                deduped.push(norm);
                if deduped.len() == MAX_RECENT_TARGET_LANGUAGES {
                    break;
                }
            }
        }
        if deduped.is_empty() {
            deduped = default_recent_target_languages();
        }
        if !deduped.contains(&self.target_language) {
            deduped.insert(0, self.target_language.clone());
            deduped.truncate(MAX_RECENT_TARGET_LANGUAGES);
        }
        self.recent_target_languages = deduped;

        self.source_language = self
            .source_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.skipped_update_version = self.skipped_update_version.trim().to_owned();
        self.rate_limit_preset = self.detect_rate_limit_preset();
    }

    /// Applies a named rate-limit & batching preset (`Custom` is a no-op).
    pub fn apply_rate_limit_preset(&mut self, preset: RateLimitPreset) {
        let Some(vals) = preset.values() else {
            return;
        };
        self.rate_limit_preset = preset;
        self.max_concurrent_requests = vals.max_concurrent_requests;
        self.min_request_interval = vals.min_request_interval;
        self.rpm_limit = vals.rpm_limit;
        self.tpm_limit = vals.tpm_limit;
        self.batch_size = vals.batch_size;
        self.batch_max_chars = vals.batch_max_chars;
        self.section_max_chars = vals.section_max_chars;
        self.max_retries_rate_limit = vals.max_retries_rate_limit;
    }

    /// Detects whether current parameters match a built-in preset, else `RateLimitPreset::Custom`.
    pub fn detect_rate_limit_preset(&self) -> RateLimitPreset {
        for preset in [
            RateLimitPreset::SafeFree,
            RateLimitPreset::Balanced,
            RateLimitPreset::FastPaid,
        ] {
            if let Some(v) = preset.values()
                && self.max_concurrent_requests == v.max_concurrent_requests
                && (self.min_request_interval - v.min_request_interval).abs() < 1e-6
                && self.rpm_limit == v.rpm_limit
                && self.tpm_limit == v.tpm_limit
                && self.batch_size == v.batch_size
                && self.batch_max_chars == v.batch_max_chars
                && self.section_max_chars == v.section_max_chars
                && self.max_retries_rate_limit == v.max_retries_rate_limit
            {
                return preset;
            }
        }
        RateLimitPreset::Custom
    }

    /// Adds a language to the front of `recent_target_languages` (MRU, deduplicated).
    pub fn record_recent_target_language(&mut self, lang_name: &str) {
        let norm = normalize_language_name(Some(lang_name));
        self.recent_target_languages.retain(|l| l != &norm);
        self.recent_target_languages.insert(0, norm);
        self.recent_target_languages
            .truncate(MAX_RECENT_TARGET_LANGUAGES);
    }

    /// Resolves the effective API key for `provider` (or `active_provider`):
    /// checks the [`SecretStore`] first, then falls back dynamically to environment variables.
    pub fn get_effective_api_key(
        &self,
        store: &dyn SecretStore,
        provider: Option<Provider>,
    ) -> Result<String> {
        let target = provider.unwrap_or(self.active_provider);
        if let Some(stored) = store.get_secret(target.keyring_account())? {
            let trimmed = stored.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
        if let Ok(env_val) = std::env::var(target.api_key_env_var()) {
            let trimmed = env_val.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
        Ok(String::new())
    }

    /// Stores or deletes an API key in the OS [`SecretStore`].
    pub fn set_api_key(
        &self,
        store: &dyn SecretStore,
        provider: Provider,
        api_key: &str,
    ) -> Result<()> {
        store.set_secret(provider.keyring_account(), api_key)
    }

    /// Resolves the effective custom base URL for `provider` (or `active_provider`),
    /// falling back to the corresponding `*_BASE_URL` environment variable.
    pub fn get_effective_base_url(&self, provider: Option<Provider>) -> String {
        let target = provider.unwrap_or(self.active_provider);
        if let Some(url) = self.base_urls.get(&target) {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if let Ok(env_val) = std::env::var(target.base_url_env_var()) {
            let trimmed = env_val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        String::new()
    }

    /// Returns the selected model ID for the active provider, or an empty string if unset.
    pub fn get_active_model(&self) -> &str {
        self.selected_models
            .get(&self.active_provider)
            .map(String::as_str)
            .unwrap_or("")
            .trim()
    }

    /// Sets the selected model ID for the active provider.
    pub fn set_active_model(&mut self, model: impl Into<String>) {
        self.selected_models
            .insert(self.active_provider, model.into().trim().to_owned());
    }

    /// Saves configuration atomically to `path` with owner-only permissions on Unix.
    pub fn save_to(&mut self, path: &Path) -> Result<()> {
        self.normalize();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let json = serde_json::to_string_pretty(self).map_err(|e| {
            RakuTransError::InvalidInput(format!("Failed to serialize config: {e}"))
        })?;

        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(json.as_bytes())?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }

        tmp.persist(path).map_err(|e| RakuTransError::Io(e.error))?;
        Ok(())
    }

    /// Saves configuration to the default OS config path.
    pub fn save(&mut self) -> Result<()> {
        self.save_to(&Self::default_config_path())
    }

    /// Loads configuration from `path`. If missing, creates defaults and saves them.
    /// If corrupt JSON, returns normalized defaults without crashing.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            let mut cfg = Self::default();
            cfg.save_to(path)?;
            return Ok(cfg);
        }
        let raw = std::fs::read_to_string(path)?;
        let mut cfg = serde_json::from_str::<AppConfig>(&raw).unwrap_or_default();
        cfg.normalize();
        Ok(cfg)
    }

    /// Loads configuration from the default OS config path.
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::default_config_path())
    }
}
