//! Shared async document translator trait, inspection metadata, request estimation,
//! concurrent batch/section execution with cache integration, and text utilities.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rakutrans_cache::{CacheMode, CacheScope, TranslationCache};
use rakutrans_core::{
    AppConfig, I18nManager, RakuTransError, Result, TranslationOptions, should_translate_text,
};
use rakutrans_llm::{
    BoxFuture, LlmManager, compute_effective_batch_char_limit, estimate_batch_item_chars,
};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const ESTIMATE_CHAR_RATIO: f64 = 0.7;
const APPEND_ORIGINAL_CHAR_RATIO: f64 = 0.75;
const MIN_CHAR_BUDGET: usize = 1000;

/// Callback invoked with `(percent_0_to_100, localized_status_message)`.
pub type ProgressCallback = Arc<dyn Fn(u8, &str) + Send + Sync>;

/// Optional callback invoked after cache check in section translation: `(cache_hits, total_unique)`.
pub type CacheCheckedCallback<'a> = &'a (dyn Fn(usize, usize) + Sync);

/// Optional progress message formatter for section translation: `(done, total, cache_hits) -> String`.
pub type SectionProgressFormatter<'a> = &'a (dyn Fn(usize, usize, usize) -> String + Sync);

/// Optional validator deciding whether a translated section is safe to persist in cache.
pub type CacheValidator<'a> = &'a (dyn Fn(&str, &str) -> bool + Sync);

/// Unified pre-translation document inspection metadata used across CLI, GUI, and request estimator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectInfo {
    #[serde(rename = "type")]
    pub doc_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub char_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_char_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translatable_char_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub word_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translatable_cells: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_texts: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_keys: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translatable_strings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paragraphs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tables: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translatable_segments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slides: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shapes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_count: Option<usize>,
}

impl InspectInfo {
    pub fn new(doc_type: impl Into<String>) -> Self {
        Self {
            doc_type: doc_type.into(),
            ..Self::default()
        }
    }

    pub fn error(doc_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            doc_type: doc_type.into(),
            error: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn is_err(&self) -> bool {
        self.error.is_some()
    }
}

/// Estimates approximate API request count from [`InspectInfo`] and [`AppConfig`].
pub fn estimate_translation_requests(
    inspect_info: &InspectInfo,
    config: Option<&AppConfig>,
) -> usize {
    if inspect_info.error.is_some() {
        return 0;
    }

    let default_cfg = AppConfig::default();
    let cfg = config.unwrap_or(&default_cfg);
    let batch_size = (cfg.batch_size as usize).max(1);
    let batch_max_chars = compute_effective_batch_char_limit(cfg, None, None, None).max(1);
    let mut section_max_chars = (cfg.section_max_chars as usize).max(1);
    if cfg.translation_options.append_original_words {
        section_max_chars =
            MIN_CHAR_BUDGET.max((section_max_chars as f64 * APPEND_ORIGINAL_CHAR_RATIO) as usize);
    }

    let doc_type = inspect_info.doc_type.to_ascii_lowercase();
    if doc_type == "markdown" || doc_type == "txt" {
        let chars = inspect_info
            .translatable_char_count
            .or(inspect_info.char_count)
            .unwrap_or(0);
        if chars == 0 {
            return 0;
        }
        return chars.div_ceil(section_max_chars).max(1);
    }

    let items = inspect_info
        .unique_texts
        .filter(|&v| v > 0)
        .or(inspect_info.translatable_segments.filter(|&v| v > 0))
        .unwrap_or(0);
    if items == 0 {
        return 0;
    }

    let by_items = items.div_ceil(batch_size);
    let unique_chars = inspect_info.unique_char_count.unwrap_or(0);
    if unique_chars > 0 {
        let by_chars = unique_chars.div_ceil(batch_max_chars);
        return by_items.max(by_chars).max(1);
    }

    let chars = inspect_info.char_count.unwrap_or(0);
    if chars > 0 {
        let scaled = ((chars as f64) * ESTIMATE_CHAR_RATIO).ceil() as usize;
        let by_chars = scaled.div_ceil(batch_max_chars);
        return by_items.max(by_chars).max(1);
    }

    by_items.max(1)
}

/// Replaces trimmed translatable content while preserving exact leading and trailing whitespace.
pub fn apply_trimmed_translation(raw: &str, translation_map: &HashMap<String, String>) -> String {
    if !should_translate_text(raw, true) {
        return raw.to_owned();
    }
    let trimmed = raw.trim();
    if let Some(translated) = translation_map.get(trimmed) {
        let leading_len = raw.len() - raw.trim_start().len();
        let trailing_start = raw.trim_end().len();
        let prefix = &raw[..leading_len];
        let suffix = &raw[trailing_start..];
        format!("{prefix}{translated}{suffix}")
    } else {
        raw.to_owned()
    }
}

/// Splits an oversized single line (> `max_chars` Unicode scalar values) along ASCII space
/// boundaries without dropping any characters. Concatenating the output equals `line` exactly.
pub fn split_long_line_chars(line: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let offsets: Vec<usize> = line
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(line.len()))
        .collect();
    let total_chars = offsets.len() - 1;
    if total_chars <= limit {
        return vec![line.to_owned()];
    }

