//! Port of Python `test_translator_registry.py`, `estimate_translation_requests` tests,
//! and Golden Parity tests verifying Rust v2 CSV, JSON, TXT, and Markdown translators
//! against the frozen Python v1 golden fixtures in `tests/golden/`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rakutrans_cache::TranslationCache;
use rakutrans_core::{AppConfig, MemorySecretStore, RakuTransError, Result, TranslationOptions};
use rakutrans_formats::{
    DocumentTranslator, FILE_DIALOG_FILTER_GROUPS, InspectInfo, TranslateRequest,
    TranslationContext, TranslatorRegistry, estimate_translation_requests, extract_extension,
    get_format_metadata,
};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Deterministic mock LLM matching `tests/golden/generate_golden.py`'s `DeterministicMockLLM("[VI] ")`.
struct GoldenMockLlmClient {
    prefix: String,
}

impl GoldenMockLlmClient {
    fn new(prefix: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            prefix: prefix.into(),
        })
    }
}

impl LlmClient for GoldenMockLlmClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            if req.is_json {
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
                // Mirror Python DeterministicMockLLM.translate_markdown_text line-by-line
                let mut out = String::new();
                for line in req.user_prompt.split_inclusive('\n') {
                    let stripped = line.trim();
                    if stripped.is_empty() || stripped.starts_with("<<<") {
                        out.push_str(line);
                    } else {
                        let leading_len = line.len() - line.trim_start().len();
                        let trailing_start = line.trim_end().len();
                        let leading = &line[..leading_len];
                        let trailing = &line[trailing_start..];
                        out.push_str(&format!("{leading}{}{stripped}{trailing}", self.prefix));
                    }
                }
                Ok(out)
            }
        })
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

struct DummyBilingualTranslator;

impl DocumentTranslator for DummyBilingualTranslator {
    fn supports_bilingual(&self) -> bool {
        true
    }

    fn inspect_file(&self, _file_path: &Path) -> InspectInfo {
        InspectInfo::new("dummy")
    }

    fn process_file<'a>(
        &'a self,
        _ctx: &'a TranslationContext,
        req: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<PathBuf>> {
        Box::pin(async move { Ok(req.file_path.clone()) })
    }
}

#[test]
fn test_registry_extensions_metadata_and_custom_registration() {
    let reg = TranslatorRegistry::with_builtin_formats();
    let exts = reg.get_supported_extensions();
    for expected in [
        ".csv", ".docx", ".json", ".md", ".pdf", ".pptx", ".tsv", ".txt", ".xlsx",
    ] {
        assert!(exts.contains(&expected.to_owned()), "missing {expected}");
        assert!(reg.is_supported(&format!("folder/sample{expected}")));
        if expected == ".xlsx" || expected == ".pdf" {
            assert!(reg.supports_bilingual(&format!("sample{expected}")));
        } else {
            assert!(!reg.supports_bilingual(&format!("sample{expected}")));
        }
    }
    assert!(reg.supports_bilingual("REPORT.XLSX"));
    assert!(reg.supports_bilingual("MANUAL.PDF"));

    assert!(!reg.is_supported("binary.exe"));
    assert!(!reg.is_supported("image.png"));
    assert!(!reg.is_supported("/tmp/README"));
    assert_eq!(extract_extension("/tmp/README"), "");
    assert_eq!(extract_extension("REPORT.CSV"), ".csv");
    assert_eq!(extract_extension("json"), ".json");

    let err = reg.get_translator("/tmp/README").err().unwrap();
    assert!(matches!(err, RakuTransError::UnsupportedFormat(_)));
    assert!(!err.to_string().contains("./tmp/readme"));

    // Non-existent file inspect returns structured error
    let missing = reg.inspect(Path::new("/nonexistent/does_not_exist.csv"));
    assert!(missing.is_err());

    // All 9 formats have UI metadata & dialog filter groups
    for ext in [
        ".xlsx", ".csv", ".tsv", ".docx", ".pptx", ".pdf", ".md", ".json", ".txt",
    ] {
        assert!(get_format_metadata(ext).is_some(), "missing metadata {ext}");
    }
    assert_eq!(FILE_DIALOG_FILTER_GROUPS.len(), 5);

    // Custom bilingual strategy registration
    reg.register("raku_test", Arc::new(DummyBilingualTranslator));
    assert!(reg.is_supported("sample.raku_test"));
    assert!(reg.supports_bilingual("sample.raku_test"));
    assert_eq!(
        reg.get_bilingual_extensions(),
        vec![".pdf", ".raku_test", ".xlsx"]
    );
}

