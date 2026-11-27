//! Port of Python `test_markdown_parser.py`: structure-aware Markdown block tokenization,
//! code fence isolation, placeholder coalescing, accidental backtick tolerance,
//! placeholder corruption fallback without cache poisoning, and prefix collision avoidance.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rakutrans_cache::TranslationCache;
use rakutrans_core::{AppConfig, MemorySecretStore, Provider, RakuTransError, Result};
use rakutrans_formats::{
    DocumentTranslator, MarkdownTranslator, TranslateRequest, TranslationContext,
};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use tempfile::TempDir;

type TransformFn = dyn Fn(&str) -> String + Send + Sync;

struct ClosureMarkdownClient {
    call_count: AtomicUsize,
    seen_chunks: Mutex<Vec<String>>,
    transform: Box<TransformFn>,
}

impl ClosureMarkdownClient {
    fn new(f: impl Fn(&str) -> String + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            call_count: AtomicUsize::new(0),
            seen_chunks: Mutex::new(Vec::new()),
            transform: Box::new(f),
        })
    }

    fn calls(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<String> {
        self.seen_chunks.lock().unwrap().clone()
    }
}

impl LlmClient for ClosureMarkdownClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.seen_chunks
                .lock()
                .unwrap()
                .push(req.user_prompt.clone());
            Ok((self.transform)(&req.user_prompt))
        })
    }
}

fn make_md_ctx(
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

const SAMPLE_MD: &str = "\
# Architecture Overview

This is an introductory paragraph explaining the service design.

## API Endpoints

```python
def get_user(user_id: int):
    return {\"id\": user_id, \"name\": \"Alice\"}
```

For more info, visit [Documentation](https://api.example.com).
";

#[tokio::test]
async fn test_markdown_flow_unique_naming_and_caching() {
    let tmp = TempDir::new().unwrap();
    let md_path = tmp.path().join("sample_doc.md");
    std::fs::write(&md_path, SAMPLE_MD).unwrap();

    let info = MarkdownTranslator::inspect(&md_path);
    assert_eq!(info.doc_type, "markdown");
    assert!(info.word_count.unwrap_or(0) > 0);
    assert!(info.char_count.unwrap_or(0) > 0);
    assert!(info.line_count.unwrap_or(0) > 0);
    assert!(info.section_count.unwrap_or(0) > 0);

    let client = ClosureMarkdownClient::new(|s| format!("[Translated in Vietnamese]\n{s}"));
    let ctx = make_md_ctx(tmp.path(), AppConfig::default(), client.clone(), "md.db");

    let req = TranslateRequest::new(&md_path).with_target_lang("Vietnamese");
    let out1 = MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    assert_eq!(out1.file_name().unwrap(), "sample_doc_vi.md");
    let first_calls = client.calls();
    assert!(first_calls > 0);

    let out1_text = std::fs::read_to_string(&out1).unwrap();
    assert!(out1_text.contains("[Translated in Vietnamese]"));
    assert!(out1_text.contains("def get_user(user_id: int):"));
    assert!(out1_text.contains("https://api.example.com"));

    // Second run increments filename AND hits cache 100% (0 additional LLM calls)
    let out2 = MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    assert_eq!(out2.file_name().unwrap(), "sample_doc_vi (1).md");
    assert_eq!(client.calls(), first_calls);
}

#[tokio::test]
async fn test_chunking_preserves_code_blocks_and_large_tables() {
    let tmp = TempDir::new().unwrap();

    // Fenced code block containing blank lines must not be split across chunks
    let code_md = format!(
        "# Title\n\n{}```python\ndef f1():\n    return 1\n\ndef f2():\n    return 2\n```\n\nTail paragraph.",
        "Intro paragraph.\n\n".repeat(80)
    );
    let chunks: Vec<String> = MarkdownTranslator::split_into_chunk_specs(&code_md, 800)
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    let fence_chunks: Vec<&String> = chunks.iter().filter(|c| c.contains("```python")).collect();
    assert_eq!(fence_chunks.len(), 1);
    assert!(fence_chunks[0].contains("def f2():"));
    assert!(fence_chunks[0].contains("\n```"));

    // Oversized table splits at row boundaries and reassembles byte-identically under passthrough
    let mut rows = vec!["| Col1 | Col2 |".to_owned(), "| --- | --- |".to_owned()];
    for i in 0..40 {
        rows.push(format!("| R{i} | {} |", "x".repeat(120)));
    }
    let table_md = format!("# Data\n\n{}\n", rows.join("\n"));
    let table_path = tmp.path().join("big_table.md");
    std::fs::write(&table_path, &table_md).unwrap();

    let passthrough = ClosureMarkdownClient::new(|s| s.to_owned());
    let ctx = make_md_ctx(
        tmp.path(),
        AppConfig::default(),
        passthrough,
        "big_table.db",
    );
    let out = MarkdownTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&table_path).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&out).unwrap(), table_md);
}

