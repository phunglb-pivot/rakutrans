//! Document format conversions:
//! - PDF -> Markdown / Text / Word (`.docx`)
//! - Word (`.docx`) <-> Markdown, Word -> Text / PDF (LibreOffice + MuPDF fallback)
//! - PowerPoint (`.pptx`) -> Markdown / Text
//! - Plain Text (`.txt`) -> Markdown / Word (`.docx`)

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use ooxml_patch::{
    DRAWING_NS, PRES_NS, REL_NS, WORD_NS, extract_direct_text, find_direct_child,
    find_direct_children, get_attr, is_element_named, parse_relationships, parse_xml,
    read_archive_entry, read_matching_entries, resolve_rel_target,
};
use rakutrans_core::{
    RakuTransError, Result, get_unique_output_path, read_text_file_auto_encoding,
};
use rakutrans_formats::{is_code_fence_close, is_md_table_line, match_code_fence_open};
use rakutrans_pdf::{PdfDocElement, extract_pdf_structured_elements, render_elements_to_flow_pdf};
use regex::Regex;
use tokio_util::sync::CancellationToken;
use xot::{Node, Xot};

use crate::ooxml_writers::{DocxBlock, write_docx_document};
use crate::tabular::{
    escape_md_cell, is_md_separator_row, render_markdown_table, split_md_table_row,
};

pub const SOFFICE_TIMEOUT_SECONDS: f64 = 90.0;
pub const SOFFICE_MAX_TIMEOUT_SECONDS: f64 = 600.0;
pub const SOFFICE_TIMEOUT_PER_MB_SECONDS: f64 = 15.0;

static MD_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.*)$").expect("valid heading regex"));
static MD_BULLET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[-*+]\s+").expect("valid bullet regex"));

const SOFFICE_CANDIDATE_PATHS: &[&str] = &[
    "/Applications/LibreOffice.app/Contents/MacOS/soffice",
    "/opt/homebrew/bin/soffice",
    "/usr/local/bin/soffice",
    "/usr/bin/soffice",
    "/usr/bin/libreoffice",
    r"C:\Program Files\LibreOffice\program\soffice.exe",
    r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
];

// ============================================================================
// PDF -> Markdown / Text / DOCX
// ============================================================================

/// Converts PDF to clean structured Markdown using MuPDF layout & table extraction.
pub fn pdf_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PDF file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let pages =
        extract_pdf_structured_elements(src).map_err(|e| RakuTransError::Other(e.to_string()))?;

    let mut has_h1 = false;
    let mut page_chunks = Vec::new();
    for elems in pages {
        if elems.is_empty() {
            continue;
        }
        let mut p_out = Vec::new();
        for elem in elems {
            match elem {
                PdfDocElement::H1(t) => {
                    has_h1 = true;
                    p_out.push(format!("# {t}\n"));
                }
                PdfDocElement::H2(t) => p_out.push(format!("## {t}\n")),
                PdfDocElement::H3(t) => p_out.push(format!("### {t}\n")),
                PdfDocElement::Bullet(t) => p_out.push(format!("- {t}")),
                PdfDocElement::Paragraph(t) => p_out.push(format!("{t}\n")),
                PdfDocElement::Table(rows) if !rows.is_empty() => {
                    let escaped: Vec<Vec<String>> = rows
                        .iter()
                        .map(|r| r.iter().map(|c| escape_md_cell(c)).collect())
                        .collect();
                    p_out.extend(render_markdown_table(&escaped, true));
                    p_out.push(String::new());
                }
                PdfDocElement::Table(_) => {}
            }
        }
        let joined = p_out.join("\n").trim().to_owned();
        if !joined.is_empty() {
            page_chunks.push(joined);
        }
    }

    let mut md_lines = Vec::new();
    if !has_h1 {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document");
        md_lines.push(format!("# {stem}\n"));
    }
    md_lines.push(page_chunks.join("\n\n"));

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", md_lines.join("\n").trim()))?;
    Ok(out_file)
}

