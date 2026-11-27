//! Prompt construction and token/character budget estimators for RakuTrans AI v2.

use std::sync::LazyLock;

use rakutrans_core::config::bounds::BATCH_MAX_CHARS_MIN;
use rakutrans_core::{AppConfig, TranslationOptions};
use regex::Regex;
use serde::Serialize;

use crate::models::ModelMetadata;

const SMALL_MODEL_OUTPUT_TOKEN_CAP: u32 = 2048;
const SMALL_MODEL_CHAR_MULTIPLIER: f64 = 1.5;
const APPEND_ORIGINAL_CHAR_RATIO: f64 = 0.75;
const INLINE_TAG_CHAR_WEIGHT: usize = 10;
const TOKEN_ASCII_CHARS_PER_TOK: f64 = 3.5;
const TOKEN_NON_ASCII_WEIGHT: f64 = 1.2;
const TOKEN_OUTPUT_MULTIPLIER: f64 = 2.2;

static INLINE_TAG_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?s(\d+)>").expect("valid inline tag regex"));
static MARKDOWN_PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<<<[A-Z0-9_]+_\d+>>>").expect("valid placeholder regex"));

const APPEND_ORIGINAL_RULE: &str = "\
APPEND ORIGINAL SOURCE WORDS AND ADAPT QUOTATION MARKS:
- UI Labels and Quotation Marks: Enclose translated UI labels, button names, and filter options using the standard quotation marks of the target language rather than retaining source-specific bracket styles. Do not insert speculative filler words, category prefixes, or extra commentary around UI labels.
- Verbatim Source Term: When appending the original term in parentheses immediately following its translation, the term inside the parentheses MUST be the exact verbatim string copied directly from the input source text in the original source language. Absolutely do not translate, interpret, or convert the original term into any other language.
- Do not annotate common everyday words or terms that remain untranslated.";

const KEEP_TERMS_RULE: &str = "\
KEEP SPECIALIZED TERMS UNTRANSLATED: Maintain proper nouns, standard abbreviations, acronyms, \
and internationally recognized terms in their original form without forcing awkward or literal translations. \
Ensure surrounding sentences flow naturally and grammatically in the target language.";

fn critical_fidelity_rule(target_lang: &str) -> String {
    format!(
        "CRITICAL FIDELITY: Except for parenthetical source term annotations, keywords, code syntax, \
         variable names, proper nouns, standard abbreviations, acronyms, numbers, punctuation, or content already in {target_lang}, \
         ALL words, sentences, and explanatory text MUST be fully translated into {target_lang}."
    )
}

/// Builds the indexed JSON batch translation system prompt.
pub fn build_system_prompt(
    target_lang: &str,
    options: &TranslationOptions,
    source_lang: Option<&str>,
) -> String {
    let clean_source = source_lang.unwrap_or("").trim();
    let source_rule = if !clean_source.is_empty() && !clean_source.eq_ignore_ascii_case("auto") {
        format!(
            "SOURCE LANGUAGE CONTEXT: The primary source language is {clean_source}. \
             Embedded foreign terms or mixed multilingual fragments may also appear."
        )
    } else {
        "SOURCE LANGUAGE CONTEXT: Input texts may be in any language or contain mixed multilingual content.".to_owned()
    };

    let mut rules = vec![
        format!(
            "You are an expert, professional document translator specializing in accurate, fluent, and natural translation into {target_lang}."
        ),
        format!("Translate every item in the provided JSON input into {target_lang}."),
        source_rule,
        critical_fidelity_rule(target_lang),
        "NATURAL & PROFESSIONAL STYLE: Ensure sentences flow naturally, grammatically, and smoothly according to professional document conventions in the target language. Do not produce rigid or literal word-for-word translations.".to_owned(),
        "STRICT OUTPUT FORMAT: Return ONLY a valid JSON object of the exact schema {\"translations\": [{\"i\": <int>, \"t\": \"<translated_text>\"}, ...]}. Every input index \"i\" MUST appear exactly once in the output with its corresponding translated string \"t\".".to_owned(),
        "Do NOT include explanations, markdown headers, conversational filler, or commentary. Output raw JSON only.".to_owned(),
        "PRESERVE FORMATTING & PLACEHOLDERS: Strictly preserve placeholders (e.g. {0}, {name}, %s), code syntax, HTML/XML tags, URLs, numbers, punctuation, and leading/trailing whitespace where appropriate.".to_owned(),
        "INLINE STYLE TAGS: If an input string contains numbered inline style markers such as <s0>...</s0>, <s1>...</s1>, preserve every exact <sN>...</sN> tag pair around its corresponding translated phrase without dropping, renaming, or adding markers.".to_owned(),
        "UI LABELS AND QUOTATION MARKS: Adapt source quotation marks or corner brackets to the standard quotation marks of the target language for UI labels, button names, and quoted terms. Do not insert extraneous words, category prefixes, or filler around them.".to_owned(),
    ];

    if options.keep_it_terms {
        rules.push(KEEP_TERMS_RULE.to_owned());
    }
    if options.append_original_words {
        rules.push(APPEND_ORIGINAL_RULE.to_owned());
    }
    let ctx = options.custom_context.trim();
    if !ctx.is_empty() {
        rules.push(format!("PROJECT GLOSSARY & CONTEXT INSTRUCTIONS:\n{ctx}"));
    }

    rules.join("\n\n")
}

