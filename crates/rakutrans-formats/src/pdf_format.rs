//! Adobe PDF (`.pdf`) in-place document translator powered by `rakutrans-pdf` (MuPDF).
//!
//! Uses decoupled async translation + in-place text-only redaction and compact Unicode relayout:
//! zero Python, zero LibreOffice required for PDF translation, preserving vector graphics,
//! tables, and images, with native bilingual interleaved-page export.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use rakutrans_core::{RakuTransError, Result, get_smart_output_path, safe_save_file};
use rakutrans_llm::BoxFuture;
use rakutrans_pdf::{
    PdfError, PdfTranslateConfig, apply_pdf_translations, extract_document_blocks, inspect_pdf,
};

use crate::translator::{DocumentTranslator, InspectInfo, TranslateRequest, TranslationContext};

fn map_pdf_err(err: PdfError) -> RakuTransError {
    match err {
        PdfError::ScannedPdf => RakuTransError::ScannedPdf,
        PdfError::Translation(e) => e,
        PdfError::Io(e) => RakuTransError::Io(e),
        other => RakuTransError::Other(other.to_string()),
    }
}

/// Translates PDF (`.pdf`) documents in-place using MuPDF while preserving layout, tables, and graphics.
#[derive(Debug, Default, Clone, Copy)]
pub struct PdfTranslator;

impl PdfTranslator {
    /// Inspects a PDF file for page count, word count, character count, and unique translatable segments.
    pub fn inspect(file_path: &Path) -> InspectInfo {
        if !file_path.exists() {
            return InspectInfo::error("pdf", "File not found");
        }
        match inspect_pdf(file_path) {
            Ok(p) => {
                let mut info = InspectInfo::new("pdf");
                info.page_count = Some(p.page_count);
                info.word_count = Some(p.word_count);
                info.char_count = Some(p.total_chars);
                info.unique_char_count = Some(p.unique_char_count);
                info.translatable_segments = Some(p.translatable_segments);
                info
            }
            Err(e) => InspectInfo::error("pdf", e.to_string()),
        }
    }
}

impl DocumentTranslator for PdfTranslator {
    fn supports_bilingual(&self) -> bool {
        true
    }

    fn inspect_file(&self, file_path: &Path) -> InspectInfo {
        Self::inspect(file_path)
    }

    fn process_file<'a>(
        &'a self,
        ctx: &'a TranslationContext,
        req: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<PathBuf>> {
        Box::pin(async move {
            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }
            if !req.file_path.exists() {
                return Err(RakuTransError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("File not found: {}", req.file_path.display()),
                )));
            }

            let (target_lang, source_lang, options) =
                ctx.resolve_params(req, self.supports_bilingual());
            let is_bilingual = options.bilingual_mode;

            TranslationContext::report_progress(
                req.progress.as_ref(),
                5,
                &ctx.t("progress_translating_content"),
            );

            let pdf_cfg = PdfTranslateConfig {
                bilingual: is_bilingual,
                ..Default::default()
            };

            // Phase 1: extract layout-aware text blocks (fails fast on scanned image-only PDFs)
            let (_, pages) =
                extract_document_blocks(&req.file_path, &pdf_cfg).map_err(map_pdf_err)?;

            let mut seen = HashSet::new();
            let mut unique_texts = Vec::new();
            for page in &pages {
                for block in &page.blocks {
                    if !block.text.is_empty() && seen.insert(block.text.clone()) {
                        unique_texts.push(block.text.clone());
                    }
                }
            }

            let out_path = if let Some(custom) = &req.custom_output_path {
                if custom
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                {
                    custom.clone()
                } else {
                    custom.with_extension("pdf")
                }
            } else {
                get_smart_output_path(
                    &req.file_path,
                    Some(&target_lang),
                    Some(".pdf"),
                    is_bilingual,
                    None,
                )
            };

            if unique_texts.is_empty() {
                let saved =
                    safe_save_file(|p| std::fs::copy(&req.file_path, p).map(|_| ()), &out_path)?;
                TranslationContext::report_progress(
                    req.progress.as_ref(),
                    100,
                    &ctx.t("progress_no_translatable_doc"),
                );
                return Ok(saved);
            }

            let count_s = unique_texts.len().to_string();
            TranslationContext::report_progress(
                req.progress.as_ref(),
                12,
                &ctx.t_fmt("progress_found_blocks", &[("count", &count_s)]),
            );

            // Phase 2: async concurrent batch translation with cache + cancellation
            let translation_map = ctx
                .translate_unique_texts(
                    &unique_texts,
                    &target_lang,
                    &source_lang,
                    &options,
                    req.progress.as_ref(),
                    12,
                    73,
                    0,
                    &req.cancel,
                )
                .await?;

            if req.cancel.is_cancelled() {
                return Err(RakuTransError::Cancelled);
            }

            TranslationContext::report_progress(
                req.progress.as_ref(),
                88,
                &ctx.t("progress_docx_to_pdf"),
            );

            // Phase 3: in-place text-only redaction + pre-measured Unicode relayout
            let saved = safe_save_file(
                |p| {
                    apply_pdf_translations(&req.file_path, p, &pages, &translation_map, &pdf_cfg)
                        .map(|_| ())
                        .map_err(|e| io::Error::other(e.to_string()))
                },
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