#[test]
fn test_estimate_translation_requests_matches_python_rules() {
    let mut cfg = AppConfig {
        batch_size: 20,
        batch_max_chars: 4000,
        section_max_chars: 3000,
        ..Default::default()
    };

    // Error info -> 0
    assert_eq!(
        estimate_translation_requests(&InspectInfo::error("csv", "bad"), Some(&cfg)),
        0
    );

    // Markdown uses translatable_char_count over section_max_chars
    let mut md_info = InspectInfo::new("markdown");
    md_info.char_count = Some(9000);
    md_info.translatable_char_count = Some(6000);
    assert_eq!(estimate_translation_requests(&md_info, Some(&cfg)), 2);

    // append_original_words shrinks section_max_chars by 0.75 (3000 -> 2250 => ceil(6000/2250) = 3)
    cfg.translation_options = TranslationOptions {
        append_original_words: true,
        ..Default::default()
    };
    assert_eq!(estimate_translation_requests(&md_info, Some(&cfg)), 3);

    // CSV uses max(ceil(unique_texts / batch_size), ceil(unique_char_count / batch_max_chars))
    cfg.translation_options.append_original_words = false;
    let mut csv_info = InspectInfo::new("csv");
    csv_info.unique_texts = Some(45);
    csv_info.unique_char_count = Some(1000);
    assert_eq!(estimate_translation_requests(&csv_info, Some(&cfg)), 3);
}

#[tokio::test]
async fn test_golden_parity_csv_json_txt_md() {
    let root = workspace_root();
    let manifest_raw = std::fs::read_to_string(root.join("tests/golden/manifest.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();

    let reg = TranslatorRegistry::with_builtin_formats();
    let tmp = TempDir::new().unwrap();
    let mut cfg = AppConfig {
        batch_size: 50,
        ..Default::default()
    };
    cfg.set_active_model("golden-mock");

    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(tmp.path().join("models_cache.json")));
    let client = GoldenMockLlmClient::new("[VI] ");
    let llm = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, client)
            .with_retry_delay_scale(0.0),
    );

    for key in ["csv", "json", "txt", "md"] {
        let entry = &manifest[key];
        let input_path = root.join(entry["input"].as_str().unwrap());
        let expected_path = root.join(entry["expected"].as_str().unwrap());

        // 1. Inspect metadata must match Python v1 golden manifest exactly
        let actual_inspect = reg.inspect(&input_path);
        let actual_inspect_json = serde_json::to_value(&actual_inspect).unwrap();
        assert_eq!(
            actual_inspect_json, entry["inspect"],
            "inspect mismatch for golden fixture '{key}'"
        );

        // 2. Output file must match Python v1 golden expected output byte-for-byte
        let cache = Arc::new(TranslationCache::open(tmp.path().join(format!("{key}.db"))).unwrap());
        let ctx = TranslationContext::new(cfg.clone(), llm.clone(), cache);
        let out_path = tmp.path().join(format!("actual_{key}.out"));
        let req = TranslateRequest::new(&input_path)
            .with_source_lang("English")
            .with_target_lang("Vietnamese")
            .with_options(TranslationOptions::default())
            .with_custom_output_path(&out_path);

        let saved = reg.translate_file(&ctx, &req).await.unwrap();
        assert_eq!(saved, out_path);

        let actual_bytes = std::fs::read(&saved).unwrap();
        let expected_bytes = std::fs::read(&expected_path).unwrap();
        assert_eq!(
            actual_bytes,
            expected_bytes,
            "byte-for-byte golden mismatch for '{key}':\nACTUAL:\n{}\nEXPECTED:\n{}",
            String::from_utf8_lossy(&actual_bytes),
            String::from_utf8_lossy(&expected_bytes)
        );
    }
}
