//! Robust JSON extraction, trailing-comma repair, indexed batch validation,
//! and intelligent retry splitting for oversized/truncated LLM outputs.

use std::collections::HashMap;
use std::sync::LazyLock;

use rakutrans_core::{RakuTransError, Result};
use regex::Regex;
use serde_json::{Deserializer, Value};

const MIN_SPLIT_RETRY_CHARS: usize = 40;

static CODE_FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)```(?:json)?\s*").expect("valid code fence regex"));
static INLINE_TAG_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?s(\d+)>").expect("valid inline tag token regex"));
static INLINE_TAG_SHIFT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(/?)s(\d+)>").expect("valid inline tag shift regex"));
static INLINE_SPAN_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?s)<s(\d+)>(.*?)</s\1>").expect("valid fancy inline span regex")
});
static SENTENCE_SPLIT_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?<=[.!?。！？；;])\s+|(?<=[。！？；])")
        .expect("valid sentence split regex")
});

fn is_preferred_translation_json(val: &Value) -> bool {
    let Some(map) = val.as_object() else {
        return false;
    };
    if ["translations", "data", "items", "result", "translated"]
        .iter()
        .any(|k| map.contains_key(*k))
    {
        return true;
    }
    !map.is_empty()
        && map
            .keys()
            .all(|k| !k.is_empty() && k.chars().all(|c| c.is_ascii_digit()))
}

fn is_numeric_marker_list(val: &Value) -> bool {
    let Some(arr) = val.as_array() else {
        return false;
    };
    !arr.is_empty() && arr.iter().all(Value::is_number)
}

fn decode_first_json_slice(text: &str) -> Option<String> {
    let mut candidates: Vec<(Value, String)> = Vec::new();
    let bytes = text.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'{' || bytes[idx] == b'[' {
            let tail = &text[idx..];
            let mut stream = Deserializer::from_str(tail).into_iter::<Value>();
            if let Some(Ok(parsed)) = stream.next()
                && (parsed.is_object() || parsed.is_array())
            {
                let consumed = stream.byte_offset();
                let slice_str = tail[..consumed].trim().to_owned();
                if is_preferred_translation_json(&parsed) {
                    return Some(slice_str);
                }
                candidates.push((parsed, slice_str));
                idx += consumed.max(1);
                continue;
            }
        }
        idx += 1;
        while idx < bytes.len() && !text.is_char_boundary(idx) {
            idx += 1;
        }
    }

    if candidates.is_empty() {
        return None;
    }
    if let Some((_, s)) = candidates.iter().find(|(v, _)| v.is_object()) {
        return Some(s.clone());
    }
    if let Some((_, s)) = candidates.iter().find(|(v, _)| !is_numeric_marker_list(v)) {
        return Some(s.clone());
    }
    Some(candidates[0].1.clone())
}

/// Removes trailing commas before `]` or `}` outside JSON string literals.
pub fn strip_trailing_json_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j], ' ' | '\t' | '\r' | '\n') {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], ']' | '}') {
                i += 1;
                continue;
            }
        }

        out.push(ch);
        i += 1;
    }

    out
}

/// Extracts a clean JSON object or array string from raw or markdown-fenced LLM output.
pub fn clean_json_text(text: &str) -> String {
    let stripped = text.trim();
    if stripped.is_empty() {
        return String::new();
    }

    // 1. Fast path: already valid JSON object or array
    if let Ok(parsed) = serde_json::from_str::<Value>(stripped)
        && (parsed.is_object() || parsed.is_array())
    {
        return stripped.to_owned();
    }

    // 2. Scan right after markdown code fences so embedded backticks inside strings don't break parsing
    for m in CODE_FENCE_RE.find_iter(stripped) {
        let after = &stripped[m.end()..];
        if let Some(extracted) = decode_first_json_slice(after) {
            return extracted;
        }
        let repaired_after = strip_trailing_json_commas(after);
        if repaired_after != after
            && let Some(extracted) = decode_first_json_slice(&repaired_after)
        {
            return extracted;
        }
    }

    // 3. Direct scan across full response; compare against trailing-comma-repaired scan
    let extracted = decode_first_json_slice(stripped);
    let repaired = strip_trailing_json_commas(stripped);
    if repaired != stripped
        && let Some(repaired_extracted) = decode_first_json_slice(&repaired)
    {
        match &extracted {
            None => return repaired_extracted,
            Some(orig_slice) => {
                if let (Ok(orig_val), Ok(rep_val)) = (
                    serde_json::from_str::<Value>(orig_slice),
                    serde_json::from_str::<Value>(&repaired_extracted),
                ) && !is_preferred_translation_json(&orig_val)
                    && is_preferred_translation_json(&rep_val)
                {
                    return repaired_extracted;
                }
            }
        }
    }

    extracted.unwrap_or(repaired)
}

fn value_to_scalar_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

fn parse_index_value(val: &Value) -> Option<usize> {
    match val {
        Value::Number(n) => n.as_u64().and_then(|v| usize::try_from(v).ok()),
        Value::String(s) => s.trim().parse::<usize>().ok(),
        _ => None,
    }
}

/// Strictly parses and validates an LLM batch translation payload.
///
/// Accepts:
/// - Indexed records: `{"translations": [{"i": 0, "t": "..."}, ...]}` or `[{"i": 0, "t": "..."}, ...]`
/// - Index-keyed dictionary: `{"0": "...", "1": "..."}`
/// - Ordered primitive string array: `["...", "..."]` or `{"translations": ["...", "..."]}`
///
/// Returns `RakuTransError::Format` on any JSON syntax error, count mismatch, duplicate/missing index,
/// or invalid item type.
pub fn parse_batch_response(raw_response: &str, expected_count: usize) -> Result<Vec<String>> {
    let cleaned = clean_json_text(raw_response);
    let mut parsed: Value = serde_json::from_str(&cleaned)
        .map_err(|e| RakuTransError::Format(format!("Invalid JSON in LLM response: {e}")))?;

    if let Some(map) = parsed.as_object() {
        // Support index-keyed dict {"0": "...", "1": "..."} when keys match 0..expected_count
        if expected_count > 0
            && map.len() == expected_count
            && (0..expected_count).all(|i| map.contains_key(&i.to_string()))
        {
            let mut result = Vec::with_capacity(expected_count);
            for i in 0..expected_count {
                let key = i.to_string();
                let val = map.get(&key).expect("checked key");
                let text = value_to_scalar_string(val).ok_or_else(|| {
                    RakuTransError::Format(format!("Invalid translated value type at index {i}"))
                })?;
                result.push(text);
            }
            return Ok(result);
        }

        let extracted_list = ["translations", "data", "items", "result", "translated"]
            .iter()
            .find_map(|k| map.get(*k).filter(|v| v.is_array()).cloned())
            .or_else(|| {
                map.values()
                    .filter(|v| v.is_array())
                    .max_by_key(|v| v.as_array().map_or(0, Vec::len))
                    .cloned()
            });

        match extracted_list {
            Some(list_val) => parsed = list_val,
            None => {
                return Err(RakuTransError::Format(
                    "Returned JSON is an object without a list property.".to_owned(),
                ));
            }
        }
    }

    let Some(arr) = parsed.as_array() else {
        return Err(RakuTransError::Format(
            "Expected JSON array in batch translation response.".to_owned(),
        ));
    };

    if arr.len() != expected_count {
        return Err(RakuTransError::Format(format!(
            "Expected {expected_count} translated items, got {} (length differs).",
            arr.len()
        )));
    }

    if expected_count == 0 {
        return Ok(Vec::new());
    }

    // Case 1: Indexed objects [{"i": 0, "t": "..."}, ...]
    if arr.iter().all(Value::is_object) {
        let mut mapped: HashMap<usize, String> = HashMap::with_capacity(expected_count);
        for (pos, item) in arr.iter().enumerate() {
            let obj = item.as_object().expect("checked object");
            let raw_idx = ["i", "index", "id"]
                .iter()
                .find_map(|k| obj.get(*k))
                .ok_or_else(|| {
                    RakuTransError::Format(format!(
                        "Missing index key 'i' in item at position {pos}"
                    ))
                })?;
            let idx_val = parse_index_value(raw_idx).ok_or_else(|| {
                RakuTransError::Format(format!("Non-integer index {raw_idx} at position {pos}"))
            })?;
            if idx_val >= expected_count {
                return Err(RakuTransError::Format(format!(
                    "Out-of-range index {idx_val} for batch of {expected_count}"
                )));
            }
            if mapped.contains_key(&idx_val) {
                return Err(RakuTransError::Format(format!(
                    "Duplicate index {idx_val} in LLM batch response"
                )));
            }

            let trans_val = ["t", "text", "translation", "translated"]
                .iter()
                .find_map(|k| obj.get(*k))
                .and_then(value_to_scalar_string)
                .ok_or_else(|| {
                    RakuTransError::Format(format!(
                        "Missing or invalid translated text for index {idx_val}"
                    ))
                })?;

            mapped.insert(idx_val, trans_val);
        }

        if mapped.len() != expected_count {
            let missing: Vec<usize> = (0..expected_count)
                .filter(|i| !mapped.contains_key(i))
                .collect();
            return Err(RakuTransError::Format(format!(
                "Missing translated indices: {missing:?}"
            )));
        }

        return Ok((0..expected_count)
            .map(|i| mapped.remove(&i).expect("all indices present"))
            .collect());
    }

    // Case 2: Ordered array of scalar strings
    let mut out = Vec::with_capacity(expected_count);
    for (pos, item) in arr.iter().enumerate() {
        let text = value_to_scalar_string(item).ok_or_else(|| {
            RakuTransError::Format(format!("Invalid item type at position {pos}"))
        })?;
        out.push(text);
    }
    Ok(out)
}

/// Shifts `<sK>` and `</sK>` indices in `text` by `+offset`.
pub fn shift_inline_tag_indices(text: &str, offset: usize) -> String {
    if offset == 0 {
        return text.to_owned();
    }
    INLINE_TAG_SHIFT_RE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let slash = caps.get(1).map_or("", |m| m.as_str());
            let idx = caps
                .get(2)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .unwrap_or(0);
            format!("<{slash}s{}>", idx + offset)
        })
        .into_owned()
}

/// Split result for an oversized single batch item: `(left, sep, right, right_tag_offset)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleItemSplit {
    pub left: String,
    pub sep: String,
    pub right: String,
    pub right_tag_offset: usize,
}