/// Converts PDF to clean plain text with unwrapped lines and page dividers.
pub fn pdf_to_text(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PDF file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("txt")),
    };

    let pages =
        extract_pdf_structured_elements(src).map_err(|e| RakuTransError::Other(e.to_string()))?;

    let mut pages_text = Vec::new();
    for (idx, elems) in pages.into_iter().enumerate() {
        let mut lines_out = Vec::new();
        for elem in elems {
            match elem {
                PdfDocElement::Table(rows) => {
                    for row in rows {
                        lines_out.push(row.join("\t"));
                    }
                }
                PdfDocElement::Bullet(t) => lines_out.push(format!("- {t}")),
                PdfDocElement::H1(t)
                | PdfDocElement::H2(t)
                | PdfDocElement::H3(t)
                | PdfDocElement::Paragraph(t) => lines_out.push(t),
            }
        }
        let body = lines_out.join("\n\n").trim().to_owned();
        pages_text.push(format!("--- Page {} ---\n{body}", idx + 1));
    }

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", pages_text.join("\n\n").trim()))?;
    Ok(out_file)
}

/// Converts PDF to an editable Microsoft Word (`.docx`) document via MuPDF layout extraction.
pub fn pdf_to_docx(
    src: &Path,
    output_path: Option<&Path>,
    cancel: Option<&CancellationToken>,
) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PDF file not found: {}", src.display()),
        )));
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RakuTransError::Cancelled);
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("docx")),
    };

    let pages =
        extract_pdf_structured_elements(src).map_err(|e| RakuTransError::Other(e.to_string()))?;

    let mut blocks = Vec::new();
    for (page_idx, elems) in pages.into_iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RakuTransError::Cancelled);
        }
        if page_idx > 0 {
            blocks.push(DocxBlock::PageBreak);
        }
        for elem in elems {
            match elem {
                PdfDocElement::H1(t) => blocks.push(DocxBlock::Heading { level: 1, text: t }),
                PdfDocElement::H2(t) => blocks.push(DocxBlock::Heading { level: 2, text: t }),
                PdfDocElement::H3(t) => blocks.push(DocxBlock::Heading { level: 3, text: t }),
                PdfDocElement::Bullet(t) => blocks.push(DocxBlock::Bullet(t)),
                PdfDocElement::Paragraph(t) => blocks.push(DocxBlock::Paragraph(t)),
                PdfDocElement::Table(rows) if !rows.is_empty() => {
                    blocks.push(DocxBlock::Table(rows));
                }
                PdfDocElement::Table(_) => {}
            }
        }
    }

    write_docx_document(&blocks, &out_file)?;
    Ok(out_file)
}

// ============================================================================
// DOCX Reading Helpers (Preserving Order across Paragraphs, Tables, SDT, Textboxes)
// ============================================================================

enum ParsedDocxItem {
    Paragraph { style: String, text: String },
    Table(Vec<Vec<String>>),
}

fn extract_docx_p_text(xot: &Xot, p_node: Node) -> String {
    fn walk(xot: &Xot, node: Node, out: &mut String) {
        for ch in xot.children(node) {
            let Some(el) = xot.element(ch) else {
                continue;
            };
            let (local, ns) = xot.name_ns_str(el.name());
            if ns == WORD_NS && (local == "txbxContent" || local == "p") {
                continue;
            }
            if ns == WORD_NS && local == "t" {
                out.push_str(&extract_direct_text(xot, ch));
            } else if ns == WORD_NS && local == "tab" {
                out.push('\t');
            } else if ns == WORD_NS && local == "br" {
                out.push('\n');
            } else {
                walk(xot, ch, out);
            }
        }
    }
    let mut out = String::new();
    walk(xot, p_node, &mut out);
    out
}