    let mut parts = Vec::new();
    let mut start_char = 0usize;
    while start_char < total_chars {
        let remaining = total_chars - start_char;
        if remaining <= limit {
            parts.push(line[offsets[start_char]..].to_owned());
            break;
        }
        let end_char = start_char + limit;
        let slice = &line[offsets[start_char]..offsets[end_char]];
        let split_byte = match slice.rfind(' ') {
            Some(rel) if rel > 0 => offsets[start_char] + rel + 1,
            _ => offsets[end_char],
        };
        parts.push(line[offsets[start_char]..split_byte].to_owned());
        // Advance start_char to the char index corresponding to split_byte.
        start_char = offsets[start_char..=end_char]
            .binary_search(&split_byte)
            .map(|rel_idx| start_char + rel_idx)
            .unwrap_or(end_char);
    }

    parts
}

/// Parameters for a single document translation request.
#[derive(Clone)]
pub struct TranslateRequest {
    pub file_path: PathBuf,
    pub target_lang: Option<String>,
    pub source_lang: Option<String>,
    pub options: Option<TranslationOptions>,
    pub custom_output_path: Option<PathBuf>,
    pub progress: Option<ProgressCallback>,
    pub cancel: CancellationToken,
}

impl TranslateRequest {
    pub fn new(file_path: impl Into<PathBuf>) -> Self {
        Self {
            file_path: file_path.into(),
            target_lang: None,
            source_lang: None,
            options: None,
            custom_output_path: None,
            progress: None,
            cancel: CancellationToken::new(),
        }
    }

    pub fn with_target_lang(mut self, target_lang: impl Into<String>) -> Self {
        self.target_lang = Some(target_lang.into());
        self
    }

    pub fn with_source_lang(mut self, source_lang: impl Into<String>) -> Self {
        self.source_lang = Some(source_lang.into());
        self
    }

    pub fn with_options(mut self, options: TranslationOptions) -> Self {
        self.options = Some(options);
        self
    }

    pub fn with_custom_output_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.custom_output_path = Some(path.into());
        self
    }

    pub fn with_progress(mut self, progress: ProgressCallback) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
}

/// Optional hooks and progress bounds for [`TranslationContext::translate_unique_sections`].
pub struct SectionTranslationParams<'a> {
    pub target_lang: &'a str,
    pub source_lang: &'a str,
    pub options: &'a TranslationOptions,
    pub mode: CacheMode,
    pub plain_text: bool,
    pub progress: Option<&'a ProgressCallback>,
    pub progress_start: u8,
    pub progress_span: u8,
    pub on_cache_checked: Option<CacheCheckedCallback<'a>>,
    pub progress_formatter: Option<SectionProgressFormatter<'a>>,
    pub cache_validator: Option<CacheValidator<'a>>,
    pub cancel: &'a CancellationToken,
}

/// Shared execution context passed to all [`DocumentTranslator`] implementations.
pub struct TranslationContext {
    pub config: AppConfig,
    pub llm: Arc<LlmManager>,
    pub cache: Arc<TranslationCache>,
    pub i18n: I18nManager,
}

impl TranslationContext {
    pub fn new(config: AppConfig, llm: Arc<LlmManager>, cache: Arc<TranslationCache>) -> Self {
        let i18n = I18nManager::new(config.ui_language);
        Self {
            config,
            llm,
            cache,
            i18n,
        }
    }

    pub fn with_i18n(mut self, i18n: I18nManager) -> Self {
        self.i18n = i18n;
        self
    }

