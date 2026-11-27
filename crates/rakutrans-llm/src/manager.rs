//! High-level async LLM translation coordinator (`LlmManager`).
//!
//! Handles batch packing, strict indexed JSON parsing, automatic binary splitting on
//! format/truncation errors, single-item `<sN>` splitting, shared 429 cooldowns,
//! separate retry budgets, and Markdown/plain-text section translation.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rakutrans_core::{
    AppConfig, Provider, RakuTransError, Result, SecretStore, TranslationOptions,
};
use tokio_util::sync::CancellationToken;

use crate::json_repair::{
    parse_batch_response, shift_inline_tag_indices, split_markdown_for_retry,
    split_single_batch_item_for_retry,
};
use crate::models::ModelsCache;
use crate::prompt::{
    build_batch_user_prompt, build_section_system_prompt, build_system_prompt,
    compute_effective_batch_char_limit, estimate_batch_item_chars, estimate_request_tokens,
};
use crate::providers::{BoxFuture, CompletionRequest, LlmClient, create_llm_client};
use crate::ratelimit::{AdaptiveRateLimiter, RateLimitSettings, sleep_cancellable};

const BACKOFF_BASE_SCHEDULE: &[f64] = &[8.0, 16.0, 32.0, 45.0];

#[derive(Debug, Clone, PartialEq)]
struct ClientCacheKey {
    provider: Provider,
    api_key: String,
    base_url: String,
    timeout_bits: u64,
    temp_bits: Option<u64>,
    strict_json_mode: bool,
}

/// High-level LLM manager coordinating provider routing, pacing, retries, and splitting.
pub struct LlmManager {
    config: Mutex<AppConfig>,
    secrets: Arc<dyn SecretStore>,
    models_cache: Arc<ModelsCache>,
    limiter: Arc<AdaptiveRateLimiter>,
    cached_client: Mutex<Option<(ClientCacheKey, Arc<dyn LlmClient>)>>,
    override_client: Option<Arc<dyn LlmClient>>,
    retry_delay_scale: f64,
}

impl LlmManager {
    /// Creates a production `LlmManager` backed by [`SecretStore`] and [`ModelsCache`].
    pub fn new(
        config: AppConfig,
        secrets: Arc<dyn SecretStore>,
        models_cache: Arc<ModelsCache>,
    ) -> Self {
        let limiter = AdaptiveRateLimiter::new(Self::settings_from_config(&config));
        Self {
            config: Mutex::new(config),
            secrets,
            models_cache,
            limiter,
            cached_client: Mutex::new(None),
            override_client: None,
            retry_delay_scale: 1.0,
        }
    }

    /// Creates an `LlmManager` with an injected custom [`LlmClient`] (for deterministic tests).
    pub fn with_client(
        config: AppConfig,
        secrets: Arc<dyn SecretStore>,
        models_cache: Arc<ModelsCache>,
        client: Arc<dyn LlmClient>,
    ) -> Self {
        let mut mgr = Self::new(config, secrets, models_cache);
        mgr.override_client = Some(client);
        mgr
    }

    /// Scales backoff delays (e.g. `0.0` in tests to avoid sleeping).
    pub fn with_retry_delay_scale(mut self, scale: f64) -> Self {
        self.retry_delay_scale = scale.max(0.0);
        self
    }

    pub fn limiter(&self) -> &Arc<AdaptiveRateLimiter> {
        &self.limiter
    }

    pub fn models_cache(&self) -> &Arc<ModelsCache> {
        &self.models_cache
    }

    fn settings_from_config(cfg: &AppConfig) -> RateLimitSettings {
        RateLimitSettings {
            max_concurrent_requests: cfg.max_concurrent_requests as usize,
            min_request_interval_secs: cfg.min_request_interval,
            rpm_limit: cfg.rpm_limit as usize,
            tpm_limit: u64::from(cfg.tpm_limit),
        }
    }

    /// Updates the active configuration and resets rate-limiter state.
    pub fn sync_config(&self, config: AppConfig) {
        let settings = Self::settings_from_config(&config);
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = config;
        self.limiter.sync_settings(settings);
    }

