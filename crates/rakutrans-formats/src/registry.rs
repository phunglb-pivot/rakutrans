//! Central format metadata and extensible [`TranslatorRegistry`] mapping file extensions
//! to [`DocumentTranslator`] strategies for CLI and Tauri GUI dispatch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use rakutrans_core::{RakuTransError, Result};
use serde::Serialize;

use crate::csv_format::CsvTranslator;
use crate::docx_format::DocxTranslator;
use crate::excel_format::ExcelTranslator;
use crate::json_format::JsonTranslator;
use crate::markdown_format::MarkdownTranslator;
use crate::pdf_format::PdfTranslator;
use crate::pptx_format::PptxTranslator;
use crate::text_format::TextTranslator;
use crate::translator::{DocumentTranslator, InspectInfo, TranslateRequest, TranslationContext};

/// UI/CLI descriptor metadata for a supported document format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormatMetadata {
    pub icon_name: &'static str,
    pub badge: &'static str,
    pub inspect_badge_key: &'static str,
    pub inspect_fields: &'static [(&'static str, &'static str)],
    pub badge_i18n_key: Option<&'static str>,
}

/// File dialog filter groups `(i18n_label_key, extensions)`.
pub const FILE_DIALOG_FILTER_GROUPS: &[(&str, &[&str])] = &[
    ("filetype_pdf", &[".pdf"]),
    ("filetype_office", &[".docx", ".pptx"]),
    ("filetype_spreadsheets", &[".xlsx", ".csv", ".tsv"]),
    ("filetype_text", &[".md", ".txt"]),
    ("filetype_json", &[".json"]),
];

const EXCEL_FIELDS: &[(&str, &str)] = &[
    ("sheets", "sheet_count"),
    ("cells", "translatable_cells"),
    ("unique", "unique_texts"),
    ("formulas", "formula_count"),
];
const CSV_FIELDS: &[(&str, &str)] = &[
    ("rows", "rows"),
    ("cols", "columns"),
    ("cells", "translatable_cells"),
    ("unique", "unique_texts"),
];
const DOCX_FIELDS: &[(&str, &str)] = &[
    ("paragraphs", "paragraphs"),
    ("tables", "tables"),
    ("words", "word_count"),
    ("segments", "translatable_segments"),
];
const PPTX_FIELDS: &[(&str, &str)] = &[
    ("slides", "slides"),
    ("shapes", "shapes"),
    ("words", "word_count"),
    ("segments", "translatable_segments"),
];
const PDF_FIELDS: &[(&str, &str)] = &[
    ("pages", "page_count"),
    ("words", "word_count"),
    ("segments", "translatable_segments"),
    ("chars", "char_count"),
];
const MD_FIELDS: &[(&str, &str)] = &[
    ("words", "word_count"),
    ("sections", "section_count"),
    ("chars", "char_count"),
];
const JSON_FIELDS: &[(&str, &str)] = &[
    ("keys", "total_keys"),
    ("strings", "translatable_strings"),
    ("unique", "unique_texts"),
];
const TXT_FIELDS: &[(&str, &str)] = &[
    ("lines", "line_count"),
    ("words", "word_count"),
    ("chars", "char_count"),
];

const CSV_METADATA: FormatMetadata = FormatMetadata {
    icon_name: "file_excel",
    badge: "CSV/TSV",
    inspect_badge_key: "inspect_csv_badge",
    inspect_fields: CSV_FIELDS,
    badge_i18n_key: None,
};

/// Returns static UI/CLI metadata for a file path or extension (e.g. `".md"`, `"notes.txt"`).
pub fn get_format_metadata(file_path_or_ext: &str) -> Option<FormatMetadata> {
    match extract_extension(file_path_or_ext).as_str() {
        ".xlsx" => Some(FormatMetadata {
            icon_name: "file_excel",
            badge: "Excel",
            inspect_badge_key: "inspect_excel_badge",
            inspect_fields: EXCEL_FIELDS,
            badge_i18n_key: None,
        }),
        ".csv" | ".tsv" => Some(CSV_METADATA),
        ".docx" => Some(FormatMetadata {
            icon_name: "file_word",
            badge: "Word",
            inspect_badge_key: "inspect_docx_badge",
            inspect_fields: DOCX_FIELDS,
            badge_i18n_key: None,
        }),
        ".pptx" => Some(FormatMetadata {
            icon_name: "file_ppt",
            badge: "PowerPoint",
            inspect_badge_key: "inspect_pptx_badge",
            inspect_fields: PPTX_FIELDS,
            badge_i18n_key: None,
        }),
        ".pdf" => Some(FormatMetadata {
            icon_name: "file_pdf",
            badge: "PDF",
            inspect_badge_key: "inspect_pdf_badge",
            inspect_fields: PDF_FIELDS,
            badge_i18n_key: None,
        }),
        ".md" => Some(FormatMetadata {
            icon_name: "file_md",
            badge: "Markdown",
            inspect_badge_key: "inspect_md_badge",
            inspect_fields: MD_FIELDS,
            badge_i18n_key: None,
        }),
        ".json" => Some(FormatMetadata {
            icon_name: "file_json",
            badge: "JSON",
            inspect_badge_key: "inspect_json_badge",
            inspect_fields: JSON_FIELDS,
            badge_i18n_key: None,
        }),
        ".txt" => Some(FormatMetadata {
            icon_name: "file_text",
            badge: "Plain Text",
            inspect_badge_key: "inspect_txt_badge",
            inspect_fields: TXT_FIELDS,
            badge_i18n_key: Some("badge_plain_text"),
        }),
        _ => None,
    }
}

