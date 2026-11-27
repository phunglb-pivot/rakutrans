//! Direct async REST clients for Google Gemini, OpenAI (and OpenAI-compatible servers),
//! and Anthropic Claude, with authoritative HTTP error and Retry-After extraction.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use rakutrans_core::{Provider, RakuTransError, Result, classify_provider_http_error};
use regex::Regex;
use reqwest::header::HeaderMap;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

use crate::models::{ModelMetadata, ModelsCache};

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CLAUDE_BASE_URL: &str = "https://api.anthropic.com";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const CLAUDE_FALLBACK_MAX_TOKENS: u32 = 8192;

const MIN_RETRY_DELAY_S: f64 = 1.0;
const MAX_RETRY_DELAY_S: f64 = 180.0;

const GEMINI_POLICY_FINISH_REASONS: &[&str] = &[
    "SAFETY",
    "RECITATION",
    "LANGUAGE",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "IMAGE_SAFETY",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
];

static COMPOUND_DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(\d+(?:\.\d+)?)m)?\s*(?:(\d+(?:\.\d+)?)s)?\s*(?:(\d+(?:\.\d+)?)ms)?$")
        .expect("valid duration regex")
});

static PROSE_RETRY_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(
            r"(?i)retry(?:ing)?\s+(?:in|after)\s+(\d+(?:\.\d+)?)\s*(?:s|sec|secs|second|seconds)\b",
        )
        .expect("valid prose retry regex"),
        Regex::new(r"(?i)try\s+again\s+in\s+(\d+(?:\.\d+)?)\s*(?:s|sec|secs|second|seconds)\b")
            .expect("valid prose retry regex"),
        Regex::new(r#"(?i)retry[-_ ]?(?:delay|after)\s*[:=]\s*["']?(\d+(?:\.\d+)?)\s*s?["']?"#)
            .expect("valid prose retry regex"),
    ]
});

/// Boxed async future alias for [`LlmClient`] implementations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Parameters for a single LLM completion call.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    pub model_name: String,
    pub is_json: bool,
}

/// Provider-agnostic async completion client trait.
pub trait LlmClient: Send + Sync {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>>;
}

pub(crate) fn normalize_base_url(custom: Option<&str>, default_url: &str) -> String {
    let raw = custom
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_url);
    raw.trim_end_matches('/').to_owned()
}

fn clamp_retry_delay(val: f64) -> f64 {
    val.clamp(MIN_RETRY_DELAY_S, MAX_RETRY_DELAY_S)
}

/// Parses duration strings like `"24s"`, `"500ms"`, `"1m30s"`, or numeric seconds.
pub fn parse_duration_seconds(raw: &str) -> Option<f64> {
    let text = raw.trim().to_ascii_lowercase();
    if text.is_empty() {
        return None;
    }
    if let Ok(v) = text.parse::<f64>() {
        return (v.is_finite() && v > 0.0).then_some(v);
    }
    if let Some(caps) = COMPOUND_DURATION_RE.captures(&text) {
        let has_any = caps.get(1).is_some() || caps.get(2).is_some() || caps.get(3).is_some();
        if !has_any {
            return None;
        }
        let mins: f64 = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0.0);
        let secs: f64 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0.0);
        let ms: f64 = caps
            .get(3)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0.0);
        let total = mins * 60.0 + secs + ms / 1000.0;
        if total > 0.0 {
            return Some(total);
        }
    }
    None
}