    fn snapshot_config(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn get_selected_model(cfg: &AppConfig) -> Result<String> {
        let model = cfg.get_active_model().trim();
        if model.is_empty() {
            return Err(RakuTransError::ModelNotFound {
                status: Some(400),
                message: format!(
                    "No model selected for {}. Please select a model in Settings.",
                    cfg.active_provider.id()
                ),
            });
        }
        Ok(model.to_owned())
    }

    fn get_client(&self, cfg: &AppConfig) -> Result<Arc<dyn LlmClient>> {
        if let Some(custom) = &self.override_client {
            return Ok(Arc::clone(custom));
        }

        let provider = cfg.active_provider;
        let api_key = cfg.get_effective_api_key(self.secrets.as_ref(), Some(provider))?;
        let base_url = cfg.get_effective_base_url(Some(provider));
        let key = ClientCacheKey {
            provider,
            api_key: api_key.clone(),
            base_url: base_url.clone(),
            timeout_bits: cfg.request_timeout.to_bits(),
            temp_bits: cfg.temperature.map(f64::to_bits),
            strict_json_mode: cfg.strict_json_mode,
        };

        let mut cache_guard = self.cached_client.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((existing_key, client)) = cache_guard.as_ref()
            && existing_key == &key
        {
            return Ok(Arc::clone(client));
        }

        let client = create_llm_client(
            provider,
            &api_key,
            if base_url.is_empty() {
                None
            } else {
                Some(base_url.as_str())
            },
            cfg.request_timeout,
            cfg.temperature,
            cfg.strict_json_mode,
            Some(Arc::clone(&self.models_cache)),
        )?;
        *cache_guard = Some((key, Arc::clone(&client)));
        self.limiter.sync_settings(Self::settings_from_config(cfg));
        Ok(client)
    }

    fn jitter_unit() -> f64 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        f64::from(nanos % 1000) / 1000.0
    }

    fn compute_backoff(&self, attempt: usize, err: &RakuTransError) -> (Duration, bool) {
        let secs = match err {
            RakuTransError::RateLimit {
                retry_after_secs, ..
            } => {
                let base = BACKOFF_BASE_SCHEDULE[attempt.min(BACKOFF_BASE_SCHEDULE.len() - 1)];
                let jitter = 0.5 + Self::jitter_unit() * 1.5;
                (base.max(retry_after_secs.unwrap_or(0.0)) + jitter) * self.retry_delay_scale
            }
            _ => {
                let exp = (1u64 << attempt.min(6)) as f64;
                let jitter = 0.1 + Self::jitter_unit() * 0.4;
                (exp + 1.0 + jitter) * self.retry_delay_scale
            }
        };
        (
            Duration::from_secs_f64(secs.max(0.0)),
            matches!(err, RakuTransError::RateLimit { .. }),
        )
    }

    fn is_non_retryable(err: &RakuTransError) -> bool {
        matches!(
            err,
            RakuTransError::Cancelled
                | RakuTransError::Auth { .. }
                | RakuTransError::Billing { .. }
                | RakuTransError::ModelNotFound { .. }
                | RakuTransError::InvalidInput(_)
                | RakuTransError::UnsupportedFormat(_)
                | RakuTransError::ScannedPdf
        )
    }

