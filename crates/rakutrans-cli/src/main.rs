//! Headless CLI for RakuTrans AI v2 (`rakutrans`).
//!
//! Provides full document inspection, AI translation, pure-Rust offline format conversion,
//! model listing/fetching, and SQLite translation memory cache management.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use rakutrans_cache::TranslationCache;
use rakutrans_convert::{
    convert_file_with_cancel, get_convert_options, get_convertible_extensions,
};
use rakutrans_core::{
    APP_NAME, APP_VERSION, AppConfig, I18nManager, OsKeyringStore, Provider, RateLimitPreset,
    SecretStore, TranslationOptions, get_app_config_dir, get_app_data_dir,
};
use rakutrans_formats::{
    ProgressCallback, TranslateRequest, TranslationContext, TranslatorRegistry,
    estimate_translation_requests,
};
use rakutrans_llm::{LlmManager, ModelsCache, fetch_live_models};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "rakutrans",
    version,
    about = "RakuTrans AI v2 — Pure-Rust Document AI Translator & Format Converter CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPreset {
    SafeFree,
    Balanced,
    FastPaid,
}

impl From<CliPreset> for RateLimitPreset {
    fn from(value: CliPreset) -> Self {
        match value {
            CliPreset::SafeFree => RateLimitPreset::SafeFree,
            CliPreset::Balanced => RateLimitPreset::Balanced,
            CliPreset::FastPaid => RateLimitPreset::FastPaid,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print application metadata, active configuration summary, and supported formats.
    Info,

    /// Inspect a document's structure, estimated API calls, and conversion targets.
    Inspect {
        /// Path to the document file.
        file: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Translate a document using the configured or overridden AI provider.
    Translate {
        /// Input document path (.pdf, .docx, .pptx, .xlsx, .md, .txt, .csv, .tsv, .json).
        file: PathBuf,
        /// Target language name or ISO code (e.g. "vi", "English", "Japanese"). Defaults to saved config.
        #[arg(short = 't', long)]
        target: Option<String>,
        /// Optional source language name or ISO code (defaults to auto-detect).
        #[arg(short = 's', long)]
        source: Option<String>,
        /// Temporary AI provider override (Gemini, OpenAI, Claude). Does not modify config.json.
        #[arg(short = 'p', long)]
        provider: Option<String>,
        /// Temporary model ID override (requires --provider). Does not modify config.json.
        #[arg(short = 'm', long)]
        model: Option<String>,
        /// Custom output file path (defaults to smart non-colliding sibling path).
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
        /// Output bilingual document (supported for .xlsx and .pdf).
        #[arg(long, default_value_t = false)]
        bilingual: bool,
        /// Translate IT/technical terms instead of keeping them untranslated.
        #[arg(long, default_value_t = false)]
        no_keep_terms: bool,
        /// Append original source words in parentheses for quoted terms.
        #[arg(long, default_value_t = false)]
        append_source: bool,
        /// Custom glossary or domain context appended to the translation prompt.
        #[arg(long, default_value = "")]
        context: String,
        /// Temporary rate-limit / throughput preset override.
        #[arg(long, value_enum)]
        preset: Option<CliPreset>,
    },

    /// Convert a document directly between supported formats (offline, pure Rust).
    Convert {
        /// Input file path.
        file: PathBuf,
        /// Target format extension (e.g. pdf, docx, md, txt, xlsx, csv).
        #[arg(long)]
        to: String,
        /// Optional custom output file path.
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },

    /// List cached models or fetch live models for a provider.
    Models {
        /// Provider name (Gemini, OpenAI, Claude).
        provider: String,
        /// Fetch live models from the provider API instead of reading local cache.
        #[arg(long, default_value_t = false)]
        fetch: bool,
    },

    /// Inspect or clear the local SQLite translation memory cache.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Debug, Subcommand)]
enum CacheAction {
    /// Print cached entry count and SQLite database path.
    Stats,
    /// Permanently delete all cached translations.
    Clear,
}

fn spawn_ctrl_c_watcher(cancel: CancellationToken) {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nCancelling operation...");
            cancel.cancel();
        }
    });
}

fn handle_info() -> Result<()> {
    let config = AppConfig::load().unwrap_or_default();
    let registry = TranslatorRegistry::with_builtin_formats();
    let model = {
        let m = config.get_active_model();
        if m.is_empty() { "(none)" } else { m }
    };

    println!("{APP_NAME} v{APP_VERSION}");
    println!("Config dir:           {}", get_app_config_dir().display());
    println!("Data dir:             {}", get_app_data_dir().display());
    println!(
        "Active provider:      {} (model: {model})",
        config.active_provider.id()
    );
    println!("Target language:      {}", config.target_language);
    println!(
        "Translate formats:    {}",
        registry.get_supported_extensions().join(", ")
    );
    println!(
        "Bilingual formats:    {}",
        registry.get_bilingual_extensions().join(", ")
    );
    println!(
        "Convertible formats:  {}",
        get_convertible_extensions().join(", ")
    );
    Ok(())
}

fn handle_inspect(file: PathBuf, as_json: bool) -> Result<()> {
    if !file.exists() {
        bail!("File not found: {}", file.display());
    }
    let meta = std::fs::metadata(&file)?;
    let config = AppConfig::load().unwrap_or_default();
    let registry = TranslatorRegistry::with_builtin_formats();
    let path_str = file.to_string_lossy();

    let is_translatable = registry.is_supported(&path_str);
    let supports_bilingual = registry.supports_bilingual(&path_str);
    let convert_targets = get_convert_options(&path_str);
    let inspect_info = if is_translatable {
        Some(registry.inspect(&file))
    } else {
        None
    };
    let estimated_requests = inspect_info
        .as_ref()
        .map(|i| estimate_translation_requests(i, Some(&config)))
        .unwrap_or(0);

    if as_json {
        let payload = json!({
            "path": file.to_string_lossy(),
            "size_bytes": meta.len(),
            "is_translatable": is_translatable,
            "supports_bilingual": supports_bilingual,
            "convert_targets": convert_targets,
            "estimated_requests": estimated_requests,
            "inspect": inspect_info,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!("File:               {}", file.display());
    println!("Size:               {} bytes", meta.len());
    println!("Translatable:       {is_translatable}");
    println!("Supports bilingual: {supports_bilingual}");
    println!(
        "Convert targets:    {}",
        if convert_targets.is_empty() {
            "(none)".to_owned()
        } else {
            convert_targets.join(", ")
        }
    );
    if let Some(info) = inspect_info {
        println!("Document type:      {}", info.doc_type);
        println!("Estimated requests: {estimated_requests}");
        if let Some(err) = info.error {
            println!("Inspect error:      {err}");
        } else {
            println!("Details:            {}", serde_json::to_string(&info)?);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_translate(
    file: PathBuf,
    target: Option<String>,
    source: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    output: Option<PathBuf>,
    mut bilingual: bool,
    no_keep_terms: bool,
    append_source: bool,
    context: String,
    preset: Option<CliPreset>,
) -> Result<()> {
    let mut config = AppConfig::load().unwrap_or_default();
    let i18n = I18nManager::new(config.ui_language);

    let clean_provider = provider.as_deref().map(str::trim).unwrap_or("");
    let clean_model = model.as_deref().map(str::trim).unwrap_or("");
    if !clean_model.is_empty() && clean_provider.is_empty() {
        bail!("{}", i18n.t("cli_err_model_requires_provider"));
    }

    if !clean_provider.is_empty() {
        let Some(parsed) = Provider::from_name(clean_provider) else {
            let providers = Provider::ALL
                .iter()
                .map(|p| p.id())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "{}",
                i18n.t_fmt(
                    "cli_err_unknown_provider",
                    &[("provider", clean_provider), ("providers", &providers)]
                )
            );
        };
        config.active_provider = parsed;
    }

    if !clean_model.is_empty() {
        config.set_active_model(clean_model);
    }

    if let Some(p) = preset {
        config.apply_rate_limit_preset(p.into());
    }

    let active_provider = config.active_provider;
    let active_model = config.get_active_model().trim().to_owned();
    if active_model.is_empty() {
        bail!(
            "{}",
            i18n.t_fmt("cli_err_no_model", &[("provider", active_provider.id())])
        );
    }

    let secrets: Arc<dyn SecretStore> = Arc::new(OsKeyringStore::default());
    let active_key = config.get_effective_api_key(secrets.as_ref(), Some(active_provider))?;
    if active_key.trim().is_empty() {
        bail!(
            "{}",
            i18n.t_fmt(
                "cli_err_no_api_key",
                &[
                    ("provider", active_provider.id()),
                    ("env_var", active_provider.api_key_env_var()),
                ]
            )
        );
    }

    if !file.exists() {
        let path_str = file.to_string_lossy();
        bail!(
            "{}",
            i18n.t_fmt("cli_err_file_not_found", &[("path", path_str.as_ref())])
        );
    }

    let registry = TranslatorRegistry::with_builtin_formats();
    let path_str = file.to_string_lossy();
    if !registry.is_supported(&path_str) {
        let supported = registry.get_supported_extensions().join(", ");
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_else(|| "(none)".to_owned());
        let detail = format!("'{ext}' ({supported})");
        bail!(
            "{}",
            i18n.t_fmt("cli_err_unsupported_file", &[("error", &detail)])
        );
    }

    if bilingual && !registry.supports_bilingual(&path_str) {
        let bilingual_exts = registry.get_bilingual_extensions().join(", ");
        let suffix = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_else(|| "(none)".to_owned());
        eprintln!(
            "{}",
            i18n.t_fmt(
                "cli_warn_bilingual_ignored",
                &[("extensions", &bilingual_exts), ("suffix", &suffix)]
            )
        );
        bilingual = false;
    }

    let target_lang = target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| config.target_language.clone());

    let options = TranslationOptions {
        keep_it_terms: !no_keep_terms,
        append_original_words: append_source,
        custom_context: context,
        bilingual_mode: bilingual,
    };

    let filename = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document");
    println!(
        "{}",
        i18n.t_fmt(
            "cli_translating_header",
            &[
                ("filename", filename),
                ("target_lang", &target_lang),
                ("provider", active_provider.id()),
                ("model", &active_model),
            ]
        )
    );

    let cache = Arc::new(TranslationCache::open_default()?);
    let models_cache = Arc::new(ModelsCache::default_store());
    let llm = Arc::new(LlmManager::new(config.clone(), secrets, models_cache));
    let ctx = TranslationContext::new(config, llm, cache);

    let cancel = CancellationToken::new();
    spawn_ctrl_c_watcher(cancel.clone());

    let progress: ProgressCallback = Arc::new(|pct, msg| {
        println!("  [{pct:3}%] {msg}");
    });

    let mut req = TranslateRequest::new(&file)
        .with_target_lang(target_lang)
        .with_options(options)
        .with_progress(progress)
        .with_cancel(cancel);

    if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
        req = req.with_source_lang(src);
    }
    if let Some(out) = output {
        req = req.with_custom_output_path(out);
    }

    let out_path = registry.translate_file(&ctx, &req).await?;
    let out_str = out_path.to_string_lossy();
    println!(
        "{}",
        i18n.t_fmt("cli_success_saved", &[("path", out_str.as_ref())])
    );
    Ok(())
}

async fn handle_convert(file: PathBuf, to: String, output: Option<PathBuf>) -> Result<()> {
    let config = AppConfig::load().unwrap_or_default();
    let i18n = I18nManager::new(config.ui_language);

    if !file.exists() {
        let path_str = file.to_string_lossy();
        bail!(
            "{}",
            i18n.t_fmt("cli_err_file_not_found", &[("path", path_str.as_ref())])
        );
    }

    let cancel = CancellationToken::new();
    spawn_ctrl_c_watcher(cancel.clone());

    let out_path = tokio::task::spawn_blocking(move || {
        convert_file_with_cancel(&file, &to, output.as_deref(), Some(&cancel))
    })
    .await??;

    let out_str = out_path.to_string_lossy();
    println!(
        "{}",
        i18n.t_fmt("cli_converted_saved", &[("path", out_str.as_ref())])
    );
    Ok(())
}

async fn handle_models(provider_raw: String, fetch: bool) -> Result<()> {
    let Some(provider) = Provider::from_name(&provider_raw) else {
        let providers = Provider::ALL
            .iter()
            .map(|p| p.id())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("Unknown provider '{provider_raw}'. Choose one of: {providers}");
    };

    let models_cache = ModelsCache::default_store();
    let models = if fetch {
        let config = AppConfig::load().unwrap_or_default();
        let secrets = OsKeyringStore::default();
        let api_key = config.get_effective_api_key(&secrets, Some(provider))?;
        if api_key.trim().is_empty() {
            bail!(
                "No API key found for {}. Set {} or save a key in the desktop app.",
                provider.id(),
                provider.api_key_env_var()
            );
        }
        let base_url = config.get_effective_base_url(Some(provider));
        fetch_live_models(
            provider,
            &api_key,
            if base_url.is_empty() {
                None
            } else {
                Some(base_url.as_str())
            },
            config.model_fetch_timeout,
            Some(&models_cache),
        )
        .await?
    } else {
        models_cache.load_models(provider)
    };

    if models.is_empty() {
        println!(
            "No cached models for {}. Run `rakutrans models {} --fetch` to refresh.",
            provider.id(),
            provider.id()
        );
    } else {
        for m in models {
            println!("{m}");
        }
    }
    Ok(())
}

fn handle_cache(action: CacheAction) -> Result<()> {
    let cache = TranslationCache::open_default()?;
    match action {
        CacheAction::Stats => {
            println!("Cache DB:     {}", cache.db_path().display());
            println!("Cached items: {}", cache.count()?);
        }
        CacheAction::Clear => {
            cache.clear()?;
            println!("Translation memory cache cleared.");
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Info => handle_info(),
        Commands::Inspect { file, json } => handle_inspect(file, json),
        Commands::Translate {
            file,
            target,
            source,
            provider,
            model,
            output,
            bilingual,
            no_keep_terms,
            append_source,
            context,
            preset,
        } => {
            handle_translate(
                file,
                target,
                source,
                provider,
                model,
                output,
                bilingual,
                no_keep_terms,
                append_source,
                context,
                preset,
            )
            .await
        }
        Commands::Convert { file, to, output } => handle_convert(file, to, output).await,
        Commands::Models { provider, fetch } => handle_models(provider, fetch).await,
        Commands::Cache { action } => handle_cache(action),
    }
}