/// Extracts server-suggested retry delay from HTTP headers, Google RPC `RetryInfo`, or prose fallback.
pub fn extract_retry_delay(
    headers: &HeaderMap,
    body_json: Option<&Value>,
    body_text: &str,
) -> Option<f64> {
    if let Some(val) = headers
        .get("retry-after-ms")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|&v| v > 0.0)
    {
        return Some(clamp_retry_delay(val / 1000.0));
    }

    if let Some(raw_ra) = headers.get("retry-after").and_then(|h| h.to_str().ok()) {
        let trimmed = raw_ra.trim();
        if let Ok(secs) = trimmed.parse::<f64>()
            && secs > 0.0
        {
            return Some(clamp_retry_delay(secs));
        }
        if let Ok(dt) = httpdate::parse_http_date(trimmed)
            && let Ok(delta) = dt.duration_since(SystemTime::now())
            && delta.as_secs_f64() > 0.0
        {
            return Some(clamp_retry_delay(delta.as_secs_f64()));
        }
    }

    for hdr_name in ["x-ratelimit-reset-requests", "x-ratelimit-reset-tokens"] {
        if let Some(raw) = headers.get(hdr_name).and_then(|h| h.to_str().ok())
            && let Some(secs) = parse_duration_seconds(raw)
        {
            return Some(clamp_retry_delay(secs));
        }
    }

    // Google RPC RetryInfo inside JSON error details
    if let Some(json) = body_json {
        let err_obj = json.get("error").unwrap_or(json);
        if let Some(details) = err_obj.get("details").and_then(Value::as_array) {
            for entry in details {
                if entry
                    .get("@type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with("RetryInfo"))
                    && let Some(delay_str) = entry.get("retryDelay").and_then(Value::as_str)
                    && let Some(secs) = parse_duration_seconds(delay_str)
                {
                    return Some(clamp_retry_delay(secs));
                }
            }
        }
    }

    for re in PROSE_RETRY_PATTERNS.iter() {
        if let Some(caps) = re.captures(body_text)
            && let Some(m) = caps.get(1)
            && let Ok(secs) = m.as_str().parse::<f64>()
            && secs > 0.0
        {
            return Some(clamp_retry_delay(secs));
        }
    }

    None
}

/// Maps an unsuccessful HTTP provider response into a structured [`RakuTransError`].
pub(crate) fn map_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
    provider_label: &str,
) -> RakuTransError {
    let parsed_json = serde_json::from_str::<Value>(body).ok();
    let err_obj = parsed_json
        .as_ref()
        .and_then(|v| v.get("error").or(Some(v)));

    let err_code = err_obj.and_then(|o| {
        ["code", "type", "status"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_str))
            .map(str::to_owned)
    });

    let err_message = err_obj
        .and_then(|o| o.get("message").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                status.canonical_reason().unwrap_or("HTTP Error").to_owned()
            } else {
                trimmed.chars().take(400).collect()
            }
        });

    let retry_after = extract_retry_delay(headers, parsed_json.as_ref(), body);
    let formatted = format!("{provider_label} (HTTP {}): {err_message}", status.as_u16());

    let should_retry_false = headers
        .get("x-should-retry")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("false"));

    if should_retry_false && !matches!(status.as_u16(), 401..=404) {
        return RakuTransError::InvalidInput(formatted);
    }

    // 400/413/422 are non-retryable client request errors
    if matches!(status.as_u16(), 400 | 413 | 422) {
        return RakuTransError::InvalidInput(formatted);
    }

    classify_provider_http_error(
        Some(status.as_u16()),
        err_code.as_deref(),
        retry_after,
        formatted,
    )
}

fn build_client(timeout_secs: f64) -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs.max(1.0)))
        .build()
        .map_err(|e| RakuTransError::Network(format!("HTTP client init failed: {e}")))
}

/// Google Gemini REST client (`POST /v1beta/models/{model}:generateContent`).
#[derive(Debug, Clone)]
pub struct GeminiClient {
    http: Client,
    api_key: String,
    base_url: String,
    temperature: Option<f64>,
    strict_json_mode: bool,
    models_cache: Option<Arc<ModelsCache>>,
}

impl GeminiClient {
    pub fn new(
        api_key: impl Into<String>,
        base_url: Option<&str>,
        timeout_secs: f64,
        temperature: Option<f64>,
        strict_json_mode: bool,
        models_cache: Option<Arc<ModelsCache>>,
    ) -> Result<Self> {
        Ok(Self {
            http: build_client(timeout_secs)?,
            api_key: api_key.into().trim().to_owned(),
            base_url: normalize_base_url(base_url, DEFAULT_GEMINI_BASE_URL),
            temperature,
            strict_json_mode,
            models_cache,
        })
    }