fn extract_docx_p_style(xot: &Xot, p_node: Node) -> String {
    find_direct_child(xot, p_node, WORD_NS, "pPr")
        .and_then(|ppr| find_direct_child(xot, ppr, WORD_NS, "pStyle"))
        .and_then(|st| get_attr(xot, st, Some(WORD_NS), "val"))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn extract_docx_table_rows(xot: &Xot, tbl_node: Node) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for tr in find_direct_children(xot, tbl_node, WORD_NS, "tr") {
        let mut row_cells = Vec::new();
        for tc in find_direct_children(xot, tr, WORD_NS, "tc") {
            let tc_pr = find_direct_child(xot, tc, WORD_NS, "tcPr");
            // Check vertical merge continuation (<w:vMerge/> without val="restart")
            let is_vmerge_cont = tc_pr
                .and_then(|pr| find_direct_child(xot, pr, WORD_NS, "vMerge"))
                .is_some_and(|vm| {
                    get_attr(xot, vm, Some(WORD_NS), "val").as_deref() != Some("restart")
                });
            let grid_span = tc_pr
                .and_then(|pr| find_direct_child(xot, pr, WORD_NS, "gridSpan"))
                .and_then(|gs| get_attr(xot, gs, Some(WORD_NS), "val"))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);

            if is_vmerge_cont {
                row_cells.push(String::new());
            } else {
                let p_texts: Vec<String> = find_direct_children(xot, tc, WORD_NS, "p")
                    .into_iter()
                    .map(|p| extract_docx_p_text(xot, p).trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                row_cells.push(p_texts.join("\n"));
            }
            // Emit empty placeholders for horizontally spanned continuation columns (no duplicate text!)
            for _ in 1..grid_span {
                row_cells.push(String::new());
            }
        }
        if !row_cells.is_empty() {
            rows.push(row_cells);
        }
    }
    rows
}

fn parse_docx_body_items(src: &Path) -> Result<Vec<ParsedDocxItem>> {
    let doc_bytes = read_archive_entry(src, "word/document.xml")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
        .ok_or_else(|| RakuTransError::InvalidInput("Missing word/document.xml".to_owned()))?;
    let (xot, doc) = parse_xml(&doc_bytes, "word/document.xml")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
    let root = xot
        .document_element(doc)
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
    let Some(body) = find_direct_child(&xot, root, WORD_NS, "body") else {
        return Ok(Vec::new());
    };

    let mut seen: HashSet<Node> = HashSet::new();
    let mut items: Vec<ParsedDocxItem> = Vec::new();

    fn walk(xot: &Xot, container: Node, seen: &mut HashSet<Node>, items: &mut Vec<ParsedDocxItem>) {
        for child in xot.children(container) {
            if is_element_named(xot, child, WORD_NS, "p") {
                if seen.insert(child) {
                    items.push(ParsedDocxItem::Paragraph {
                        style: extract_docx_p_style(xot, child),
                        text: extract_docx_p_text(xot, child),
                    });
                }
                for desc in xot.descendants(child) {
                    if is_element_named(xot, desc, WORD_NS, "txbxContent") {
                        for tb_p in xot.descendants(desc) {
                            if is_element_named(xot, tb_p, WORD_NS, "p") && seen.insert(tb_p) {
                                items.push(ParsedDocxItem::Paragraph {
                                    style: extract_docx_p_style(xot, tb_p),
                                    text: extract_docx_p_text(xot, tb_p),
                                });
                            }
                        }
                    }
                }
            } else if is_element_named(xot, child, WORD_NS, "tbl") {
                if seen.insert(child) {
                    let rows = extract_docx_table_rows(xot, child);
                    if !rows.is_empty() {
                        items.push(ParsedDocxItem::Table(rows));
                    }
                }
            } else if is_element_named(xot, child, WORD_NS, "sdt") {
                if let Some(content) = find_direct_child(xot, child, WORD_NS, "sdtContent") {
                    walk(xot, content, seen, items);
                }
            } else if is_element_named(xot, child, WORD_NS, "sdtContent")
                || is_element_named(xot, child, WORD_NS, "txbxContent")
            {
                walk(xot, child, seen, items);
            }
        }
    }

    walk(&xot, body, &mut seen, &mut items);
    Ok(items)
}

// ============================================================================
// DOCX -> Markdown / Text / PDF
// ============================================================================