    pub fn t(&self, key: &str) -> String {
        self.i18n.t(key)
    }

    pub fn t_fmt(&self, key: &str, args: &[(&str, &str)]) -> String {
        self.i18n.t_fmt(key, args)
    }

    pub fn report_progress(progress: Option<&ProgressCallback>, pct: u8, msg: &str) {
        if let Some(cb) = progress {
            cb(pct.min(100), msg);
        }
    }

    /// Resolves effective `(target_lang, source_lang, options)` from request + config defaults.
    pub fn resolve_params(
        &self,
        req: &TranslateRequest,
        supports_bilingual: bool,
    ) -> (String, String, TranslationOptions) {
        let target_lang = req
            .target_lang
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.config.target_language)
            .to_owned();

        let source_lang = req
            .source_lang
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto")
            .to_owned();

        let mut options = req
            .options
            .clone()
            .unwrap_or_else(|| self.config.translation_options.clone());

        if !supports_bilingual && options.bilingual_mode {
            options.bilingual_mode = false;
        }

        (target_lang, source_lang, options)
    }

    pub fn cache_scope<'a>(
        &'a self,
        target_lang: &'a str,
        source_lang: &'a str,
        options: &'a TranslationOptions,
        mode: CacheMode,
    ) -> CacheScope<'a> {
        CacheScope::new(
            self.config.active_provider.id(),
            self.config.get_active_model(),
            target_lang,
            options,
        )
        .with_source_lang(Some(source_lang))
        .with_mode(mode)
    }

    /// Partitions items into batches bounded by item count and effective character budget.
    pub fn pack_batches<T, F>(
        &self,
        items: Vec<T>,
        text_fn: F,
        max_items: Option<usize>,
        max_chars: Option<usize>,
        options: Option<&TranslationOptions>,
    ) -> Vec<Vec<T>>
    where
        F: Fn(&T) -> &str,
    {
        if items.is_empty() {
            return Vec::new();
        }

        let configured_items = (self.config.batch_size as usize).max(1);
        let item_limit = max_items
            .map(|m| configured_items.min(m).max(1))
            .unwrap_or(configured_items);

        let model_meta = self
            .llm
            .models_cache()
            .get_model_metadata(self.config.active_provider, self.config.get_active_model());
        let char_limit = compute_effective_batch_char_limit(
            &self.config,
            model_meta.as_ref(),
            options,
            max_chars,
        );

        let mut batches: Vec<Vec<T>> = Vec::new();
        let mut curr: Vec<T> = Vec::new();
        let mut curr_chars = 0usize;

        for item in items {
            let item_chars = estimate_batch_item_chars(text_fn(&item));
            if !curr.is_empty()
                && (curr.len() >= item_limit || curr_chars + item_chars > char_limit)
            {
                batches.push(curr);
                curr = vec![item];
                curr_chars = item_chars;
            } else {
                curr.push(item);
                curr_chars += item_chars;
            }
        }

        if !curr.is_empty() {
            batches.push(curr);
        }

        batches
    }

    fn max_workers(&self, total_tasks: usize) -> usize {
        if total_tasks <= 1 {
            return 1;
        }
        (self.config.max_concurrent_requests as usize)
            .max(1)
            .min(total_tasks)
    }

    /// Deterministic cache lookup, bounded concurrent batch translation, and cache persistence.
    #[allow(clippy::too_many_arguments)]
    pub async fn translate_unique_texts(
        &self,
        unique_texts: &[String],
        target_lang: &str,
        source_lang: &str,
        options: &TranslationOptions,
        progress: Option<&ProgressCallback>,
        progress_start: u8,
        progress_span: u8,
        duplicate_saved: usize,
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, String>> {
        if unique_texts.is_empty() {
            return Ok(HashMap::new());
        }
        if cancel.is_cancelled() {
            return Err(RakuTransError::Cancelled);
        }

        let scope = self.cache_scope(target_lang, source_lang, options, CacheMode::Batch);
        let (cached_map, uncached_items) = self
            .cache
            .get_batch(unique_texts, &scope)
            .map_err(|e| RakuTransError::Cache(e.to_string()))?;

        let mut translation_map: HashMap<String, String> =
            HashMap::with_capacity(unique_texts.len());
        for (idx, tr) in &cached_map {
            translation_map.insert(unique_texts[*idx].clone(), tr.clone());
        }

        let cache_hits = cached_map.len();
        if uncached_items.is_empty() {
            return Ok(translation_map);
        }

        let batches = self.pack_batches(uncached_items, |item| &item.1, None, None, Some(options));
        let total_batches = batches.len();
        let max_workers = self.max_workers(total_batches);
        let in_flight_limit = max_workers * 2;

        let mut pending_iter = batches.into_iter();
        let mut join_set: JoinSet<Result<(Vec<String>, Vec<String>)>> = JoinSet::new();
        let mut completed_batches = 0usize;

        let spawn_batch = |js: &mut JoinSet<Result<(Vec<String>, Vec<String>)>>,
                           batch_items: Vec<(usize, String)>| {
            let llm = Arc::clone(&self.llm);
            let target = target_lang.to_owned();
            let source = source_lang.to_owned();
            let opts = options.clone();
            let token = cancel.clone();
            js.spawn(async move {
                if token.is_cancelled() {
                    return Err(RakuTransError::Cancelled);
                }
                let src_batch: Vec<String> = batch_items.into_iter().map(|(_, s)| s).collect();
                let translated = llm
                    .translate_batch(
                        &src_batch,
                        &target,
                        Some(&opts),
                        Some(&source),
                        None,
                        &token,
                    )
                    .await?;
                if translated.len() != src_batch.len() {
                    return Err(RakuTransError::Format(format!(
                        "Batch translation count mismatch: expected {}, got {}.",
                        src_batch.len(),
                        translated.len()
                    )));
                }
                Ok((src_batch, translated))
            });
        };

        while join_set.len() < in_flight_limit {
            if cancel.is_cancelled() {
                join_set.abort_all();
                return Err(RakuTransError::Cancelled);
            }
            if let Some(batch) = pending_iter.next() {
                spawn_batch(&mut join_set, batch);
            } else {
                break;
            }
        }

        while !join_set.is_empty() {
            let next_res = tokio::select! {
                _ = cancel.cancelled() => {
                    join_set.abort_all();
                    return Err(RakuTransError::Cancelled);
                }
                res = join_set.join_next() => res,
            };

            let Some(join_outcome) = next_res else {
                break;
            };

            let (src_texts, trans_texts) = match join_outcome {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    join_set.abort_all();
                    return Err(err);
                }
                Err(join_err) => {
                    join_set.abort_all();
                    return Err(RakuTransError::Other(format!(
                        "Translation task aborted: {join_err}"
                    )));
                }
            };

            self.cache
                .save_batch(&src_texts, &trans_texts, &scope)
                .map_err(|e| RakuTransError::Cache(e.to_string()))?;

            for (orig, tr) in src_texts.into_iter().zip(trans_texts) {
                translation_map.insert(orig, tr);
            }

            completed_batches += 1;
            let pct = progress_start.saturating_add(
                ((completed_batches * usize::from(progress_span)) / total_batches) as u8,
            );
            if let Some(cb) = progress {
                let done_s = completed_batches.to_string();
                let total_s = total_batches.to_string();
                let msg = if duplicate_saved > 0 {
                    let cached_s = cache_hits.to_string();
                    let dedup_s = duplicate_saved.to_string();
                    self.t_fmt(
                        "progress_batch_dedup",
                        &[
                            ("done", &done_s),
                            ("total", &total_s),
                            ("cached", &cached_s),
                            ("dedup", &dedup_s),
                        ],
                    )
                } else {
                    self.t_fmt("progress_batch", &[("done", &done_s), ("total", &total_s)])
                };
                cb(pct.min(100), &msg);
            }

            if let Some(batch) = pending_iter.next() {
                spawn_batch(&mut join_set, batch);
            }
        }

        Ok(translation_map)
    }

    /// Deduplicated cache lookup, bounded concurrent section translation, and validated cache writes
    /// for Markdown and Plain Text documents.
    pub async fn translate_unique_sections(
        &self,
        sections: &[String],
        params: SectionTranslationParams<'_>,
    ) -> Result<HashMap<String, String>> {
        let mut seen = HashSet::new();
        let mut unique_sections = Vec::new();
        for s in sections {
            if !s.trim().is_empty() && seen.insert(s.as_str()) {
                unique_sections.push(s.clone());
            }
        }
        if unique_sections.is_empty() {
            return Ok(HashMap::new());
        }
        if params.cancel.is_cancelled() {
            return Err(RakuTransError::Cancelled);
        }

        let scope = self.cache_scope(
            params.target_lang,
            params.source_lang,
            params.options,
            params.mode,
        );
        let (cached_map, uncached_items) = self
            .cache
            .get_batch(&unique_sections, &scope)
            .map_err(|e| RakuTransError::Cache(e.to_string()))?;

        let mut translation_map: HashMap<String, String> =
            HashMap::with_capacity(unique_sections.len());
        for (idx, tr) in &cached_map {
            translation_map.insert(unique_sections[*idx].clone(), tr.clone());
        }

        let cache_hits = cached_map.len();
        let total_unique = unique_sections.len();
        if let Some(on_checked) = params.on_cache_checked {
            on_checked(cache_hits, total_unique);
        }

        if uncached_items.is_empty() {
            return Ok(translation_map);
        }

        let max_workers = self.max_workers(uncached_items.len());
        let in_flight_limit = max_workers * 2;
        let mut pending_iter = uncached_items.into_iter();
        let mut join_set: JoinSet<Result<(String, String)>> = JoinSet::new();
        let mut completed_count = cache_hits;

        let spawn_section = |js: &mut JoinSet<Result<(String, String)>>, section_text: String| {
            let llm = Arc::clone(&self.llm);
            let target = params.target_lang.to_owned();
            let source = params.source_lang.to_owned();
            let opts = params.options.clone();
            let plain_text = params.plain_text;
            let token = params.cancel.clone();
            js.spawn(async move {
                if token.is_cancelled() {
                    return Err(RakuTransError::Cancelled);
                }
                let translated = llm
                    .translate_markdown_text(
                        &section_text,
                        &target,
                        Some(&opts),
                        Some(&source),
                        None,
                        plain_text,
                        &token,
                    )
                    .await?;
                Ok((section_text, translated))
            });
        };

        while join_set.len() < in_flight_limit {
            if params.cancel.is_cancelled() {
                join_set.abort_all();
                return Err(RakuTransError::Cancelled);
            }
            if let Some((_, text)) = pending_iter.next() {
                spawn_section(&mut join_set, text);
            } else {
                break;
            }
        }

        while !join_set.is_empty() {
            let next_res = tokio::select! {
                _ = params.cancel.cancelled() => {
                    join_set.abort_all();
                    return Err(RakuTransError::Cancelled);
                }
                res = join_set.join_next() => res,
            };

            let Some(join_outcome) = next_res else {
                break;
            };

            let (section_text, translated) = match join_outcome {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    join_set.abort_all();
                    return Err(err);
                }
                Err(join_err) => {
                    join_set.abort_all();
                    return Err(RakuTransError::Other(format!(
                        "Section translation task aborted: {join_err}"
                    )));
                }
            };

            let should_cache = params
                .cache_validator
                .map(|validate| validate(&section_text, &translated))
                .unwrap_or(true);
            if should_cache {
                self.cache
                    .save_batch(
                        std::slice::from_ref(&section_text),
                        std::slice::from_ref(&translated),
                        &scope,
                    )
                    .map_err(|e| RakuTransError::Cache(e.to_string()))?;
            }

            translation_map.insert(section_text, translated);
            completed_count += 1;

            let pct = params.progress_start.saturating_add(
                ((completed_count * usize::from(params.progress_span)) / total_unique.max(1)) as u8,
            );
            if let Some(cb) = params.progress {
                let msg = if let Some(fmt) = params.progress_formatter {
                    fmt(completed_count, total_unique, cache_hits)
                } else {
                    let done_s = completed_count.to_string();
                    let total_s = total_unique.to_string();
                    let cached_s = cache_hits.to_string();
                    self.t_fmt(
                        "progress_section",
                        &[
                            ("done", &done_s),
                            ("total", &total_s),
                            ("cached", &cached_s),
                        ],
                    )
                };
                cb(pct.min(100), &msg);
            }

            if let Some((_, text)) = pending_iter.next() {
                spawn_section(&mut join_set, text);
            }
        }

        Ok(translation_map)
    }
}

/// Unified async contract for all document format translators in RakuTrans AI v2.
pub trait DocumentTranslator: Send + Sync {
    fn supports_bilingual(&self) -> bool {
        false
    }

    fn inspect_file(&self, file_path: &Path) -> InspectInfo;

    fn process_file<'a>(
        &'a self,
        ctx: &'a TranslationContext,
        req: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<PathBuf>>;
}
