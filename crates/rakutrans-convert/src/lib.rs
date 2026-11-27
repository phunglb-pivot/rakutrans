//! Pure-Rust document & data format conversion engine for RakuTrans AI v2.
//!
//! Supports all 19 cross-format conversions (PDF, DOCX, PPTX, XLSX, CSV/TSV, Markdown, TXT)
//! with zero Python runtime dependencies and optional LibreOffice (`soffice`) acceleration
//! for `docx -> pdf` (with built-in MuPDF flow-PDF fallback).

pub mod documents;
pub mod ooxml_writers;
pub mod tabular;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rakutrans_core::{RakuTransError, Result, get_smart_output_path};
use tokio_util::sync::CancellationToken;

pub use documents::{
    SOFFICE_MAX_TIMEOUT_SECONDS, SOFFICE_TIMEOUT_PER_MB_SECONDS, SOFFICE_TIMEOUT_SECONDS,
    compute_soffice_timeout, docx_to_markdown, docx_to_pdf, docx_to_pdf_with_options, docx_to_text,
    find_soffice_binary, markdown_to_docx, pdf_to_docx, pdf_to_markdown, pdf_to_text,
    pptx_to_markdown, pptx_to_text, text_to_docx, text_to_markdown,
};
pub use ooxml_writers::{
    DocxBlock, XlsxCell, XlsxCellValue, XlsxRow, XlsxSheet, XlsxStyle, write_docx_document,
    write_xlsx_workbook, xml_escape,
};
pub use tabular::{
    coerce_excel_value, csv_to_excel, csv_to_markdown, escape_md_cell, excel_to_csv,
    excel_to_markdown, is_md_separator_row, markdown_to_csv, markdown_to_excel,
    render_markdown_table, split_md_table_row, unique_sheet_name,
};

/// Single source of truth for all supported `(source_ext, target_ext)` conversion pairs.
pub const CONVERSION_PAIRS: &[(&str, &str)] = &[
    ("pdf", "docx"),
    ("pdf", "md"),
    ("pdf", "txt"),
    ("xlsx", "csv"),
    ("xlsx", "md"),
    ("csv", "xlsx"),
    ("csv", "md"),
    ("tsv", "xlsx"),
    ("tsv", "md"),
    ("docx", "pdf"),
    ("docx", "md"),
    ("docx", "txt"),
    ("pptx", "md"),
    ("pptx", "txt"),
    ("md", "docx"),
    ("md", "xlsx"),
    ("md", "csv"),
    ("txt", "md"),
    ("txt", "docx"),
];

fn extract_source_ext(file_path_or_ext: &str) -> String {
    let raw = file_path_or_ext.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('.') && !raw.contains('/') && !raw.contains('\\') {
        return raw.trim_start_matches('.').to_owned();
    }
    if let Some(ext) = Path::new(&raw).extension().and_then(|e| e.to_str()) {
        return ext.to_owned();
    }
    if !raw.contains('/') && !raw.contains('\\') {
        return raw;
    }
    String::new()
}

/// Returns sorted list of supported source extensions (e.g. `[".csv", ".docx", ...]`).
pub fn get_convertible_extensions() -> Vec<String> {
    let set: BTreeSet<String> = CONVERSION_PAIRS
        .iter()
        .map(|(src, _)| format!(".{src}"))
        .collect();
    set.into_iter().collect()
}

/// Returns sorted list of unique target conversion format keys (e.g. `["csv", "docx", ...]`).
pub fn get_supported_conversion_targets() -> Vec<String> {
    let set: BTreeSet<String> = CONVERSION_PAIRS
        .iter()
        .map(|(_, tgt)| (*tgt).to_owned())
        .collect();
    set.into_iter().collect()
}

/// Returns `true` if `file_path_or_ext` has at least one registered conversion target.
pub fn is_convert_supported(file_path_or_ext: &str) -> bool {
    let ext = extract_source_ext(file_path_or_ext);
    !ext.is_empty() && CONVERSION_PAIRS.iter().any(|(src, _)| *src == ext)
}

/// Returns available target format keys for a source file path or extension, in canonical order.
pub fn get_convert_options(file_path_or_ext: &str) -> Vec<&'static str> {
    let ext = extract_source_ext(file_path_or_ext);
    if ext.is_empty() {
        return Vec::new();
    }
    CONVERSION_PAIRS
        .iter()
        .filter(|(src, _)| *src == ext)
        .map(|(_, tgt)| *tgt)
        .collect()
}

/// Directly converts `source_path` to `target_format` without translation.
pub fn convert_file_direct(
    source_path: &Path,
    target_format: &str,
    output_path: Option<&Path>,
) -> Result<PathBuf> {
    convert_file_with_cancel(source_path, target_format, output_path, None)
}

/// Directly converts `source_path` to `target_format` with optional [`CancellationToken`].
pub fn convert_file_with_cancel(
    source_path: &Path,
    target_format: &str,
    output_path: Option<&Path>,
    cancel: Option<&CancellationToken>,
) -> Result<PathBuf> {
    let src_fmt = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let tgt_fmt = target_format
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();

    let out = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_smart_output_path(source_path, None, Some(&format!(".{tgt_fmt}")), false, None),
    };

    match (src_fmt.as_str(), tgt_fmt.as_str()) {
        ("pdf", "docx") => pdf_to_docx(source_path, Some(&out), cancel),
        ("pdf", "md") => pdf_to_markdown(source_path, Some(&out)),
        ("pdf", "txt") => pdf_to_text(source_path, Some(&out)),
        ("xlsx", "csv") => excel_to_csv(source_path, Some(&out)),
        ("xlsx", "md") => excel_to_markdown(source_path, Some(&out)),
        ("csv" | "tsv", "xlsx") => csv_to_excel(source_path, Some(&out)),
        ("csv" | "tsv", "md") => csv_to_markdown(source_path, Some(&out)),
        ("docx", "pdf") => docx_to_pdf(source_path, Some(&out), cancel),
        ("docx", "md") => docx_to_markdown(source_path, Some(&out)),
        ("docx", "txt") => docx_to_text(source_path, Some(&out)),
        ("pptx", "md") => pptx_to_markdown(source_path, Some(&out)),
        ("pptx", "txt") => pptx_to_text(source_path, Some(&out)),
        ("md", "docx") => markdown_to_docx(source_path, Some(&out)),
        ("md", "xlsx") => markdown_to_excel(source_path, Some(&out)),
        ("md", "csv") => markdown_to_csv(source_path, Some(&out)),
        ("txt", "md") => text_to_markdown(source_path, Some(&out)),
        ("txt", "docx") => text_to_docx(source_path, Some(&out)),
        _ => Err(RakuTransError::UnsupportedFormat(format!(
            "Cannot convert .{src_fmt} to .{tgt_fmt}"
        ))),
    }
}