/// Converts Microsoft Word (`.docx`) to GitHub Flavored Markdown preserving block reading order.
pub fn docx_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Word document not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let items = parse_docx_body_items(src)?;
    let has_top_heading = items
        .iter()
        .filter_map(|it| match it {
            ParsedDocxItem::Paragraph { style, text } => Some((style, text)),
            _ => None,
        })
        .take(3)
        .any(|(style, text)| {
            !text.trim().is_empty()
                && (style.contains("heading1")
                    || style.contains("heading 1")
                    || style.contains("title"))
        });

    let mut md_lines = Vec::new();
    if !has_top_heading {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document");
        md_lines.push(format!("# {stem}\n"));
    }

    for item in items {
        match item {
            ParsedDocxItem::Paragraph { style, text } => {
                let txt = text.trim();
                if txt.is_empty() {
                    continue;
                }
                if style.contains("title") {
                    md_lines.push(format!("# {txt}\n"));
                } else if style.contains("heading1") || style.contains("heading 1") {
                    md_lines.push(if has_top_heading {
                        format!("# {txt}\n")
                    } else {
                        format!("## {txt}\n")
                    });
                } else if style.contains("heading2") || style.contains("heading 2") {
                    md_lines.push(if has_top_heading {
                        format!("## {txt}\n")
                    } else {
                        format!("### {txt}\n")
                    });
                } else if style.contains("heading3") || style.contains("heading 3") {
                    md_lines.push(if has_top_heading {
                        format!("### {txt}\n")
                    } else {
                        format!("#### {txt}\n")
                    });
                } else if style.contains("heading4") || style.contains("heading 4") {
                    md_lines.push(if has_top_heading {
                        format!("#### {txt}\n")
                    } else {
                        format!("##### {txt}\n")
                    });
                } else if style.contains("listbullet") || style.contains("list bullet") {
                    md_lines.push(format!("- {txt}"));
                } else {
                    md_lines.push(format!("{txt}\n"));
                }
            }
            ParsedDocxItem::Table(rows) => {
                let escaped: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|c| escape_md_cell(c)).collect())
                    .collect();
                md_lines.extend(render_markdown_table(&escaped, true));
                md_lines.push(String::new());
            }
        }
    }

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", md_lines.join("\n").trim()))?;
    Ok(out_file)
}

/// Converts Microsoft Word (`.docx`) to plain text preserving document order.
pub fn docx_to_text(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Word document not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("txt")),
    };

    let mut texts = Vec::new();
    for item in parse_docx_body_items(src)? {
        match item {
            ParsedDocxItem::Paragraph { text, .. } => {
                let t = text.trim();
                if !t.is_empty() {
                    texts.push(t.to_owned());
                }
            }
            ParsedDocxItem::Table(rows) => {
                for row in rows {
                    let row_text = row
                        .iter()
                        .map(|c| c.trim())
                        .filter(|c| !c.is_empty())
                        .collect::<Vec<_>>()
                        .join("\t");
                    if !row_text.is_empty() {
                        texts.push(row_text);
                    }
                }
            }
        }
    }

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", texts.join("\n\n").trim()))?;
    Ok(out_file)
}

