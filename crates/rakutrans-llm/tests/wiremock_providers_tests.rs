use std::sync::Arc;

use rakutrans_core::{Provider, RakuTransError};
use rakutrans_llm::{
    ClaudeClient, CompletionRequest, GeminiClient, LlmClient, ModelMetadata, ModelsCache,
    OpenAiClient, fetch_live_models,
};
use serde_json::json;
use tempfile::tempdir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn gemini_client_completion_clamps_temperature_and_handles_errors_and_models() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    let cache = Arc::new(ModelsCache::new(dir.path().join("models_cache.json")));

    // 1. Live models list filters generateContent & saves metadata
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .and(header("x-goog-api-key", "gem-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [
                {
                    "name": "models/gemini-2.5-flash",
                    "displayName": "Gemini 2.5 Flash",
                    "inputTokenLimit": 1000000,
                    "outputTokenLimit": 65536,
                    "maxTemperature": 1.5,
                    "supportedGenerationMethods": ["generateContent"]
                },
                {
                    "name": "models/text-embedding-004",
                    "supportedGenerationMethods": ["embedContent"]
                }
            ]
        })))
        .mount(&server)
        .await;

    let models = fetch_live_models(
        Provider::Gemini,
        "gem-key",
        Some(&server.uri()),
        10.0,
        Some(cache.as_ref()),
    )
    .await
    .unwrap();
    assert_eq!(models, vec!["gemini-2.5-flash"]);
    assert_eq!(
        cache
            .get_model_metadata(Provider::Gemini, "gemini-2.5-flash")
            .unwrap()
            .max_temperature,
        Some(1.5)
    );

    // 2. Completion ignores thought parts and returns text
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-2.5-flash:generateContent"))
        .and(header("x-goog-api-key", "gem-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": {
                    "parts": [
                        {"thought": true, "text": "internal reasoning"},
                        {"text": "{\"translations\": [{\"i\": 0, \"t\": \"Xin chào\"}]}"}
                    ]
                }
            }]
        })))
        .mount(&server)
        .await;

    let client = GeminiClient::new(
        "gem-key",
        Some(&server.uri()),
        10.0,
        Some(2.0), // clamped to 1.5 by cached metadata
        true,
        Some(Arc::clone(&cache)),
    )
    .unwrap();

    let out = client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "gemini-2.5-flash".into(),
            is_json: true,
        })
        .await
        .unwrap();
    assert!(out.contains("Xin chào"));
    assert!(!out.contains("internal reasoning"));

    // 3. MAX_TOKENS -> Format error
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-trunc:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{ "finishReason": "MAX_TOKENS", "content": {"parts": [{"text": "{cut"}]} }]
        })))
        .mount(&server)
        .await;

    let err = client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "gemini-trunc".into(),
            is_json: true,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, RakuTransError::Format(_)));

    // 4. 429 with Google RPC RetryInfo
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-rl:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "Quota exceeded",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.RetryInfo",
                    "retryDelay": "14s"
                }]
            }
        })))
        .mount(&server)
        .await;

    let rl_err = client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "gemini-rl".into(),
            is_json: true,
        })
        .await
        .unwrap_err();
    match rl_err {
        RakuTransError::RateLimit {
            status,
            retry_after_secs,
            ..
        } => {
            assert_eq!(status, Some(429));
            assert_eq!(retry_after_secs, Some(14.0));
        }
        other => panic!("Expected RateLimit, got {other:?}"),
    }
}

#[tokio::test]
async fn openai_client_completion_models_sorting_and_error_mapping() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    let cache = ModelsCache::new(dir.path().join("models_cache.json"));

    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer oa-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "gpt-old", "created": 1000, "owned_by": "openai"},
                {"id": "gpt-new-a", "created": 2000, "owned_by": "openai"},
                {"id": "gpt-new-b", "created": 2000, "owned_by": "openai"}
            ]
        })))
        .mount(&server)
        .await;

    let models = fetch_live_models(
        Provider::OpenAi,
        "oa-key",
        Some(&server.uri()),
        10.0,
        Some(&cache),
    )
    .await
    .unwrap();
    assert_eq!(models, vec!["gpt-new-a", "gpt-new-b", "gpt-old"]);

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer oa-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "{\"translations\": [{\"i\": 0, \"t\": \"Chào\"}]}"}
            }]
        })))
        .mount(&server)
        .await;

    let client = OpenAiClient::new("oa-key", Some(&server.uri()), 10.0, Some(0.2), true).unwrap();
    let out = client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "gpt-new-a".into(),
            is_json: true,
        })
        .await
        .unwrap();
    assert!(out.contains("Chào"));

    // 401 -> Auth error
    let bad_client = OpenAiClient::new("bad-key", Some(&server.uri()), 10.0, None, true).unwrap();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer bad-key"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"code": "invalid_api_key", "message": "Incorrect API key"}
        })))
        .mount(&server)
        .await;

    let auth_err = bad_client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "gpt-new-a".into(),
            is_json: true,
        })
        .await
        .unwrap_err();
    assert!(matches!(auth_err, RakuTransError::Auth { .. }));
}

#[tokio::test]
async fn claude_client_resolves_max_tokens_filters_models_and_skips_thinking_blocks() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    let cache = Arc::new(ModelsCache::new(dir.path().join("models_cache.json")));

    // Models list ranks active before deprecated and drops retired
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", "cl-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "claude-retired", "type": "model", "lifecycle": "retired", "created_at": "2025-01-01T00:00:00Z"},
                {"id": "claude-old", "type": "model", "lifecycle": "deprecated", "created_at": "2026-01-01T00:00:00Z"},
                {"id": "claude-sonnet-4-5", "type": "model", "lifecycle": "active", "created_at": "2025-10-01T00:00:00Z", "max_tokens": 16384}
            ]
        })))
        .mount(&server)
        .await;

    let models = fetch_live_models(
        Provider::Claude,
        "cl-key",
        Some(&server.uri()),
        10.0,
        Some(cache.as_ref()),
    )
    .await
    .unwrap();
    assert_eq!(models, vec!["claude-sonnet-4-5", "claude-old"]);

    // Model retrieve endpoint for an uncached model
    Mock::given(method("GET"))
        .and(path("/v1/models/claude-fresh"))
        .and(header("x-api-key", "cl-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "claude-fresh",
            "max_tokens": 32768
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "cl-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": "hmm..."},
                {"type": "text", "text": "{\"translations\": [{\"i\": 0, \"t\": \"Thành công\"}]}"}
            ]
        })))
        .mount(&server)
        .await;

    let client = ClaudeClient::new(
        "cl-key",
        Some(&server.uri()),
        10.0,
        None,
        Some(Arc::clone(&cache)),
    )
    .unwrap();

    let out = client
        .generate_completion(CompletionRequest {
            system_prompt: "sys".into(),
            user_prompt: "usr".into(),
            model_name: "claude-fresh".into(),
            is_json: true,
        })
        .await
        .unwrap();
    assert!(out.contains("Thành công"));
    assert!(!out.contains("hmm"));
    assert_eq!(
        cache
            .get_model_metadata(Provider::Claude, "claude-fresh")
            .unwrap(),
        ModelMetadata {
            max_tokens: Some(32768),
            ..Default::default()
        }
    );
}
