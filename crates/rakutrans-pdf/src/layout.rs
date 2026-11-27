//! PDF layout analysis: vector table-grid detection from `page.drawings()`, per-cell splitting,
//! multi-line paragraph merging, bold heading heuristics, and structured document extraction
//! shared by both in-place translation (P5a) and PDF -> MD/TXT/DOCX conversion (P5b).

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use mupdf::drawing::DrawingItem;
use mupdf::pdf::{PdfDocument, PdfPage};
use mupdf::shape::PdfColor;
use mupdf::{
    Quad, Rect, StructuredTextChar, TextBlockContent, TextCharFlags, TextPageFlags, WriteMode,
};
use regex::Regex;

use crate::fonts::is_cjk_char;
use crate::{ExtractedBlock, Result, should_translate_segment};

static BULLET_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[•●▪◦・\-*]|\d+[.)])\s+").expect("valid bullet regex"));

/// A rectangular table cell detected from vector borders on a PDF page.
#[derive(Debug, Clone)]
pub struct DetectedTable {
    pub bounds: Rect,
    /// Sorted X column dividers (`cols + 1` values).
    pub xs: Vec<f32>,
    /// Sorted Y row dividers (`rows + 1` values).
    pub ys: Vec<f32>,
}

impl DetectedTable {
    pub fn cell_rect(&self, row: usize, col: usize) -> Rect {
        Rect::new(
            self.xs[col],
            self.ys[row],
            self.xs[col + 1],
            self.ys[row + 1],
        )
    }

    pub fn row_count(&self) -> usize {
        self.ys.len().saturating_sub(1)
    }

    pub fn col_count(&self) -> usize {
        self.xs.len().saturating_sub(1)
    }

    /// Finds `(row, col)` containing point `(cx, cy)` if inside this table.
    pub fn locate_point(&self, cx: f32, cy: f32) -> Option<(usize, usize)> {
        if cx < self.bounds.x0 - 1.0
            || cx > self.bounds.x1 + 1.0
            || cy < self.bounds.y0 - 1.0
            || cy > self.bounds.y1 + 1.0
        {
            return None;
        }
        let col = self
            .xs
            .windows(2)
            .position(|w| cx >= w[0] - 1.0 && cx <= w[1] + 1.0)?;
        let row = self
            .ys
            .windows(2)
            .position(|w| cy >= w[0] - 1.0 && cy <= w[1] + 1.0)?;
        Some((row, col))
    }
}

/// High-level structured document element extracted from a PDF page (used by P5b converters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfDocElement {
    H1(String),
    H2(String),
    H3(String),
    Bullet(String),
    Paragraph(String),
    Table(Vec<Vec<String>>),
}

pub(crate) fn extraction_flags() -> TextPageFlags {
    TextPageFlags::PRESERVE_WHITESPACE
        | TextPageFlags::PRESERVE_IMAGES
        | TextPageFlags::ACCURATE_BBOXES
        | TextPageFlags::DEHYPHENATE
}

pub(crate) fn argb_to_pdf_color(argb: u32) -> PdfColor {
    let r = ((argb >> 16) & 0xFF) as f32 / 255.0;
    let g = ((argb >> 8) & 0xFF) as f32 / 255.0;
    let b = (argb & 0xFF) as f32 / 255.0;
    PdfColor::rgb(r, g, b)
}

/// Joins two wrapped lines smartly: de-hyphenates split ASCII words, joins CJK without spaces,
/// and joins Latin/Vietnamese with a single space.
pub fn join_text_pair(prev: &str, curr: &str) -> String {
    if prev.is_empty() {
        return curr.to_owned();
    }
    if curr.is_empty() {
        return prev.to_owned();
    }
    let prev_chars: Vec<char> = prev.chars().collect();
    let first_curr = curr.chars().next().unwrap_or(' ');
    if prev_chars.len() >= 2
        && *prev_chars.last().unwrap() == '-'
        && prev_chars[prev_chars.len() - 2].is_ascii_alphabetic()
        && first_curr.is_ascii_lowercase()
    {
        let stripped: String = prev_chars[..prev_chars.len() - 1].iter().collect();
        return format!("{stripped}{curr}");
    }
    let last_prev = *prev_chars.last().unwrap_or(&' ');
    if is_cjk_char(last_prev) || is_cjk_char(first_curr) {
        format!("{prev}{curr}")
    } else {
        format!("{prev} {curr}")
    }
}

