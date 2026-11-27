//! Tauri IPC command handlers exposing RakuTrans AI v2 core, LLM, formats, and converter crates.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use rakutrans_convert::{
    convert_file_with_cancel, get_convert_options, get_convertible_extensions,
};
use rakutrans_core::config::bounds;
use rakutrans_core::{
    APP_NAME, APP_VERSION, AppConfig, DiagnosticInfo, HIGH_REQUEST_WARNING_THRESHOLD, I18nManager,
    LARGE_FILE_REQUEST_FALLBACK_THRESHOLD, LARGE_FILE_SIZE_BYTES, Provider, RakuTransError,
    RateLimitPreset, SecretStore, TranslationOptions, UiLanguage, diagnose_error,
    get_all_languages,
};
use rakutrans_formats::{
    InspectInfo, ProgressCallback, TranslateRequest, TranslationContext,
    estimate_translation_requests, get_format_metadata,
};
use rakutrans_llm::{CompletionRequest, LlmManager, create_llm_client, fetch_live_models};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::state::AppState;
use crate::updater::{UpdateCheckResult, check_for_updates, is_safe_https_url};

pub const EVENT_TRANSLATION_PROGRESS: &str = "translation-progress";
pub const EVENT_CONVERSION_PROGRESS: &str = "conversion-progress";

/// Structured error returned by Tauri IPC commands so the UI can render localized diagnostics.
#[derive(Debug, Clone, Serialize)]
pub struct CommandError {
    pub message: String,
    pub diagnostic: Option<Box<DiagnosticInfo>>,
}

