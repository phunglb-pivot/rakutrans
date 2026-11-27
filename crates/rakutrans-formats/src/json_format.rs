//! JSON localization and configuration translator preserving exact key order,
//! non-string types, and arbitrary nesting depth (>1200 levels) with zero recursion
//! during parsing, traversal, replacement, serialization, and drop.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use rakutrans_core::{
    RakuTransError, Result, get_smart_output_path, read_text_file_auto_encoding, safe_save_file,
    should_translate_text,
};
use rakutrans_llm::BoxFuture;

use crate::translator::{
    DocumentTranslator, InspectInfo, TranslateRequest, TranslationContext,
    apply_trimmed_translation,
};

#[derive(Debug)]
enum JsonNode {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<usize>),
    Object(Vec<(String, usize)>),
}

/// Flat heap-allocated JSON arena immune to stack overflow on both parse and drop.
#[derive(Debug)]
struct JsonArena {
    nodes: Vec<JsonNode>,
    root: usize,
}

impl JsonArena {
    fn parse(input: &str) -> std::result::Result<Self, String> {
        enum Container {
            Array(Vec<usize>),
            Object {
                entries: Vec<(String, usize)>,
                pending_key: Option<String>,
            },
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Expect {
            Value,
            AfterValue,
            ObjectKeyOrEnd,
            ObjectColon,
            ArrayValueOrEnd,
        }

        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut pos = 0usize;

        let skip_ws = |p: &mut usize| {
            while *p < len && matches!(bytes[*p], b' ' | b'\t' | b'\r' | b'\n') {
                *p += 1;
            }
        };

        let parse_string = |p: &mut usize| -> std::result::Result<String, String> {
            let start = *p;
            if start >= len || bytes[start] != b'"' {
                return Err(format!("Expected '\"' at byte {start}"));
            }
            *p += 1;
            while *p < len {
                match bytes[*p] {
                    b'\\' => {
                        *p += 2;
                        if *p > len {
                            return Err("Unterminated escape sequence in JSON string".to_owned());
                        }
                    }
                    b'"' => {
                        *p += 1;
                        let slice = &input[start..*p];
                        return serde_json::from_str::<String>(slice)
                            .map_err(|e| format!("Invalid JSON string at byte {start}: {e}"));
                    }
                    _ => *p += 1,
                }
            }
            Err(format!("Unterminated JSON string starting at byte {start}"))
        };

        let mut nodes: Vec<JsonNode> = Vec::new();
        let mut stack: Vec<Container> = Vec::new();
        let mut expect = Expect::Value;
        let mut root_idx: Option<usize> = None;

        let attach_value = |val_idx: usize,
                            stack: &mut [Container],
                            root_idx: &mut Option<usize>|
         -> std::result::Result<(), String> {
            if let Some(top) = stack.last_mut() {
                match top {
                    Container::Array(items) => items.push(val_idx),
                    Container::Object {
                        entries,
                        pending_key,
                    } => {
                        let key = pending_key.take().ok_or_else(|| {
                            "Internal parser error: missing object key".to_owned()
                        })?;
                        entries.push((key, val_idx));
                    }
                }
            } else if root_idx.is_none() {
                *root_idx = Some(val_idx);
            } else {
                return Err("Unexpected trailing JSON value".to_owned());
            }
            Ok(())
        };

        loop {
            skip_ws(&mut pos);
            match expect {
                Expect::Value | Expect::ArrayValueOrEnd => {
                    if pos >= len {
                        return Err("Unexpected end of JSON input".to_owned());
                    }
                    if expect == Expect::ArrayValueOrEnd && bytes[pos] == b']' {
                        pos += 1;
                        let Some(Container::Array(items)) = stack.pop() else {
                            return Err("Mismatched ']'".to_owned());
                        };
                        let idx = nodes.len();
                        nodes.push(JsonNode::Array(items));
                        attach_value(idx, &mut stack, &mut root_idx)?;
                        expect = Expect::AfterValue;
                        continue;
                    }
                    match bytes[pos] {
                        b'{' => {
                            pos += 1;
                            stack.push(Container::Object {
                                entries: Vec::new(),
                                pending_key: None,
                            });
                            expect = Expect::ObjectKeyOrEnd;
                        }
                        b'[' => {
                            pos += 1;
                            stack.push(Container::Array(Vec::new()));
                            expect = Expect::ArrayValueOrEnd;
                        }
                        b'"' => {
                            let s = parse_string(&mut pos)?;
                            let idx = nodes.len();
                            nodes.push(JsonNode::String(s));
                            attach_value(idx, &mut stack, &mut root_idx)?;
                            expect = Expect::AfterValue;
                        }
                        b't' if input[pos..].starts_with("true") => {
                            pos += 4;
                            let idx = nodes.len();
                            nodes.push(JsonNode::Bool(true));
                            attach_value(idx, &mut stack, &mut root_idx)?;
                            expect = Expect::AfterValue;
                        }
                        b'f' if input[pos..].starts_with("false") => {
                            pos += 5;
                            let idx = nodes.len();
                            nodes.push(JsonNode::Bool(false));
                            attach_value(idx, &mut stack, &mut root_idx)?;
                            expect = Expect::AfterValue;
                        }
                        b'n' if input[pos..].starts_with("null") => {
                            pos += 4;
                            let idx = nodes.len();
                            nodes.push(JsonNode::Null);
                            attach_value(idx, &mut stack, &mut root_idx)?;
                            expect = Expect::AfterValue;
                        }
                        b'-' | b'0'..=b'9' => {
                            let start = pos;
                            while pos < len
                                && !matches!(
                                    bytes[pos],
                                    b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}'
                                )
                            {
                                pos += 1;
                            }
                            let raw_num = &input[start..pos];
                            serde_json::from_str::<serde_json::Number>(raw_num)
                                .map_err(|e| format!("Invalid JSON number '{raw_num}': {e}"))?;
                            let idx = nodes.len();
                            nodes.push(JsonNode::Number(raw_num.to_owned()));
                            attach_value(idx, &mut stack, &mut root_idx)?;
                            expect = Expect::AfterValue;
                        }
                        ch => {
                            return Err(format!(
                                "Unexpected character '{}' at byte {pos}",
                                ch as char
                            ));
                        }
                    }
                }
                Expect::ObjectKeyOrEnd => {
                    if pos >= len {
                        return Err("Unexpected end of JSON object".to_owned());
                    }
                    if bytes[pos] == b'}' {
                        pos += 1;
                        let Some(Container::Object {
                            entries,
                            pending_key: None,
                        }) = stack.pop()
                        else {
                            return Err("Mismatched '}'".to_owned());
                        };
                        let idx = nodes.len();
                        nodes.push(JsonNode::Object(entries));
                        attach_value(idx, &mut stack, &mut root_idx)?;
                        expect = Expect::AfterValue;
                    } else if bytes[pos] == b'"' {
                        let key = parse_string(&mut pos)?;
                        if let Some(Container::Object { pending_key, .. }) = stack.last_mut() {
                            *pending_key = Some(key);
                        }
                        expect = Expect::ObjectColon;
                    } else {
                        return Err(format!("Expected object key or '}}' at byte {pos}"));
                    }
                }
                Expect::ObjectColon => {
                    if pos >= len || bytes[pos] != b':' {
                        return Err(format!("Expected ':' at byte {pos}"));
                    }
                    pos += 1;
                    expect = Expect::Value;
                }
                Expect::AfterValue => {
                    if stack.is_empty() {
                        if pos < len {
                            return Err(format!("Trailing characters at byte {pos}"));
                        }
                        break;
                    }
                    if pos >= len {
                        return Err("Unexpected end of JSON container".to_owned());
                    }
                    match stack.last() {
                        Some(Container::Array(_)) => match bytes[pos] {
                            b',' => {
                                pos += 1;
                                expect = Expect::Value;
                            }
                            b']' => {
                                pos += 1;
                                let Some(Container::Array(items)) = stack.pop() else {
                                    unreachable!();
                                };
                                let idx = nodes.len();
                                nodes.push(JsonNode::Array(items));
                                attach_value(idx, &mut stack, &mut root_idx)?;
                                expect = Expect::AfterValue;
                            }
                            _ => return Err(format!("Expected ',' or ']' at byte {pos}")),
                        },
                        Some(Container::Object { .. }) => match bytes[pos] {
                            b',' => {
                                pos += 1;
                                skip_ws(&mut pos);
                                if pos >= len || bytes[pos] != b'"' {
                                    return Err(format!(
                                        "Expected object key after ',' at byte {pos}"
                                    ));
                                }
                                let key = parse_string(&mut pos)?;
                                if let Some(Container::Object { pending_key, .. }) =
                                    stack.last_mut()
                                {
                                    *pending_key = Some(key);
                                }
                                expect = Expect::ObjectColon;
                            }
                            b'}' => {
                                pos += 1;
                                let Some(Container::Object {
                                    entries,
                                    pending_key: None,
                                }) = stack.pop()
                                else {
                                    return Err("Mismatched '}'".to_owned());
                                };
                                let idx = nodes.len();
                                nodes.push(JsonNode::Object(entries));
                                attach_value(idx, &mut stack, &mut root_idx)?;
                                expect = Expect::AfterValue;
                            }
                            _ => return Err(format!("Expected ',' or '}}' at byte {pos}")),
                        },
                        None => unreachable!(),
                    }
                }
            }
        }

        let root = root_idx.ok_or_else(|| "Empty JSON document".to_owned())?;
        Ok(Self { nodes, root })
    }

