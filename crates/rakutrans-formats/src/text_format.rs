//! Plain text (`.txt`) document translator with paragraph/line chunking,
//! concurrent section translation, and option-aware cache isolation.

use std::io;
use std::path::{Path, PathBuf};

use rakutrans_cache::CacheMode;
use rakutrans_core::{
    RakuTransError, Result, count_words_multilingual, get_smart_output_path,
    read_text_file_auto_encoding, safe_save_file,
};
use rakutrans_llm::BoxFuture;

use crate::translator::{
    DocumentTranslator, InspectInfo, SectionTranslationParams, TranslateRequest,
    TranslationContext, split_long_line_chars,
};

/// Translates `.txt` plain-text files preserving blank lines and exact separators.
#[derive(Debug, Default, Clone, Copy)]
pub struct TextTranslator;

impl TextTranslator {
    /// Splits plain text into `(chunk_text, join_sep_after_chunk)` tuples preserving exact
    /// paragraph and line boundaries, never exceeding `max_chars` Unicode characters per chunk.
    pub fn split_text_chunks(content: &str, max_chars: usize) -> Vec<(String, String)> {
        let limit = max_chars.max(1);
        if content.chars().count() <= limit {
            return vec![(content.to_owned(), String::new())];
        }

        let paragraphs: Vec<&str> = content.split("\n\n").collect();
        let mut atomic_units: Vec<(String, String)> = Vec::new();

        for (p_idx, para) in paragraphs.iter().enumerate() {
            let sep_after = if p_idx + 1 < paragraphs.len() {
                "\n\n"
            } else {
                ""
            };
            if para.chars().count() <= limit {
                atomic_units.push(((*para).to_owned(), sep_after.to_owned()));
            } else {
                let lines: Vec<&str> = para.split('\n').collect();
                for (l_idx, ln) in lines.iter().enumerate() {
                    let l_sep = if l_idx + 1 < lines.len() {
                        "\n"
                    } else {
                        sep_after
                    };
                    if ln.chars().count() <= limit {
                        atomic_units.push(((*ln).to_owned(), l_sep.to_owned()));
                    } else {
                        let sub_parts = split_long_line_chars(ln, limit);
                        let last_sub = sub_parts.len().saturating_sub(1);
                        for (s_idx, sub) in sub_parts.into_iter().enumerate() {
                            let s_sep = if s_idx < last_sub { "" } else { l_sep };
                            atomic_units.push((sub, s_sep.to_owned()));
                        }
                    }
                }
            }
        }

        let mut chunks: Vec<(String, String)> = Vec::new();
        let mut buf_text = String::new();
        let mut pending_sep = String::new();

        for (unit, sep_after) in atomic_units {
            if buf_text.is_empty() && pending_sep.is_empty() {
                buf_text = unit;
                pending_sep = sep_after;
                continue;
            }

            if buf_text.is_empty() && !pending_sep.is_empty() {
                chunks.push((String::new(), pending_sep));
                buf_text = unit;
                pending_sep = sep_after;
                continue;
            }

            if unit.is_empty() && !sep_after.is_empty() {
                pending_sep.push_str(&sep_after);
                continue;
            }

            let candidate_len =
                buf_text.chars().count() + pending_sep.chars().count() + unit.chars().count();
            if candidate_len > limit {
                chunks.push((buf_text, pending_sep));
                buf_text = unit;
                pending_sep = sep_after;
            } else {
                buf_text.push_str(&pending_sep);
                buf_text.push_str(&unit);
                pending_sep = sep_after;
            }
        }

        if !buf_text.is_empty() || !pending_sep.is_empty() {
            chunks.push((buf_text, pending_sep));
        }

        chunks
    }

    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("txt", "File not found");
        }
        let (content, _) = match read_text_file_auto_encoding(file_path) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("txt", e.to_string()),
        };

        let line_count = content.lines().count();
        let word_count = count_words_multilingual(&content);
        let mut info = InspectInfo::new("txt");
        info.char_count = Some(content.chars().count());
        info.word_count = Some(word_count);
        info.line_count = Some(line_count);
        info
    }
}

impl DocumentTranslator for TextTranslator {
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
                &ctx.t("progress_reading_txt"),
            );

            let (content, _) = read_text_file_auto_encoding(&req.file_path)?;

            if content.trim().is_empty() {
                let out_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    Some(".txt"),
                    false,
                    req.custom_output_path.as_deref(),
                );
                let saved = safe_save_file(|p| std::fs::write(p, &content), &out_path)?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_file"),
                );
                return Ok(saved);
            }

            let section_max_chars = (ctx.config.section_max_chars as usize).max(1);
            let chunk_specs = Self::split_text_chunks(&content, section_max_chars);
            let section_inputs: Vec<String> = chunk_specs
                .iter()
                .filter(|(text, _)| !text.trim().is_empty())
                .map(|(text, _)| text.clone())
                .collect();

            let formatter = |done: usize, total: usize, _hits: usize| {
                let done_s = done.to_string();
                let total_s = total.to_string();
                ctx.t_fmt(
                    "progress_text_section",
                    &[("done", &done_s), ("total", &total_s)],
                )
            };

            let section_map = ctx
                .translate_unique_sections(
                    &section_inputs,
                    SectionTranslationParams {
                        target_lang: &target_lang,
                        source_lang: &source_lang,
                        options: &options,
                        mode: CacheMode::PlainText,
                        plain_text: true,
                        progress: req.progress.as_ref(),
                        progress_start: 10,
                        progress_span: 80,
                        on_cache_checked: None,
                        progress_formatter: Some(&formatter),
                        cache_validator: None,
                        cancel: &req.cancel,
                    },
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            let mut final_content = String::with_capacity(content.len());
            for (chunk_text, sep_after) in &chunk_specs {
                if chunk_text.trim().is_empty() {
                    final_content.push_str(chunk_text);
                } else {
                    final_content.push_str(section_map.get(chunk_text).unwrap_or(chunk_text));
                }
                final_content.push_str(sep_after);
            }

            let out_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                Some(".txt"),
                false,
                req.custom_output_path.as_deref(),
            );
            let saved = safe_save_file(|p| std::fs::write(p, &final_content), &out_path)?;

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