#[derive(Serialize)]
struct IndexedItem<'a> {
    i: usize,
    t: &'a str,
}

/// Builds the indexed JSON user prompt for a translation batch.
pub fn build_batch_user_prompt<S: AsRef<str>>(texts: &[S], target_lang: &str) -> String {
    let payload: Vec<IndexedItem<'_>> = texts
        .iter()
        .enumerate()
        .map(|(i, t)| IndexedItem { i, t: t.as_ref() })
        .collect();
    let json = serde_json::to_string(&payload).expect("serializing indexed batch items");
    let count = texts.len();
    let last_idx = count.saturating_sub(1);
    format!(
        "Translate all {count} items into {target_lang}. \
         Return ONLY a JSON object {{\"translations\": [{{\"i\": 0, \"t\": \"...\"}}]}} \
         containing every index i from 0 to {last_idx}:\n{json}"
    )
}

/// Builds the system prompt for Markdown or plain-text section translation.
pub fn build_section_system_prompt(
    section_text: &str,
    target_lang: &str,
    options: &TranslationOptions,
    source_lang: Option<&str>,
    plain_text: bool,
) -> String {
    let clean_source = source_lang.unwrap_or("").trim();
    let source_note = if !clean_source.is_empty() && !clean_source.eq_ignore_ascii_case("auto") {
        format!(
            "The primary source language is {clean_source} (mixed multilingual terms may still appear).\n"
        )
    } else {
        "The input document may contain mixed multilingual text.\n".to_owned()
    };

    let (base_prompt, mut next_idx) = if plain_text {
        (
            format!(
                "You are a professional translator. Translate the following plain text document into {target_lang}.\n\
                 {source_note}{}\nSTRICT RULES:\n\
                 1. PRESERVE ALL LINE BREAKS, INDENTATION, AND PARAGRAPH STRUCTURE EXACTLY.\n\
                 2. DO NOT invent Markdown formatting or alter symbols like #, *, -, or |.\n\
                 3. DO NOT translate URLs, file paths, placeholders ({{0}}, %s), or identifiers.\n\
                 4. Return ONLY the translated text without conversational introduction or conclusion.\n\
                 5. UI LABELS AND QUOTATION MARKS: Adapt source quotation marks or corner brackets to the standard quotation marks of the target language for quoted terms. Do not insert extraneous words, category prefixes, or filler around them.",
                critical_fidelity_rule(target_lang)
            ),
            6usize,
        )
    } else {
        (
            format!(
                "You are a professional translator. Translate the following Markdown document into {target_lang}.\n\
                 {source_note}{}\nSTRICT RULES:\n\
                 1. PRESERVE ALL MARKDOWN FORMATTING (headers, lists, tables, bold, italics, links, blockquotes).\n\
                 2. If the input contains partial Markdown table rows (`| ... |`) without a header/separator row, keep them strictly as pipe-delimited rows without adding extra headers, separator rows, or blank lines.\n\
                 3. DO NOT translate code within code blocks or inline code.\n\
                 4. DO NOT translate URLs in markdown links or images.\n\
                 5. Return ONLY the translated Markdown text without conversational introduction or conclusion.\n\
                 6. UI LABELS AND QUOTATION MARKS: Adapt source quotation marks or corner brackets to the standard quotation marks of the target language for UI labels, button names, and quoted terms. Do not insert extraneous words, category prefixes, or filler around them.",
                critical_fidelity_rule(target_lang)
            ),
            7usize,
        )
    };

    let mut parts = vec![base_prompt];

    if !plain_text && MARKDOWN_PLACEHOLDER_RE.is_match(section_text) {
        parts.push(format!(
            "{next_idx}. PRESERVE PLACEHOLDER TOKENS: Keep every placeholder token matching <<<...>>> \
             (e.g. <<<RAKUTRANS_CODE_0>>>) verbatim, unchanged, and on its own line; do not translate, renumber, wrap in backticks, or remove it."
        ));
        next_idx += 1;
    }
    if options.keep_it_terms {
        parts.push(format!("{next_idx}. {KEEP_TERMS_RULE}"));
        next_idx += 1;
    }
    if options.append_original_words {
        parts.push(format!("{next_idx}. {APPEND_ORIGINAL_RULE}"));
    }
    let ctx = options.custom_context.trim();
    if !ctx.is_empty() {
        parts.push(format!("\nCUSTOM GLOSSARY & CONTEXT:\n{ctx}"));
    }

    parts.join("\n")
}

