//! Document format parsers, async `DocumentTranslator` contract, and `TranslatorRegistry`
//! for RakuTrans AI v2.
//!
//! Supports all 9 formats natively in pure Rust + MuPDF:
//! CSV/TSV, JSON, Plain Text, Markdown, DOCX, PPTX, XLSX (with bilingual tabs),
//! and in-place PDF (with bilingual interleaved pages).

pub mod csv_format;
pub mod docx_format;
pub mod excel_format;
pub mod json_format;
pub mod markdown_format;
pub mod pdf_format;
pub mod pptx_format;
pub mod registry;
pub mod text_format;
pub mod translator;

pub use csv_format::CsvTranslator;
pub use docx_format::DocxTranslator;
pub use excel_format::{ExcelTranslator, unique_orig_sheet_title};
pub use json_format::JsonTranslator;
pub use markdown_format::{
    MarkdownTranslator, MdBlock, MdBlockKind, is_code_fence_close, is_md_table_line,
    match_code_fence_open, tokenize_markdown_blocks,
};
pub use pdf_format::PdfTranslator;
pub use pptx_format::PptxTranslator;
pub use registry::{
    FILE_DIALOG_FILTER_GROUPS, FormatMetadata, TranslatorRegistry, extract_extension,
    get_format_metadata,
};
pub use text_format::TextTranslator;
pub use translator::{
    DocumentTranslator, InspectInfo, ProgressCallback, SectionTranslationParams, TranslateRequest,
    TranslationContext, apply_trimmed_translation, estimate_translation_requests,
    split_long_line_chars,
};