    async fn execute_with_retry<T, F>(
        &self,
        cfg: &AppConfig,
        estimated_tokens: u64,
        max_retries_override: Option<u32>,
        cancel: &CancellationToken,
        mut op: F,
    ) -> Result<T>
    where
        F: FnMut() -> BoxFuture<'static, Result<T>>,
    {
        let general_limit = max_retries_override
            .map(|v| v.max(1))
            .unwrap_or(cfg.max_retries_general) as usize;
        let rate_limit_max = max_retries_override
            .map(|v| v.max(1))
            .unwrap_or(cfg.max_retries_rate_limit) as usize;
        let format_limit = if max_retries_override == Some(1) {
            1
        } else {
            general_limit.min(cfg.max_retries_format as usize).max(1)
        };
        let total_limit = max_retries_override
            .map(|v| v.max(1) as usize)
            .unwrap_or(rate_limit_max + general_limit);

        let mut rate_attempts = 0usize;
        let mut general_attempts = 0usize;
        let mut format_attempts = 0usize;
        let last_error: RakuTransError;

        loop {
            let outcome = {
                let _conc_guard = self.limiter.acquire_concurrency(cancel).await?;
                self.limiter
                    .acquire_request_slot(estimated_tokens, cancel)
                    .await?;
                tokio::select! {
                    _ = cancel.cancelled() => Err(RakuTransError::Cancelled),
                    res = op() => res,
                }
            };

            match outcome {
                Ok(val) => {
                    self.limiter.record_success();
                    return Ok(val);
                }
                Err(err) => {
                    if Self::is_non_retryable(&err) {
                        return Err(err);
                    }

                    // Truncation errors from provider (MAX_TOKENS / length) should split immediately
                    if let RakuTransError::Format(ref msg) = err
                        && (msg.contains("MAX_TOKENS")
                            || msg.contains("finish_reason=length")
                            || msg.contains("stop_reason=max_tokens"))
                    {
                        return Err(err);
                    }

                    if matches!(err, RakuTransError::Format(_)) {
                        format_attempts += 1;
                        let total = rate_attempts + general_attempts + format_attempts;
                        if format_attempts >= format_limit || total >= total_limit {
                            last_error = err;
                            break;
                        }
                        let wait = Duration::from_secs_f64(
                            (0.2 + Self::jitter_unit() * 0.3) * self.retry_delay_scale,
                        );
                        sleep_cancellable(wait, cancel).await?;
                        continue;
                    }

                    if matches!(err, RakuTransError::RateLimit { .. }) {
                        let (wait, _) = self.compute_backoff(rate_attempts, &err);
                        rate_attempts += 1;
                        let total = rate_attempts + general_attempts + format_attempts;
                        if rate_attempts >= rate_limit_max || total >= total_limit {
                            self.limiter.clear_cooldown();
                            last_error = err;
                            break;
                        }
                        self.limiter.record_rate_limit(wait);
                    } else {
                        let (wait, _) = self.compute_backoff(general_attempts, &err);
                        general_attempts += 1;
                        let total = rate_attempts + general_attempts + format_attempts;
                        if general_attempts >= general_limit || total >= total_limit {
                            if rate_attempts > 0 {
                                self.limiter.clear_cooldown();
                            }
                            last_error = err;
                            break;
                        }
                        sleep_cancellable(wait, cancel).await?;
                    }
                }
            }
        }

        Err(last_error)
    }

    /// Translates a batch of strings into `target_lang`, guaranteeing output length == input length.
    /// Automatically packs oversized batches, enforces indexed JSON alignment, binary-splits batches
    /// on structural/truncation errors, and splits single oversized items (preserving `<sN>` tags).
    pub fn translate_batch<'a>(
        &'a self,
        texts: &'a [String],
        target_lang: &'a str,
        options: Option<&'a TranslationOptions>,
        source_lang: Option<&'a str>,
        max_retries: Option<u32>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            if cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            let cfg = self.snapshot_config();
            let opts = options.unwrap_or(&cfg.translation_options).clone();
            let model_name = Self::get_selected_model(&cfg)?;
            let model_meta = self
                .models_cache
                .get_model_metadata(cfg.active_provider, &model_name);

            let max_items = (cfg.batch_size as usize).max(1);
            let max_chars =
                compute_effective_batch_char_limit(&cfg, model_meta.as_ref(), Some(&opts), None);

            let total_chars: usize = texts.iter().map(|t| estimate_batch_item_chars(t)).sum();
            if texts.len() > 1 && (texts.len() > max_items || total_chars > max_chars) {
                let mut sub_batches: Vec<Vec<String>> = Vec::new();
                let mut curr: Vec<String> = Vec::new();
                let mut curr_chars = 0usize;

                for t in texts {
                    let t_len = estimate_batch_item_chars(t);
                    if !curr.is_empty()
                        && (curr.len() >= max_items || curr_chars + t_len > max_chars)
                    {
                        sub_batches.push(curr);
                        curr = vec![t.clone()];
                        curr_chars = t_len;
                    } else {
                        curr.push(t.clone());
                        curr_chars += t_len;
                    }
                }
                if !curr.is_empty() {
                    sub_batches.push(curr);
                }

                let mut combined = Vec::with_capacity(texts.len());
                for sub in sub_batches {
                    let part = self
                        .translate_batch(
                            &sub,
                            target_lang,
                            Some(&opts),
                            source_lang,
                            max_retries,
                            cancel,
                        )
                        .await?;
                    combined.extend(part);
                }
                return Ok(combined);
            }

