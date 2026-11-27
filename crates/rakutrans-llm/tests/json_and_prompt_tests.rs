use rakutrans_core::{AppConfig, TranslationOptions};
use rakutrans_llm::{
    ModelMetadata, build_batch_user_prompt, build_section_system_prompt, build_system_prompt,
    clean_json_text, compute_effective_batch_char_limit, estimate_batch_item_chars,
    estimate_request_tokens, estimate_text_tokens, extract_retry_delay, parse_batch_response,
    parse_duration_seconds, shift_inline_tag_indices, split_markdown_for_retry,
    split_single_batch_item_for_retry, strip_trailing_json_commas,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::json;

#[test]
fn clean_json_text_handles_fences_prose_marker_lists_and_trailing_commas() {
    // Markdown fence with embedded backticks inside string value
    let fenced = "Here is the JSON:\n```json\n{\"translations\": [{\"i\": 0, \"t\": \"Use `cargo test` now\"}]}\n```\nDone!";
    assert_eq!(
        parse_batch_response(fenced, 1).unwrap(),
        vec!["Use `cargo test` now"]
    );

    // Leading numeric marker list [1, 2] must be skipped in favor of translation object
    let with_marker = "Step [1, 2]: {\"translations\": [{\"i\": 0, \"t\": \"Xin chào\"}]}";
    assert_eq!(
        parse_batch_response(with_marker, 1).unwrap(),
        vec!["Xin chào"]
    );

    // Trailing comma outside strings is repaired; comma inside string is untouched
    let trailing = "{\"translations\": [{\"i\": 0, \"t\": \"A, B,\",},],}";
    let stripped = strip_trailing_json_commas(trailing);
    assert_eq!(
        stripped,
        "{\"translations\": [{\"i\": 0, \"t\": \"A, B,\"}]}"
    );
    assert_eq!(parse_batch_response(trailing, 1).unwrap(), vec!["A, B,"]);

    assert_eq!(clean_json_text("   "), "");
}

#[test]
fn parse_batch_response_accepts_all_valid_shapes_and_rejects_mismatches() {
    // Out-of-order indexed records reassembled in 0..N order
    let indexed = r#"{"translations": [{"i": 1, "t": "Hai"}, {"i": 0, "t": "Một"}]}"#;
    assert_eq!(
        parse_batch_response(indexed, 2).unwrap(),
        vec!["Một", "Hai"]
    );

    // Index-keyed dict
    let dict = r#"{"0": "A", "1": "B"}"#;
    assert_eq!(parse_batch_response(dict, 2).unwrap(), vec!["A", "B"]);

    // Plain array
    let arr = r#"["X", "Y"]"#;
    assert_eq!(parse_batch_response(arr, 2).unwrap(), vec!["X", "Y"]);

    // Rejects count mismatch, duplicate index, out-of-range index
    assert!(parse_batch_response(r#"{"translations": [{"i": 0, "t": "Only"}]}"#, 2).is_err());
    assert!(
        parse_batch_response(
            r#"{"translations": [{"i": 0, "t": "A"}, {"i": 0, "t": "B"}]}"#,
            2
        )
        .is_err()
    );
    assert!(
        parse_batch_response(
            r#"{"translations": [{"i": 0, "t": "A"}, {"i": 5, "t": "B"}]}"#,
            2
        )
        .is_err()
    );
}

#[test]
fn retry_splitting_handles_inline_tags_sentences_cjk_and_code_fences() {
    // Inline tag groups split cleanly and shift right-half indices
    let tagged = "<s0>One</s0><s1>Two</s1><s2>Three</s2><s3>Four</s3>";
    let sp = split_single_batch_item_for_retry(tagged).unwrap();
    assert_eq!(sp.left, "<s0>One</s0><s1>Two</s1>");
    assert_eq!(sp.right, "<s0>Three</s0><s1>Four</s1>");
    assert_eq!(sp.right_tag_offset, 2);
    assert_eq!(
        shift_inline_tag_indices("<s0>Ba</s0><s1>Bốn</s1>", sp.right_tag_offset),
        "<s2>Ba</s2><s3>Bốn</s3>"
    );

    // Sentence boundary split (Japanese punctuation via fancy-regex lookbehind)
    let jp = "これは最初の長い日本語の文章です。これは二番目のとても重要な日本語の文章です。これも三番目の文章です。";
    let jp_sp = split_single_batch_item_for_retry(jp).unwrap();
    assert!(jp_sp.left.ends_with('。'));
    assert_eq!(format!("{}{}{}", jp_sp.left, jp_sp.sep, jp_sp.right), jp);

    // Markdown retry split must NOT cut inside a fenced code block
    let md = "Intro paragraph before code.\n\n```python\ndef foo():\n    x = 1\n\n    return x\n```\n\nClosing paragraph after code block.";
    let (l, sep, r) = split_markdown_for_retry(md, false).unwrap();
    assert_eq!(format!("{l}{sep}{r}"), md);
    assert_eq!(l.matches("```").count() % 2, 0);
    assert_eq!(r.matches("```").count() % 2, 0);
}

#[test]
fn prompt_builder_and_budget_estimators_match_rules() {
    let opts = TranslationOptions {
        keep_it_terms: true,
        append_original_words: true,
        custom_context: "Glossary: Loop Engineering".into(),
        bilingual_mode: false,
    };

    let sys = build_system_prompt("Vietnamese", &opts, Some("Japanese"));
    assert!(sys.contains("primary source language is Japanese"));
    assert!(sys.contains("STRICT OUTPUT FORMAT"));
    assert!(sys.contains("KEEP SPECIALIZED TERMS UNTRANSLATED"));
    assert!(sys.contains("APPEND ORIGINAL SOURCE WORDS"));
    assert!(sys.contains("Glossary: Loop Engineering"));

    let usr = build_batch_user_prompt(&["Hello", "World"], "Vietnamese");
    assert!(usr.contains("Translate all 2 items into Vietnamese"));
    assert!(usr.contains("from 0 to 1"));

    let md_sys = build_section_system_prompt(
        "Intro\n<<<RAKUTRANS_CODE_0>>>\nBody",
        "Vietnamese",
        &opts,
        None,
        false,
    );
    assert!(md_sys.contains("PRESERVE PLACEHOLDER TOKENS"));

    // Small model output cap + append_original_words reduction
    let cfg = AppConfig::default();
    let small_meta = ModelMetadata {
        output_token_limit: Some(1024),
        ..Default::default()
    };
    let eff = compute_effective_batch_char_limit(&cfg, Some(&small_meta), Some(&opts), None);
    // 1024 * 1.5 = 1536 -> * 0.75 = 1152
    assert_eq!(eff, 1152);

    assert!(estimate_batch_item_chars("<s0>hi</s0>") > estimate_batch_item_chars("hi"));
    assert!(estimate_text_tokens("日本語テスト") > estimate_text_tokens("abcdef"));
    assert!(estimate_request_tokens(&sys, &usr) > estimate_text_tokens(&sys));
}

#[test]
fn retry_delay_and_duration_parsing_cover_headers_rpc_and_prose() {
    assert_eq!(parse_duration_seconds("24s"), Some(24.0));
    assert_eq!(parse_duration_seconds("500ms"), Some(0.5));
    assert_eq!(parse_duration_seconds("1m30s"), Some(90.0));
    assert_eq!(parse_duration_seconds("0s"), None);

    let mut hdrs = HeaderMap::new();
    hdrs.insert("retry-after-ms", HeaderValue::from_static("4500"));
    assert_eq!(extract_retry_delay(&hdrs, None, ""), Some(4.5));

    let mut hdrs2 = HeaderMap::new();
    hdrs2.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("12s"),
    );
    assert_eq!(extract_retry_delay(&hdrs2, None, ""), Some(12.0));

    let rpc = json!({
        "error": {
            "details": [
                {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "18s"}
            ]
        }
    });
    assert_eq!(
        extract_retry_delay(&HeaderMap::new(), Some(&rpc), ""),
        Some(18.0)
    );

    assert_eq!(
        extract_retry_delay(&HeaderMap::new(), None, "Please try again in 9.5 seconds."),
        Some(9.5)
    );
}
