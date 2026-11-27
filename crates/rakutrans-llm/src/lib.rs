//! LLM provider REST clients, model fetcher, JSON repair, sliding-window rate limiter,
//! retry/backoff, and high-level `LlmManager` for RakuTrans AI v2.

pub mod json_repair;
pub mod manager;
pub mod models;
pub mod prompt;
pub mod providers;
pub mod ratelimit;

pub use json_repair::{
    SingleItemSplit, clean_json_text, parse_batch_response, shift_inline_tag_indices,
    split_markdown_for_retry, split_single_batch_item_for_retry, strip_trailing_json_commas,
};
pub use manager::LlmManager;
pub use models::{
    ModelMetadata, ModelsCache, fetch_claude_models, fetch_gemini_models, fetch_live_models,
    fetch_openai_models,
};
pub use prompt::{
    build_batch_user_prompt, build_section_system_prompt, build_system_prompt,
    compute_effective_batch_char_limit, estimate_batch_item_chars, estimate_request_tokens,
    estimate_text_tokens,
};
pub use providers::{
    BoxFuture, ClaudeClient, CompletionRequest, GeminiClient, LlmClient, OpenAiClient,
    create_llm_client, extract_retry_delay, parse_duration_seconds,
};
pub use ratelimit::{AdaptiveRateLimiter, RateLimitSettings, sleep_cancellable};

/// Minimal synchronous text translator trait used by PoCs and deterministic unit tests.
pub trait TextTranslator {
    fn translate(&self, text: &str) -> rakutrans_core::Result<String>;
}

/// Deterministic mock translator for PoCs and parity tests.
#[derive(Debug, Clone)]
pub struct PrefixMockTranslator {
    pub prefix: String,
}

impl PrefixMockTranslator {
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
        }
    }
}

impl TextTranslator for PrefixMockTranslator {
    fn translate(&self, text: &str) -> rakutrans_core::Result<String> {
        Ok(format!("{}{}", self.prefix, text))
    }
}
