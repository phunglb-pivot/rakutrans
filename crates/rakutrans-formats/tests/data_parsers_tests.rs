//! Port of Python `test_data_parser.py`: CSV/TSV, JSON (including >1200 deep nesting),
//! Plain Text chunking, plain_text prompt flag, cache option isolation, and explicit model guard.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rakutrans_cache::TranslationCache;
use rakutrans_core::{
    AppConfig, MemorySecretStore, Provider, RakuTransError, Result, TranslationOptions,
};
use rakutrans_formats::{
    CsvTranslator, DocumentTranslator, JsonTranslator, TextTranslator, TranslateRequest,
    TranslationContext,
};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct SpyMockLlmClient {
    call_count: AtomicUsize,
    seen_requests: Mutex<Vec<CompletionRequest>>,
    prefix: String,
}

impl SpyMockLlmClient {
    fn new(prefix: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            call_count: AtomicUsize::new(0),
            seen_requests: Mutex::new(Vec::new()),
            prefix: prefix.into(),
        })
    }

    fn calls(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.seen_requests.lock().unwrap().clone()
    }
}

impl LlmClient for SpyMockLlmClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.seen_requests.lock().unwrap().push(req.clone());

            if req.is_json {
                // Batch prompt ends with the JSON array of {"i": ..., "t": ...} on its last line.
                let json_part = req
                    .user_prompt
                    .rsplit_once('\n')
                    .map(|(_, tail)| tail)
                    .unwrap_or(&req.user_prompt);
                let items: Vec<Value> = serde_json::from_str(json_part)
                    .map_err(|e| RakuTransError::Format(e.to_string()))?;
                let translated: Vec<Value> = items
                    .into_iter()
                    .map(|item| {
                        let idx = item["i"].as_u64().unwrap_or(0);
                        let text = item["t"].as_str().unwrap_or("");
                        json!({"i": idx, "t": format!("{}{}", self.prefix, text)})
                    })
                    .collect();
                Ok(serde_json::to_string(&translated).unwrap())
            } else {
                Ok(format!("{}{}", self.prefix, req.user_prompt))
            }
        })
    }
}

fn make_context(
    dir: &Path,
    mut cfg: AppConfig,
    client: Arc<dyn LlmClient>,
    cache_name: &str,
) -> TranslationContext {
    if cfg.get_active_model().is_empty() {
        cfg.set_active_model("mock-model");
    }
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(dir.join("models_cache.json")));
    let llm = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, client)
            .with_retry_delay_scale(0.0),
    );
    let cache = Arc::new(TranslationCache::open(dir.join(cache_name)).unwrap());
    TranslationContext::new(cfg, llm, cache)
}

#[tokio::test]
async fn test_csv_and_tsv_translation() {
    let tmp = TempDir::new().unwrap();
    let csv_file = tmp.path().join("products.csv");
    std::fs::write(
        &csv_file,
        "ID,Product Name,Category,Price\n\
         1,Wireless Mouse,Electronics,25.99\n\
         2,Mechanical Keyboard,Electronics,89.50\n",
    )
    .unwrap();

    let info = CsvTranslator::inspect(&csv_file);
    assert_eq!(info.doc_type, "csv");
    assert_eq!(info.rows, Some(3));
    assert_eq!(info.columns, Some(4));
    assert!(info.translatable_cells.unwrap_or(0) > 0);
    assert_eq!(info.delimiter.as_deref(), Some(","));

    let spy = SpyMockLlmClient::new("[Vietnamese] ");
    let ctx = make_context(tmp.path(), AppConfig::default(), spy.clone(), "csv.db");
    let req = TranslateRequest::new(&csv_file).with_target_lang("Vietnamese");
    let out_path = CsvTranslator.process_file(&ctx, &req).await.unwrap();

    assert!(out_path.exists());
    assert_eq!(out_path.file_name().unwrap(), "products_vi.csv");

    let raw_bytes = std::fs::read(&out_path).unwrap();
    assert!(
        raw_bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "CSV output must start with UTF-8 BOM"
    );
    let content = std::str::from_utf8(&raw_bytes[3..]).unwrap();
    assert!(content.contains("[Vietnamese] Product Name"));
    assert!(content.contains("[Vietnamese] Wireless Mouse"));
    assert!(content.contains("25.99"));
    assert!(content.contains("89.50"));

    // TSV test
    let tsv_file = tmp.path().join("data.tsv");
    std::fs::write(&tsv_file, "Name\tRole\nAlice\tEngineer\nBob\tDesigner\n").unwrap();
    let tsv_req = TranslateRequest::new(&tsv_file).with_target_lang("Vietnamese");
    let tsv_out = CsvTranslator.process_file(&ctx, &tsv_req).await.unwrap();
    assert_eq!(tsv_out.file_name().unwrap(), "data_vi.tsv");
    let tsv_raw = std::fs::read(&tsv_out).unwrap();
    assert!(tsv_raw.starts_with(&[0xEF, 0xBB, 0xBF]));
    let tsv_text = std::str::from_utf8(&tsv_raw[3..]).unwrap();
    assert!(tsv_text.contains("[Vietnamese] Engineer"));
    assert!(tsv_text.contains('\t'));
}