/// Splits a truncated Markdown or plain-text section near its midpoint at a blank-line
/// or newline boundary outside fenced code blocks.
pub fn split_markdown_for_retry(text: &str, plain_text: bool) -> Option<(String, String, String)> {
    if text.chars().count() < MIN_SPLIT_RETRY_CHARS {
        return None;
    }

    let mid = text.len() / 2;
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    let mut line_breaks: Vec<usize> = Vec::new();
    let mut pos = 0usize;
    let mut fence_char: Option<char> = None;
    let mut fence_len = 0usize;

    for line in text.split_inclusive('\n') {
        let trimmed_start = line.trim_start();
        if !plain_text
            && (trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~"))
            && let Some(ch) = trimmed_start.chars().next()
        {
            let run_len = trimmed_start.chars().take_while(|&c| c == ch).count();
            let rest = &trimmed_start[run_len * ch.len_utf8()..];
            if fence_char.is_none() && run_len >= 3 {
                fence_char = Some(ch);
                fence_len = run_len;
            } else if fence_char == Some(ch) && run_len >= fence_len && rest.trim().is_empty() {
                fence_char = None;
                fence_len = 0;
            }
        }

        let line_end = pos + line.len();
        if fence_char.is_none() {
            if line.trim().is_empty() && pos > 0 && line_end < text.len() {
                candidates.push((pos, line_end));
            }
            if line_end > 0 && line_end < text.len() && line.ends_with('\n') {
                line_breaks.push(line_end);
            }
        }
        pos = line_end;
    }

    if let Some(&(split_start, split_end)) =
        candidates.iter().min_by_key(|&&(s, _)| s.abs_diff(mid))
    {
        return Some((
            text[..split_start].to_owned(),
            text[split_start..split_end].to_owned(),
            text[split_end..].to_owned(),
        ));
    }

    if let Some(&split_pos) = line_breaks.iter().min_by_key(|&&p| p.abs_diff(mid)) {
        return Some((
            text[..split_pos].to_owned(),
            String::new(),
            text[split_pos..].to_owned(),
        ));
    }

    None
}

/// Splits a single oversized batch item that failed with a format/truncation error.
pub fn split_single_batch_item_for_retry(text: &str) -> Option<SingleItemSplit> {
    if text.is_empty() {
        return None;
    }

    // Case 1: Inline-tagged paragraph (<s0>...</s0><s1>...</s1>...)
    if INLINE_TAG_TOKEN_RE.is_match(text) {
        let mut spans: Vec<(usize, String, String)> = Vec::new();
        for cap_res in INLINE_SPAN_RE.captures_iter(text) {
            let caps = cap_res.ok()?;
            let whole = caps.get(0)?.as_str().to_owned();
            let idx: usize = caps.get(1)?.as_str().parse().ok()?;
            let inner = caps.get(2)?.as_str().to_owned();
            spans.push((idx, whole, inner));
        }

        let indices_sequential = spans.len() >= 2
            && spans
                .iter()
                .enumerate()
                .all(|(expected, (actual, _, _))| *actual == expected);
        let full_reconstructed: String = spans.iter().map(|(_, w, _)| w.as_str()).collect();

        if indices_sequential && full_reconstructed == text {
            let mid_group = spans.len() / 2;
            let left: String = spans[..mid_group]
                .iter()
                .enumerate()
                .map(|(i, (_, _, inner))| format!("<s{i}>{inner}</s{i}>"))
                .collect();
            let right: String = spans[mid_group..]
                .iter()
                .enumerate()
                .map(|(i, (_, _, inner))| format!("<s{i}>{inner}</s{i}>"))
                .collect();
            return Some(SingleItemSplit {
                left,
                sep: String::new(),
                right,
                right_tag_offset: mid_group,
            });
        }
        return None;
    }

    // Case 2: Untagged text >= MIN_SPLIT_RETRY_CHARS
    if text.chars().count() < MIN_SPLIT_RETRY_CHARS {
        return None;
    }

    if text.contains('\n')
        && let Some((left, sep, right)) = split_markdown_for_retry(text, true)
        && !left.trim().is_empty()
        && !right.trim().is_empty()
    {
        return Some(SingleItemSplit {
            left,
            sep,
            right,
            right_tag_offset: 0,
        });
    }

    let mid = text.len() / 2;
    let low_bound = text.len() / 5;
    let high_bound = text.len() - low_bound;

    // Sentence boundary near midpoint
    let mut best_sent: Option<(usize, usize)> = None;
    for m in SENTENCE_SPLIT_RE.find_iter(text).flatten() {
        let pos = m.end();
        if pos >= low_bound && pos <= high_bound {
            let better = match best_sent {
                None => true,
                Some((_, prev_end)) => pos.abs_diff(mid) < prev_end.abs_diff(mid),
            };
            if better {
                best_sent = Some((m.start(), m.end()));
            }
        }
    }
    if let Some((start, end)) = best_sent {
        let left = &text[..start];
        let sep = &text[start..end];
        let right = &text[end..];
        if !left.trim().is_empty() && !right.trim().is_empty() {
            return Some(SingleItemSplit {
                left: left.to_owned(),
                sep: sep.to_owned(),
                right: right.to_owned(),
                right_tag_offset: 0,
            });
        }
    }

    // Whitespace boundary near midpoint
    let mut ws_candidates = Vec::new();
    for (idx, ch) in text.char_indices() {
        if ch == ' ' && idx >= low_bound && idx <= high_bound && idx > 0 && idx + 1 < text.len() {
            ws_candidates.push(idx);
        }
    }
    if let Some(&split_idx) = ws_candidates.iter().min_by_key(|&&p| p.abs_diff(mid)) {
        let left = &text[..split_idx];
        let right = &text[split_idx + 1..];
        if !left.trim().is_empty() && !right.trim().is_empty() {
            return Some(SingleItemSplit {
                left: left.to_owned(),
                sep: " ".to_owned(),
                right: right.to_owned(),
                right_tag_offset: 0,
            });
        }
    }

    // Unspaced CJK / continuous text fallback at char midpoint
    let char_mid = text.chars().count() / 2;
    if let Some((byte_mid, _)) = text.char_indices().nth(char_mid) {
        let left = &text[..byte_mid];
        let right = &text[byte_mid..];
        if !left.trim().is_empty() && !right.trim().is_empty() {
            return Some(SingleItemSplit {
                left: left.to_owned(),
                sep: String::new(),
                right: right.to_owned(),
                right_tag_offset: 0,
            });
        }
    }

    None
}