/// Locates the LibreOffice `soffice` executable across PATH and standard OS install paths.
pub fn find_soffice_binary() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        let exe_names: &[&str] = if cfg!(windows) {
            &["soffice.exe", "soffice.com", "libreoffice.exe"]
        } else {
            &["soffice", "libreoffice"]
        };
        for dir in std::env::split_paths(&path_var) {
            for name in exe_names {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    for raw in SOFFICE_CANDIDATE_PATHS {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Scales LibreOffice PDF export timeout with input DOCX size (`90s..=600s`).
pub fn compute_soffice_timeout(src_path: &Path) -> f64 {
    let size_mb = std::fs::metadata(src_path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    (SOFFICE_TIMEOUT_SECONDS + size_mb * SOFFICE_TIMEOUT_PER_MB_SECONDS)
        .clamp(SOFFICE_TIMEOUT_SECONDS, SOFFICE_MAX_TIMEOUT_SECONDS)
}

fn convert_docx_with_soffice(
    soffice: &Path,
    src: &Path,
    out_file: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<bool> {
    let timeout = Duration::from_secs_f64(compute_soffice_timeout(src));
    let tmp_dir = tempfile::tempdir()?;

    let mut child = Command::new(soffice)
        .arg("--headless")
        .arg("--convert-to")
        .arg("pdf")
        .arg("--outdir")
        .arg(tmp_dir.path())
        .arg(src)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;

    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RakuTransError::Cancelled);
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Ok(false);
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
    let gen_pdf = tmp_dir.path().join(format!("{stem}.pdf"));
    if gen_pdf.is_file() {
        if let Some(parent) = out_file.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&gen_pdf, out_file)?;
        return Ok(true);
    }
    Ok(false)
}

/// Converts Microsoft Word (`.docx`) to PDF using optional LibreOffice headless (`soffice`)
/// with a built-in pure-Rust MuPDF flow renderer fallback (zero external dependencies required).
pub fn docx_to_pdf(
    src: &Path,
    output_path: Option<&Path>,
    cancel: Option<&CancellationToken>,
) -> Result<PathBuf> {
    docx_to_pdf_with_options(src, output_path, cancel, true)
}

/// Internal/testable variant allowing disabling `soffice` to exercise the MuPDF fallback directly.
pub fn docx_to_pdf_with_options(
    src: &Path,
    output_path: Option<&Path>,
    cancel: Option<&CancellationToken>,
    try_soffice: bool,
) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Word document not found: {}", src.display()),
        )));
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RakuTransError::Cancelled);
    }

    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("pdf")),
    };

    if try_soffice
        && let Some(soffice) = find_soffice_binary()
        && convert_docx_with_soffice(&soffice, src, &out_file, cancel)?
    {
        return Ok(out_file);
    }

    // Built-in MuPDF flow renderer fallback (handles Unicode/Vietnamese/CJK + literal XML/HTML safely)
    let items = parse_docx_body_items(src)?;
    let mut elements = Vec::with_capacity(items.len());
    for item in items {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RakuTransError::Cancelled);
        }
        match item {
            ParsedDocxItem::Paragraph { style, text } => {
                let txt = text.trim();
                if txt.is_empty() {
                    continue;
                }
                if style.contains("title")
                    || style.contains("heading1")
                    || style.contains("heading 1")
                {
                    elements.push(PdfDocElement::H1(txt.to_owned()));
                } else if style.contains("heading2") || style.contains("heading 2") {
                    elements.push(PdfDocElement::H2(txt.to_owned()));
                } else if style.contains("heading3") || style.contains("heading 3") {
                    elements.push(PdfDocElement::H3(txt.to_owned()));
                } else if style.contains("listbullet") || style.contains("list bullet") {
                    elements.push(PdfDocElement::Bullet(txt.to_owned()));
                } else {
                    elements.push(PdfDocElement::Paragraph(txt.to_owned()));
                }
            }
            ParsedDocxItem::Table(rows) => {
                elements.push(PdfDocElement::Table(rows));
            }
        }
    }

    render_elements_to_flow_pdf(&elements, &out_file)
        .map_err(|e| RakuTransError::Other(e.to_string()))?;
    Ok(out_file)
}

// ============================================================================
// Markdown & Plain Text -> DOCX / Markdown
// ============================================================================

/// Converts Markdown (`.md`) to a styled Word (`.docx`) document.
pub fn markdown_to_docx(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Markdown file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("docx")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut blocks = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw_line = lines[idx];
        let stripped = raw_line.trim();
        if stripped.is_empty() {
            idx += 1;
            continue;
        }

        if let Some((fc, fl)) = match_code_fence_open(raw_line) {
            let mut code_lines = Vec::new();
            idx += 1;
            while idx < lines.len() && !is_code_fence_close(lines[idx], fc, fl) {
                code_lines.push(lines[idx]);
                idx += 1;
            }
            if idx < lines.len() {
                idx += 1;
            }
            if !code_lines.is_empty() {
                blocks.push(DocxBlock::Code(code_lines.join("\n")));
            }
            continue;
        }

        if let Some(caps) = MD_HEADING_RE.captures(stripped) {
            let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(1).min(4) as u8;
            let text = caps
                .get(2)
                .map(|m| m.as_str().trim().to_owned())
                .unwrap_or_default();
            blocks.push(DocxBlock::Heading { level, text });
            idx += 1;
            continue;
        }

        if is_md_table_line(stripped) {
            let mut table_lines = Vec::new();
            while idx < lines.len() && is_md_table_line(lines[idx]) {
                table_lines.push(lines[idx].trim());
                idx += 1;
            }
            let mut parsed_rows = Vec::new();
            for (t_idx, tl) in table_lines.iter().enumerate() {
                let cells = split_md_table_row(tl);
                if !is_md_separator_row(&cells, t_idx) {
                    parsed_rows.push(cells);
                }
            }
            if !parsed_rows.is_empty() {
                blocks.push(DocxBlock::Table(parsed_rows));
            }
            continue;
        }

        if MD_BULLET_RE.is_match(stripped) {
            let item_text = MD_BULLET_RE.replace(stripped, "").trim().to_owned();
            blocks.push(DocxBlock::Bullet(item_text));
            idx += 1;
            continue;
        }

        blocks.push(DocxBlock::Paragraph(stripped.to_owned()));
        idx += 1;
    }

    write_docx_document(&blocks, &out_file)?;
    Ok(out_file)
}

