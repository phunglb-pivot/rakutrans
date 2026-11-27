//! Dynamic model fetcher and atomic local `models_cache.json` store for Gemini, OpenAI, and Claude.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rakutrans_core::{Provider, RakuTransError, Result, get_app_data_dir};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::NamedTempFile;

use crate::providers::{
    ANTHROPIC_VERSION, DEFAULT_CLAUDE_BASE_URL, DEFAULT_GEMINI_BASE_URL, DEFAULT_OPENAI_BASE_URL,
    map_http_error, normalize_base_url,
};

pub const MODELS_CACHE_FILE_NAME: &str = "models_cache.json";

/// Provider-reported metadata for a single model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_token_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_token_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_actions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ProviderModelsEntry {
    updated_at: u64,
    models: Vec<String>,
    models_meta: BTreeMap<String, ModelMetadata>,
}

type ModelsCacheMap = BTreeMap<String, ProviderModelsEntry>;

/// Thread-safe, atomic local cache for fetched model IDs and metadata.
#[derive(Debug)]
pub struct ModelsCache {
    path: PathBuf,
    lock: Mutex<()>,
}

impl ModelsCache {
    pub fn default_store() -> Self {
        Self::new(get_app_data_dir().join(MODELS_CACHE_FILE_NAME))
    }

    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_unlocked(&self) -> ModelsCacheMap {
        if !self.path.exists() {
            return BTreeMap::new();
        }
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return BTreeMap::new();
        };
        serde_json::from_str::<ModelsCacheMap>(&raw).unwrap_or_default()
    }

    fn write_unlocked(&self, data: &ModelsCacheMap) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let json = serde_json::to_string_pretty(data)
            .map_err(|e| RakuTransError::Cache(format!("Serialize models cache failed: {e}")))?;

        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(json.as_bytes())?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }

        tmp.persist(&self.path)
            .map_err(|e| RakuTransError::Io(e.error))?;
        Ok(())
    }

    pub fn load_models(&self, provider: Provider) -> Vec<String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read_unlocked();
        data.get(provider.id())
            .map(|e| e.models.clone())
            .unwrap_or_default()
    }

    pub fn load_metadata_map(&self, provider: Provider) -> BTreeMap<String, ModelMetadata> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read_unlocked();
        data.get(provider.id())
            .map(|e| e.models_meta.clone())
            .unwrap_or_default()
    }

    pub fn get_model_metadata(
        &self,
        provider: Provider,
        model_name: &str,
    ) -> Option<ModelMetadata> {
        if model_name.trim().is_empty() {
            return None;
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read_unlocked();
        data.get(provider.id())
            .and_then(|e| e.models_meta.get(model_name))
            .cloned()
    }

    pub fn save_models(
        &self,
        provider: Provider,
        models: &[String],
        models_meta: Option<BTreeMap<String, ModelMetadata>>,
    ) -> Result<()> {
        if models.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.read_unlocked();

        let mut deduped = Vec::with_capacity(models.len());
        for m in models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|x| x == trimmed) {
                deduped.push(trimmed.to_owned());
            }
        }

        let existing_meta = data
            .get(provider.id())
            .map(|e| e.models_meta.clone())
            .unwrap_or_default();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        data.insert(
            provider.id().to_owned(),
            ProviderModelsEntry {
                updated_at: now,
                models: deduped,
                models_meta: models_meta.unwrap_or(existing_meta),
            },
        );
        self.write_unlocked(&data)
    }

    pub fn update_model_metadata(
        &self,
        provider: Provider,
        model_name: &str,
        meta: ModelMetadata,
    ) -> Result<()> {
        let model = model_name.trim();
        if model.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.read_unlocked();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = data
            .entry(provider.id().to_owned())
            .or_insert_with(|| ProviderModelsEntry {
                updated_at: now,
                models: Vec::new(),
                models_meta: BTreeMap::new(),
            });
        entry.models_meta.insert(model.to_owned(), meta);
        self.write_unlocked(&data)
    }
}