            let system_prompt = build_system_prompt(target_lang, &opts, source_lang);
            let user_prompt = build_batch_user_prompt(texts, target_lang);
            let est_tokens = u64::from(estimate_request_tokens(&system_prompt, &user_prompt));
            let client = self.get_client(&cfg)?;
            let expected_len = texts.len();

            let attempt_res = self
                .execute_with_retry(&cfg, est_tokens, max_retries, cancel, || {
                    let client = Arc::clone(&client);
                    let req = CompletionRequest {
                        system_prompt: system_prompt.clone(),
                        user_prompt: user_prompt.clone(),
                        model_name: model_name.clone(),
                        is_json: true,
                    };
                    Box::pin(async move {
                        let raw = client.generate_completion(req).await?;
                        parse_batch_response(&raw, expected_len)
                    })
                })
                .await;

            match attempt_res {
                Ok(res) => Ok(res),
                Err(RakuTransError::Format(err_msg)) => {
                    if texts.len() > 1 {
                        let mid = texts.len() / 2;
                        let left = self
                            .translate_batch(
                                &texts[..mid],
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                cancel,
                            )
                            .await?;
                        let right = self
                            .translate_batch(
                                &texts[mid..],
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                cancel,
                            )
                            .await?;
                        let mut merged = left;
                        merged.extend(right);
                        return Ok(merged);
                    }

                    if let Some(split) = split_single_batch_item_for_retry(&texts[0]) {
                        let left_in = vec![split.left];
                        let right_in = vec![split.right];
                        let left_tr = self
                            .translate_batch(
                                &left_in,
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                cancel,
                            )
                            .await?;
                        let mut right_tr = self
                            .translate_batch(
                                &right_in,
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                cancel,
                            )
                            .await?;
                        let mut r_str = right_tr.pop().unwrap_or_default();
                        if split.right_tag_offset > 0 {
                            r_str = shift_inline_tag_indices(&r_str, split.right_tag_offset);
                        }
                        let l_str = left_tr.into_iter().next().unwrap_or_default();
                        return Ok(vec![format!("{l_str}{}{r_str}", split.sep)]);
                    }

                    Err(RakuTransError::Format(err_msg))
                }
                Err(other) => Err(other),
            }
        })
    }

    /// Translates a Markdown or plain-text section, automatically splitting truncated sections
    /// outside code fences on format/truncation errors.
    #[allow(clippy::too_many_arguments)]
    pub fn translate_markdown_text<'a>(
        &'a self,
        section_text: &'a str,
        target_lang: &'a str,
        options: Option<&'a TranslationOptions>,
        source_lang: Option<&'a str>,
        max_retries: Option<u32>,
        plain_text: bool,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            if section_text.trim().is_empty() {
                return Ok(section_text.to_owned());
            }
            if cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            let cfg = self.snapshot_config();
            let opts = options.unwrap_or(&cfg.translation_options).clone();
            let model_name = Self::get_selected_model(&cfg)?;
            let system_prompt = build_section_system_prompt(
                section_text,
                target_lang,
                &opts,
                source_lang,
                plain_text,
            );
            let est_tokens = u64::from(estimate_request_tokens(&system_prompt, section_text));
            let client = self.get_client(&cfg)?;

            let attempt_res = self
                .execute_with_retry(&cfg, est_tokens, max_retries, cancel, || {
                    let client = Arc::clone(&client);
                    let req = CompletionRequest {
                        system_prompt: system_prompt.clone(),
                        user_prompt: section_text.to_owned(),
                        model_name: model_name.clone(),
                        is_json: false,
                    };
                    Box::pin(async move { client.generate_completion(req).await })
                })
                .await;

            match attempt_res {
                Ok(res) => Ok(res),
                Err(RakuTransError::Format(err_msg)) => {
                    if let Some((left_text, sep, right_text)) =
                        split_markdown_for_retry(section_text, plain_text)
                    {
                        let left_tr = self
                            .translate_markdown_text(
                                &left_text,
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                plain_text,
                                cancel,
                            )
                            .await?;
                        let right_tr = self
                            .translate_markdown_text(
                                &right_text,
                                target_lang,
                                Some(&opts),
                                source_lang,
                                max_retries,
                                plain_text,
                                cancel,
                            )
                            .await?;
                        return Ok(format!("{left_tr}{sep}{right_tr}"));
                    }
                    Err(RakuTransError::Format(err_msg))
                }
                Err(other) => Err(other),
            }
        })
    }
}