/// Converts Plain Text (`.txt`) to Word (`.docx`) literally without Markdown heuristics.
pub fn text_to_docx(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Text file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("docx")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let mut blocks = Vec::new();
    for para in content.split("\n\n") {
        let cleaned = para.trim_matches(['\r', '\n']);
        if !cleaned.trim().is_empty() {
            blocks.push(DocxBlock::Paragraph(cleaned.to_owned()));
        }
    }

    write_docx_document(&blocks, &out_file)?;
    Ok(out_file)
}

/// Converts Plain Text (`.txt`) to Markdown (`.md`).
pub fn text_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Text file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("notes");
    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("# {stem}\n\n{}\n", content.trim()))?;
    Ok(out_file)
}

// ============================================================================
// PPTX -> Markdown / Text
// ============================================================================

struct ParsedSlide {
    shapes: Vec<ParsedSlideShape>,
    notes: String,
}

enum ParsedSlideShape {
    Text {
        is_title: bool,
        paragraphs: Vec<String>,
    },
    Table(Vec<Vec<String>>),
}

fn extract_a_p_text(xot: &Xot, p_node: Node) -> String {
    let mut out = String::new();
    for ch in xot.children(p_node) {
        if is_element_named(xot, ch, DRAWING_NS, "r") {
            if let Some(t) = find_direct_child(xot, ch, DRAWING_NS, "t") {
                out.push_str(&extract_direct_text(xot, t).replace('\x0b', "\n"));
            }
        } else if is_element_named(xot, ch, DRAWING_NS, "br") {
            out.push('\n');
        }
    }
    out
}

fn is_title_shape(xot: &Xot, sp_node: Node) -> bool {
    find_direct_child(xot, sp_node, PRES_NS, "nvSpPr")
        .and_then(|nv| find_direct_child(xot, nv, PRES_NS, "nvPr"))
        .and_then(|nvp| find_direct_child(xot, nvp, PRES_NS, "ph"))
        .and_then(|ph| get_attr(xot, ph, None, "type"))
        .is_some_and(|t| t == "title" || t == "ctrTitle")
}

