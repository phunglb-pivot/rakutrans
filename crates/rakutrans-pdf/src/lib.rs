//! Production in-place PDF translation engine & flow-PDF renderer powered by MuPDF (AGPL-3.0).
//!
//! Pipeline:
//! 1. Detect scanned image-only PDFs & compute document modal body font size
//! 2. Detect vector table grids via `page.drawings()`, split table rows into per-cell boxes,
//!    and merge vertically adjacent body lines into coherent paragraphs
//! 3. Translate deduplicated blocks via async `LlmManager` (or sync `TextTranslator`)
//! 4. Redact ONLY text inside translated line rects (preserving vector graphics & images)
//! 5. Pre-measure text wrapping with cached `mupdf::Font` metrics, select compact script-aware
//!    Unicode fonts, relayout in-place, and optionally interleave original & translated pages

pub mod fonts;
pub mod layout;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use mupdf::pdf::{
    InsertPdfOptions, InsertPosition, PageSelection, PdfDocument, PdfPage, PdfRedactImageMethod,
    PdfRedactLineArtMethod, PdfRedactOptions, PdfRedactTextMethod, PdfWriteOptions,
};
use mupdf::shape::{FinishOptions, PdfColor, Shape, TextAlign, TextboxOptions};
use mupdf::{Colorspace, ImageFormat, Matrix, Rect, Size, TextBlockContent, WriteMode};
use rakutrans_core::{count_words_multilingual, should_translate_text};
use rakutrans_llm::TextTranslator;
use thiserror::Error;

pub use fonts::{
    CachedFont, FontPool, find_compact_unicode_fonts, find_system_unicode_fonts,
    find_wide_unicode_font, is_cjk_char, prepare_wrappable_text,
};
pub use layout::{
    DetectedTable, PdfDocElement, compute_document_body_font_size, detect_page_tables,
    extract_page_blocks_with_layout, extract_pdf_structured_elements, join_lines_smart,
    join_text_pair,
};