    fn resolve_temperature(&self, model_name: &str) -> Option<f64> {
        let mut temp = self.temperature?.max(0.0);
        if let Some(cache) = &self.models_cache
            && let Some(meta) = cache.get_model_metadata(Provider::Gemini, model_name)
            && let Some(max_t) = meta.max_temperature
            && max_t > 0.0
        {
            temp = temp.min(max_t);
        }
        Some(temp)
    }

    async fn call(&self, req: CompletionRequest) -> Result<String> {
        if self.api_key.is_empty() {
            return Err(RakuTransError::Auth {
                status: Some(401),
                code: Some("invalid_api_key".into()),
                message: "Gemini API key is missing. Please configure it in Settings.".into(),
            });
        }
        let model = req.model_name.trim();
        if model.is_empty() {
            return Err(RakuTransError::ModelNotFound {
                status: Some(400),
                message: "No Gemini model selected. Please select a model in Settings.".into(),
            });
        }

        let mut gen_config = serde_json::Map::new();
        if req.is_json && self.strict_json_mode {
            gen_config.insert(
                "responseMimeType".into(),
                Value::String("application/json".into()),
            );
        }
        if let Some(temp) = self.resolve_temperature(model) {
            gen_config.insert("temperature".into(), json!(temp));
        }

        let mut payload = json!({
            "systemInstruction": {
                "parts": [{"text": req.system_prompt}]
            },
            "contents": [{
                "role": "user",
                "parts": [{"text": req.user_prompt}]
            }],
        });
        if !gen_config.is_empty() {
            payload["generationConfig"] = Value::Object(gen_config);
        }

        let url = format!("{}/v1beta/models/{model}:generateContent", self.base_url);
        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| RakuTransError::Network(format!("Gemini request failed: {e}")))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|e| RakuTransError::Network(format!("Gemini response read failed: {e}")))?;

        if !status.is_success() {
            return Err(map_http_error(status, &headers, &body, "Gemini API Error"));
        }

        let json: Value = serde_json::from_str(&body)
            .map_err(|e| RakuTransError::Format(format!("Invalid Gemini response JSON: {e}")))?;

        if let Some(block_reason) = json
            .get("promptFeedback")
            .and_then(|pf| pf.get("blockReason"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(RakuTransError::InvalidInput(format!(
                "Gemini blocked the request ({block_reason})."
            )));
        }

        let Some(candidate) = json
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(String::new());
        };

        if let Some(finish_reason) = candidate.get("finishReason").and_then(Value::as_str) {
            let upper = finish_reason.to_ascii_uppercase();
            if upper == "MAX_TOKENS" {
                return Err(RakuTransError::Format(
                    "Gemini response truncated (finishReason=MAX_TOKENS).".into(),
                ));
            }
            if GEMINI_POLICY_FINISH_REASONS.contains(&upper.as_str()) {
                return Err(RakuTransError::InvalidInput(format!(
                    "Gemini stopped generation due to policy ({finish_reason})."
                )));
            }
        }

        let mut out = String::new();
        if let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(txt) = part.get("text").and_then(Value::as_str) {
                    out.push_str(txt);
                }
            }
        }
        Ok(out)
    }
}

impl LlmClient for GeminiClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(self.call(req))
    }
}

/// OpenAI (and Ollama / LM Studio / proxy compatible) Chat Completions REST client.
#[derive(Debug, Clone)]
pub struct OpenAiClient {
    http: Client,
    api_key: String,
    base_url: String,
    temperature: Option<f64>,
    strict_json_mode: bool,
}

impl OpenAiClient {
    pub fn new(
        api_key: impl Into<String>,
        base_url: Option<&str>,
        timeout_secs: f64,
        temperature: Option<f64>,
        strict_json_mode: bool,
    ) -> Result<Self> {
        Ok(Self {
            http: build_client(timeout_secs)?,
            api_key: api_key.into().trim().to_owned(),
            base_url: normalize_base_url(base_url, DEFAULT_OPENAI_BASE_URL),
            temperature,
            strict_json_mode,
        })
    }