fn parse_pptx_slides(src: &Path) -> Result<Vec<ParsedSlide>> {
    let all_entries = read_matching_entries(src, |name| {
        (name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
            || (name.starts_with("ppt/slides/_rels/slide") && name.ends_with(".rels"))
            || (name.starts_with("ppt/notesSlides/notesSlide") && name.ends_with(".xml"))
    })
    .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
    let entry_map: HashMap<String, Vec<u8>> = all_entries.into_iter().collect();

    let mut slide_paths = Vec::new();
    if let (Some(pres_bytes), Some(rels_bytes)) = (
        read_archive_entry(src, "ppt/presentation.xml")
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?,
        read_archive_entry(src, "ppt/_rels/presentation.xml.rels")
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?,
    ) {
        let rels = parse_relationships(&rels_bytes, "ppt/_rels/presentation.xml.rels")
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
        let rel_map: HashMap<String, String> = rels
            .into_iter()
            .map(|r| (r.id, resolve_rel_target("ppt", &r.target)))
            .collect();
        if let Ok((xot, doc)) = parse_xml(&pres_bytes, "ppt/presentation.xml") {
            for node in xot.descendants(doc) {
                if is_element_named(&xot, node, PRES_NS, "sldId")
                    && let Some(rid) = get_attr(&xot, node, Some(REL_NS), "id")
                    && let Some(target) = rel_map.get(&rid)
                    && entry_map.contains_key(target)
                {
                    slide_paths.push(target.clone());
                }
            }
        }
    }
    if slide_paths.is_empty() {
        slide_paths = entry_map
            .keys()
            .filter(|k| k.starts_with("ppt/slides/slide") && k.ends_with(".xml"))
            .cloned()
            .collect();
        slide_paths.sort();
    }

    fn walk_tree(xot: &Xot, container: Node, shapes: &mut Vec<ParsedSlideShape>) {
        for child in xot.children(container) {
            if is_element_named(xot, child, PRES_NS, "grpSp") {
                walk_tree(xot, child, shapes);
            } else if is_element_named(xot, child, PRES_NS, "sp") {
                if let Some(tx) = find_direct_child(xot, child, PRES_NS, "txBody") {
                    let paras: Vec<String> = find_direct_children(xot, tx, DRAWING_NS, "p")
                        .into_iter()
                        .map(|p| extract_a_p_text(xot, p))
                        .filter(|s| !s.trim().is_empty())
                        .collect();
                    if !paras.is_empty() {
                        shapes.push(ParsedSlideShape::Text {
                            is_title: is_title_shape(xot, child),
                            paragraphs: paras,
                        });
                    }
                }
            } else if is_element_named(xot, child, PRES_NS, "graphicFrame") {
                for tbl in xot
                    .descendants(child)
                    .filter(|&n| is_element_named(xot, n, DRAWING_NS, "tbl"))
                {
                    let mut rows = Vec::new();
                    for tr in find_direct_children(xot, tbl, DRAWING_NS, "tr") {
                        let mut row_cells = Vec::new();
                        for tc in find_direct_children(xot, tr, DRAWING_NS, "tc") {
                            let is_merged_cont = get_attr(xot, tc, None, "hMerge").as_deref()
                                == Some("1")
                                || get_attr(xot, tc, None, "vMerge").as_deref() == Some("1");
                            if is_merged_cont {
                                row_cells.push(String::new());
                            } else if let Some(tx) =
                                find_direct_child(xot, tc, DRAWING_NS, "txBody")
                            {
                                let txt = find_direct_children(xot, tx, DRAWING_NS, "p")
                                    .into_iter()
                                    .map(|p| extract_a_p_text(xot, p).trim().to_owned())
                                    .filter(|s| !s.is_empty())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                row_cells.push(txt);
                            } else {
                                row_cells.push(String::new());
                            }
                        }
                        if !row_cells.is_empty() {
                            rows.push(row_cells);
                        }
                    }
                    if !rows.is_empty() {
                        shapes.push(ParsedSlideShape::Table(rows));
                    }
                }
            }
        }
    }

    let mut slides = Vec::new();
    for slide_path in slide_paths {
        let Some(bytes) = entry_map.get(&slide_path) else {
            continue;
        };
        let (xot, doc) = parse_xml(bytes, &slide_path)
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
        let mut shapes = Vec::new();
        if let Ok(root) = xot.document_element(doc)
            && let Some(csld) = find_direct_child(&xot, root, PRES_NS, "cSld")
            && let Some(tree) = find_direct_child(&xot, csld, PRES_NS, "spTree")
        {
            walk_tree(&xot, tree, &mut shapes);
        }

        // Resolve linked notesSlide if present
        let mut notes = String::new();
        let filename = Path::new(&slide_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let slide_rels_path = format!("ppt/slides/_rels/{filename}.rels");
        if let Some(srels_bytes) = entry_map.get(&slide_rels_path)
            && let Ok(srels) = parse_relationships(srels_bytes, &slide_rels_path)
            && let Some(notes_rel) = srels.iter().find(|r| r.rel_type.ends_with("/notesSlide"))
        {
            let notes_path = resolve_rel_target("ppt/slides", &notes_rel.target);
            if let Some(nbytes) = entry_map.get(&notes_path)
                && let Ok((nxot, ndoc)) = parse_xml(nbytes, &notes_path)
            {
                let mut note_lines = Vec::new();
                for sp in nxot
                    .descendants(ndoc)
                    .filter(|&n| is_element_named(&nxot, n, PRES_NS, "sp"))
                {
                    // Skip non-body notes placeholders (slide number/image)
                    let ph_type = find_direct_child(&nxot, sp, PRES_NS, "nvSpPr")
                        .and_then(|nv| find_direct_child(&nxot, nv, PRES_NS, "nvPr"))
                        .and_then(|nvp| find_direct_child(&nxot, nvp, PRES_NS, "ph"))
                        .and_then(|ph| get_attr(&nxot, ph, None, "type"));
                    if matches!(
                        ph_type.as_deref(),
                        Some("sldNum" | "sldImg" | "hdr" | "ftr" | "dt")
                    ) {
                        continue;
                    }
                    if let Some(tx) = find_direct_child(&nxot, sp, PRES_NS, "txBody") {
                        for p in find_direct_children(&nxot, tx, DRAWING_NS, "p") {
                            let t = extract_a_p_text(&nxot, p);
                            if !t.trim().is_empty() {
                                note_lines.push(t.trim().to_owned());
                            }
                        }
                    }
                }
                notes = note_lines.join("\n");
            }
        }

        slides.push(ParsedSlide { shapes, notes });
    }

    Ok(slides)
}

/// Extracts slides outline, group shapes, tables, and speaker notes from `.pptx` to Markdown.
pub fn pptx_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PowerPoint presentation not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("presentation");
    let mut md_lines = vec![format!("# {stem}\n")];

    for (idx, slide) in parse_pptx_slides(src)?.into_iter().enumerate() {
        md_lines.push(format!("## Slide {}\n", idx + 1));
        for shape in slide.shapes {
            match shape {
                ParsedSlideShape::Text {
                    is_title,
                    paragraphs,
                } => {
                    for p in paragraphs {
                        let clean = p.replace('\n', " ");
                        let t = clean.trim();
                        if !t.is_empty() {
                            if is_title {
                                md_lines.push(format!("### {t}"));
                            } else {
                                md_lines.push(format!("- {t}"));
                            }
                        }
                    }
                }
                ParsedSlideShape::Table(rows) => {
                    let escaped: Vec<Vec<String>> = rows
                        .iter()
                        .map(|r| r.iter().map(|c| escape_md_cell(c)).collect())
                        .collect();
                    md_lines.extend(render_markdown_table(&escaped, true));
                    md_lines.push(String::new());
                }
            }
        }
        if !slide.notes.trim().is_empty() {
            md_lines.push(format!("\n> **Notes:** {}\n", slide.notes.trim()));
        }
        md_lines.push(String::new());
    }

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", md_lines.join("\n").trim()))?;
    Ok(out_file)
}

/// Extracts slides text, group shapes, tables, and speaker notes from `.pptx` to plain text.
pub fn pptx_to_text(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PowerPoint presentation not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("txt")),
    };

    let mut texts = Vec::new();
    for (idx, slide) in parse_pptx_slides(src)?.into_iter().enumerate() {
        texts.push(format!("=== Slide {} ===", idx + 1));
        for shape in slide.shapes {
            match shape {
                ParsedSlideShape::Text { paragraphs, .. } => {
                    for p in paragraphs {
                        let t = p.trim();
                        if !t.is_empty() {
                            texts.push(t.to_owned());
                        }
                    }
                }
                ParsedSlideShape::Table(rows) => {
                    for row in rows {
                        let row_txt = row
                            .iter()
                            .map(|c| c.replace('\n', " "))
                            .map(|c| c.trim().to_owned())
                            .filter(|c| !c.is_empty())
                            .collect::<Vec<_>>()
                            .join("\t");
                        if !row_txt.is_empty() {
                            texts.push(row_txt);
                        }
                    }
                }
            }
        }
        if !slide.notes.trim().is_empty() {
            texts.push(format!("[Notes] {}", slide.notes.trim()));
        }
        texts.push(String::new());
    }

    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_file, format!("{}\n", texts.join("\n").trim()))?;
    Ok(out_file)
}