impl CommandError {
    pub fn plain(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            diagnostic: None,
        }
    }

    pub fn diagnosed(err: &RakuTransError, lang: UiLanguage) -> Self {
        let i18n = I18nManager::new(lang);
        let diag = diagnose_error(err, &i18n);
        Self {
            message: diag.message.clone(),
            diagnostic: Some(Box::new(diag)),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub api_key_env_var: &'static str,
    pub base_url_env_var: &'static str,
    pub api_guide_url: &'static str,
    pub guide_i18n_key: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct LanguageOption {
    pub code: &'static str,
    pub name: &'static str,
    pub native_name: &'static str,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiKeyStatus {
    pub has_key: bool,
    /// `"keychain"` | `"env"` | `"none"`
    pub source: &'static str,
    pub masked_preview: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingBoundsDto {
    pub temperature_min: f64,
    pub temperature_max: f64,
    pub request_timeout_min: f64,
    pub request_timeout_max: f64,
    pub batch_size_min: u32,
    pub batch_size_max: u32,
    pub batch_max_chars_min: u32,
    pub batch_max_chars_max: u32,
    pub section_max_chars_min: u32,
    pub section_max_chars_max: u32,
    pub max_concurrent_min: u32,
    pub max_concurrent_max: u32,
    pub min_interval_min: f64,
    pub min_interval_max: f64,
    pub rpm_limit_max: u32,
    pub tpm_limit_max: u32,
    pub retries_rate_limit_min: u32,
    pub retries_rate_limit_max: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapState {
    pub app_name: &'static str,
    pub app_version: &'static str,
    pub os: &'static str,
    pub config: AppConfig,
    pub languages: Vec<LanguageOption>,
    pub providers: Vec<ProviderDescriptor>,
    pub api_key_status: BTreeMap<String, ApiKeyStatus>,
    pub cached_models: BTreeMap<String, Vec<String>>,
    pub cache_count: usize,
    pub supported_extensions: Vec<String>,
    pub bilingual_extensions: Vec<String>,
    pub convertible_extensions: Vec<String>,
    pub locale_catalog: HashMap<String, String>,
    pub bounds: SettingBoundsDto,
    pub large_file_size_bytes: u64,
    pub high_request_warning_threshold: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInspectionDto {
    pub path: String,
    pub file_name: String,
    pub extension: String,
    pub size_bytes: u64,
    pub is_translatable: bool,
    pub supports_bilingual: bool,
    pub is_convertible: bool,
    pub convert_options: Vec<String>,
    pub badge_label: String,
    pub badge_i18n_key: Option<String>,
    pub inspect_badge_key: Option<String>,
    pub inspect_info: Option<InspectInfo>,
    pub estimated_requests: usize,
    pub is_large_file: bool,
    pub needs_high_request_confirm: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgressPayload {
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TranslationOutputDto {
    pub output_path: String,
    pub file_name: String,
    pub cache_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConversionOutputDto {
    pub output_path: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestConnectionResult {
    pub ok: bool,
    pub model: String,
    pub latency_ms: u128,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartTranslationArgs {
    pub file_path: String,
    pub target_lang: String,
    pub source_lang: Option<String>,
    pub options: TranslationOptions,
    pub custom_output_path: Option<String>,
}

/// Masks an API key safely for UI display without exposing secret material.
pub fn mask_api_key(secret: &str) -> String {
    let trimmed = secret.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 8 {
        return "••••••••".to_owned();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}••••{suffix}")
}

fn provider_api_key_status(store: &dyn SecretStore, provider: Provider) -> ApiKeyStatus {
    if let Ok(Some(stored)) = store.get_secret(provider.keyring_account()) {
        let trimmed = stored.trim();
        if !trimmed.is_empty() {
            return ApiKeyStatus {
                has_key: true,
                source: "keychain",
                masked_preview: mask_api_key(trimmed),
            };
        }
    }
    if let Ok(env_val) = std::env::var(provider.api_key_env_var()) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return ApiKeyStatus {
                has_key: true,
                source: "env",
                masked_preview: mask_api_key(trimmed),
            };
        }
    }
    ApiKeyStatus {
        has_key: false,
        source: "none",
        masked_preview: String::new(),
    }
}

fn all_api_key_statuses(store: &dyn SecretStore) -> BTreeMap<String, ApiKeyStatus> {
    Provider::ALL
        .into_iter()
        .map(|p| (p.id().to_owned(), provider_api_key_status(store, p)))
        .collect()
}

fn provider_descriptors() -> Vec<ProviderDescriptor> {
    Provider::ALL
        .into_iter()
        .map(|p| ProviderDescriptor {
            id: p.id(),
            display_name: p.display_name(),
            api_key_env_var: p.api_key_env_var(),
            base_url_env_var: p.base_url_env_var(),
            api_guide_url: p.api_guide_url(),
            guide_i18n_key: match p {
                Provider::Gemini => "guide_gemini",
                Provider::OpenAi => "guide_openai",
                Provider::Claude => "guide_claude",
            },
        })
        .collect()
}

fn parse_provider(raw: &str) -> Result<Provider, CommandError> {
    Provider::from_name(raw).ok_or_else(|| CommandError::plain(format!("Unknown provider: {raw}")))
}

#[tauri::command]
pub fn get_bootstrap_state(state: State<'_, AppState>) -> Result<BootstrapState, CommandError> {
    let config = state.snapshot_config();
    let languages = get_all_languages()
        .iter()
        .map(|l| LanguageOption {
            code: l.code,
            name: l.name,
            native_name: l.native_name,
            display_name: l.display_name(),
        })
        .collect();

    let cached_models = Provider::ALL
        .into_iter()
        .map(|p| (p.id().to_owned(), state.models_cache.load_models(p)))
        .collect();

    let cache_count = state.cache.count().unwrap_or(0);

    Ok(BootstrapState {
        app_name: APP_NAME,
        app_version: APP_VERSION,
        os: std::env::consts::OS,
        locale_catalog: I18nManager::export_catalog(config.ui_language).clone(),
        config,
        languages,
        providers: provider_descriptors(),
        api_key_status: all_api_key_statuses(state.secrets.as_ref()),
        cached_models,
        cache_count,
        supported_extensions: state.registry.get_supported_extensions(),
        bilingual_extensions: state.registry.get_bilingual_extensions(),
        convertible_extensions: get_convertible_extensions(),
        bounds: SettingBoundsDto {
            temperature_min: bounds::TEMPERATURE_MIN,
            temperature_max: bounds::TEMPERATURE_MAX,
            request_timeout_min: bounds::REQUEST_TIMEOUT_MIN,
            request_timeout_max: bounds::REQUEST_TIMEOUT_MAX,
            batch_size_min: bounds::BATCH_SIZE_MIN,
            batch_size_max: bounds::BATCH_SIZE_MAX,
            batch_max_chars_min: bounds::BATCH_MAX_CHARS_MIN,
            batch_max_chars_max: bounds::BATCH_MAX_CHARS_MAX,
            section_max_chars_min: bounds::SECTION_MAX_CHARS_MIN,
            section_max_chars_max: bounds::SECTION_MAX_CHARS_MAX,
            max_concurrent_min: bounds::MAX_CONCURRENT_MIN,
            max_concurrent_max: bounds::MAX_CONCURRENT_MAX,
            min_interval_min: bounds::MIN_INTERVAL_MIN,
            min_interval_max: bounds::MIN_INTERVAL_MAX,
            rpm_limit_max: bounds::RPM_LIMIT_MAX,
            tpm_limit_max: bounds::TPM_LIMIT_MAX,
            retries_rate_limit_min: bounds::RETRIES_RATE_LIMIT_MIN,
            retries_rate_limit_max: bounds::RETRIES_RATE_LIMIT_MAX,
        },
        large_file_size_bytes: LARGE_FILE_SIZE_BYTES,
        high_request_warning_threshold: HIGH_REQUEST_WARNING_THRESHOLD,
    })
}

#[tauri::command]
pub fn get_locale_catalog(lang: String) -> HashMap<String, String> {
    let ui_lang = UiLanguage::from_code(&lang).unwrap_or(UiLanguage::En);
    I18nManager::export_catalog(ui_lang).clone()
}

#[tauri::command]
pub fn save_config(
    state: State<'_, AppState>,
    config: AppConfig,
) -> Result<AppConfig, CommandError> {
    state
        .update_config(|cfg| *cfg = config)
        .map_err(CommandError::plain)
}

#[tauri::command]
pub fn apply_rate_preset(
    state: State<'_, AppState>,
    preset: RateLimitPreset,
) -> Result<AppConfig, CommandError> {
    state
        .update_config(|cfg| cfg.apply_rate_limit_preset(preset))
        .map_err(CommandError::plain)
}

#[tauri::command]
pub fn reset_advanced_defaults(state: State<'_, AppState>) -> Result<AppConfig, CommandError> {
    state
        .update_config(|cfg| {
            cfg.apply_rate_limit_preset(RateLimitPreset::Balanced);
            cfg.temperature = None;
            cfg.request_timeout = bounds::REQUEST_TIMEOUT_DEFAULT;
            cfg.strict_json_mode = true;
            cfg.max_retries_general = bounds::RETRIES_GENERAL_DEFAULT;
            cfg.max_retries_format = bounds::RETRIES_FORMAT_DEFAULT;
        })
        .map_err(CommandError::plain)
}

#[tauri::command]
pub fn set_api_key(
    state: State<'_, AppState>,
    provider: String,
    api_key: String,
) -> Result<ApiKeyStatus, CommandError> {
    let prov = parse_provider(&provider)?;
    let cfg = state.snapshot_config();
    cfg.set_api_key(state.secrets.as_ref(), prov, &api_key)
        .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;
    Ok(provider_api_key_status(state.secrets.as_ref(), prov))
}

#[tauri::command]
pub async fn fetch_models(
    state: State<'_, AppState>,
    provider: String,
    api_key_override: Option<String>,
    base_url_override: Option<String>,
) -> Result<Vec<String>, CommandError> {
    let prov = parse_provider(&provider)?;
    let cfg = state.snapshot_config();
    let i18n = I18nManager::new(cfg.ui_language);

    let key = match api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(k) => k.to_owned(),
        None => cfg
            .get_effective_api_key(state.secrets.as_ref(), Some(prov))
            .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?,
    };

    if key.is_empty() {
        return Err(CommandError::plain(i18n.t("err_enter_api_key_models")));
    }

    let base_url = match base_url_override.as_deref().map(str::trim) {
        Some(u) if !u.is_empty() => Some(u.to_owned()),
        Some(_) => None,
        None => {
            let eff = cfg.get_effective_base_url(Some(prov));
            if eff.is_empty() { None } else { Some(eff) }
        }
    };

    let models = fetch_live_models(
        prov,
        &key,
        base_url.as_deref(),
        cfg.model_fetch_timeout,
        Some(state.models_cache.as_ref()),
    )
    .await
    .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;

    if models.is_empty() {
        return Err(CommandError::plain(
            i18n.t_fmt("err_no_models_returned", &[("provider", prov.id())]),
        ));
    }

    Ok(models)
}

#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    provider: String,
    model: String,
    api_key_override: Option<String>,
    base_url_override: Option<String>,
) -> Result<TestConnectionResult, CommandError> {
    let prov = parse_provider(&provider)?;
    let cfg = state.snapshot_config();
    let i18n = I18nManager::new(cfg.ui_language);
    let model_trimmed = model.trim().to_owned();
    if model_trimmed.is_empty() {
        return Err(CommandError::plain(i18n.t("err_select_model")));
    }

    let key = match api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(k) => k.to_owned(),
        None => cfg
            .get_effective_api_key(state.secrets.as_ref(), Some(prov))
            .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?,
    };
    if key.is_empty() {
        return Err(CommandError::plain(i18n.t("err_enter_api_key")));
    }

    let base_url = match base_url_override.as_deref().map(str::trim) {
        Some(u) if !u.is_empty() => Some(u.to_owned()),
        Some(_) => None,
        None => {
            let eff = cfg.get_effective_base_url(Some(prov));
            if eff.is_empty() { None } else { Some(eff) }
        }
    };

    let client = create_llm_client(
        prov,
        &key,
        base_url.as_deref(),
        cfg.request_timeout.min(30.0),
        cfg.temperature,
        false,
        Some(Arc::clone(&state.models_cache)),
    )
    .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;

    let started = Instant::now();
    client
        .generate_completion(CompletionRequest {
            system_prompt: "You are a connectivity test endpoint. Reply briefly.".to_owned(),
            user_prompt: "Reply with OK.".to_owned(),
            model_name: model_trimmed.clone(),
            is_json: false,
        })
        .await
        .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;

    Ok(TestConnectionResult {
        ok: true,
        model: model_trimmed,
        latency_ms: started.elapsed().as_millis(),
    })
}

#[tauri::command]
pub async fn inspect_file(
    state: State<'_, AppState>,
    path: String,
) -> Result<FileInspectionDto, CommandError> {
    let cfg = state.snapshot_config();
    let registry = Arc::clone(&state.registry);
    let path_buf = PathBuf::from(&path);

    let meta = std::fs::metadata(&path_buf)
        .map_err(|e| CommandError::diagnosed(&RakuTransError::Io(e), cfg.ui_language))?;
    if !meta.is_file() {
        return Err(CommandError::plain("Selected path is not a file."));
    }

    let size_bytes = meta.len();
    let file_name = path_buf
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document")
        .to_owned();
    let extension = path_buf
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();

    let is_translatable = registry.is_supported(&path);
    let supports_bilingual = registry.supports_bilingual(&path);
    let convert_options: Vec<String> = get_convert_options(&path)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let is_convertible = !convert_options.is_empty();
    let fmt_meta = get_format_metadata(&path);

    let inspect_info = if is_translatable {
        let reg_clone = Arc::clone(&registry);
        let p_clone = path_buf.clone();
        let info = tokio::task::spawn_blocking(move || reg_clone.inspect(&p_clone))
            .await
            .map_err(|e| CommandError::plain(format!("Inspection task failed: {e}")))?;
        Some(info)
    } else {
        None
    };

    let estimated_requests = inspect_info
        .as_ref()
        .map(|info| estimate_translation_requests(info, Some(&cfg)))
        .unwrap_or(0);

    let is_large_file = size_bytes >= LARGE_FILE_SIZE_BYTES
        || estimated_requests >= LARGE_FILE_REQUEST_FALLBACK_THRESHOLD as usize;
    let needs_high_request_confirm = estimated_requests >= HIGH_REQUEST_WARNING_THRESHOLD as usize;

    Ok(FileInspectionDto {
        path,
        file_name,
        extension,
        size_bytes,
        is_translatable,
        supports_bilingual,
        is_convertible,
        convert_options,
        badge_label: fmt_meta
            .as_ref()
            .map(|m| m.badge.to_owned())
            .unwrap_or_else(|| "File".to_owned()),
        badge_i18n_key: fmt_meta
            .as_ref()
            .and_then(|m| m.badge_i18n_key.map(str::to_owned)),
        inspect_badge_key: fmt_meta.as_ref().map(|m| m.inspect_badge_key.to_owned()),
        inspect_info,
        estimated_requests,
        is_large_file,
        needs_high_request_confirm,
    })
}

#[tauri::command]
pub async fn start_translation(
    app: AppHandle,
    state: State<'_, AppState>,
    args: StartTranslationArgs,
) -> Result<TranslationOutputDto, CommandError> {
    let mut cfg = state.snapshot_config();
    let i18n = I18nManager::new(cfg.ui_language);

    // Pre-flight validation for API key & selected model
    let api_key = cfg
        .get_effective_api_key(state.secrets.as_ref(), None)
        .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;
    if api_key.trim().is_empty() {
        let err = RakuTransError::Auth {
            status: Some(401),
            code: Some("invalid_api_key".to_owned()),
            message: i18n.t_fmt("err_no_api_key", &[("provider", cfg.active_provider.id())]),
        };
        return Err(CommandError::diagnosed(&err, cfg.ui_language));
    }

    if cfg.get_active_model().trim().is_empty() {
        let err = RakuTransError::ModelNotFound {
            status: Some(400),
            message: i18n.t_fmt("err_no_model", &[("provider", cfg.active_provider.id())]),
        };
        return Err(CommandError::diagnosed(&err, cfg.ui_language));
    }

    // Persist MRU target language and latest translation options
    cfg = state
        .update_config(|c| {
            c.target_language = args.target_lang.clone();
            c.record_recent_target_language(&args.target_lang);
            c.translation_options = args.options.clone();
        })
        .map_err(CommandError::plain)?;

    let task_guard = state.begin_task().map_err(CommandError::plain)?;
    let cancel = task_guard.token();

    let llm = Arc::new(LlmManager::new(
        cfg.clone(),
        Arc::clone(&state.secrets),
        Arc::clone(&state.models_cache),
    ));
    let ctx = TranslationContext::new(cfg.clone(), llm, Arc::clone(&state.cache));

    let app_for_progress = app.clone();
    let progress_cb: ProgressCallback = Arc::new(move |percent, message| {
        let _ = app_for_progress.emit(
            EVENT_TRANSLATION_PROGRESS,
            ProgressPayload {
                percent,
                message: message.to_owned(),
            },
        );
    });

    let mut req = TranslateRequest::new(&args.file_path)
        .with_target_lang(args.target_lang)
        .with_options(args.options)
        .with_progress(progress_cb)
        .with_cancel(cancel);

    if let Some(src) = args.source_lang.filter(|s| !s.trim().is_empty()) {
        req = req.with_source_lang(src);
    }
    if let Some(out) = args.custom_output_path.filter(|s| !s.trim().is_empty()) {
        req = req.with_custom_output_path(out);
    }

    let output_path = state
        .registry
        .translate_file(&ctx, &req)
        .await
        .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;

    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output")
        .to_owned();
    let cache_count = state.cache.count().unwrap_or(0);

    Ok(TranslationOutputDto {
        output_path: output_path.to_string_lossy().into_owned(),
        file_name,
        cache_count,
    })
}

#[tauri::command]
pub async fn start_conversion(
    app: AppHandle,
    state: State<'_, AppState>,
    file_path: String,
    target_format: String,
    custom_output_path: Option<String>,
) -> Result<ConversionOutputDto, CommandError> {
    let cfg = state.snapshot_config();
    let i18n = I18nManager::new(cfg.ui_language);
    let task_guard = state.begin_task().map_err(CommandError::plain)?;
    let cancel = task_guard.token();

    let target_upper = target_format
        .trim()
        .trim_start_matches('.')
        .to_ascii_uppercase();
    let _ = app.emit(
        EVENT_CONVERSION_PROGRESS,
        ProgressPayload {
            percent: 25,
            message: i18n.t_fmt("converting_progress", &[("target", &target_upper)]),
        },
    );

    let src_path = PathBuf::from(&file_path);
    let custom_out = custom_output_path
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let tgt_fmt = target_format.clone();

    let result = tokio::task::spawn_blocking(move || {
        convert_file_with_cancel(&src_path, &tgt_fmt, custom_out.as_deref(), Some(&cancel))
    })
    .await
    .map_err(|e| CommandError::plain(format!("Conversion task failed: {e}")))?
    .map_err(|e| CommandError::diagnosed(&e, cfg.ui_language))?;

    let file_name = result
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("converted")
        .to_owned();

    let _ = app.emit(
        EVENT_CONVERSION_PROGRESS,
        ProgressPayload {
            percent: 100,
            message: i18n.t_fmt("convert_success", &[("filename", &file_name)]),
        },
    );

    Ok(ConversionOutputDto {
        output_path: result.to_string_lossy().into_owned(),
        file_name,
    })
}

#[tauri::command]
pub fn cancel_active_task(state: State<'_, AppState>) -> bool {
    state.cancel_active()
}

#[tauri::command]
pub fn get_cache_count(state: State<'_, AppState>) -> Result<usize, CommandError> {
    state
        .cache
        .count()
        .map_err(|e| CommandError::plain(e.to_string()))
}

#[tauri::command]
pub fn clear_cache(state: State<'_, AppState>) -> Result<usize, CommandError> {
    state
        .cache
        .clear()
        .map_err(|e| CommandError::plain(e.to_string()))?;
    Ok(0)
}

#[tauri::command]
pub fn save_copy_as(source_path: String, dest_path: String) -> Result<String, CommandError> {
    let src = Path::new(&source_path);
    let dst = Path::new(&dest_path);
    if !src.exists() {
        return Err(CommandError::plain(format!(
            "Source file not found: {source_path}"
        )));
    }
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| CommandError::plain(e.to_string()))?;
    }
    std::fs::copy(src, dst).map_err(|e| CommandError::plain(e.to_string()))?;
    Ok(dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output")
        .to_owned())
}

#[tauri::command]
pub fn open_output_file(path: String) -> Result<(), CommandError> {
    let target = Path::new(&path);
    if !target.exists() {
        return Err(CommandError::plain(format!("File not found: {path}")));
    }
    spawn_os_open(target)
}

#[tauri::command]
pub fn reveal_in_folder(path: String) -> Result<(), CommandError> {
    let target = Path::new(&path);
    if !target.exists() {
        return Err(CommandError::plain(format!("Path not found: {path}")));
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(target)
            .spawn()
            .map_err(|e| CommandError::plain(e.to_string()))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(format!("/select,{}", target.display()))
            .spawn()
            .map_err(|e| CommandError::plain(e.to_string()))?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = target.parent().unwrap_or(target);
        spawn_os_open(dir)
    }
}

#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), CommandError> {
    let trimmed = url.trim();
    if !is_safe_https_url(trimmed) {
        return Err(CommandError::plain(
            "Only HTTPS URLs can be opened externally.",
        ));
    }
    spawn_os_open_str(trimmed)
}

fn spawn_os_open(path: &Path) -> Result<(), CommandError> {
    spawn_os_open_str(&path.to_string_lossy())
}

fn spawn_os_open_str(target: &str) -> Result<(), CommandError> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(target)
            .spawn()
            .map_err(|e| CommandError::plain(e.to_string()))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", target])
            .spawn()
            .map_err(|e| CommandError::plain(e.to_string()))?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| CommandError::plain(e.to_string()))?;
        Ok(())
    }
}