const SCANNED_MIN_ALNUM_PER_PAGE: usize = 10;
const SCANNED_AVG_ALNUM_PER_PAGE: usize = 5;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("MuPDF error: {0}")]
    MuPdf(#[from] mupdf::Error),
    #[error("Translation error: {0}")]
    Translation(#[from] rakutrans_core::RakuTransError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Scanned image-only PDF detected (no extractable text)")]
    ScannedPdf,
    #[error("No suitable Unicode font found for PDF rendering")]
    FontNotFound,
}

pub type Result<T> = std::result::Result<T, PdfError>;

/// Metadata obtained by inspecting a PDF file.
#[derive(Debug, Clone)]
pub struct PdfInspectInfo {
    pub page_count: usize,
    pub text_block_count: usize,
    pub translatable_block_count: usize,
    pub image_block_count: usize,
    pub word_count: usize,
    pub total_chars: usize,
    pub unique_char_count: usize,
    pub translatable_segments: usize,
    pub body_font_size: f32,
    pub is_scanned: bool,
}

/// Extracted translatable block on a single PDF page.
#[derive(Debug, Clone)]
pub struct ExtractedBlock {
    pub text: String,
    pub bounds: Rect,
    pub line_rects: Vec<Rect>,
    pub font_size: f32,
    pub color: PdfColor,
    pub is_bold: bool,
    pub wmode: WriteMode,
}

/// Extracted page ready for decoupled async translation & in-place relayout.
#[derive(Debug, Clone)]
pub struct ExtractedPage {
    pub page_index: usize,
    pub blocks: Vec<ExtractedBlock>,
}

/// Statistics from an in-place translation run.
#[derive(Debug, Clone, Default)]
pub struct PdfTranslateReport {
    pub pages_processed: usize,
    pub blocks_extracted: usize,
    pub blocks_translated: usize,
    pub blocks_shrunk: usize,
    pub blocks_overflowed: usize,
    pub drawings_before: usize,
    pub drawings_after: usize,
    pub images_before: usize,
    pub images_after: usize,
}

/// Options controlling in-place PDF translation.
#[derive(Debug, Clone)]
pub struct PdfTranslateConfig {
    /// Optional 0-based page range to process (`None` = all pages).
    pub page_range: Option<Range<usize>>,
    /// Regular TrueType/OpenType font bytes for rendering translated text.
    pub regular_font_bytes: Option<Vec<u8>>,
    /// Bold TrueType/OpenType font bytes (falls back to regular if `None`).
    pub bold_font_bytes: Option<Vec<u8>>,
    /// Minimum font scale ratio relative to original font size during auto-shrink.
    pub min_font_scale: f32,
    /// Absolute minimum font size in points.
    pub min_font_size: f32,
    /// Enable vector table-grid splitting during layout extraction.
    pub table_hunt: bool,
    /// Produce interleaved bilingual PDF (original page followed by translated page).
    pub bilingual: bool,
}

impl Default for PdfTranslateConfig {
    fn default() -> Self {
        Self {
            page_range: None,
            regular_font_bytes: None,
            bold_font_bytes: None,
            min_font_scale: 0.50,
            min_font_size: 5.5,
            table_hunt: true,
            bilingual: false,
        }
    }
}

/// Translatability heuristic shared by PDF block extraction and inspection.
pub fn should_translate_segment(text: &str) -> bool {
    should_translate_text(text, false)
}

/// Extracts layout-aware translatable blocks from a single MuPDF page (default 11pt body size).
pub fn extract_page_blocks(page: &PdfPage, table_hunt: bool) -> Result<Vec<ExtractedBlock>> {
    extract_page_blocks_with_layout(page, 11.0, table_hunt)
}

/// Inspects a PDF file for page count, words, chars, unique segments, body font size,
/// and scanned image-only detection (including stray watermark/page-number heuristics).
pub fn inspect_pdf(path: &Path) -> Result<PdfInspectInfo> {
    let doc = PdfDocument::open(path)?;
    let page_count = doc.page_count()? as usize;
    let mut text_block_count = 0usize;
    let mut translatable_block_count = 0usize;
    let mut image_block_count = 0usize;
    let mut pages_with_images = 0usize;
    let mut total_alnum = 0usize;
    let mut max_page_alnum = 0usize;
    let mut total_words = 0usize;
    let mut total_chars = 0usize;
    let mut unique_texts: HashSet<String> = HashSet::new();
    let mut size_weights: HashMap<i32, usize> = HashMap::new();

    for idx in 0..page_count {
        let page = doc.load_pdf_page(idx as i32)?;
        let has_images = !page.images().unwrap_or_default().is_empty();
        let tp = page.to_text_page(layout::extraction_flags())?;
        let st = tp.structured();
        let mut page_alnum = 0usize;
        let mut page_has_img_block = has_images;

        for block in st.blocks {
            match block.content {
                TextBlockContent::Text { lines } => {
                    text_block_count += 1;
                    let mut text_lines = Vec::new();
                    for line in lines {
                        let t = line.text.trim();
                        if !t.is_empty() {
                            text_lines.push(t.to_owned());
                            total_words += count_words_multilingual(t);
                            total_chars += t.chars().count();
                            page_alnum += t.chars().filter(|c| c.is_alphanumeric()).count();
                            if should_translate_segment(t) {
                                unique_texts.insert(t.to_owned());
                            }
                        }
                        for ch in line.chars {
                            if !ch.ch.is_whitespace() {
                                let bucket = (ch.size * 10.0).round() as i32;
                                *size_weights.entry(bucket).or_insert(0) += 1;
                            }
                        }
                    }
                    let joined = join_lines_smart(&text_lines);
                    if should_translate_segment(&joined) {
                        translatable_block_count += 1;
                    }
                }
                TextBlockContent::Image { .. } => {
                    image_block_count += 1;
                    page_has_img_block = true;
                }
                TextBlockContent::Other => {}
            }
        }

        if page_has_img_block {
            pages_with_images += 1;
            if image_block_count == 0 {
                image_block_count += 1;
            }
        }
        total_alnum += page_alnum;
        max_page_alnum = max_page_alnum.max(page_alnum);
    }

    let body_font_size = size_weights
        .into_iter()
        .max_by_key(|(_, w)| *w)
        .map_or(11.0, |(bucket, _)| bucket as f32 / 10.0);

    let is_scanned = if page_count == 0 || pages_with_images == 0 {
        false
    } else if total_alnum == 0 {
        true
    } else {
        pages_with_images >= (page_count / 2).max(1)
            && max_page_alnum <= SCANNED_MIN_ALNUM_PER_PAGE
            && total_alnum <= SCANNED_AVG_ALNUM_PER_PAGE * page_count
    };

    let unique_char_count: usize = unique_texts.iter().map(|s| s.chars().count()).sum();

    Ok(PdfInspectInfo {
        page_count,
        text_block_count,
        translatable_block_count,
        image_block_count,
        word_count: total_words,
        total_chars,
        unique_char_count,
        translatable_segments: unique_texts.len(),
        body_font_size,
        is_scanned,
    })
}

fn clamp_rect_to_page(rect: Rect, page_bounds: Rect) -> Rect {
    Rect::new(
        rect.x0.max(page_bounds.x0 + 2.0),
        rect.y0.max(page_bounds.y0 + 2.0),
        rect.x1.min(page_bounds.x1 - 2.0).max(rect.x0 + 4.0),
        rect.y1.min(page_bounds.y1 - 2.0).max(rect.y0 + 4.0),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FitOutcome {
    Exact,
    Shrunk,
    Overflowed,
}

fn insert_fitted_textbox(
    shape: &mut Shape<'_>,
    block: &ExtractedBlock,
    translated_text: &str,
    page_bounds: Rect,
    font_pool: &mut FontPool,
    config: &PdfTranslateConfig,
) -> Result<FitOutcome> {
    let wrappable = prepare_wrappable_text(translated_text);
    let orig_size = block.font_size.clamp(6.0, 72.0);
    let min_size = (orig_size * config.min_font_scale)
        .max(config.min_font_size)
        .min(orig_size);

    let base_rect = clamp_rect_to_page(
        Rect::new(
            block.bounds.x0,
            block.bounds.y0 - 0.5,
            block.bounds.x1 + 2.0,
            block.bounds.y1 + orig_size * 0.35,
        ),
        page_bounds,
    );

    let font = font_pool.select_font_for_text(&wrappable, block.is_bold);
    let est = font.estimate_fitting_size(
        &wrappable,
        base_rect.width(),
        base_rect.height(),
        orig_size,
        min_size,
    );

    // Fast path: try pre-measured optimal (fontsize, lineheight) first, then at most 2 shrink steps.
    if let Some((mut trial_size, mut trial_lh)) = est {
        for attempt in 0..3 {
            let opts = TextboxOptions {
                fontsize: trial_size,
                lineheight: trial_lh,
                fontname: font.name.to_owned(),
                fontfile: Some(&font.bytes),
                fill: Some(block.color.clone()),
                simple: false,
                align: TextAlign::Left,
                ..Default::default()
            };
            let unused = shape.insert_textbox(base_rect, &wrappable, &opts)?;
            if unused >= 0.0 {
                return Ok(if (trial_size - orig_size).abs() < 0.05 && attempt == 0 {
                    FitOutcome::Exact
                } else {
                    FitOutcome::Shrunk
                });
            }
            trial_size = (trial_size * 0.90).max(min_size);
            trial_lh = 1.06;
        }
    } else {
        // Pre-measurement predicts min_size won't fit in base_rect; test min_size once before expanding.
        let opts = TextboxOptions {
            fontsize: min_size,
            lineheight: 1.06,
            fontname: font.name.to_owned(),
            fontfile: Some(&font.bytes),
            fill: Some(block.color.clone()),
            simple: false,
            align: TextAlign::Left,
            ..Default::default()
        };
        if shape.insert_textbox(base_rect, &wrappable, &opts)? >= 0.0 {
            return Ok(FitOutcome::Shrunk);
        }
    }

    // Controlled vertical expansion fallback when translated text exceeds original bbox.
    let expanded_rect = clamp_rect_to_page(
        Rect::new(
            base_rect.x0,
            base_rect.y0,
            (base_rect.x1 + 12.0).min(page_bounds.x1 - 12.0),
            (base_rect.y1 + orig_size * 4.0).min(page_bounds.y1 - 8.0),
        ),
        page_bounds,
    );
    let fallback_opts = TextboxOptions {
        fontsize: min_size,
        lineheight: 1.05,
        fontname: font.name.to_owned(),
        fontfile: Some(&font.bytes),
        fill: Some(block.color.clone()),
        simple: false,
        align: TextAlign::Left,
        ..Default::default()
    };
    let _ = shape.insert_textbox(expanded_rect, &wrappable, &fallback_opts)?;
    Ok(FitOutcome::Overflowed)
}

/// Phase 1 of decoupled PDF translation: inspects PDF, rejects scanned PDFs, and extracts
/// layout-aware translatable blocks per page.
pub fn extract_document_blocks(
    input_path: &Path,
    config: &PdfTranslateConfig,
) -> Result<(PdfInspectInfo, Vec<ExtractedPage>)> {
    let info = inspect_pdf(input_path)?;
    if info.is_scanned {
        return Err(PdfError::ScannedPdf);
    }

    let doc = PdfDocument::open(input_path)?;
    let page_count = doc.page_count()? as usize;
    let range = match &config.page_range {
        Some(r) => r.start.min(page_count)..r.end.min(page_count),
        None => 0..page_count,
    };

    let mut pages = Vec::with_capacity(range.len());
    for page_idx in range {
        let page = doc.load_pdf_page(page_idx as i32)?;
        let blocks =
            extract_page_blocks_with_layout(&page, info.body_font_size, config.table_hunt)?;
        pages.push(ExtractedPage {
            page_index: page_idx,
            blocks,
        });
    }

    Ok((info, pages))
}

/// Phase 2 of decoupled PDF translation: redacts original text, inserts pre-measured translated
/// text with compact Unicode fonts, and writes single-language or bilingual interleaved PDF.
pub fn apply_pdf_translations(
    input_path: &Path,
    output_path: &Path,
    extracted_pages: &[ExtractedPage],
    translations: &HashMap<String, String>,
    config: &PdfTranslateConfig,
) -> Result<PdfTranslateReport> {
    let mut font_pool = FontPool::from_config(config)?;
    let mut doc = PdfDocument::open(input_path)?;
    let mut report = PdfTranslateReport::default();

    let redact_opts = PdfRedactOptions {
        black_boxes: false,
        image_method: PdfRedactImageMethod::None,
        line_art: PdfRedactLineArtMethod::None,
        text: PdfRedactTextMethod::Remove,
    };

    for ep in extracted_pages {
        let mut page = doc.load_pdf_page(ep.page_index as i32)?;
        let page_bounds = page.bounds()?;
        report.drawings_before += page.drawings().map(|d| d.len()).unwrap_or(0);
        report.images_before += page.images().map(|i| i.len()).unwrap_or(0);
        report.pages_processed += 1;
        report.blocks_extracted += ep.blocks.len();

        let mut translated_blocks = Vec::with_capacity(ep.blocks.len());
        for block in &ep.blocks {
            if block.wmode != WriteMode::Horizontal {
                continue;
            }
            let Some(translated) = translations.get(&block.text) else {
                continue;
            };
            for &line_rect in &block.line_rects {
                if line_rect.width() > 0.0 && line_rect.height() > 0.0 {
                    page.add_redact_annotation(line_rect)?;
                }
            }
            translated_blocks.push((block, translated.as_str()));
        }

        if translated_blocks.is_empty() {
            report.drawings_after += page.drawings().map(|d| d.len()).unwrap_or(0);
            report.images_after += page.images().map(|i| i.len()).unwrap_or(0);
            continue;
        }

        page.apply_redactions_with_options(redact_opts)?;

        {
            let mut shape = Shape::new(&mut page)?;
            for (block, translated) in &translated_blocks {
                match insert_fitted_textbox(
                    &mut shape,
                    block,
                    translated,
                    page_bounds,
                    &mut font_pool,
                    config,
                )? {
                    FitOutcome::Exact => {}
                    FitOutcome::Shrunk => report.blocks_shrunk += 1,
                    FitOutcome::Overflowed => report.blocks_overflowed += 1,
                }
                report.blocks_translated += 1;
            }
            shape.commit(&mut doc, true)?;
        }

        report.drawings_after += page.drawings().map(|d| d.len()).unwrap_or(0);
        report.images_after += page.images().map(|i| i.len()).unwrap_or(0);
    }

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let mut write_opts = PdfWriteOptions::default();
    write_opts
        .set_compress(true)
        .set_compress_fonts(true)
        .set_garbage_level(4);

    if config.bilingual {
        let orig_doc = PdfDocument::open(input_path)?;
        let mut bilingual_doc = PdfDocument::new();
        for ep in extracted_pages {
            let sel = PageSelection::Pages(vec![ep.page_index]);
            let orig_opts = InsertPdfOptions {
                source_pages: sel.clone(),
                target: InsertPosition::Append,
                ..Default::default()
            };
            bilingual_doc.insert_pdf(&orig_doc, orig_opts)?;
            let trans_opts = InsertPdfOptions {
                source_pages: sel,
                target: InsertPosition::Append,
                ..Default::default()
            };
            bilingual_doc.insert_pdf(&doc, trans_opts)?;
        }
        bilingual_doc.save_with_options(&output_path.to_string_lossy(), write_opts)?;
    } else {
        doc.save_with_options(&output_path.to_string_lossy(), write_opts)?;
    }

    Ok(report)
}

/// Synchronous convenience wrapper translating a PDF in-place via a [`TextTranslator`].
pub fn translate_pdf_in_place<T: TextTranslator>(
    input_path: &Path,
    output_path: &Path,
    translator: &T,
    config: &PdfTranslateConfig,
) -> Result<PdfTranslateReport> {
    let (_, pages) = extract_document_blocks(input_path, config)?;
    let mut translations: HashMap<String, String> = HashMap::new();

    for ep in &pages {
        for block in &ep.blocks {
            if block.wmode != WriteMode::Horizontal {
                continue;
            }
            if !translations.contains_key(&block.text) {
                let translated = translator.translate(&block.text)?;
                translations.insert(block.text.clone(), translated);
            }
        }
    }

    apply_pdf_translations(input_path, output_path, &pages, &translations, config)
}

/// Renders specified 0-based pages of a PDF to PNG files for visual verification.
pub fn render_pages_to_png(
    pdf_path: &Path,
    out_dir: &Path,
    pages: &[usize],
    prefix: &str,
    scale: f32,
) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(out_dir)?;
    let doc = PdfDocument::open(pdf_path)?;
    let total = doc.page_count()? as usize;
    let ctm = Matrix::new_scale(scale, scale);
    let cs = Colorspace::device_rgb();
    let mut outputs = Vec::new();

    for &idx in pages {
        if idx >= total {
            continue;
        }
        let page = doc.load_pdf_page(idx as i32)?;
        let pixmap = page.to_pixmap(&ctm, &cs, false, true)?;
        let out_file = out_dir.join(format!("{prefix}_page_{:02}.png", idx + 1));
        pixmap.save_as(&out_file.to_string_lossy(), ImageFormat::PNG)?;
        outputs.push(out_file);
    }

    Ok(outputs)
}

/// Flow-based PDF generator powered by MuPDF (used as zero-LibreOffice fallback for `docx_to_pdf`).
/// Renders headings, wrapped paragraphs, bullet lists, and bordered tables cleanly with full
/// Unicode support and literal XML/HTML text fidelity.
pub fn render_elements_to_flow_pdf(elements: &[PdfDocElement], output_path: &Path) -> Result<()> {
    enum PageOp {
        Text {
            rect: Rect,
            wrappable: String,
            fontsize: f32,
            lineheight: f32,
            is_bold: bool,
        },
        TableRow {
            y0: f32,
            row_h: f32,
            num_cols: usize,
            is_header: bool,
            cells: Vec<String>,
        },
    }

    let mut font_pool = FontPool::from_config(&PdfTranslateConfig::default())?;
    let page_w = Size::A4.width;
    let page_h = Size::A4.height;
    let margin = 42.0_f32;
    let usable_w = page_w - 2.0 * margin;
    let max_y = page_h - margin;

    let mut pages: Vec<Vec<PageOp>> = vec![Vec::new()];
    let mut cursor_y = margin;

    for elem in elements {
        match elem {
            PdfDocElement::H1(text)
            | PdfDocElement::H2(text)
            | PdfDocElement::H3(text)
            | PdfDocElement::Bullet(text)
            | PdfDocElement::Paragraph(text) => {
                let (rendered_text, fontsize, is_bold, space_before, space_after) = match elem {
                    PdfDocElement::H1(_) => (text.clone(), 16.0_f32, true, 10.0_f32, 6.0_f32),
                    PdfDocElement::H2(_) => (text.clone(), 13.5_f32, true, 8.0_f32, 5.0_f32),
                    PdfDocElement::H3(_) => (text.clone(), 11.5_f32, true, 6.0_f32, 4.0_f32),
                    PdfDocElement::Bullet(_) => {
                        (format!("• {text}"), 10.5_f32, false, 1.0_f32, 4.0_f32)
                    }
                    PdfDocElement::Paragraph(_) => {
                        (text.clone(), 10.5_f32, false, 0.0_f32, 6.0_f32)
                    }
                    PdfDocElement::Table(_) => unreachable!(),
                };
                if rendered_text.trim().is_empty() {
                    continue;
                }
                let wrappable = prepare_wrappable_text(&rendered_text);
                let lh = 1.28_f32;
                let font = font_pool.select_font_for_text(&wrappable, is_bold);
                let n_lines = font.estimate_wrapped_lines(&wrappable, usable_w, fontsize);
                let block_h = (n_lines as f32) * fontsize * lh + 6.0;

                if cursor_y > margin {
                    cursor_y += space_before;
                }
                if cursor_y + block_h > max_y && cursor_y > margin {
                    pages.push(Vec::new());
                    cursor_y = margin;
                }

                let rect = Rect::new(
                    margin,
                    cursor_y,
                    margin + usable_w,
                    (cursor_y + block_h + fontsize).min(max_y),
                );
                pages.last_mut().unwrap().push(PageOp::Text {
                    rect,
                    wrappable,
                    fontsize,
                    lineheight: lh,
                    is_bold,
                });
                cursor_y += block_h + space_after;
            }
            PdfDocElement::Table(rows) => {
                if rows.is_empty() {
                    continue;
                }
                let num_cols = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
                let col_w = usable_w / num_cols as f32;
                let cell_pad = 4.0_f32;
                let fontsize = 9.5_f32;
                let lh = 1.22_f32;

                for (r_idx, row) in rows.iter().enumerate() {
                    let mut max_lines = 1usize;
                    for cell_txt in row {
                        let w_txt = prepare_wrappable_text(cell_txt);
                        let font = font_pool.select_font_for_text(&w_txt, r_idx == 0);
                        let lns = font.estimate_wrapped_lines(
                            &w_txt,
                            (col_w - 2.0 * cell_pad).max(16.0),
                            fontsize,
                        );
                        max_lines = max_lines.max(lns);
                    }
                    let row_h = (max_lines as f32) * fontsize * lh + 2.0 * cell_pad + 4.0;
                    if cursor_y + row_h > max_y && cursor_y > margin {
                        pages.push(Vec::new());
                        cursor_y = margin;
                    }
                    pages.last_mut().unwrap().push(PageOp::TableRow {
                        y0: cursor_y,
                        row_h,
                        num_cols,
                        is_header: r_idx == 0,
                        cells: row.clone(),
                    });
                    cursor_y += row_h;
                }
                cursor_y += 8.0;
            }
        }
    }

    let mut doc = PdfDocument::new();
    let cell_pad = 4.0_f32;
    for page_ops in pages {
        let mut page = doc.new_page(Size::A4)?;
        let mut shape = Shape::new(&mut page)?;

        for op in page_ops {
            match op {
                PageOp::Text {
                    rect,
                    wrappable,
                    fontsize,
                    lineheight,
                    is_bold,
                } => {
                    let font = font_pool.select_font_for_text(&wrappable, is_bold);
                    let opts = TextboxOptions {
                        fontsize,
                        lineheight,
                        fontname: font.name.to_owned(),
                        fontfile: Some(&font.bytes),
                        fill: Some(PdfColor::rgb(0.08, 0.08, 0.08)),
                        simple: false,
                        align: TextAlign::Left,
                        ..Default::default()
                    };
                    let _ = shape.insert_textbox(rect, &wrappable, &opts)?;
                }
                PageOp::TableRow {
                    y0,
                    row_h,
                    num_cols,
                    is_header,
                    cells,
                } => {
                    let col_w = usable_w / num_cols as f32;
                    for c_idx in 0..num_cols {
                        let x0 = margin + (c_idx as f32) * col_w;
                        let cell_rect = Rect::new(x0, y0, x0 + col_w, y0 + row_h);
                        shape.draw_rect(&cell_rect)?.finish(&FinishOptions {
                            color: Some(PdfColor::rgb(0.65, 0.65, 0.65)),
                            fill: if is_header {
                                Some(PdfColor::rgb(0.93, 0.95, 0.98))
                            } else {
                                None
                            },
                            width: 0.5,
                            ..Default::default()
                        })?;

                        if let Some(cell_txt) = cells.get(c_idx)
                            && !cell_txt.trim().is_empty()
                        {
                            let w_txt = prepare_wrappable_text(cell_txt);
                            let font = font_pool.select_font_for_text(&w_txt, is_header);
                            let inner = Rect::new(
                                cell_rect.x0 + cell_pad,
                                cell_rect.y0 + cell_pad,
                                (cell_rect.x1 - cell_pad).max(cell_rect.x0 + cell_pad + 4.0),
                                (cell_rect.y1 - cell_pad + 2.0).max(cell_rect.y0 + cell_pad + 4.0),
                            );
                            let opts = TextboxOptions {
                                fontsize: 9.5,
                                lineheight: 1.22,
                                fontname: font.name.to_owned(),
                                fontfile: Some(&font.bytes),
                                fill: Some(PdfColor::rgb(0.08, 0.08, 0.08)),
                                simple: false,
                                align: TextAlign::Left,
                                ..Default::default()
                            };
                            let _ = shape.insert_textbox(inner, &w_txt, &opts)?;
                        }
                    }
                }
            }
        }

        shape.commit(&mut doc, true)?;
    }

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let mut write_opts = PdfWriteOptions::default();
    write_opts
        .set_compress(true)
        .set_compress_fonts(true)
        .set_garbage_level(4);
    doc.save_with_options(&output_path.to_string_lossy(), write_opts)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mupdf::Point;
    use rakutrans_llm::PrefixMockTranslator;
    use tempfile::tempdir;

    struct StaticMapTranslator(HashMap<String, String>);

    impl TextTranslator for StaticMapTranslator {
        fn translate(&self, text: &str) -> rakutrans_core::Result<String> {
            Ok(self
                .0
                .get(text)
                .cloned()
                .unwrap_or_else(|| format!("[VI] {text}")))
        }
    }

    #[test]
    fn in_place_pdf_redacts_text_preserves_drawings_and_renders_vietnamese() {
        let dir = tempdir().unwrap();
        let src_pdf = dir.path().join("input.pdf");
        let dst_pdf = dir.path().join("output.pdf");
        let bilingual_pdf = dir.path().join("bilingual.pdf");

        // 1. Build a synthetic PDF with vector box + English text.
        {
            let mut doc = PdfDocument::new();
            let mut page = doc.new_page(Size::A4).unwrap();
            let mut shape = Shape::new(&mut page).unwrap();
            shape
                .draw_rect(&Rect::new(40.0, 40.0, 550.0, 140.0))
                .unwrap()
                .finish(&FinishOptions {
                    color: Some(PdfColor::rgb(0.1, 0.2, 0.8)),
                    fill: Some(PdfColor::rgb(0.92, 0.96, 1.0)),
                    width: 1.5,
                    ..Default::default()
                })
                .unwrap();
            let opts = TextboxOptions {
                fontsize: 16.0,
                fill: Some(PdfColor::rgb(0.0, 0.0, 0.0)),
                ..Default::default()
            };
            shape
                .insert_textbox(
                    Rect::new(56.0, 56.0, 530.0, 125.0),
                    "Quarterly Engineering Architecture Review",
                    &opts,
                )
                .unwrap();
            shape
                .draw_line(Point::new(40.0, 180.0), Point::new(550.0, 180.0))
                .unwrap()
                .finish(&FinishOptions {
                    color: Some(PdfColor::rgb(0.4, 0.4, 0.4)),
                    width: 1.0,
                    ..Default::default()
                })
                .unwrap();
            shape.commit(&mut doc, true).unwrap();
            doc.save(&src_pdf.to_string_lossy()).unwrap();
        }

        // 2. Translate in-place with Vietnamese diacritics (longer than source!).
        let mut map = HashMap::new();
        map.insert(
            "Quarterly Engineering Architecture Review".to_owned(),
            "Đánh giá Kiến trúc Kỹ thuật Hàng quý — Tự động co cỡ chữ và giữ nguyên khung vẽ"
                .to_owned(),
        );
        let translator = StaticMapTranslator(map);

        let report = translate_pdf_in_place(
            &src_pdf,
            &dst_pdf,
            &translator,
            &PdfTranslateConfig::default(),
        )
        .unwrap();

        assert_eq!(report.pages_processed, 1);
        assert_eq!(report.blocks_translated, 1);
        assert!(report.drawings_before >= 2);
        assert_eq!(
            report.drawings_before, report.drawings_after,
            "Vector drawings must be preserved during text-only redaction"
        );

        // Compact Latin/Vietnamese font should keep output compact (< 1.5 MB, not 16 MB!)
        let out_size = std::fs::metadata(&dst_pdf).unwrap().len();
        assert!(
            out_size < 1_500_000,
            "Expected compact Vietnamese PDF (< 1.5 MB), got {out_size} bytes"
        );

        // 3. Re-open translated PDF and confirm original English text is gone and Vietnamese is present.
        let out_doc = PdfDocument::open(dst_pdf.as_path()).unwrap();
        let out_page = out_doc.load_pdf_page(0).unwrap();
        let extracted = out_page
            .to_text_page(mupdf::TextPageFlags::PRESERVE_WHITESPACE)
            .unwrap()
            .to_text()
            .unwrap();
        assert!(
            !extracted.contains("Quarterly"),
            "Original text should be redacted, got: {extracted}"
        );
        assert!(
            extracted.contains("Kiến trúc"),
            "Vietnamese text should be embedded, got: {extracted}"
        );

        // 4. Verify bilingual mode produces 2 interleaved pages (original + translated).
        let bi_cfg = PdfTranslateConfig {
            bilingual: true,
            ..Default::default()
        };
        translate_pdf_in_place(
            &src_pdf,
            &bilingual_pdf,
            &PrefixMockTranslator::new("[VI] "),
            &bi_cfg,
        )
        .unwrap();
        let bi_doc = PdfDocument::open(bilingual_pdf.as_path()).unwrap();
        assert_eq!(bi_doc.page_count().unwrap(), 2);
    }

    #[test]
    fn flow_pdf_renderer_handles_headings_tables_and_xml_literals() {
        let dir = tempdir().unwrap();
        let out_pdf = dir.path().join("flow.pdf");
        let elems = vec![
            PdfDocElement::H1("System Report".to_owned()),
            PdfDocElement::Paragraph("<br>Literal tag <tag>hello</tag> & ampersand".to_owned()),
            PdfDocElement::Table(vec![
                vec!["Col A".to_owned(), "Col B".to_owned()],
                vec!["Row <1> & <br>".to_owned(), "Tiếng Việt OK".to_owned()],
            ]),
        ];
        render_elements_to_flow_pdf(&elems, &out_pdf).unwrap();
        let doc = PdfDocument::open(out_pdf.as_path()).unwrap();
        let txt = doc
            .load_pdf_page(0)
            .unwrap()
            .to_text_page(mupdf::TextPageFlags::PRESERVE_WHITESPACE)
            .unwrap()
            .to_text()
            .unwrap();
        assert!(txt.contains("System Report"));
        assert!(txt.contains("<tag>hello</tag>"));
        assert!(txt.contains("Row <1> & <br>"));
        assert!(txt.contains("Tiếng Việt OK"));
    }
}