#[tokio::test]
async fn test_json_translation_preserves_keys_order_and_primitives() {
    let tmp = TempDir::new().unwrap();
    let json_file = tmp.path().join("en.json");
    let input_json = r#"{
  "app_title": "Storefront",
  "version": 2.5,
  "is_active": true,
  "messages": {
    "welcome": "Welcome back, {user}!",
    "items_count": "You have %d items in your cart."
  },
  "tags": ["Electronics", "Computers"]
}"#;
    std::fs::write(&json_file, input_json).unwrap();

    let info = JsonTranslator::inspect(&json_file);
    assert_eq!(info.doc_type, "json");
    assert_eq!(info.total_keys, Some(7));
    assert_eq!(info.translatable_strings, Some(5));

    let spy = SpyMockLlmClient::new("[Vietnamese] ");
    let ctx = make_context(tmp.path(), AppConfig::default(), spy, "json.db");
    let req = TranslateRequest::new(&json_file).with_target_lang("Vietnamese");
    let out_path = JsonTranslator.process_file(&ctx, &req).await.unwrap();
    assert_eq!(out_path.file_name().unwrap(), "en_vi.json");

    let out_str = std::fs::read_to_string(&out_path).unwrap();
    let res: Value = serde_json::from_str(&out_str).unwrap();

    // Key order preserved verbatim
    let keys: Vec<&String> = res.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        vec!["app_title", "version", "is_active", "messages", "tags"]
    );
    assert_eq!(res["version"], json!(2.5));
    assert_eq!(res["is_active"], json!(true));
    assert_eq!(res["app_title"], json!("[Vietnamese] Storefront"));
    assert_eq!(
        res["messages"]["welcome"],
        json!("[Vietnamese] Welcome back, {user}!")
    );
    assert_eq!(res["tags"][0], json!("[Vietnamese] Electronics"));
}

#[tokio::test]
async fn test_text_translation_plain_flag_and_cache_option_isolation() {
    let tmp = TempDir::new().unwrap();
    let txt_file = tmp.path().join("plain.txt");
    std::fs::write(&txt_file, "# Not a heading\n\nPlain body line.").unwrap();

    let info = TextTranslator::inspect(&txt_file);
    assert_eq!(info.doc_type, "txt");
    assert_eq!(info.line_count, Some(3));
    assert!(info.word_count.unwrap_or(0) > 0);

    let spy = SpyMockLlmClient::new("[Vietnamese] ");
    let cache = Arc::new(TranslationCache::open(tmp.path().join("txt_iso.db")).unwrap());
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(tmp.path().join("models_cache.json")));

    let mut cfg_a = AppConfig {
        translation_options: TranslationOptions {
            custom_context: "Context A".to_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg_a.set_active_model("mock-model");

    let llm_a = Arc::new(
        LlmManager::with_client(
            cfg_a.clone(),
            secrets.clone(),
            models_cache.clone(),
            spy.clone(),
        )
        .with_retry_delay_scale(0.0),
    );
    let ctx_a = TranslationContext::new(cfg_a, llm_a, cache.clone());
    let req = TranslateRequest::new(&txt_file).with_target_lang("Vietnamese");
    let out_a = TextTranslator.process_file(&ctx_a, &req).await.unwrap();
    assert_eq!(out_a.file_name().unwrap(), "plain_vi.txt");
    assert_eq!(spy.calls(), 1);
    // Plain text system prompt must mention "plain text" (not Markdown formatting)
    let first_sys = &spy.requests()[0].system_prompt;
    assert!(
        first_sys.to_ascii_lowercase().contains("plain text"),
        "expected plain-text prompt, got: {first_sys}"
    );

    // Repeating with same context hits cache (0 new calls)
    TextTranslator.process_file(&ctx_a, &req).await.unwrap();
    assert_eq!(spy.calls(), 1);

    // Different custom_context must NOT hit cache from Context A
    let mut cfg_b = AppConfig {
        translation_options: TranslationOptions {
            custom_context: "Context B".to_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg_b.set_active_model("mock-model");
    let llm_b = Arc::new(
        LlmManager::with_client(cfg_b.clone(), secrets, models_cache, spy.clone())
            .with_retry_delay_scale(0.0),
    );
    let ctx_b = TranslationContext::new(cfg_b, llm_b, cache);
    TextTranslator.process_file(&ctx_b, &req).await.unwrap();
    assert_eq!(spy.calls(), 2);
}

#[tokio::test]
async fn test_text_requires_explicit_model_and_caches_per_model() {
    let tmp = TempDir::new().unwrap();
    let txt_file = tmp.path().join("first_run.txt");
    std::fs::write(&txt_file, "Hello world.").unwrap();

    let spy = SpyMockLlmClient::new("VI:");
    let cache = Arc::new(TranslationCache::open(tmp.path().join("model_guard.db")).unwrap());
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(tmp.path().join("models_cache.json")));

    // Empty selected model must fail explicitly without invoking LLM
    let mut cfg = AppConfig {
        active_provider: Provider::OpenAi,
        ..Default::default()
    };
    cfg.selected_models.insert(Provider::OpenAi, String::new());
    let llm = Arc::new(
        LlmManager::with_client(
            cfg.clone(),
            secrets.clone(),
            models_cache.clone(),
            spy.clone(),
        )
        .with_retry_delay_scale(0.0),
    );
    let ctx = TranslationContext::new(cfg.clone(), llm, cache.clone());
    let req = TranslateRequest::new(&txt_file).with_target_lang("Vietnamese");

    let err = TextTranslator.process_file(&ctx, &req).await.unwrap_err();
    assert!(matches!(err, RakuTransError::ModelNotFound { .. }));
    assert_eq!(spy.calls(), 0);

    // Selecting a model succeeds and caches for subsequent runs
    cfg.set_active_model("gpt-live-1");
    let llm2 = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, spy.clone())
            .with_retry_delay_scale(0.0),
    );
    let ctx2 = TranslationContext::new(cfg, llm2, cache);
    TextTranslator.process_file(&ctx2, &req).await.unwrap();
    assert_eq!(spy.calls(), 1);
    TextTranslator.process_file(&ctx2, &req).await.unwrap();
    assert_eq!(spy.calls(), 1);
}

