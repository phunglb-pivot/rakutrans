//! Structure-aware Markdown (`.md`) translator.
//!
//! Tokenizes fenced code blocks, pipe-delimited tables, and prose while preserving exact
//! separators, isolates large code fences with collision-free placeholders, coalesces surrounding
//! prose into minimal API calls, and falls back to per-subchunk translation if the model corrupts
//! a placeholder (without poisoning the cache).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rakutrans_cache::CacheMode;
use rakutrans_core::{
    RakuTransError, Result, count_words_multilingual, get_smart_output_path,
    read_text_file_auto_encoding, safe_save_file,
};
use rakutrans_llm::BoxFuture;
use regex::Regex;

use crate::translator::{
    DocumentTranslator, InspectInfo, SectionTranslationParams, TranslateRequest,
    TranslationContext, split_long_line_chars,
};

const STANDALONE_CODE_FENCE_MIN_CHARS: usize = 150;
const CODE_PLACEHOLDER_BASE: &str = "RAKUTRANS_CODE_";

// CommonMark: backtick fence info strings cannot contain backticks, so inline ```code``` spans
// at the start of a line never hijack block tokenization.
static FENCE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:(`{3,})([^`]*)|(~{3,})(.*))$").expect("valid fence regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdBlockKind {
    CodeFence,
    Table,
    Prose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdBlock {
    pub kind: MdBlockKind,
    pub text: String,
    pub sep_after: String,
}

#[derive(Debug, Clone)]
enum PlanSegment {
    Literal {
        text: String,
        sep: String,
    },
    Masked {
        masked_text: String,
        /// Ordered `(placeholder_token, verbatim_code_gap)` pairs.
        placeholders: Vec<(String, String)>,
        sep: String,
        sub_specs: Vec<(String, String)>,
    },
}

/// Returns `Some((fence_char, fence_len))` if `line` opens a CommonMark fenced code block.
pub fn match_code_fence_open(line: &str) -> Option<(char, usize)> {
    let caps = FENCE_OPEN_RE.captures(line)?;
    let seq = caps.get(1).or_else(|| caps.get(3))?.as_str();
    let ch = seq.chars().next()?;
    Some((ch, seq.len()))
}

/// Checks whether `line` closes an open code fence delimited by `fence_char` of at least `fence_len`.
pub fn is_code_fence_close(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= fence_len && trimmed.chars().all(|c| c == fence_char)
}

/// Returns `true` when `line` looks like a pipe-delimited Markdown table row.
pub fn is_md_table_line(line: &str) -> bool {
    let stripped = line.trim();
    stripped.len() >= 2 && stripped.starts_with('|') && stripped.ends_with('|')
}

fn consume_trailing_blanks(lines: &[&str], mut idx: usize) -> (usize, String) {
    let n = lines.len();
    if idx >= n {
        return (idx, String::new());
    }
    let mut blank_run = 0usize;
    while idx < n && lines[idx].trim().is_empty() {
        blank_run += 1;
        idx += 1;
    }
    (idx, "\n".repeat(1 + blank_run))
}

/// Tokenizes Markdown into ordered [`MdBlock`] units preserving exact inter-block separators.
pub fn tokenize_markdown_blocks(text: &str) -> Vec<MdBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks: Vec<MdBlock> = Vec::new();
    let n = lines.len();
    let mut i = 0usize;

    while i < n {
        if lines[i].trim().is_empty() {
            let mut blank_count = 0usize;
            while i < n && lines[i].trim().is_empty() {
                blank_count += 1;
                i += 1;
            }
            if let Some(prev) = blocks.last_mut() {
                prev.sep_after.push_str(&"\n".repeat(blank_count));
            } else {
                blocks.push(MdBlock {
                    kind: MdBlockKind::Prose,
                    text: String::new(),
                    sep_after: "\n".repeat(blank_count),
                });
            }
            continue;
        }

        if let Some((fence_char, fence_len)) = match_code_fence_open(lines[i]) {
            let mut buf = vec![lines[i]];
            i += 1;
            while i < n {
                buf.push(lines[i]);
                if is_code_fence_close(lines[i], fence_char, fence_len) {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let (next_i, sep) = consume_trailing_blanks(&lines, i);
            i = next_i;
            blocks.push(MdBlock {
                kind: MdBlockKind::CodeFence,
                text: buf.join("\n"),
                sep_after: sep,
            });
            continue;
        }

        if is_md_table_line(lines[i]) {
            let mut buf = vec![lines[i]];
            i += 1;
            while i < n && is_md_table_line(lines[i]) {
                buf.push(lines[i]);
                i += 1;
            }
            let (next_i, sep) = consume_trailing_blanks(&lines, i);
            i = next_i;
            blocks.push(MdBlock {
                kind: MdBlockKind::Table,
                text: buf.join("\n"),
                sep_after: sep,
            });
            continue;
        }

        let mut buf = vec![lines[i]];
        i += 1;
        while i < n {
            if lines[i].trim().is_empty()
                || match_code_fence_open(lines[i]).is_some()
                || is_md_table_line(lines[i])
            {
                break;
            }
            buf.push(lines[i]);
            i += 1;
        }
        let (next_i, sep) = consume_trailing_blanks(&lines, i);
        i = next_i;
        blocks.push(MdBlock {
            kind: MdBlockKind::Prose,
            text: buf.join("\n"),
            sep_after: sep,
        });
    }

    blocks
}

fn has_translatable_markdown(chunk_text: &str) -> bool {
    if chunk_text.trim().is_empty() {
        return false;
    }
    tokenize_markdown_blocks(chunk_text)
        .into_iter()
        .any(|b| b.kind != MdBlockKind::CodeFence && !b.text.trim().is_empty())
}

fn choose_placeholder_prefix(content: &str) -> String {
    let mut prefix = CODE_PLACEHOLDER_BASE.to_owned();
    while content.contains(&format!("<<<{prefix}")) {
        prefix.insert(0, 'X');
    }
    prefix
}

fn normalize_and_validate_placeholders(translated: &str, tokens: &[String]) -> Option<String> {
    let mut out = translated.to_owned();
    for token in tokens {
        let backticked = format!("`{token}`");
        if out.contains(&backticked) {
            out = out.replace(&backticked, token);
        }
        if out.matches(token.as_str()).count() != 1 {
            return None;
        }
    }
    Some(out)
}

fn restore_masked_placeholders(
    translated: &str,
    placeholders: &[(String, String)],
) -> Option<String> {
    if placeholders.is_empty() {
        return Some(translated.to_owned());
    }
    let tokens: Vec<String> = placeholders.iter().map(|(tok, _)| tok.clone()).collect();
    let mut normalized = normalize_and_validate_placeholders(translated, &tokens)?;
    for (token, orig_gap) in placeholders {
        normalized = normalized.replacen(token.as_str(), orig_gap.as_str(), 1);
    }
    Some(normalized)
}

struct ActiveMasked {
    parts: Vec<String>,
    cur_len: usize,
    pending_sep: String,
    pending_gap: Vec<(String, String)>,
    placeholders: Vec<(String, String)>,
    sub_specs: Vec<(String, String)>,
}

fn build_masked_chunk_plan(
    chunk_specs: Vec<(String, String)>,
    max_chars: usize,
    placeholder_prefix: &str,
) -> Vec<PlanSegment> {
    let mut plan: Vec<PlanSegment> = Vec::new();
    let mut active: Option<ActiveMasked> = None;

    let flush_active = |plan: &mut Vec<PlanSegment>, active: &mut Option<ActiveMasked>| {
        let Some(act) = active.take() else {
            return;
        };
        plan.push(PlanSegment::Masked {
            masked_text: act.parts.concat(),
            placeholders: act.placeholders,
            sep: act.pending_sep,
            sub_specs: act.sub_specs,
        });
        for (gap_text, gap_sep) in act.pending_gap {
            plan.push(PlanSegment::Literal {
                text: gap_text,
                sep: gap_sep,
            });
        }
    };

    let start_active = |chunk_text: String, sep_after: String| ActiveMasked {
        cur_len: chunk_text.chars().count(),
        parts: vec![chunk_text.clone()],
        pending_sep: sep_after.clone(),
        pending_gap: Vec::new(),
        placeholders: Vec::new(),
        sub_specs: vec![(chunk_text, sep_after)],
    };

    for (chunk_text, sep_after) in chunk_specs {
        if !has_translatable_markdown(&chunk_text) {
            if let Some(act) = active.as_mut() {
                act.pending_gap.push((chunk_text, sep_after));
            } else {
                plan.push(PlanSegment::Literal {
                    text: chunk_text,
                    sep: sep_after,
                });
            }
            continue;
        }

        let Some(act) = active.as_mut() else {
            active = Some(start_active(chunk_text, sep_after));
            continue;
        };

        let gap_has_text = act.pending_gap.iter().any(|(t, _)| !t.is_empty());
        if !gap_has_text {
            let mut extra_sep = act.pending_sep.clone();
            for (g_text, g_sep) in &act.pending_gap {
                extra_sep.push_str(g_text);
                extra_sep.push_str(g_sep);
            }
            let candidate_len =
                act.cur_len + extra_sep.chars().count() + chunk_text.chars().count();
            if candidate_len <= max_chars {
                act.parts.push(extra_sep);
                act.parts.push(chunk_text.clone());
                act.cur_len = candidate_len;
                act.pending_sep = sep_after.clone();
                let drained = std::mem::take(&mut act.pending_gap);
                act.sub_specs.extend(drained);
                act.sub_specs.push((chunk_text, sep_after));
            } else {
                flush_active(&mut plan, &mut active);
                active = Some(start_active(chunk_text, sep_after));
            }
            continue;
        }

        let sep_before = act.pending_sep.clone();
        let sep_after_tok = act
            .pending_gap
            .last()
            .map(|(_, s)| s.clone())
            .unwrap_or_default();
        let token = format!("<<<{placeholder_prefix}{}>>>", act.placeholders.len());
        let candidate_len = act.cur_len
            + sep_before.chars().count()
            + token.chars().count()
            + sep_after_tok.chars().count()
            + chunk_text.chars().count();
        let can_mask_safely = candidate_len <= max_chars
            && sep_before.ends_with('\n')
            && sep_after_tok.starts_with('\n');

        if can_mask_safely {
            let gap_len = act.pending_gap.len();
            let mut gap_body = String::new();
            for (idx, (g_text, g_sep)) in act.pending_gap.iter().enumerate() {
                gap_body.push_str(g_text);
                if idx + 1 < gap_len {
                    gap_body.push_str(g_sep);
                }
            }
            act.placeholders.push((token.clone(), gap_body));
            act.parts.push(sep_before);
            act.parts.push(token);
            act.parts.push(sep_after_tok);
            act.parts.push(chunk_text.clone());
            act.cur_len = candidate_len;
            act.pending_sep = sep_after.clone();
            let drained = std::mem::take(&mut act.pending_gap);
            act.sub_specs.extend(drained);
            act.sub_specs.push((chunk_text, sep_after));
        } else {
            flush_active(&mut plan, &mut active);
            active = Some(start_active(chunk_text, sep_after));
        }
    }

    flush_active(&mut plan, &mut active);
    plan
}

/// Translates `.md` Markdown files preserving structure, tables, and code fences.
#[derive(Debug, Default, Clone, Copy)]
pub struct MarkdownTranslator;

impl MarkdownTranslator {
    /// Splits Markdown into `(chunk_text, sep_after_chunk)` specs respecting fenced code blocks
    /// and table row boundaries, isolating large fenced code blocks so they bypass LLM calls.
    pub fn split_into_chunk_specs(text: &str, max_chars: usize) -> Vec<(String, String)> {
        if text.is_empty() {
            return vec![(String::new(), String::new())];
        }
        let limit = max_chars.max(1);
        let trailing_nl = if text.ends_with('\n') { "\n" } else { "" };
        let standalone_fence_min = STANDALONE_CODE_FENCE_MIN_CHARS.min((limit / 4).max(60));
        let blocks = tokenize_markdown_blocks(text);
        let has_standalone_fence = blocks.iter().any(|b| {
            b.kind == MdBlockKind::CodeFence && b.text.chars().count() >= standalone_fence_min
        });

        if text.chars().count() <= limit && !has_standalone_fence {
            return vec![(text.to_owned(), String::new())];
        }

        let mut atomic_units: Vec<MdBlock> = Vec::new();
        for block in blocks {
            if block.text.chars().count() <= limit || block.kind == MdBlockKind::CodeFence {
                atomic_units.push(block);
                continue;
            }

            let b_lines: Vec<&str> = block.text.lines().collect();
            let mut cur_lines: Vec<&str> = Vec::new();
            let mut cur_len = 0usize;

            for (l_idx, ln) in b_lines.iter().enumerate() {
                let is_last = l_idx + 1 == b_lines.len();
                let line_sep = if is_last {
                    block.sep_after.as_str()
                } else {
                    "\n"
                };
                let ln_chars = ln.chars().count();

                if ln_chars > limit && block.kind == MdBlockKind::Prose {
                    if !cur_lines.is_empty() {
                        atomic_units.push(MdBlock {
                            kind: block.kind,
                            text: cur_lines.join("\n"),
                            sep_after: "\n".to_owned(),
                        });
                        cur_lines.clear();
                        cur_len = 0;
                    }
                    let sub_parts = split_long_line_chars(ln, limit);
                    let last_sub = sub_parts.len().saturating_sub(1);
                    for (s_idx, sub) in sub_parts.into_iter().enumerate() {
                        atomic_units.push(MdBlock {
                            kind: block.kind,
                            text: sub,
                            sep_after: if s_idx < last_sub {
                                String::new()
                            } else {
                                line_sep.to_owned()
                            },
                        });
                    }
                    continue;
                }

                let added_len = ln_chars + usize::from(!cur_lines.is_empty());
                if !cur_lines.is_empty() && cur_len + added_len > limit {
                    atomic_units.push(MdBlock {
                        kind: block.kind,
                        text: cur_lines.join("\n"),
                        sep_after: "\n".to_owned(),
                    });
                    cur_lines = vec![*ln];
                    cur_len = ln_chars;
                } else {
                    cur_lines.push(*ln);
                    cur_len += added_len;
                }
            }

            if !cur_lines.is_empty() {
                atomic_units.push(MdBlock {
                    kind: block.kind,
                    text: cur_lines.join("\n"),
                    sep_after: block.sep_after,
                });
            }
        }

        let mut chunks: Vec<(String, String)> = Vec::new();
        let mut buf_text = String::new();
        let mut pending_sep = String::new();
        let mut buf_is_isolated = false;

        for unit in atomic_units {
            let is_isolated_fence = unit.kind == MdBlockKind::CodeFence
                && unit.text.chars().count() >= standalone_fence_min;

            if buf_text.is_empty() && pending_sep.is_empty() {
                buf_text = unit.text;
                pending_sep = unit.sep_after;
                buf_is_isolated = is_isolated_fence;
                continue;
            }

            if buf_text.is_empty() && !pending_sep.is_empty() {
                chunks.push((String::new(), pending_sep));
                buf_text = unit.text;
                pending_sep = unit.sep_after;
                buf_is_isolated = is_isolated_fence;
                continue;
            }

            let candidate_len =
                buf_text.chars().count() + pending_sep.chars().count() + unit.text.chars().count();
            if buf_is_isolated || is_isolated_fence || candidate_len > limit {
                chunks.push((buf_text, pending_sep));
                buf_text = unit.text;
                pending_sep = unit.sep_after;
                buf_is_isolated = is_isolated_fence;
            } else {
                buf_text.push_str(&pending_sep);
                buf_text.push_str(&unit.text);
                pending_sep = unit.sep_after;
            }
        }

        if !buf_text.is_empty() || !pending_sep.is_empty() {
            let final_sep = if pending_sep.is_empty() {
                trailing_nl.to_owned()
            } else {
                pending_sep
            };
            chunks.push((buf_text, final_sep));
        }

        chunks
    }

    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("markdown", "File not found");
        }
        let (content, _) = match read_text_file_auto_encoding(file_path) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("markdown", e.to_string()),
        };

        let line_count = content.lines().count();
        let word_count = count_words_multilingual(&content);
        let blocks = tokenize_markdown_blocks(&content);
        let section_count = blocks.iter().filter(|b| !b.text.trim().is_empty()).count();
        let translatable_chars: usize = blocks
            .iter()
            .filter(|b| {
                !b.text.trim().is_empty()
                    && !(b.kind == MdBlockKind::CodeFence
                        && b.text.chars().count() >= STANDALONE_CODE_FENCE_MIN_CHARS)
            })
            .map(|b| b.text.chars().count() + b.sep_after.chars().count())
            .sum();

        let mut info = InspectInfo::new("markdown");
        info.char_count = Some(content.chars().count());
        info.translatable_char_count = Some(translatable_chars);
        info.word_count = Some(word_count);
        info.line_count = Some(line_count);
        info.section_count = Some(section_count);
        info
    }
}