#[tauri::command]
pub async fn check_updates(state: State<'_, AppState>) -> Result<UpdateCheckResult, CommandError> {
    let cfg = state.snapshot_config();
    Ok(check_for_updates(cfg.ui_language).await)
}

#[tauri::command]
pub fn skip_update_version(
    state: State<'_, AppState>,
    version: String,
) -> Result<AppConfig, CommandError> {
    state
        .update_config(|cfg| {
            cfg.skipped_update_version = version.trim().to_owned();
        })
        .map_err(CommandError::plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakutrans_core::MemorySecretStore;

    #[test]
    fn masks_api_keys_without_exposing_middle() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short"), "••••••••");
        assert_eq!(mask_api_key("sk-proj-1234567890abcd"), "sk-p••••abcd");
    }

    #[test]
    fn key_status_reports_keychain_masked_preview() {
        let store = MemorySecretStore::new();
        store
            .set_secret(
                Provider::Gemini.keyring_account(),
                "AIzaSyDemoSecretKey9999",
            )
            .unwrap();
        let status = provider_api_key_status(&store, Provider::Gemini);
        assert!(status.has_key);
        assert_eq!(status.source, "keychain");
        assert_eq!(status.masked_preview, "AIza••••9999");
        assert!(!status.masked_preview.contains("DemoSecret"));
    }
}