    async fn call(&self, req: CompletionRequest) -> Result<String> {
        if self.api_key.is_empty() {
            return Err(RakuTransError::Auth {
                status: Some(401),
                code: Some("invalid_api_key".into()),
                message: "OpenAI API key is missing. Please configure it in Settings.".into(),
            });
        }
        let model = req.model_name.trim();
        if model.is_empty() {
            return Err(RakuTransError::ModelNotFound {
                status: Some(400),
                message: "No OpenAI model selected. Please select a model in Settings.".into(),
            });
        }

        let mut payload = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": req.system_prompt},
                {"role": "user", "content": req.user_prompt}
            ]
        });
        if req.is_json && self.strict_json_mode {
            payload["response_format"] = json!({"type": "json_object"});
        }
        if let Some(temp) = self.temperature {
            payload["temperature"] = json!(temp);
        }

        let url = format!("{}/chat/completions", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| RakuTransError::Network(format!("OpenAI request failed: {e}")))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|e| RakuTransError::Network(format!("OpenAI response read failed: {e}")))?;

        if !status.is_success() {
            return Err(map_http_error(status, &headers, &body, "OpenAI API Error"));
        }

        let json: Value = serde_json::from_str(&body)
            .map_err(|e| RakuTransError::Format(format!("Invalid OpenAI response JSON: {e}")))?;

        let Some(choice) = json
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(String::new());
        };

        let message = choice.get("message");
        if let Some(refusal) = message
            .and_then(|m| m.get("refusal"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(RakuTransError::InvalidInput(format!(
                "OpenAI refused request: {refusal}"
            )));
        }

        match choice.get("finish_reason").and_then(Value::as_str) {
            Some("content_filter") => {
                return Err(RakuTransError::InvalidInput(
                    "OpenAI blocked output due to content_filter.".into(),
                ));
            }
            Some("length") => {
                return Err(RakuTransError::Format(
                    "OpenAI response truncated (finish_reason=length).".into(),
                ));
            }
            _ => {}
        }

        Ok(message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }
}

impl LlmClient for OpenAiClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(self.call(req))
    }
}

/// Anthropic Claude Messages REST client (`POST /v1/messages`).
#[derive(Debug)]
pub struct ClaudeClient {
    http: Client,
    api_key: String,
    base_url: String,
    temperature: Option<f64>,
    models_cache: Option<Arc<ModelsCache>>,
    max_tokens_mem: Mutex<HashMap<String, u32>>,
}

impl ClaudeClient {
    pub fn new(
        api_key: impl Into<String>,
        base_url: Option<&str>,
        timeout_secs: f64,
        temperature: Option<f64>,
        models_cache: Option<Arc<ModelsCache>>,
    ) -> Result<Self> {
        Ok(Self {
            http: build_client(timeout_secs)?,
            api_key: api_key.into().trim().to_owned(),
            base_url: normalize_base_url(base_url, DEFAULT_CLAUDE_BASE_URL),
            temperature,
            models_cache,
            max_tokens_mem: Mutex::new(HashMap::new()),
        })
    }

    async fn resolve_max_tokens(&self, model_name: &str) -> Result<u32> {
        if let Some(&cached) = self
            .max_tokens_mem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_name)
        {
            return Ok(cached);
        }

        if let Some(cache) = &self.models_cache
            && let Some(meta) = cache.get_model_metadata(Provider::Claude, model_name)
            && let Some(max_tok) = meta.max_tokens
            && max_tok > 0
        {
            self.max_tokens_mem
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(model_name.to_owned(), max_tok);
            return Ok(max_tok);
        }

