use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakutrans_core::{AppConfig, MemorySecretStore, Provider, RakuTransError};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

type HandlerFn =
    Box<dyn Fn(usize, &CompletionRequest) -> rakutrans_core::Result<String> + Send + Sync>;

struct ScriptedClient {
    calls: AtomicUsize,
    handler: HandlerFn,
}

impl ScriptedClient {
    fn new<F>(handler: F) -> Arc<Self>
    where
        F: Fn(usize, &CompletionRequest) -> rakutrans_core::Result<String> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            handler: Box::new(handler),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl LlmClient for ScriptedClient {
    fn generate_completion(
        &self,
        req: CompletionRequest,
    ) -> BoxFuture<'_, rakutrans_core::Result<String>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let res = (self.handler)(n, &req);
        Box::pin(async move { res })
    }
}

fn make_config() -> AppConfig {
    let mut cfg = AppConfig {
        active_provider: Provider::Gemini,
        min_request_interval: 0.0,
        rpm_limit: 0,
        tpm_limit: 0,
        max_concurrent_requests: 4,
        batch_size: 10,
        batch_max_chars: 1000,
        ..Default::default()
    };
    cfg.selected_models
        .insert(Provider::Gemini, "gemini-2.5-flash".into());
    cfg
}

fn extract_batch_items(user_prompt: &str) -> Vec<String> {
    let payload_line = user_prompt.rsplit_once('\n').unwrap().1;
    let arr: Vec<Value> = serde_json::from_str(payload_line).unwrap();
    arr.into_iter()
        .map(|v| v["t"].as_str().unwrap().to_owned())
        .collect()
}

fn make_indexed_json(items: &[String]) -> String {
    let translations: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(i, t)| json!({"i": i, "t": format!("[VI] {t}")}))
        .collect();
    json!({"translations": translations}).to_string()
}

#[tokio::test]
async fn manager_retries_rate_limits_throttles_concurrency_and_recovers() {
    let dir = tempdir().unwrap();
    let client = ScriptedClient::new(|call_idx, req| {
        if call_idx < 2 {
            return Err(RakuTransError::RateLimit {
                status: Some(429),
                code: Some("resource_exhausted".into()),
                retry_after_secs: Some(1.0),
                message: "Too many requests".into(),
            });
        }
        let items = extract_batch_items(&req.user_prompt);
        Ok(make_indexed_json(&items))
    });

    let mgr = LlmManager::with_client(
        make_config(),
        Arc::new(MemorySecretStore::new()),
        Arc::new(ModelsCache::new(dir.path().join("m.json"))),
        client.clone(),
    )
    .with_retry_delay_scale(0.0);

    let cancel = CancellationToken::new();
    let input = vec!["Hello".into(), "World".into()];
    let out = mgr
        .translate_batch(&input, "Vietnamese", None, None, None, &cancel)
        .await
        .unwrap();

    assert_eq!(out, vec!["[VI] Hello", "[VI] World"]);
    assert_eq!(client.call_count(), 3);
    // Rate limit dropped concurrency to 1
    assert_eq!(mgr.limiter().effective_concurrency(), 1);

    // 7 more consecutive successes (total 8) restore concurrency by +1
    for _ in 0..7 {
        mgr.limiter().record_success();
    }
    assert_eq!(mgr.limiter().effective_concurrency(), 2);
}

#[tokio::test]
async fn manager_fails_immediately_on_non_retryable_auth_and_billing() {
    let dir = tempdir().unwrap();
    let client = ScriptedClient::new(|_, _| {
        Err(RakuTransError::Auth {
            status: Some(401),
            code: Some("invalid_api_key".into()),
            message: "Invalid key".into(),
        })
    });

    let mgr = LlmManager::with_client(
        make_config(),
        Arc::new(MemorySecretStore::new()),
        Arc::new(ModelsCache::new(dir.path().join("m.json"))),
        client.clone(),
    )
    .with_retry_delay_scale(0.0);

    let cancel = CancellationToken::new();
    let err = mgr
        .translate_batch(&["A".into()], "Vietnamese", None, None, None, &cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, RakuTransError::Auth { .. }));
    assert_eq!(client.call_count(), 1, "Auth error must never retry");
}