    fn collect_stats(&self) -> (usize, Vec<String>) {
        let mut key_count = 0usize;
        let mut strings = Vec::new();
        let mut stack = vec![self.root];

        while let Some(idx) = stack.pop() {
            match &self.nodes[idx] {
                JsonNode::Object(entries) => {
                    key_count += entries.len();
                    for (_, child) in entries.iter().rev() {
                        stack.push(*child);
                    }
                }
                JsonNode::Array(items) => {
                    for child in items.iter().rev() {
                        stack.push(*child);
                    }
                }
                JsonNode::String(s) if should_translate_text(s, true) => {
                    strings.push(s.clone());
                }
                _ => {}
            }
        }

        (key_count, strings)
    }

    fn replace_strings(&mut self, translation_map: &HashMap<String, String>) {
        for node in &mut self.nodes {
            if let JsonNode::String(s) = node {
                *s = apply_trimmed_translation(s, translation_map);
            }
        }
    }

    /// Iterative pretty JSON writer (2-space indent, UTF-8) matching `json.dump(..., indent=2, ensure_ascii=False)`.
    fn write_pretty(&self, target_path: &Path) -> io::Result<()> {
        enum Op {
            Node(usize, usize),
            Lit(String),
        }

        let file = File::create(target_path)?;
        let mut out = BufWriter::new(file);
        let mut stack = vec![Op::Node(self.root, 0)];

        while let Some(op) = stack.pop() {
            match op {
                Op::Lit(s) => out.write_all(s.as_bytes())?,
                Op::Node(idx, depth) => match &self.nodes[idx] {
                    JsonNode::Object(entries) => {
                        if entries.is_empty() {
                            out.write_all(b"{}")?;
                        } else {
                            out.write_all(b"{\n")?;
                            let pad = " ".repeat((depth + 1) * 2);
                            let close_pad = " ".repeat(depth * 2);
                            stack.push(Op::Lit(format!("\n{close_pad}}}")));
                            let last = entries.len() - 1;
                            for (i, (k, child)) in entries.iter().enumerate().rev() {
                                if i < last {
                                    stack.push(Op::Lit(",\n".to_owned()));
                                }
                                stack.push(Op::Node(*child, depth + 1));
                                let key_json = serde_json::to_string(k)
                                    .map_err(|e| io::Error::other(e.to_string()))?;
                                stack.push(Op::Lit(format!("{pad}{key_json}: ")));
                            }
                        }
                    }
                    JsonNode::Array(items) => {
                        if items.is_empty() {
                            out.write_all(b"[]")?;
                        } else {
                            out.write_all(b"[\n")?;
                            let pad = " ".repeat((depth + 1) * 2);
                            let close_pad = " ".repeat(depth * 2);
                            stack.push(Op::Lit(format!("\n{close_pad}]")));
                            let last = items.len() - 1;
                            for (i, child) in items.iter().enumerate().rev() {
                                if i < last {
                                    stack.push(Op::Lit(",\n".to_owned()));
                                }
                                stack.push(Op::Node(*child, depth + 1));
                                stack.push(Op::Lit(pad.clone()));
                            }
                        }
                    }
                    JsonNode::String(s) => {
                        let encoded = serde_json::to_string(s)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        out.write_all(encoded.as_bytes())?;
                    }
                    JsonNode::Number(n) => out.write_all(n.as_bytes())?,
                    JsonNode::Bool(true) => out.write_all(b"true")?,
                    JsonNode::Bool(false) => out.write_all(b"false")?,
                    JsonNode::Null => out.write_all(b"null")?,
                },
            }
        }

        out.flush()
    }
}