#[tokio::test]
async fn test_markdown_requires_explicit_model_and_caches_per_model() {
    let tmp = TempDir::new().unwrap();
    let md_path = tmp.path().join("explicit_model.md");
    std::fs::write(&md_path, SAMPLE_MD).unwrap();

    let client = ClosureMarkdownClient::new(|s| format!("[VI]\n{s}"));
    let cache = Arc::new(TranslationCache::open(tmp.path().join("md_model.db")).unwrap());
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(tmp.path().join("models_cache.json")));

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
            client.clone(),
        )
        .with_retry_delay_scale(0.0),
    );
    let ctx = TranslationContext::new(cfg.clone(), llm, cache.clone());
    let req = TranslateRequest::new(&md_path).with_target_lang("Vietnamese");

    let err = MarkdownTranslator
        .process_file(&ctx, &req)
        .await
        .unwrap_err();
    assert!(matches!(err, RakuTransError::ModelNotFound { .. }));
    assert_eq!(client.calls(), 0);

    cfg.set_active_model("gpt-live-1");
    let llm2 = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, client.clone())
            .with_retry_delay_scale(0.0),
    );
    let ctx2 = TranslationContext::new(cfg, llm2, cache);
    MarkdownTranslator.process_file(&ctx2, &req).await.unwrap();
    let after_first = client.calls();
    assert!(after_first > 0);
    MarkdownTranslator.process_file(&ctx2, &req).await.unwrap();
    assert_eq!(client.calls(), after_first);
}

#[tokio::test]
async fn test_inline_backticks_leading_blanks_and_code_only_chunk_skipped() {
    let tmp = TempDir::new().unwrap();
    let md_doc = format!(
        "\n\n```inline_var``` is described here.\n\n{}```python\ndef only_code():\n    return 42\n```\n\nClosing prose line.\n",
        "Paragraph filler.\n\n".repeat(40)
    );
    let md_path = tmp.path().join("edge_fence.md");
    std::fs::write(&md_path, &md_doc).unwrap();

    let specs = MarkdownTranslator::split_into_chunk_specs(&md_doc, 400);
    assert!(specs[0].1.starts_with("\n\n"));

    let spy = ClosureMarkdownClient::new(|s| format!("[TR]\n{s}"));
    let ctx = make_md_ctx(tmp.path(), AppConfig::default(), spy.clone(), "edge.db");
    let out = MarkdownTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&md_path).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();
    let out_text = std::fs::read_to_string(&out).unwrap();

    assert!(out_text.contains("[TR]\n"));
    assert!(out_text.contains("Closing prose line."));
    assert!(out_text.contains("def only_code():"));
    assert!(!spy.seen().iter().any(|c| {
        c.trim_start().starts_with("```python")
            && c.contains("only_code")
            && !c.contains("Paragraph")
            && !c.contains("Closing")
    }));
}

#[tokio::test]
async fn test_large_code_fence_isolated_and_long_prose_line_splits() {
    let tmp = TempDir::new().unwrap();
    let large_code = format!(
        "```python\n{}\n```",
        (0..15)
            .map(|i| format!("def helper_{i}(x):\n    return x + {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let doc = format!(
        "# Intro\n\nPlease review the snippet below.\n\n{large_code}\n\nConclusion text.\n"
    );
    let md_path = tmp.path().join("isolated_code.md");
    std::fs::write(&md_path, &doc).unwrap();

    let spy = ClosureMarkdownClient::new(|s| format!("[VI] {s}"));
    let cfg = AppConfig {
        section_max_chars: 6000,
        ..Default::default()
    };
    let ctx = make_md_ctx(tmp.path(), cfg, spy.clone(), "iso.db");
    let out = MarkdownTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&md_path).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();
    let out_text = std::fs::read_to_string(&out).unwrap();

    let seen = spy.seen();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains("def helper_0"));
    assert!(seen[0].contains("<<<RAKUTRANS_CODE_0>>>"));
    assert!(out_text.contains(&large_code));
    assert!(out_text.contains("[VI] # Intro"));
    assert!(out_text.contains("Conclusion text."));

    // Long unwrapped prose line splits along whitespace and reconstructs identically
    let long_line_md = "word ".repeat(300);
    let line_specs = MarkdownTranslator::split_into_chunk_specs(&long_line_md, 400);
    assert!(line_specs.len() > 1);
    assert!(line_specs.iter().all(|(c, _)| c.chars().count() <= 400));
    let rebuilt: String = line_specs.iter().map(|(c, s)| format!("{c}{s}")).collect();
    assert_eq!(rebuilt, long_line_md);
}