#[tokio::test]
async fn manager_binary_splits_batches_and_inline_tag_items_on_truncation() {
    let dir = tempdir().unwrap();
    let seen_batches = Arc::new(Mutex::new(Vec::<usize>::new()));
    let seen_clone = Arc::clone(&seen_batches);

    let client = ScriptedClient::new(move |_, req| {
        let items = extract_batch_items(&req.user_prompt);
        seen_clone.lock().unwrap().push(items.len());
        if items.len() > 2 {
            // Simulate MAX_TOKENS truncation for batches > 2
            return Err(RakuTransError::Format(
                "Gemini response truncated (finishReason=MAX_TOKENS).".into(),
            ));
        }
        Ok(make_indexed_json(&items))
    });

    let mgr = LlmManager::with_client(
        make_config(),
        Arc::new(MemorySecretStore::new()),
        Arc::new(ModelsCache::new(dir.path().join("m.json"))),
        client,
    )
    .with_retry_delay_scale(0.0);

    let cancel = CancellationToken::new();
    let inputs: Vec<String> = vec!["A".into(), "B".into(), "C".into(), "D".into()];
    let out = mgr
        .translate_batch(&inputs, "Vietnamese", None, None, None, &cancel)
        .await
        .unwrap();
    assert_eq!(out, vec!["[VI] A", "[VI] B", "[VI] C", "[VI] D"]);
    assert_eq!(*seen_batches.lock().unwrap(), vec![4, 2, 2]);

    // Now test single-item inline <sN> split with index renumbering!
    let tag_client = ScriptedClient::new(|_, req| {
        let items = extract_batch_items(&req.user_prompt);
        let single = &items[0];
        if single.contains("<s2>") {
            return Err(RakuTransError::Format(
                "OpenAI response truncated (finish_reason=length).".into(),
            ));
        }
        // Echo with inner text translated while keeping <s0>/<s1> tags
        let translated = single
            .replace("One", "Một")
            .replace("Two", "Hai")
            .replace("Three", "Ba")
            .replace("Four", "Bốn");
        Ok(json!({"translations": [{"i": 0, "t": translated}]}).to_string())
    });

    let tag_mgr = LlmManager::with_client(
        make_config(),
        Arc::new(MemorySecretStore::new()),
        Arc::new(ModelsCache::new(dir.path().join("m2.json"))),
        tag_client,
    )
    .with_retry_delay_scale(0.0);

    let tagged_in = vec!["<s0>One</s0><s1>Two</s1><s2>Three</s2><s3>Four</s3>".into()];
    let tagged_out = tag_mgr
        .translate_batch(&tagged_in, "Vietnamese", None, None, None, &cancel)
        .await
        .unwrap();
    assert_eq!(
        tagged_out,
        vec!["<s0>Một</s0><s1>Hai</s1><s2>Ba</s2><s3>Bốn</s3>"]
    );
}

#[tokio::test]
async fn manager_splits_truncated_markdown_and_honors_cancellation() {
    let dir = tempdir().unwrap();
    let md_client = ScriptedClient::new(|_, req| {
        if req.user_prompt.len() > 60 {
            return Err(RakuTransError::Format(
                "Claude response truncated (stop_reason=max_tokens).".into(),
            ));
        }
        Ok(format!("[VI] {}", req.user_prompt))
    });

    let mgr = LlmManager::with_client(
        make_config(),
        Arc::new(MemorySecretStore::new()),
        Arc::new(ModelsCache::new(dir.path().join("m3.json"))),
        md_client,
    )
    .with_retry_delay_scale(0.0);

    let cancel = CancellationToken::new();
    let md = "First paragraph with enough characters.\n\nSecond paragraph also long enough.";
    let out = mgr
        .translate_markdown_text(md, "Vietnamese", None, None, None, false, &cancel)
        .await
        .unwrap();
    assert!(out.contains("[VI] First paragraph"));
    assert!(out.contains("[VI] Second paragraph"));

    // Cancellation during backoff aborts promptly
    let rl_client = ScriptedClient::new(|_, _| {
        Err(RakuTransError::RateLimit {
            status: Some(429),
            code: None,
            retry_after_secs: Some(30.0),
            message: "429".into(),
        })
    });
    let cancel_mgr = Arc::new(
        LlmManager::with_client(
            make_config(),
            Arc::new(MemorySecretStore::new()),
            Arc::new(ModelsCache::new(dir.path().join("m4.json"))),
            rl_client,
        )
        .with_retry_delay_scale(1.0),
    );
    let tok = CancellationToken::new();
    let tok_trigger = tok.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tok_trigger.cancel();
    });
    let res = cancel_mgr
        .translate_batch(&["Hello".into()], "Vietnamese", None, None, None, &tok)
        .await;
    assert!(matches!(res, Err(RakuTransError::Cancelled)));
}