#[tokio::test]
async fn test_single_row_semicolon_csv_deep_json_and_long_line_txt_split() {
    let tmp = TempDir::new().unwrap();

    // 1. Single-row semicolon CSV detection
    let one_row_csv = tmp.path().join("one_row.csv");
    std::fs::write(&one_row_csv, "Name;City;Role\n").unwrap();
    let info = CsvTranslator::inspect(&one_row_csv);
    assert_eq!(info.delimiter.as_deref(), Some(";"));
    assert_eq!(info.columns, Some(3));

    // 2. Deeply nested JSON (1200 levels) must not overflow stack or error
    let deep_json = tmp.path().join("deep.json");
    let mut raw = String::new();
    for _ in 0..1200 {
        raw.push_str("{\"child\":");
    }
    raw.push_str("{\"leaf\":\"Hello deep world\"}");
    for _ in 0..1200 {
        raw.push('}');
    }
    std::fs::write(&deep_json, &raw).unwrap();

    let j_info = JsonTranslator::inspect(&deep_json);
    assert_eq!(j_info.error, None);
    assert_eq!(j_info.translatable_strings, Some(1));

    let spy = SpyMockLlmClient::new("[Vietnamese] ");
    let ctx = make_context(tmp.path(), AppConfig::default(), spy, "deep.db");
    let out_json = JsonTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&deep_json).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();
    let out_content = std::fs::read_to_string(&out_json).unwrap();
    assert!(out_content.contains("[Vietnamese] Hello deep world"));

    // 3. Single line > max_chars splits safely and reconstructs identically
    let long_line = "word ".repeat(1000);
    let chunks = TextTranslator::split_text_chunks(&long_line, 500);
    assert!(chunks.len() > 1);
    assert!(chunks.iter().all(|(c, _)| c.chars().count() <= 500));
    let reconstructed: String = chunks.iter().map(|(c, sep)| format!("{c}{sep}")).collect();
    assert_eq!(reconstructed, long_line);
}

#[tokio::test]
async fn test_cancellation_aborts_data_translation_immediately() {
    let tmp = TempDir::new().unwrap();
    let csv_file = tmp.path().join("cancel.csv");
    std::fs::write(&csv_file, "a,b\nHello,World\n").unwrap();

    let spy = SpyMockLlmClient::new("[VI] ");
    let ctx = make_context(tmp.path(), AppConfig::default(), spy.clone(), "cancel.db");
    let cancel = CancellationToken::new();
    cancel.cancel();

    let req = TranslateRequest::new(&csv_file)
        .with_target_lang("Vietnamese")
        .with_cancel(cancel);
    let err = CsvTranslator.process_file(&ctx, &req).await.unwrap_err();
    assert!(matches!(err, RakuTransError::Cancelled));
    assert_eq!(spy.calls(), 0);

    // Silence unused import warning for HashMap check
    let _m: HashMap<String, String> = HashMap::new();
}