#[tokio::test]
async fn test_interleaved_code_blocks_coalesced_backtick_tolerant_and_cached() {
    let tmp = TempDir::new().unwrap();
    let mut blocks = Vec::new();
    let mut code_blocks = Vec::new();
    for i in 0..10 {
        let code = format!(
            "```python\n{}\n```",
            (0..10)
                .map(|j| format!("def fn_{i}_{j}(v):\n    return v + {j}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        blocks.push(format!(
            "## Section {i}\n\nExplanation for step {i}.\n\n{code}"
        ));
        code_blocks.push(code);
    }
    blocks.push("Final summary line.".to_owned());
    let doc_text = format!("{}\n", blocks.join("\n\n"));

    let md_path = tmp.path().join("many_code_blocks.md");
    std::fs::write(&md_path, &doc_text).unwrap();

    // Simulate model accidentally wrapping placeholder tokens in single backticks
    let spy = ClosureMarkdownClient::new(|md| {
        let mut out = String::new();
        for line in md.split_inclusive('\n') {
            let trimmed = line.trim();
            let line_ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
            if trimmed.starts_with("<<<") && trimmed.ends_with(">>>") {
                out.push_str(&format!("`{trimmed}`{line_ending}"));
            } else if !trimmed.is_empty() {
                out.push_str(&format!("[VI] {line}"));
            } else {
                out.push_str(line);
            }
        }
        out
    });

    let cfg = AppConfig {
        section_max_chars: 8000,
        ..Default::default()
    };
    let ctx = make_md_ctx(tmp.path(), cfg, spy.clone(), "interleaved.db");
    let req = TranslateRequest::new(&md_path).with_target_lang("Vietnamese");
    let out = MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    let out_text = std::fs::read_to_string(&out).unwrap();

    assert_eq!(spy.seen().len(), 1);
    for (i, code) in code_blocks.iter().enumerate() {
        assert!(!spy.seen()[0].contains(&format!("fn_{i}_0")));
        assert!(out_text.contains(code));
        assert!(out_text.contains(&format!("[VI] ## Section {i}")));
    }
    assert!(out_text.contains("[VI] Final summary line."));

    // Second run hits cache 100%
    let calls_before = spy.calls();
    MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    assert_eq!(spy.calls(), calls_before);
}

#[tokio::test]
async fn test_placeholder_corruption_falls_back_cleanly_without_poisoning_cache() {
    let tmp = TempDir::new().unwrap();
    let code1 = format!(
        "```python\n{}\n```",
        (0..15)
            .map(|i| format!("val_{i} = {i} * 2"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let doc = format!("# First\n\nAlpha paragraph.\n\n{code1}\n\nBeta paragraph.\n");
    let md_path = tmp.path().join("fallback_code.md");
    std::fs::write(&md_path, &doc).unwrap();

    // Simulate LLM dropping placeholder token on masked input, succeeding on unmasked sub-chunks
    let spy = ClosureMarkdownClient::new(|md| {
        if md.contains("<<<RAKUTRANS_CODE_") {
            return md.replace("<<<RAKUTRANS_CODE_0>>>", "");
        }
        md.lines()
            .map(|ln| {
                if ln.trim().is_empty() {
                    ln.to_owned()
                } else {
                    format!("[VI] {ln}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    });

    let cfg = AppConfig {
        section_max_chars: 8000,
        ..Default::default()
    };
    let ctx = make_md_ctx(tmp.path(), cfg, spy.clone(), "fallback.db");
    let req = TranslateRequest::new(&md_path).with_target_lang("Vietnamese");

    let out = MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    let out_text = std::fs::read_to_string(&out).unwrap();

    // 1 failed masked attempt + 2 clean unmasked sub-chunk fallback calls
    assert_eq!(spy.calls(), 3);
    assert!(out_text.contains(&code1));
    assert!(out_text.contains("[VI] # First"));
    assert!(out_text.contains("[VI] Beta paragraph."));

    // Corrupted masked result was NOT cached; valid fallback sub-chunks WERE cached -> +1 call only
    let calls_before = spy.calls();
    let out2 = MarkdownTranslator.process_file(&ctx, &req).await.unwrap();
    let out2_text = std::fs::read_to_string(&out2).unwrap();
    assert!(out2_text.contains(&code1));
    assert_eq!(spy.calls(), calls_before + 1);
}

#[tokio::test]
async fn test_placeholder_prefix_avoids_collision_with_source_text() {
    let tmp = TempDir::new().unwrap();
    let code1 = format!(
        "```python\n{}\n```",
        (0..15)
            .map(|i| format!("row_{i} = {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let doc =
        format!("Literal token <<<RAKUTRANS_CODE_0>>> in prose.\n\n{code1}\n\nTrailing line.\n");
    let md_path = tmp.path().join("collision_code.md");
    std::fs::write(&md_path, &doc).unwrap();

    let spy = ClosureMarkdownClient::new(|md| md.replace("Trailing line.", "[VI] Trailing line."));
    let cfg = AppConfig {
        section_max_chars: 8000,
        ..Default::default()
    };
    let ctx = make_md_ctx(tmp.path(), cfg, spy.clone(), "collision.db");
    let out = MarkdownTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&md_path).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();
    let out_text = std::fs::read_to_string(&out).unwrap();

    assert_eq!(spy.calls(), 1);
    assert!(spy.seen()[0].contains("<<<XRAKUTRANS_CODE_0>>>"));
    assert!(out_text.contains("Literal token <<<RAKUTRANS_CODE_0>>> in prose."));
    assert!(out_text.contains(&code1));
    assert!(out_text.contains("[VI] Trailing line."));
}