/// Computes the effective per-batch character budget honoring `batch_max_chars`,
/// small model output token caps, and output expansion when `append_original_words` is set.
pub fn compute_effective_batch_char_limit(
    config: &AppConfig,
    model_meta: Option<&ModelMetadata>,
    options: Option<&TranslationOptions>,
    explicit_max_chars: Option<usize>,
) -> usize {
    let min_budget = BATCH_MAX_CHARS_MIN as usize;
    let configured = (config.batch_max_chars as usize).max(min_budget);

    if let Some(cap) = explicit_max_chars {
        return configured.min(cap).max(min_budget);
    }

    let mut limit = configured;
    if let Some(meta) = model_meta
        && let Some(out_lim) = meta.output_token_limit.or(meta.max_tokens)
        && out_lim > 0
        && out_lim <= SMALL_MODEL_OUTPUT_TOKEN_CAP
    {
        let capped = ((out_lim as f64) * SMALL_MODEL_CHAR_MULTIPLIER) as usize;
        limit = limit.min(capped.max(min_budget));
    }

    let effective_opts = options.unwrap_or(&config.translation_options);
    if effective_opts.append_original_words {
        limit = ((limit as f64) * APPEND_ORIGINAL_CHAR_RATIO) as usize;
    }

    limit.max(min_budget)
}

/// Estimates effective character budget consumed by a batch item, accounting for
/// synthetic inline style tags (`<s0>...</s0>`).
pub fn estimate_batch_item_chars(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let tag_count = INLINE_TAG_TOKEN_RE.find_iter(text).count();
    text.chars().count() + tag_count * INLINE_TAG_CHAR_WEIGHT
}

/// Fast heuristic token estimator distinguishing ASCII vs non-ASCII/CJK characters.
pub fn estimate_text_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let mut non_ascii = 0usize;
    let mut total = 0usize;
    for ch in text.chars() {
        total += 1;
        if !ch.is_ascii() {
            non_ascii += 1;
        }
    }
    let ascii = total - non_ascii;
    let est =
        (ascii as f64 / TOKEN_ASCII_CHARS_PER_TOK) + (non_ascii as f64 * TOKEN_NON_ASCII_WEIGHT);
    (est as u32).max(1)
}

/// Estimates combined input + translated output tokens for proactive TPM throttling.
pub fn estimate_request_tokens(system_prompt: &str, user_prompt: &str) -> u32 {
    let sys = estimate_text_tokens(system_prompt) as f64;
    let usr = estimate_text_tokens(user_prompt) as f64;
    ((sys + usr * TOKEN_OUTPUT_MULTIPLIER) as u32).max(1)
}