/// Translates `.json` files while strictly preserving keys, key order, and primitive types.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonTranslator;

impl JsonTranslator {
    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("json", "File not found");
        }
        let (content, _) = match read_text_file_auto_encoding(file_path) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("json", e.to_string()),
        };

        let arena = match JsonArena::parse(&content) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("json", e),
        };

        let (key_count, strings) = arena.collect_stats();
        let mut total_chars = 0usize;
        let mut unique_texts: HashSet<String> = HashSet::new();

        for s in &strings {
            let trimmed = s.trim();
            total_chars += trimmed.chars().count();
            unique_texts.insert(trimmed.to_owned());
        }

        let unique_char_count: usize = unique_texts.iter().map(|t| t.chars().count()).sum();
        let mut info = InspectInfo::new("json");
        info.total_keys = Some(key_count);
        info.translatable_strings = Some(strings.len());
        info.unique_texts = Some(unique_texts.len());
        info.char_count = Some(total_chars);
        info.unique_char_count = Some(unique_char_count);
        info
    }
}

impl DocumentTranslator for JsonTranslator {
    fn inspect_file(&self, file_path: &Path) -> InspectInfo {
        Self::inspect(file_path)
    }

    fn process_file<'a>(
        &'a self,
        ctx: &'a TranslationContext,
        req: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<PathBuf>> {
        Box::pin(async move {
            if !req.file_path.exists() {
                return Err(RakuTransError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("File not found: {}", req.file_path.display()),
                )));
            }

            let (target_lang, source_lang, options) =
                ctx.resolve_params(req, self.supports_bilingual());

            TranslationContext::report_progress(
                req.progress.as_ref(),
                5,
                &ctx.t("progress_reading_json"),
            );

            let (content, _) = read_text_file_auto_encoding(&req.file_path)?;
            let mut arena = JsonArena::parse(&content)
                .map_err(|e| RakuTransError::InvalidInput(format!("Invalid JSON: {e}")))?;

            let (_, strings) = arena.collect_stats();
            let mut seen = HashSet::new();
            let mut unique_list = Vec::new();
            for s in strings {
                let trimmed = s.trim().to_owned();
                if seen.insert(trimmed.clone()) {
                    unique_list.push(trimmed);
                }
            }

            if unique_list.is_empty() {
                let out_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    Some(".json"),
                    false,
                    req.custom_output_path.as_deref(),
                );
                let saved = safe_save_file(|p| arena.write_pretty(p), &out_path)?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_file"),
                );
                return Ok(saved);
            }

            let count_s = unique_list.len().to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                10,
                &ctx.t_fmt("progress_found_phrases", &[("count", &count_s)]),
            );

            let translation_map = ctx
                .translate_unique_texts(
                    &unique_list,
                    &target_lang,
                    &source_lang,
                    &options,
                    req.progress.as_ref(),
                    10,
                    75,
                    0,
                    &req.cancel,
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                90,
                &ctx.t("progress_rebuilding_json"),
            );

            arena.replace_strings(&translation_map);

            let out_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                Some(".json"),
                false,
                req.custom_output_path.as_deref(),
            );
            let saved = safe_save_file(|p| arena.write_pretty(p), &out_path)?;

            let filename = saved
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                100,
                &ctx.t_fmt("progress_saved_file", &[("filename", filename)]),
            );

            Ok(saved)
        })
    }
}