fn build_http_client(timeout_secs: f64) -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs.max(1.0)))
        .build()
        .map_err(|e| RakuTransError::Network(format!("Failed to build HTTP client: {e}")))
}

fn strip_gemini_prefix(name: &str) -> &str {
    name.strip_prefix("models/").unwrap_or(name)
}

/// Fetches available models directly from the Gemini Models REST API (`GET /v1beta/models`).
pub async fn fetch_gemini_models(
    api_key: &str,
    base_url: Option<&str>,
    timeout_secs: f64,
) -> Result<(Vec<String>, BTreeMap<String, ModelMetadata>)> {
    let client = build_http_client(timeout_secs)?;
    let base = normalize_base_url(base_url, DEFAULT_GEMINI_BASE_URL);
    let mut models = Vec::new();
    let mut meta_map = BTreeMap::new();
    let mut page_token: Option<String> = None;

    for _ in 0..20 {
        let url = match &page_token {
            Some(tok) => format!("{base}/v1beta/models?pageToken={tok}"),
            None => format!("{base}/v1beta/models"),
        };
        let resp = client
            .get(&url)
            .header("x-goog-api-key", api_key)
            .send()
            .await
            .map_err(|e| RakuTransError::Network(format!("Gemini list models failed: {e}")))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .text()
            .await
            .map_err(|e| RakuTransError::Network(format!("Gemini read body failed: {e}")))?;
        if !status.is_success() {
            return Err(map_http_error(status, &headers, &body, "Gemini Models API"));
        }

        let json: Value = serde_json::from_str(&body)
            .map_err(|e| RakuTransError::Format(format!("Invalid Gemini models JSON: {e}")))?;

        if let Some(arr) = json.get("models").and_then(Value::as_array) {
            for item in arr {
                let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let name = strip_gemini_prefix(raw_name).trim();
                if name.is_empty() {
                    continue;
                }
                let actions: Vec<String> = item
                    .get("supportedGenerationMethods")
                    .or_else(|| item.get("supportedActions"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                if !actions.iter().any(|a| a == "generateContent") {
                    continue;
                }

                if !meta_map.contains_key(name) {
                    models.push(name.to_owned());
                }
                meta_map.insert(
                    name.to_owned(),
                    ModelMetadata {
                        display_name: item
                            .get("displayName")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        input_token_limit: item
                            .get("inputTokenLimit")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                        output_token_limit: item
                            .get("outputTokenLimit")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                        max_temperature: item.get("maxTemperature").and_then(Value::as_f64),
                        supported_actions: actions,
                        ..Default::default()
                    },
                );
            }
        }

        match json
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(tok) => page_token = Some(tok.to_owned()),
            None => break,
        }
    }

    Ok((models, meta_map))
}

/// Fetches available models from an OpenAI-compatible `/models` endpoint,
/// sorted by `created` descending while preserving API order on ties.
pub async fn fetch_openai_models(
    api_key: &str,
    base_url: Option<&str>,
    timeout_secs: f64,
) -> Result<(Vec<String>, BTreeMap<String, ModelMetadata>)> {
    let client = build_http_client(timeout_secs)?;
    let base = normalize_base_url(base_url, DEFAULT_OPENAI_BASE_URL);
    let url = format!("{base}/models");

    let resp = client
        .get(&url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| RakuTransError::Network(format!("OpenAI list models failed: {e}")))?;

    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .text()
        .await
        .map_err(|e| RakuTransError::Network(format!("OpenAI read body failed: {e}")))?;
    if !status.is_success() {
        return Err(map_http_error(status, &headers, &body, "OpenAI Models API"));
    }

    let json: Value = serde_json::from_str(&body)
        .map_err(|e| RakuTransError::Format(format!("Invalid OpenAI models JSON: {e}")))?;

    let mut entries: Vec<(i64, usize, String, ModelMetadata)> = Vec::new();
    if let Some(arr) = json.get("data").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let model_id = item.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if model_id.is_empty() {
                continue;
            }
            let created = item.get("created").and_then(Value::as_i64);
            let meta = ModelMetadata {
                owned_by: item
                    .get("owned_by")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                created,
                ..Default::default()
            };
            entries.push((created.unwrap_or(0), idx, model_id.to_owned(), meta));
        }
    }

    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut models = Vec::new();
    let mut meta_map = BTreeMap::new();
    for (_, _, id, meta) in entries {
        if let std::collections::btree_map::Entry::Vacant(slot) = meta_map.entry(id.clone()) {
            models.push(id);
            slot.insert(meta);
        }
    }

    Ok((models, meta_map))
}