impl DocumentTranslator for MarkdownTranslator {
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
            let (content, _) = read_text_file_auto_encoding(&req.file_path)?;

            if content.trim().is_empty() {
                let target_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    None,
                    false,
                    req.custom_output_path.as_deref(),
                );
                let output_path = safe_save_file(|p| std::fs::write(p, &content), &target_path)?;
                let filename = output_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t_fmt("progress_saved_file", &[("filename", filename)]),
                );
                return Ok(output_path);
            }

            let section_max_chars = (ctx.config.section_max_chars as usize).max(1);
            let chunk_specs = Self::split_into_chunk_specs(&content, section_max_chars);
            let placeholder_prefix = choose_placeholder_prefix(&content);
            let plan = build_masked_chunk_plan(chunk_specs, section_max_chars, &placeholder_prefix);
            let total_chunks = plan.len();

            let mut section_inputs: Vec<String> = Vec::new();
            let mut expected_tokens_by_text: HashMap<String, Vec<String>> = HashMap::new();
            for seg in &plan {
                if let PlanSegment::Masked {
                    masked_text,
                    placeholders,
                    ..
                } = seg
                {
                    section_inputs.push(masked_text.clone());
                    if !placeholders.is_empty()
                        && !expected_tokens_by_text.contains_key(masked_text)
                    {
                        let tokens = placeholders.iter().map(|(t, _)| t.clone()).collect();
                        expected_tokens_by_text.insert(masked_text.clone(), tokens);
                    }
                }
            }

            let validate_masked_cache = |src_chunk: &str, translated_chunk: &str| -> bool {
                let Some(tokens) = expected_tokens_by_text.get(src_chunk) else {
                    return true;
                };
                normalize_and_validate_placeholders(translated_chunk, tokens).is_some()
            };

            let on_cache_checked = |cache_hits: usize, _total_unique: usize| {
                let total_s = total_chunks.to_string();
                let cached_s = cache_hits.to_string();
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    5,
                    &ctx.t_fmt(
                        "progress_prepared_md",
                        &[("total", &total_s), ("cached", &cached_s)],
                    ),
                );
            };

            let section_map = ctx
                .translate_unique_sections(
                    &section_inputs,
                    SectionTranslationParams {
                        target_lang: &target_lang,
                        source_lang: &source_lang,
                        options: &options,
                        mode: CacheMode::Markdown,
                        plain_text: false,
                        progress: req.progress.as_ref(),
                        progress_start: 10,
                        progress_span: 80,
                        on_cache_checked: Some(&on_cache_checked),
                        progress_formatter: None,
                        cache_validator: Some(&validate_masked_cache),
                        cancel: &req.cancel,
                    },
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                95,
                &ctx.t("progress_saving_md"),
            );

            let mut resolved_segments: Vec<Option<String>> = Vec::with_capacity(plan.len());
            let mut fallback_indices: Vec<usize> = Vec::new();
            let mut fallback_inputs: Vec<String> = Vec::new();

            for (idx, seg) in plan.iter().enumerate() {
                match seg {
                    PlanSegment::Literal { text, sep } => {
                        resolved_segments.push(Some(format!("{text}{sep}")));
                    }
                    PlanSegment::Masked {
                        masked_text,
                        placeholders,
                        sep,
                        sub_specs,
                    } => {
                        let raw_translated = section_map
                            .get(masked_text)
                            .map(String::as_str)
                            .unwrap_or(masked_text.as_str());
                        if let Some(restored) =
                            restore_masked_placeholders(raw_translated, placeholders)
                        {
                            resolved_segments.push(Some(format!("{restored}{sep}")));
                        } else {
                            resolved_segments.push(None);
                            fallback_indices.push(idx);
                            for (sub_text, _) in sub_specs {
                                if has_translatable_markdown(sub_text) {
                                    fallback_inputs.push(sub_text.clone());
                                }
                            }
                        }
                    }
                }
            }

            if !fallback_indices.is_empty() {
                let fb_map = ctx
                    .translate_unique_sections(
                        &fallback_inputs,
                        SectionTranslationParams {
                            target_lang: &target_lang,
                            source_lang: &source_lang,
                            options: &options,
                            mode: CacheMode::Markdown,
                            plain_text: false,
                            progress: req.progress.as_ref(),
                            progress_start: 90,
                            progress_span: 5,
                            on_cache_checked: None,
                            progress_formatter: None,
                            cache_validator: None,
                            cancel: &req.cancel,
                        },
                    )
                    .await?;

                for idx in fallback_indices {
                    if let PlanSegment::Masked { sub_specs, .. } = &plan[idx] {
                        let mut rebuilt = String::new();
                        for (orig_sub, sub_sep) in sub_specs {
                            if !has_translatable_markdown(orig_sub) {
                                rebuilt.push_str(orig_sub);
                            } else {
                                rebuilt.push_str(fb_map.get(orig_sub).unwrap_or(orig_sub));
                            }
                            rebuilt.push_str(sub_sep);
                        }
                        resolved_segments[idx] = Some(rebuilt);
                    }
                }
            }

            let mut final_markdown = String::with_capacity(content.len());
            for part in resolved_segments.into_iter().flatten() {
                final_markdown.push_str(&part);
            }

            let target_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                None,
                false,
                req.custom_output_path.as_deref(),
            );
            let output_path = safe_save_file(|p| std::fs::write(p, &final_markdown), &target_path)?;

            let filename = output_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let note_key = if output_path.file_name() != target_path.file_name() {
                "progress_saved_lock_note"
            } else {
                "progress_saved_to"
            };
            let note = ctx.t_fmt(note_key, &[("filename", filename)]);
            TranslationContext::report_progress(
                req.progress.as_ref(),
                100,
                &ctx.t_fmt("progress_completed_note", &[("note", &note)]),
            );

            Ok(output_path)
        })
    }
}
