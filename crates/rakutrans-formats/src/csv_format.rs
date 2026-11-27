//! CSV and TSV spreadsheet translator preserving table structure, delimiters, quotes,
//! numbers, and formulas, writing UTF-8-SIG (`\xEF\xBB\xBF`) for cross-platform Excel compatibility.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write};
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

const CSV_SNIFF_MAX_LINES: usize = 20;
const CSV_CANDIDATE_DELIMITERS: [u8; 4] = *b",\t;|";
const SINGLE_ROW_CANDIDATES: [u8; 4] = *b",;\t|";
const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// Translates `.csv` and `.tsv` spreadsheet files.
#[derive(Debug, Default, Clone, Copy)]
pub struct CsvTranslator;

impl CsvTranslator {
    /// Deterministically detects the field delimiter (`,`, `\t`, `;`, or `|`).
    pub fn detect_delimiter(file_path: &Path, content: &str) -> u8 {
        if file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"))
        {
            return b'\t';
        }

        let non_empty: Vec<&str> = content
            .lines()
            .filter(|ln| !ln.trim().is_empty())
            .take(CSV_SNIFF_MAX_LINES)
            .collect();
        if non_empty.is_empty() {
            return b',';
        }

        let sample = non_empty.join("\n");

        if non_empty.len() == 1 {
            let mut best_delim = b',';
            let mut best_cols = 0usize;
            for cand in SINGLE_ROW_CANDIDATES {
                let cols = Self::parse_csv_rows(&sample, cand)
                    .into_iter()
                    .next()
                    .map(|r| r.len())
                    .unwrap_or(0);
                if cols > best_cols {
                    best_cols = cols;
                    best_delim = cand;
                }
            }
            return if best_cols > 1 { best_delim } else { b',' };
        }

        // Multi-row sniff: pick candidate with >1 columns and highest column-count consistency.
        let mut best_delim = b',';
        let mut best_score: (usize, usize, usize) = (0, 0, 0);

        for (priority_idx, &cand) in CSV_CANDIDATE_DELIMITERS.iter().enumerate() {
            let rows = Self::parse_csv_rows(&sample, cand);
            if rows.is_empty() {
                continue;
            }
            let mut freq: HashMap<usize, usize> = HashMap::new();
            for row in &rows {
                *freq.entry(row.len()).or_insert(0) += 1;
            }
            let (mode_cols, mode_count) = freq
                .into_iter()
                .max_by_key(|&(cols, count)| (count, cols))
                .unwrap_or((1, 0));
            if mode_cols <= 1 {
                continue;
            }
            let consistency_pct = (mode_count * 100) / rows.len();
            let tie_break = CSV_CANDIDATE_DELIMITERS.len() - priority_idx;
            let score = (consistency_pct, mode_cols, tie_break);
            if score > best_score {
                best_score = score;
                best_delim = cand;
            }
        }

        best_delim
    }

    fn parse_csv_rows(content: &str, delimiter: u8) -> Vec<Vec<String>> {
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(content.as_bytes());

        let mut rows = Vec::new();
        for record in reader.records().flatten() {
            rows.push(record.iter().map(str::to_owned).collect());
        }
        rows
    }

    fn write_csv(target_path: &Path, rows: &[Vec<String>], delimiter: u8) -> io::Result<()> {
        let mut file = File::create(target_path)?;
        file.write_all(UTF8_BOM)?;
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter)
            .terminator(csv::Terminator::CRLF)
            .quote_style(csv::QuoteStyle::Necessary)
            .from_writer(file);
        for row in rows {
            writer
                .write_record(row)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        writer.flush()?;
        Ok(())
    }

    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("csv", "File not found");
        }
        let (content, _) = match read_text_file_auto_encoding(file_path) {
            Ok(v) => v,
            Err(e) => return InspectInfo::error("csv", e.to_string()),
        };

        let delimiter = Self::detect_delimiter(file_path, &content);
        let rows = Self::parse_csv_rows(&content, delimiter);

        let mut row_count = 0usize;
        let mut max_cols = 0usize;
        let mut translatable_cells = 0usize;
        let mut total_chars = 0usize;
        let mut unique_texts: HashSet<String> = HashSet::new();

        for row in rows {
            if row.is_empty() {
                continue;
            }
            row_count += 1;
            max_cols = max_cols.max(row.len());
            for cell in row {
                if should_translate_text(&cell, true) {
                    let trimmed = cell.trim();
                    translatable_cells += 1;
                    total_chars += trimmed.chars().count();
                    unique_texts.insert(trimmed.to_owned());
                }
            }
        }

        let unique_char_count: usize = unique_texts.iter().map(|t| t.chars().count()).sum();
        let mut info = InspectInfo::new("csv");
        info.rows = Some(row_count);
        info.columns = Some(max_cols);
        info.translatable_cells = Some(translatable_cells);
        info.unique_texts = Some(unique_texts.len());
        info.char_count = Some(total_chars);
        info.unique_char_count = Some(unique_char_count);
        info.delimiter = Some((delimiter as char).to_string());
        info
    }
}

impl DocumentTranslator for CsvTranslator {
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
                &ctx.t("progress_reading_csv"),
            );

            let (content, _) = read_text_file_auto_encoding(&req.file_path)?;
            let delimiter = Self::detect_delimiter(&req.file_path, &content);
            let rows = Self::parse_csv_rows(&content, delimiter);

            let mut seen = HashSet::new();
            let mut unique_texts = Vec::new();
            for row in &rows {
                for cell in row {
                    if should_translate_text(cell, true) {
                        let trimmed = cell.trim().to_owned();
                        if seen.insert(trimmed.clone()) {
                            unique_texts.push(trimmed);
                        }
                    }
                }
            }

            let src_ext = req
                .file_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{e}"));

            if unique_texts.is_empty() {
                let out_path = get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    src_ext.as_deref(),
                    false,
                    req.custom_output_path.as_deref(),
                );
                let saved = safe_save_file(|p| Self::write_csv(p, &rows, delimiter), &out_path)?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_file"),
                );
                return Ok(saved);
            }

            let count_s = unique_texts.len().to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                10,
                &ctx.t_fmt("progress_found_cells", &[("count", &count_s)]),
            );

            let translation_map = ctx
                .translate_unique_texts(
                    &unique_texts,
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
                &ctx.t("progress_applying_csv"),
            );

            let translated_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| apply_trimmed_translation(cell, &translation_map))
                        .collect()
                })
                .collect();

            let out_path = get_smart_output_path(
                &req.file_path,
                Some(&target_lang),
                src_ext.as_deref(),
                false,
                req.custom_output_path.as_deref(),
            );
            let saved = safe_save_file(
                |p| Self::write_csv(p, &translated_rows, delimiter),
                &out_path,
            )?;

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