/// Fetches available models from Anthropic `/v1/models`, ranking active models before deprecated
/// and skipping retired models.
pub async fn fetch_claude_models(
    api_key: &str,
    base_url: Option<&str>,
    timeout_secs: f64,
) -> Result<(Vec<String>, BTreeMap<String, ModelMetadata>)> {
    let client = build_http_client(timeout_secs)?;
    let base = normalize_base_url(base_url, DEFAULT_CLAUDE_BASE_URL);
    let url = format!("{base}/v1/models");

    let resp = client
        .get(&url)
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .send()
        .await
        .map_err(|e| RakuTransError::Network(format!("Claude list models failed: {e}")))?;

    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .text()
        .await
        .map_err(|e| RakuTransError::Network(format!("Claude read body failed: {e}")))?;
    if !status.is_success() {
        return Err(map_http_error(status, &headers, &body, "Claude Models API"));
    }

    let json: Value = serde_json::from_str(&body)
        .map_err(|e| RakuTransError::Format(format!("Invalid Claude models JSON: {e}")))?;

    let mut entries: Vec<(u8, String, usize, String, ModelMetadata)> = Vec::new();
    if let Some(arr) = json.get("data").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let model_id = item.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if model_id.is_empty() {
                continue;
            }
            if let Some(mtype) = item.get("type").and_then(Value::as_str)
                && mtype != "model"
            {
                continue;
            }
            let lifecycle = item
                .get("lifecycle")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if lifecycle.as_deref() == Some("retired") {
                continue;
            }
            let lifecycle_rank = if lifecycle.as_deref() == Some("deprecated") {
                1u8
            } else {
                0u8
            };
            let created_at = item
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let meta = ModelMetadata {
                display_name: item
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                max_tokens: item
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
                max_input_tokens: item
                    .get("max_input_tokens")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
                lifecycle,
                ..Default::default()
            };
            entries.push((lifecycle_rank, created_at, idx, model_id.to_owned(), meta));
        }
    }

    // Active models before deprecated, newest ISO created_at first, API order on ties.
    entries.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut models = Vec::new();
    let mut meta_map = BTreeMap::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for (_, _, _, id, meta) in entries {
        if seen.insert(id.clone(), ()).is_none() {
            models.push(id.clone());
            meta_map.insert(id, meta);
        }
    }

    Ok((models, meta_map))
}

/// Fetches live models for `provider` and persists both IDs and metadata into `cache`.
pub async fn fetch_live_models(
    provider: Provider,
    api_key: &str,
    base_url: Option<&str>,
    timeout_secs: f64,
    cache: Option<&ModelsCache>,
) -> Result<Vec<String>> {
    let key = api_key.trim();
    if key.is_empty() {
        return Ok(Vec::new());
    }

    let (models, meta_map) = match provider {
        Provider::Gemini => fetch_gemini_models(key, base_url, timeout_secs).await?,
        Provider::OpenAi => fetch_openai_models(key, base_url, timeout_secs).await?,
        Provider::Claude => fetch_claude_models(key, base_url, timeout_secs).await?,
    };

    if let Some(store) = cache
        && !models.is_empty()
    {
        let _ = store.save_models(provider, &models, Some(meta_map));
    }

    Ok(models)
}