/// Extracts a normalized lowercase dot-prefixed extension from a file path or bare extension.
/// Extensionless paths such as `/tmp/README` return `""` instead of `".readme"`.
pub fn extract_extension(file_path_or_ext: &str) -> String {
    let raw = file_path_or_ext.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('.') && !raw.contains('/') && !raw.contains('\\') {
        return raw;
    }
    if let Some(ext) = Path::new(&raw).extension().and_then(|e| e.to_str()) {
        return format!(".{ext}");
    }
    if !raw.contains('/') && !raw.contains('\\') {
        return format!(".{raw}");
    }
    String::new()
}

/// Thread-safe Strategy Registry mapping extensions to [`DocumentTranslator`] implementations.
pub struct TranslatorRegistry {
    strategies: RwLock<HashMap<String, Arc<dyn DocumentTranslator>>>,
}

impl Default for TranslatorRegistry {
    fn default() -> Self {
        Self::with_builtin_formats()
    }
}

impl TranslatorRegistry {
    /// Creates an empty registry.
    pub fn empty() -> Self {
        Self {
            strategies: RwLock::new(HashMap::new()),
        }
    }

    /// Creates a registry populated with all currently implemented built-in translators.
    pub fn with_builtin_formats() -> Self {
        let reg = Self::empty();
        let csv: Arc<dyn DocumentTranslator> = Arc::new(CsvTranslator);
        reg.register(".csv", Arc::clone(&csv));
        reg.register(".tsv", csv);
        reg.register(".json", Arc::new(JsonTranslator));
        reg.register(".txt", Arc::new(TextTranslator));
        reg.register(".md", Arc::new(MarkdownTranslator));
        reg.register(".docx", Arc::new(DocxTranslator));
        reg.register(".pptx", Arc::new(PptxTranslator));
        reg.register(".xlsx", Arc::new(ExcelTranslator));
        reg.register(".pdf", Arc::new(PdfTranslator));
        reg
    }

    /// Registers or overrides the translator strategy for `extension`.
    pub fn register(&self, extension: &str, translator: Arc<dyn DocumentTranslator>) {
        let mut ext = extension.trim().to_ascii_lowercase();
        if !ext.starts_with('.') {
            ext.insert(0, '.');
        }
        self.strategies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ext, translator);
    }

    /// Returns a sorted list of registered extensions (e.g. `[".csv", ".json", ".md", ...]`).
    pub fn get_supported_extensions(&self) -> Vec<String> {
        let mut exts: Vec<String> = self
            .strategies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        exts.sort();
        exts
    }

    /// Returns `true` if `file_path_or_ext` has a registered translator.
    pub fn is_supported(&self, file_path_or_ext: &str) -> bool {
        let ext = extract_extension(file_path_or_ext);
        self.strategies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&ext)
    }

    /// Returns `true` if the registered translator supports bilingual output.
    pub fn supports_bilingual(&self, file_path_or_ext: &str) -> bool {
        let ext = extract_extension(file_path_or_ext);
        self.strategies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ext)
            .is_some_and(|t| t.supports_bilingual())
    }

    /// Returns a sorted list of extensions supporting bilingual output.
    pub fn get_bilingual_extensions(&self) -> Vec<String> {
        let mut exts: Vec<String> = self
            .strategies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, t)| t.supports_bilingual())
            .map(|(ext, _)| ext.clone())
            .collect();
        exts.sort();
        exts
    }

    /// Looks up the registered translator for `file_path_or_ext`.
    pub fn get_translator(&self, file_path_or_ext: &str) -> Result<Arc<dyn DocumentTranslator>> {
        let ext = extract_extension(file_path_or_ext);
        let guard = self.strategies.read().unwrap_or_else(|e| e.into_inner());
        if let Some(tr) = guard.get(&ext) {
            return Ok(Arc::clone(tr));
        }
        let mut supported: Vec<&str> = guard.keys().map(String::as_str).collect();
        supported.sort_unstable();
        Err(RakuTransError::UnsupportedFormat(format!(
            "Unsupported file format '{ext}'. Supported formats: {}",
            supported.join(", ")
        )))
    }

    /// Runs pre-translation inspection on `file_path` via its registered translator.
    pub fn inspect(&self, file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("", "File not found");
        }
        let path_str = file_path.to_string_lossy();
        match self.get_translator(&path_str) {
            Ok(translator) => translator.inspect_file(file_path),
            Err(err) => InspectInfo::error("", err.to_string()),
        }
    }

    /// Dispatches translation of `req.file_path` to its registered translator.
    pub async fn translate_file(
        &self,
        ctx: &TranslationContext,
        req: &TranslateRequest,
    ) -> Result<PathBuf> {
        let path_str = req.file_path.to_string_lossy();
        let translator = self.get_translator(&path_str)?;
        translator.process_file(ctx, req).await
    }
}