        // Live retrieve model metadata from GET /v1/models/{model}
        let url = format!("{}/v1/models/{model_name}", self.base_url);
        let resp = self
            .http
            .get(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await;

        if let Ok(r) = resp
            && r.status().is_success()
            && let Ok(text) = r.text().await
            && let Ok(json) = serde_json::from_str::<Value>(&text)
            && let Some(api_max) = json
                .get("max_tokens")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
        {
            self.max_tokens_mem
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(model_name.to_owned(), api_max);
            if let Some(cache) = &self.models_cache {
                let _ = cache.update_model_metadata(
                    Provider::Claude,
                    model_name,
                    ModelMetadata {
                        max_tokens: Some(api_max),
                        max_input_tokens: json
                            .get("max_input_tokens")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                        lifecycle: json
                            .get("lifecycle")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        ..Default::default()
                    },
                );
            }
            return Ok(api_max);
        }

        // Safe fallback for compatible gateways that do not expose /v1/models/{id}
        Ok(CLAUDE_FALLBACK_MAX_TOKENS)
    }

    async fn call(&self, req: CompletionRequest) -> Result<String> {
        if self.api_key.is_empty() {
            return Err(RakuTransError::Auth {
                status: Some(401),
                code: Some("invalid_api_key".into()),
                message: "Anthropic Claude API key is missing. Please configure it in Settings."
                    .into(),
            });
        }
        let model = req.model_name.trim();
        if model.is_empty() {
            return Err(RakuTransError::ModelNotFound {
                status: Some(400),
                message: "No Claude model selected. Please select a model in Settings.".into(),
            });
        }

        let max_tokens = self.resolve_max_tokens(model).await?;
        let mut payload = json!({
            "model": model,
            "max_tokens": max_tokens,
            "system": req.system_prompt,
            "messages": [
                {"role": "user", "content": req.user_prompt}
            ]
        });
        if let Some(temp) = self.temperature {
            payload["temperature"] = json!(temp);
        }

        let url = format!("{}/v1/messages", self.base_url);
        let resp = self
            .http
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&payload)
            .send()
            .await
            .map_err(|e| RakuTransError::Network(format!("Claude request failed: {e}")))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|e| RakuTransError::Network(format!("Claude response read failed: {e}")))?;

        if !status.is_success() {
            return Err(map_http_error(status, &headers, &body, "Claude API Error"));
        }

        let json: Value = serde_json::from_str(&body)
            .map_err(|e| RakuTransError::Format(format!("Invalid Claude response JSON: {e}")))?;

        match json.get("stop_reason").and_then(Value::as_str) {
            Some("max_tokens") => {
                return Err(RakuTransError::Format(
                    "Claude response truncated (stop_reason=max_tokens).".into(),
                ));
            }
            Some(reason @ ("refusal" | "model_context_window_exceeded")) => {
                return Err(RakuTransError::InvalidInput(format!(
                    "Claude stopped generation ({reason})."
                )));
            }
            _ => {}
        }

        let mut out = String::new();
        if let Some(blocks) = json.get("content").and_then(Value::as_array) {
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str);
                if (btype.is_none() || btype == Some("text"))
                    && let Some(txt) = block.get("text").and_then(Value::as_str)
                {
                    out.push_str(txt);
                }
            }
        }
        Ok(out)
    }
}

impl LlmClient for ClaudeClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(self.call(req))
    }
}

/// Factory creating a live provider REST client.
pub fn create_llm_client(
    provider: Provider,
    api_key: &str,
    base_url: Option<&str>,
    timeout_secs: f64,
    temperature: Option<f64>,
    strict_json_mode: bool,
    models_cache: Option<Arc<ModelsCache>>,
) -> Result<Arc<dyn LlmClient>> {
    match provider {
        Provider::Gemini => Ok(Arc::new(GeminiClient::new(
            api_key,
            base_url,
            timeout_secs,
            temperature,
            strict_json_mode,
            models_cache,
        )?)),
        Provider::OpenAi => Ok(Arc::new(OpenAiClient::new(
            api_key,
            base_url,
            timeout_secs,
            temperature,
            strict_json_mode,
        )?)),
        Provider::Claude => Ok(Arc::new(ClaudeClient::new(
            api_key,
            base_url,
            timeout_secs,
            temperature,
            models_cache,
        )?)),
    }
}