pub fn join_lines_smart(lines: &[String]) -> String {
    let mut out = String::new();
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        out = join_text_pair(&out, trimmed);
    }
    out
}

fn cluster_coords(mut vals: Vec<f32>, tol: f32) -> Vec<f32> {
    if vals.is_empty() {
        return Vec::new();
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mut clusters: Vec<(f32, usize)> = Vec::new();
    for v in vals {
        if let Some((avg, cnt)) = clusters.last_mut()
            && (v - *avg).abs() <= tol
        {
            *avg = (*avg * *cnt as f32 + v) / (*cnt as f32 + 1.0);
            *cnt += 1;
        } else {
            clusters.push((v, 1));
        }
    }
    clusters.into_iter().map(|(avg, _)| avg).collect()
}

/// Detects table grids from axis-aligned vector strokes/rectangles in `page.drawings()`.
pub fn detect_page_tables(page: &PdfPage) -> Vec<DetectedTable> {
    let Ok(drawings) = page.drawings() else {
        return Vec::new();
    };

    // Collect horizontal (y, x0, x1) and vertical (x, y0, y1) ruling segments
    let mut h_segs: Vec<(f32, f32, f32)> = Vec::new();
    let mut v_segs: Vec<(f32, f32, f32)> = Vec::new();

    for d in &drawings {
        for item in &d.items {
            match *item {
                DrawingItem::Line(p0, p1) => {
                    let dx = (p1.x - p0.x).abs();
                    let dy = (p1.y - p0.y).abs();
                    if dy <= 1.2 && dx >= 18.0 {
                        h_segs.push(((p0.y + p1.y) * 0.5, p0.x.min(p1.x), p0.x.max(p1.x)));
                    } else if dx <= 1.2 && dy >= 10.0 {
                        v_segs.push(((p0.x + p1.x) * 0.5, p0.y.min(p1.y), p0.y.max(p1.y)));
                    }
                }
                DrawingItem::Rect { rect, .. } => {
                    let w = rect.width();
                    let h = rect.height();
                    // Thin filled rules (common in Chromium/Notion PDFs!)
                    if h <= 2.5 && w >= 18.0 {
                        h_segs.push(((rect.y0 + rect.y1) * 0.5, rect.x0, rect.x1));
                    } else if w <= 2.5 && h >= 10.0 {
                        v_segs.push(((rect.x0 + rect.x1) * 0.5, rect.y0, rect.y1));
                    } else if w >= 18.0 && h >= 10.0 && d.color.is_some() {
                        // Stroked rectangle contributes 4 edges
                        h_segs.push((rect.y0, rect.x0, rect.x1));
                        h_segs.push((rect.y1, rect.x0, rect.x1));
                        v_segs.push((rect.x0, rect.y0, rect.y1));
                        v_segs.push((rect.x1, rect.y0, rect.y1));
                    }
                }
                _ => {}
            }
        }
    }

    if h_segs.len() < 3 || v_segs.len() < 2 {
        return Vec::new();
    }

    // Group intersecting h_segs & v_segs into connected table components
    let total = h_segs.len() + v_segs.len();
    let mut parent: Vec<usize> = (0..total).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let tol = 3.5_f32;
    let h_len = h_segs.len();
    for (hi, &(hy, hx0, hx1)) in h_segs.iter().enumerate() {
        for (vi, &(vx, vy0, vy1)) in v_segs.iter().enumerate() {
            if vx >= hx0 - tol && vx <= hx1 + tol && hy >= vy0 - tol && hy <= vy1 + tol {
                let rh = find(&mut parent, hi);
                let rv = find(&mut parent, h_len + vi);
                if rh != rv {
                    parent[rh] = rv;
                }
            }
        }
    }

    let mut comp_h: HashMap<usize, Vec<(f32, f32, f32)>> = HashMap::new();
    let mut comp_v: HashMap<usize, Vec<(f32, f32, f32)>> = HashMap::new();
    for (hi, &seg) in h_segs.iter().enumerate() {
        let root = find(&mut parent, hi);
        comp_h.entry(root).or_default().push(seg);
    }
    for (vi, &seg) in v_segs.iter().enumerate() {
        let root = find(&mut parent, h_len + vi);
        comp_v.entry(root).or_default().push(seg);
    }

    let mut tables = Vec::new();
    for (root, hs) in comp_h {
        let Some(vs) = comp_v.get(&root) else {
            continue;
        };
        let xs = cluster_coords(vs.iter().map(|s| s.0).collect(), 3.0);
        let ys = cluster_coords(hs.iter().map(|s| s.0).collect(), 3.0);
        // Require at least 2 columns and 2 rows (3 vertical lines, 3 horizontal lines)
        if xs.len() >= 3 && ys.len() >= 3 {
            let bounds = Rect::new(
                *xs.first().unwrap(),
                *ys.first().unwrap(),
                *xs.last().unwrap(),
                *ys.last().unwrap(),
            );
            if bounds.width() >= 60.0 && bounds.height() >= 24.0 {
                tables.push(DetectedTable { bounds, xs, ys });
            }
        }
    }

    tables.sort_by(|a, b| {
        a.bounds
            .y0
            .total_cmp(&b.bounds.y0)
            .then_with(|| a.bounds.x0.total_cmp(&b.bounds.x0))
    });
    tables
}

fn quad_bounds(q: &Quad) -> Rect {
    let x0 = q.ul.x.min(q.ur.x).min(q.ll.x).min(q.lr.x);
    let y0 = q.ul.y.min(q.ur.y).min(q.ll.y).min(q.lr.y);
    let x1 = q.ul.x.max(q.ur.x).max(q.ll.x).max(q.lr.x);
    let y1 = q.ul.y.max(q.ur.y).max(q.ll.y).max(q.lr.y);
    Rect::new(x0, y0, x1, y1)
}

#[derive(Clone)]
struct LinePiece {
    text: String,
    bounds: Rect,
    font_size: f32,
    argb: u32,
    is_bold: bool,
    wmode: WriteMode,
}

fn build_line_piece_from_chars(
    chars: &[StructuredTextChar],
    wmode: WriteMode,
) -> Option<LinePiece> {
    let raw: String = chars
        .iter()
        .map(|c| if c.ch == '\u{00A0}' { ' ' } else { c.ch })
        .collect();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut union_rect: Option<Rect> = None;
    let mut size_sum = 0.0_f64;
    let mut non_ws = 0usize;
    let mut bold_count = 0usize;
    let mut color_counts: HashMap<u32, usize> = HashMap::new();

    for ch in chars {
        if ch.ch.is_whitespace() {
            continue;
        }
        let r = quad_bounds(&ch.quad);
        union_rect = Some(match union_rect {
            Some(acc) => acc.r#union(&r),
            None => r,
        });
        size_sum += f64::from(ch.size);
        non_ws += 1;
        if ch.flags.contains(TextCharFlags::BOLD) {
            bold_count += 1;
        }
        *color_counts.entry(ch.argb).or_insert(0) += 1;
    }

    let bounds = union_rect?;
    let font_size = if non_ws > 0 {
        (size_sum / non_ws as f64) as f32
    } else {
        11.0
    };
    let argb = color_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map_or(0xFF00_0000, |(a, _)| a);
    let is_bold = non_ws > 0 && bold_count * 2 >= non_ws;

    Some(LinePiece {
        text: trimmed.to_owned(),
        bounds,
        font_size,
        argb,
        is_bold,
        wmode,
    })
}

fn color_distance_small(a: u32, b: u32) -> bool {
    let dr = (((a >> 16) & 0xFF) as i32 - ((b >> 16) & 0xFF) as i32).abs();
    let dg = (((a >> 8) & 0xFF) as i32 - ((b >> 8) & 0xFF) as i32).abs();
    let db = ((a & 0xFF) as i32 - (b & 0xFF) as i32).abs();
    dr + dg + db <= 30
}

fn pieces_to_block(
    pieces: &[LinePiece],
    override_bounds: Option<Rect>,
    body_font_size: f32,
) -> Option<ExtractedBlock> {
    if pieces.is_empty() {
        return None;
    }
    let texts: Vec<String> = pieces.iter().map(|p| p.text.clone()).collect();
    let joined = join_lines_smart(&texts);
    if !should_translate_segment(&joined) {
        return None;
    }

    let mut union_rect = pieces[0].bounds;
    let mut line_rects = Vec::with_capacity(pieces.len());
    let mut size_acc = 0.0_f64;
    let mut weight_acc = 0usize;
    let mut bold_weight = 0usize;
    let mut color_weights: HashMap<u32, usize> = HashMap::new();

    for p in pieces {
        union_rect = union_rect.r#union(&p.bounds);
        line_rects.push(p.bounds);
        let w = p.text.chars().count().max(1);
        size_acc += f64::from(p.font_size) * (w as f64);
        weight_acc += w;
        if p.is_bold {
            bold_weight += w;
        }
        *color_weights.entry(p.argb).or_insert(0) += w;
    }

    let font_size = (size_acc / weight_acc.max(1) as f64) as f32;
    let dominant_argb = color_weights
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map_or(0xFF00_0000, |(a, _)| a);
    // Bold heuristic: explicit BOLD flag OR heading-sized text (>= 1.25x body size for Type3 PDFs)
    let is_bold = (bold_weight * 2 >= weight_acc) || (font_size >= body_font_size * 1.25);

    Some(ExtractedBlock {
        text: joined,
        bounds: override_bounds.unwrap_or(union_rect),
        line_rects,
        font_size,
        color: argb_to_pdf_color(dominant_argb),
        is_bold,
        wmode: pieces[0].wmode,
    })
}

/// Extracts layout-aware translatable blocks from a PDF page:
/// - Splits table rows into per-cell blocks bounded by detected vector cell rects
/// - Merges vertically adjacent body lines into coherent paragraphs
/// - Applies bold heading heuristic (`font_size >= body_font_size * 1.25`)
pub fn extract_page_blocks_with_layout(
    page: &PdfPage,
    body_font_size: f32,
    table_hunt: bool,
) -> Result<Vec<ExtractedBlock>> {
    let tables = if table_hunt {
        detect_page_tables(page)
    } else {
        Vec::new()
    };

    let text_page = page.to_text_page(extraction_flags())?;
    let structured = text_page.structured();

    let mut cell_buckets: HashMap<(usize, usize, usize), Vec<LinePiece>> = HashMap::new();
    let mut free_lines: Vec<LinePiece> = Vec::new();

    for block in structured.blocks {
        let TextBlockContent::Text { lines } = block.content else {
            continue;
        };
        for line in lines {
            if line.text.trim().is_empty() {
                continue;
            }
            if !tables.is_empty() && !line.chars.is_empty() {
                // Partition characters across table cells vs free prose
                let mut per_cell: HashMap<(usize, usize, usize), Vec<StructuredTextChar>> =
                    HashMap::new();
                let mut free_chars: Vec<StructuredTextChar> = Vec::new();

                for ch in line.chars {
                    let cb = quad_bounds(&ch.quad);
                    let cx = (cb.x0 + cb.x1) * 0.5;
                    let cy = (cb.y0 + cb.y1) * 0.5;
                    let mut placed = false;
                    for (t_idx, tbl) in tables.iter().enumerate() {
                        if let Some((r, c)) = tbl.locate_point(cx, cy) {
                            per_cell.entry((t_idx, r, c)).or_default().push(ch.clone());
                            placed = true;
                            break;
                        }
                    }
                    if !placed {
                        free_chars.push(ch);
                    }
                }

                for (key, chs) in per_cell {
                    if let Some(piece) = build_line_piece_from_chars(&chs, line.wmode) {
                        cell_buckets.entry(key).or_default().push(piece);
                    }
                }
                if let Some(piece) = build_line_piece_from_chars(&free_chars, line.wmode) {
                    free_lines.push(piece);
                }
            } else if let Some(piece) = build_line_piece_from_chars(&line.chars, line.wmode) {
                free_lines.push(piece);
            }
        }
    }

    let mut blocks: Vec<ExtractedBlock> = Vec::new();

    // 1. Emit per-cell table blocks with inner-cell padding bounds
    let mut cell_keys: Vec<(usize, usize, usize)> = cell_buckets.keys().copied().collect();
    cell_keys.sort_unstable();
    for key in cell_keys {
        let (t_idx, r, c) = key;
        if let Some(mut pieces) = cell_buckets.remove(&key) {
            pieces.sort_by(|a, b| {
                a.bounds
                    .y0
                    .total_cmp(&b.bounds.y0)
                    .then_with(|| a.bounds.x0.total_cmp(&b.bounds.x0))
            });
            let cell_r = tables[t_idx].cell_rect(r, c);
            let pad = 2.0_f32;
            let padded = Rect::new(
                cell_r.x0 + pad,
                cell_r.y0 + pad,
                (cell_r.x1 - pad).max(cell_r.x0 + pad + 4.0),
                (cell_r.y1 - pad).max(cell_r.y0 + pad + 4.0),
            );
            if let Some(blk) = pieces_to_block(&pieces, Some(padded), body_font_size) {
                blocks.push(blk);
            }
        }
    }

    // 2. Sort free lines in reading order and merge adjacent paragraph lines
    free_lines.sort_by(|a, b| {
        let ya = (a.bounds.y0 * 2.0).round() / 2.0;
        let yb = (b.bounds.y0 * 2.0).round() / 2.0;
        ya.total_cmp(&yb)
            .then_with(|| a.bounds.x0.total_cmp(&b.bounds.x0))
    });

    let line_gap_limit = (body_font_size * 0.65).max(6.5);
    let mut grouped: Vec<Vec<LinePiece>> = Vec::new();

    for piece in free_lines {
        let can_merge = if let Some(prev_group) = grouped.last()
            && let Some(prev) = prev_group.last()
        {
            let v_gap = piece.bounds.y0 - prev.bounds.y1;
            let x_diff = (piece.bounds.x0 - prev.bounds.x0).abs();
            let size_diff = (piece.font_size - prev.font_size).abs();
            let is_heading = prev.font_size >= body_font_size * 1.25;
            let starts_bullet = BULLET_START_RE.is_match(&piece.text);
            let horiz_overlap =
                piece.bounds.x0 < prev.bounds.x1 && prev.bounds.x0 < piece.bounds.x1;

            piece.wmode == prev.wmode
                && piece.wmode == WriteMode::Horizontal
                && !is_heading
                && !starts_bullet
                && x_diff <= 14.0
                && horiz_overlap
                && (-1.5..=line_gap_limit).contains(&v_gap)
                && size_diff <= 1.2
                && piece.is_bold == prev.is_bold
                && color_distance_small(piece.argb, prev.argb)
        } else {
            false
        };

        if can_merge {
            grouped.last_mut().unwrap().push(piece);
        } else {
            grouped.push(vec![piece]);
        }
    }

    for grp in grouped {
        if let Some(blk) = pieces_to_block(&grp, None, body_font_size) {
            blocks.push(blk);
        }
    }

    blocks.sort_by(|a, b| {
        a.bounds
            .y0
            .total_cmp(&b.bounds.y0)
            .then_with(|| a.bounds.x0.total_cmp(&b.bounds.x0))
    });

    Ok(blocks)
}

/// Computes character-weighted modal body font size across all pages of a PDF.
pub fn compute_document_body_font_size(doc: &PdfDocument) -> Result<f32> {
    let page_count = doc.page_count()? as usize;
    let mut size_weights: HashMap<i32, usize> = HashMap::new();

    for idx in 0..page_count {
        let page = doc.load_pdf_page(idx as i32)?;
        let tp = page.to_text_page(extraction_flags())?;
        let st = tp.structured();
        for block in st.blocks {
            if let TextBlockContent::Text { lines } = block.content {
                for line in lines {
                    for ch in line.chars {
                        if !ch.ch.is_whitespace() {
                            let bucket = (ch.size * 10.0).round() as i32;
                            *size_weights.entry(bucket).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
    }

    Ok(size_weights
        .into_iter()
        .max_by_key(|(_, w)| *w)
        .map_or(11.0, |(bucket, _)| bucket as f32 / 10.0))
}

/// Extracts structured document elements (`H1`/`H2`/`H3`/`Bullet`/`Paragraph`/`Table`) per page
/// in vertical reading order for PDF -> Markdown / Text / DOCX conversions.
pub fn extract_pdf_structured_elements(path: &Path) -> Result<Vec<Vec<PdfDocElement>>> {
    let doc = PdfDocument::open(path)?;
    let body_size = compute_document_body_font_size(&doc)?;
    let page_count = doc.page_count()? as usize;
    let mut all_pages = Vec::with_capacity(page_count);

    for idx in 0..page_count {
        let page = doc.load_pdf_page(idx as i32)?;
        let tables = detect_page_tables(&page);
        let tp = page.to_text_page(extraction_flags())?;
        let st = tp.structured();

        let mut table_cells: Vec<Vec<Vec<Vec<LinePiece>>>> = tables
            .iter()
            .map(|t| vec![vec![Vec::new(); t.col_count()]; t.row_count()])
            .collect();
        let mut free_lines: Vec<LinePiece> = Vec::new();

        for block in st.blocks {
            let TextBlockContent::Text { lines } = block.content else {
                continue;
            };
            for line in lines {
                if line.text.trim().is_empty() {
                    continue;
                }
                if !tables.is_empty() && !line.chars.is_empty() {
                    let mut per_cell: HashMap<(usize, usize, usize), Vec<StructuredTextChar>> =
                        HashMap::new();
                    let mut free_chars: Vec<StructuredTextChar> = Vec::new();
                    for ch in line.chars {
                        let cb = quad_bounds(&ch.quad);
                        let cx = (cb.x0 + cb.x1) * 0.5;
                        let cy = (cb.y0 + cb.y1) * 0.5;
                        let mut placed = false;
                        for (t_idx, tbl) in tables.iter().enumerate() {
                            if let Some((r, c)) = tbl.locate_point(cx, cy) {
                                per_cell.entry((t_idx, r, c)).or_default().push(ch.clone());
                                placed = true;
                                break;
                            }
                        }
                        if !placed {
                            free_chars.push(ch);
                        }
                    }
                    for ((t_idx, r, c), chs) in per_cell {
                        if let Some(piece) = build_line_piece_from_chars(&chs, line.wmode) {
                            table_cells[t_idx][r][c].push(piece);
                        }
                    }
                    if let Some(piece) = build_line_piece_from_chars(&free_chars, line.wmode) {
                        free_lines.push(piece);
                    }
                } else if let Some(piece) = build_line_piece_from_chars(&line.chars, line.wmode) {
                    free_lines.push(piece);
                }
            }
        }

        let mut positioned: Vec<(f32, f32, PdfDocElement)> = Vec::new();

        // Emit detected non-empty tables
        for (t_idx, tbl) in tables.iter().enumerate() {
            let mut rows: Vec<Vec<String>> = Vec::new();
            for row_cells in &mut table_cells[t_idx] {
                let mut row_strs = Vec::with_capacity(row_cells.len());
                for cell_pieces in row_cells.iter_mut() {
                    cell_pieces.sort_by(|a, b| a.bounds.y0.total_cmp(&b.bounds.y0));
                    let lines: Vec<String> = cell_pieces.iter().map(|p| p.text.clone()).collect();
                    row_strs.push(join_lines_smart(&lines));
                }
                if row_strs.iter().any(|s| !s.is_empty()) {
                    rows.push(row_strs);
                }
            }
            if rows.len() >= 2 || (rows.len() == 1 && rows[0].len() >= 2) {
                positioned.push((tbl.bounds.y0, tbl.bounds.x0, PdfDocElement::Table(rows)));
            }
        }

        // Group free lines into paragraphs/headings/bullets
        free_lines.sort_by(|a, b| {
            let ya = (a.bounds.y0 * 2.0).round() / 2.0;
            let yb = (b.bounds.y0 * 2.0).round() / 2.0;
            ya.total_cmp(&yb)
                .then_with(|| a.bounds.x0.total_cmp(&b.bounds.x0))
        });

        let line_gap_limit = (body_size * 0.65).max(6.5);
        let mut grouped: Vec<Vec<LinePiece>> = Vec::new();
        for piece in free_lines {
            let can_merge = if let Some(prev_grp) = grouped.last()
                && let Some(prev) = prev_grp.last()
            {
                let v_gap = piece.bounds.y0 - prev.bounds.y1;
                let x_diff = (piece.bounds.x0 - prev.bounds.x0).abs();
                let size_diff = (piece.font_size - prev.font_size).abs();
                !BULLET_START_RE.is_match(&piece.text)
                    && x_diff <= 14.0
                    && (-1.5..=line_gap_limit).contains(&v_gap)
                    && size_diff <= 1.2
            } else {
                false
            };
            if can_merge {
                grouped.last_mut().unwrap().push(piece);
            } else {
                grouped.push(vec![piece]);
            }
        }

        for grp in grouped {
            let texts: Vec<String> = grp.iter().map(|p| p.text.clone()).collect();
            let joined = join_lines_smart(&texts);
            if joined.is_empty() {
                continue;
            }
            let y0 = grp[0].bounds.y0;
            let x0 = grp[0].bounds.x0;
            let total_w: usize = grp.iter().map(|p| p.text.chars().count().max(1)).sum();
            let avg_sz: f32 = (grp
                .iter()
                .map(|p| f64::from(p.font_size) * (p.text.chars().count().max(1) as f64))
                .sum::<f64>()
                / total_w.max(1) as f64) as f32;
            let is_bold = grp
                .iter()
                .filter(|p| p.is_bold)
                .map(|p| p.text.chars().count().max(1))
                .sum::<usize>()
                * 2
                >= total_w;

            let elem = if BULLET_START_RE.is_match(&joined) {
                let clean = BULLET_START_RE.replace(&joined, "").trim().to_owned();
                PdfDocElement::Bullet(clean)
            } else if avg_sz >= body_size * 1.55 && joined.chars().count() < 200 {
                PdfDocElement::H1(joined)
            } else if avg_sz >= body_size * 1.25 && joined.chars().count() < 200 {
                PdfDocElement::H2(joined)
            } else if (avg_sz >= body_size * 1.1
                || (is_bold
                    && joined.chars().count() < 100
                    && !joined.ends_with(['.', '。', '!', '?'])))
                && grp.len() <= 2
            {
                PdfDocElement::H3(joined)
            } else {
                PdfDocElement::Paragraph(joined)
            };

            positioned.push((y0, x0, elem));
        }

        positioned.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        all_pages.push(positioned.into_iter().map(|(_, _, el)| el).collect());
    }

    Ok(all_pages)
}
