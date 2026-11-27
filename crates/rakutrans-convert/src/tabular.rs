//! Tabular format conversions: Excel <-> Markdown, Excel <-> CSV, CSV/TSV <-> Markdown.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use ooxml_patch::{
    REL_NS, SPREADSHEET_NS, extract_direct_text, find_direct_child, find_direct_children, get_attr,
    is_element_named, parse_relationships, parse_xml, read_archive_entry, resolve_rel_target,
};
use rakutrans_core::{
    RakuTransError, Result, get_unique_output_path, read_text_file_auto_encoding,
};
use rakutrans_formats::{
    CsvTranslator, is_code_fence_close, is_md_table_line, match_code_fence_open,
};
use regex::Regex;

use crate::ooxml_writers::{
    XlsxCell, XlsxCellValue, XlsxRow, XlsxSheet, XlsxStyle, write_xlsx_workbook,
};

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

static MD_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.*)$").expect("valid heading regex"));
static MD_SEP_CELL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^:?-{1,}:?$").expect("valid sep cell regex"));
static BR_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("valid br regex"));
static STRICT_INT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?(?:0|[1-9]\d*)$").expect("valid int regex"));
static STRICT_FLOAT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?(?:0|[1-9]\d*)\.(\d+)$").expect("valid float regex"));
static INVALID_SHEET_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\\/*?:\[\]]").expect("valid sheet chars regex"));

/// Formats normalized table cell rows as GFM pipe-table lines.
pub fn render_markdown_table(rows: &[Vec<String>], leading_blank: bool) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let header = &rows[0];
    let first_line = format!("| {} |", header.join(" | "));
    let mut lines = vec![if leading_blank {
        format!("\n{first_line}")
    } else {
        first_line
    }];
    lines.push(format!("| {} |", vec!["---"; header.len()].join(" | ")));
    for data_row in &rows[1..] {
        let mut padded: Vec<&str> = data_row.iter().map(String::as_str).collect();
        if padded.len() < header.len() {
            padded.resize(header.len(), "");
        }
        padded.truncate(header.len());
        lines.push(format!("| {} |", padded.join(" | ")));
    }
    lines
}

/// Escapes cell text for a GFM Markdown table cell.
pub fn escape_md_cell(val: &str) -> String {
    val.replace('\x0b', "\n")
        .replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace('\n', "<br>")
        .trim()
        .to_owned()
}

/// Splits a GFM table row into unescaped cell strings, keeping `\|` inside cells.
pub fn split_md_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if s.ends_with('|') {
        let bs_count = s[..s.len() - 1]
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if bs_count.is_multiple_of(2) {
            s = &s[..s.len() - 1];
        }
    }

    let chars: Vec<char> = s.chars().collect();
    let mut cells = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '|' | '\\') {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '|' {
            let clean = BR_TAG_RE.replace_all(buf.trim(), "\n").into_owned();
            cells.push(clean);
            buf.clear();
            i += 1;
            continue;
        }
        buf.push(ch);
        i += 1;
    }

    let clean = BR_TAG_RE.replace_all(buf.trim(), "\n").into_owned();
    cells.push(clean);
    cells
}

/// Returns `true` only for the GFM delimiter row at `row_idx == 1`.
pub fn is_md_separator_row(cells: &[String], row_idx: usize) -> bool {
    if row_idx != 1 || cells.is_empty() {
        return false;
    }
    cells.iter().all(|c| MD_SEP_CELL_RE.is_match(c.trim()))
}

/// Coerces strictly formatted numeric strings to `Int`/`Float`, preserving leading zeros (`001`),
/// versions (`1.2.3`), and formulas (`=1+1`).
pub fn coerce_excel_value(raw: &str) -> XlsxCellValue {
    let s = raw.trim();
    if s.is_empty() {
        return XlsxCellValue::Text(String::new());
    }
    if s.starts_with('=') {
        return XlsxCellValue::Formula(s.to_owned());
    }
    if STRICT_INT_RE.is_match(s)
        && let Ok(v) = s.parse::<i64>()
    {
        return XlsxCellValue::Int(v);
    }
    if let Some(caps) = STRICT_FLOAT_RE.captures(s)
        && let Ok(v) = s.parse::<f64>()
    {
        let frac = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let fmt = if frac.ends_with('0') {
            Some(format!("0.{}", "0".repeat(frac.len())))
        } else {
            None
        };
        return XlsxCellValue::Float(v, fmt);
    }
    XlsxCellValue::Text(raw.to_owned())
}

/// Builds a valid, unique Excel sheet name `<= 31` chars.
pub fn unique_sheet_name(raw_title: &str, existing: &[String]) -> String {
    let cleaned = INVALID_SHEET_CHARS_RE
        .replace_all(raw_title.trim(), "_")
        .into_owned();
    let base: String = if cleaned.is_empty() {
        "Sheet1".to_owned()
    } else {
        cleaned.chars().take(31).collect()
    };
    if !existing.contains(&base) {
        return base;
    }
    let prefix_src = if cleaned.is_empty() {
        "Sheet".to_owned()
    } else {
        cleaned
    };
    let mut counter = 1usize;
    loop {
        let suffix = format!("_{counter}");
        let take_n = 31usize.saturating_sub(suffix.len()).max(1);
        let candidate = format!(
            "{}{suffix}",
            prefix_src.chars().take(take_n).collect::<String>()
        );
        if !existing.contains(&candidate) {
            return candidate;
        }
        counter += 1;
    }
}

/// Converts Excel column letters from a cell coordinate like `"AB12"` into 0-based column index.
fn parse_cell_col_index(coord: &str) -> Option<usize> {
    let mut col = 0usize;
    let mut saw_letter = false;
    for b in coord.bytes() {
        if b.is_ascii_alphabetic() {
            saw_letter = true;
            col = col * 26 + ((b.to_ascii_uppercase() - b'A') as usize + 1);
        } else {
            break;
        }
    }
    if saw_letter { Some(col - 1) } else { None }
}

fn extract_ss_text(xot: &xot::Xot, container: xot::Node) -> String {
    let mut out = String::new();
    for ch in xot.children(container) {
        if is_element_named(xot, ch, SPREADSHEET_NS, "t") {
            out.push_str(&extract_direct_text(xot, ch));
        } else if is_element_named(xot, ch, SPREADSHEET_NS, "r") {
            for r_ch in xot.children(ch) {
                if is_element_named(xot, r_ch, SPREADSHEET_NS, "t") {
                    out.push_str(&extract_direct_text(xot, r_ch));
                }
            }
        }
    }
    out
}

/// Reads all worksheet tables `(sheet_name, rows_of_strings)` from an `.xlsx` file (skipping chartsheets).
/// Uses cached formula values when available and falls back to `=<formula>` when cached `<v>` is empty.
pub(crate) fn read_xlsx_worksheets(src: &Path) -> Result<Vec<(String, Vec<Vec<String>>)>> {
    let wb_bytes = read_archive_entry(src, "xl/workbook.xml")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
        .ok_or_else(|| RakuTransError::InvalidInput("Missing xl/workbook.xml".to_owned()))?;
    let rels_bytes = read_archive_entry(src, "xl/_rels/workbook.xml.rels")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
        .ok_or_else(|| {
            RakuTransError::InvalidInput("Missing xl/_rels/workbook.xml.rels".to_owned())
        })?;

    let rels = parse_relationships(&rels_bytes, "xl/_rels/workbook.xml.rels")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
    let rel_map: HashMap<String, (String, String)> = rels
        .into_iter()
        .map(|r| (r.id, (r.rel_type, resolve_rel_target("xl", &r.target))))
        .collect();

    // Load sharedStrings if present
    let mut shared_strings = Vec::new();
    if let Some(ss_bytes) = read_archive_entry(src, "xl/sharedStrings.xml")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
    {
        let (xot, doc) = parse_xml(&ss_bytes, "xl/sharedStrings.xml")
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
        if let Ok(root) = xot.document_element(doc) {
            for si in find_direct_children(&xot, root, SPREADSHEET_NS, "si") {
                shared_strings.push(extract_ss_text(&xot, si));
            }
        }
    }

    let (wb_xot, wb_doc) = parse_xml(&wb_bytes, "xl/workbook.xml")
        .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
    let mut sheets_out = Vec::new();

    for node in wb_xot.descendants(wb_doc) {
        if !is_element_named(&wb_xot, node, SPREADSHEET_NS, "sheet") {
            continue;
        }
        let name = get_attr(&wb_xot, node, None, "name").unwrap_or_else(|| "Sheet".to_owned());
        let Some(rid) = get_attr(&wb_xot, node, Some(REL_NS), "id") else {
            continue;
        };
        let Some((rel_type, part_path)) = rel_map.get(&rid) else {
            continue;
        };
        if !rel_type.ends_with("/worksheet") {
            continue;
        }
        let Some(ws_bytes) = read_archive_entry(src, part_path)
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?
        else {
            continue;
        };

        let (xot, doc) = parse_xml(&ws_bytes, part_path)
            .map_err(|e| RakuTransError::InvalidInput(e.to_string()))?;
        let mut rows = Vec::new();
        for row_node in xot
            .descendants(doc)
            .filter(|&n| is_element_named(&xot, n, SPREADSHEET_NS, "row"))
        {
            let mut row_vals: Vec<String> = Vec::new();
            let mut fallback_col = 0usize;
            for cell in find_direct_children(&xot, row_node, SPREADSHEET_NS, "c") {
                let col_idx = get_attr(&xot, cell, None, "r")
                    .and_then(|r| parse_cell_col_index(&r))
                    .unwrap_or(fallback_col);
                fallback_col = col_idx + 1;

                let cell_type = get_attr(&xot, cell, None, "t");
                let formula_opt = find_direct_child(&xot, cell, SPREADSHEET_NS, "f")
                    .map(|f| extract_direct_text(&xot, f));
                let val_str = match cell_type.as_deref() {
                    Some("s") => find_direct_child(&xot, cell, SPREADSHEET_NS, "v")
                        .and_then(|v| extract_direct_text(&xot, v).trim().parse::<usize>().ok())
                        .and_then(|idx| shared_strings.get(idx).cloned())
                        .unwrap_or_default(),
                    Some("inlineStr") => find_direct_child(&xot, cell, SPREADSHEET_NS, "is")
                        .map(|is_el| extract_ss_text(&xot, is_el))
                        .unwrap_or_default(),
                    Some("b") => find_direct_child(&xot, cell, SPREADSHEET_NS, "v")
                        .map(|v| {
                            if extract_direct_text(&xot, v).trim() == "1" {
                                "TRUE".to_owned()
                            } else {
                                "FALSE".to_owned()
                            }
                        })
                        .unwrap_or_default(),
                    _ => {
                        let v_raw = find_direct_child(&xot, cell, SPREADSHEET_NS, "v")
                            .map(|v| extract_direct_text(&xot, v))
                            .unwrap_or_default();
                        if v_raw.trim().is_empty() {
                            if let Some(f_expr) = formula_opt {
                                if f_expr.trim().starts_with('=') {
                                    f_expr
                                } else {
                                    format!("={f_expr}")
                                }
                            } else {
                                String::new()
                            }
                        } else {
                            v_raw
                        }
                    }
                };

                if col_idx >= row_vals.len() {
                    row_vals.resize(col_idx + 1, String::new());
                }
                row_vals[col_idx] = val_str;
            }
            rows.push(row_vals);
        }

        sheets_out.push((name, rows));
    }

    Ok(sheets_out)
}

fn write_csv_utf8_bom(dst: &Path, rows: &[Vec<String>]) -> Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = File::create(dst)?;
    file.write_all(UTF8_BOM)?;
    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(file);
    for row in rows {
        writer
            .write_record(row)
            .map_err(|e| RakuTransError::Io(io::Error::other(e.to_string())))?;
    }
    writer.flush()?;
    Ok(())
}

/// Converts Excel (`.xlsx`) to multi-sheet GitHub Flavored Markdown.
pub fn excel_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Excel file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("workbook");
    let mut md_lines = vec![format!("# {stem}\n")];

    for (sheet_name, raw_rows) in read_xlsx_worksheets(src)? {
        let mut filtered: Vec<Vec<String>> = raw_rows
            .into_iter()
            .filter(|r| r.iter().any(|c| !c.trim().is_empty()))
            .collect();
        if filtered.is_empty() {
            continue;
        }

        md_lines.push(format!("## {sheet_name}\n"));

        // Single-cell banner row followed by multi-column row -> subheading
        let first_non_empty: Vec<&str> = filtered[0]
            .iter()
            .map(String::as_str)
            .filter(|c| !c.trim().is_empty())
            .collect();
        if filtered.len() >= 2
            && first_non_empty.len() == 1
            && filtered[1].iter().filter(|c| !c.trim().is_empty()).count() >= 2
        {
            md_lines.push(format!("### {}\n", first_non_empty[0].trim()));
            filtered.remove(0);
        }

        let max_cols = filtered.iter().map(Vec::len).max().unwrap_or(0);
        let active_cols: Vec<usize> = (0..max_cols)
            .filter(|&c| {
                filtered
                    .iter()
                    .any(|r| r.get(c).is_some_and(|v| !v.trim().is_empty()))
            })
            .collect();
        if active_cols.is_empty() {
            continue;
        }

        let table_rows: Vec<Vec<String>> = filtered
            .iter()
            .map(|r| {
                active_cols
                    .iter()
                    .map(|&c| escape_md_cell(r.get(c).map(String::as_str).unwrap_or("")))
                    .collect()
            })
            .collect();
        md_lines.extend(render_markdown_table(&table_rows, false));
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

/// Converts Markdown (`.md`) to a styled Excel (`.xlsx`) workbook.
pub fn markdown_to_excel(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Markdown file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("xlsx")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let lines: Vec<&str> = content.lines().collect();

    let mut sheets: Vec<XlsxSheet> = vec![XlsxSheet::new("Document")];
    let mut cur_idx = 0usize;
    let mut current_row = 1usize;
    let mut sheet_has_content = false;
    let mut has_named_section_sheet = false;
    let mut pending_doc_title: Option<String> = None;

    let flush_pending_title = |sheets: &mut [XlsxSheet],
                               cur_idx: usize,
                               current_row: &mut usize,
                               pending_doc_title: &mut Option<String>,
                               sheet_has_content: &mut bool| {
        if let Some(title) = pending_doc_title.take() {
            sheets[cur_idx].rows.push(XlsxRow {
                row_num: *current_row,
                height: None,
                cells: vec![XlsxCell {
                    col: 1,
                    value: XlsxCellValue::Text(title),
                    style: XlsxStyle::Title,
                }],
            });
            *current_row += 2;
            *sheet_has_content = true;
        }
    };

    let mut idx = 0usize;
    while idx < lines.len() {
        let raw_line = lines[idx];
        let line = raw_line.trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }

        if let Some((fence_char, fence_len)) = match_code_fence_open(raw_line) {
            flush_pending_title(
                &mut sheets,
                cur_idx,
                &mut current_row,
                &mut pending_doc_title,
                &mut sheet_has_content,
            );
            let mut code_lines = Vec::new();
            idx += 1;
            while idx < lines.len() && !is_code_fence_close(lines[idx], fence_char, fence_len) {
                code_lines.push(lines[idx]);
                idx += 1;
            }
            if idx < lines.len() {
                idx += 1;
            }
            if !code_lines.is_empty() {
                sheets[cur_idx].rows.push(XlsxRow {
                    row_num: current_row,
                    height: None,
                    cells: vec![XlsxCell {
                        col: 1,
                        value: XlsxCellValue::Text(code_lines.join("\n")),
                        style: XlsxStyle::Code,
                    }],
                });
                current_row += 2;
                sheet_has_content = true;
            }
            continue;
        }

        if let Some(caps) = MD_HEADING_RE.captures(line) {
            let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(1);
            let heading_text = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
            if level == 1 {
                if !sheet_has_content && !has_named_section_sheet && pending_doc_title.is_none() {
                    pending_doc_title = Some(heading_text.to_owned());
                } else {
                    flush_pending_title(
                        &mut sheets,
                        cur_idx,
                        &mut current_row,
                        &mut pending_doc_title,
                        &mut sheet_has_content,
                    );
                    sheets[cur_idx].rows.push(XlsxRow {
                        row_num: current_row,
                        height: None,
                        cells: vec![XlsxCell {
                            col: 1,
                            value: XlsxCellValue::Text(heading_text.to_owned()),
                            style: XlsxStyle::Title,
                        }],
                    });
                    current_row += 2;
                    sheet_has_content = true;
                }
            } else if level == 2 {
                if !sheet_has_content && !has_named_section_sheet {
                    sheets[cur_idx].title = unique_sheet_name(heading_text, &[]);
                    pending_doc_title = None;
                } else {
                    let existing: Vec<String> = sheets.iter().map(|s| s.title.clone()).collect();
                    let new_name = unique_sheet_name(heading_text, &existing);
                    sheets.push(XlsxSheet::new(new_name));
                    cur_idx = sheets.len() - 1;
                    current_row = 1;
                }
                has_named_section_sheet = true;
                sheet_has_content = false;
            } else {
                flush_pending_title(
                    &mut sheets,
                    cur_idx,
                    &mut current_row,
                    &mut pending_doc_title,
                    &mut sheet_has_content,
                );
                sheets[cur_idx].rows.push(XlsxRow {
                    row_num: current_row,
                    height: None,
                    cells: vec![XlsxCell {
                        col: 1,
                        value: XlsxCellValue::Text(heading_text.to_owned()),
                        style: XlsxStyle::Subhead,
                    }],
                });
                current_row += 1;
                sheet_has_content = true;
            }
            idx += 1;
            continue;
        }

        if is_md_table_line(line) {
            flush_pending_title(
                &mut sheets,
                cur_idx,
                &mut current_row,
                &mut pending_doc_title,
                &mut sheet_has_content,
            );
            let mut table_lines = Vec::new();
            while idx < lines.len() && is_md_table_line(lines[idx]) {
                table_lines.push(lines[idx].trim());
                idx += 1;
            }
            let mut table_data: Vec<Vec<String>> = Vec::new();
            for (t_idx, t_line) in table_lines.iter().enumerate() {
                let cells = split_md_table_row(t_line);
                if is_md_separator_row(&cells, t_idx) {
                    continue;
                }
                table_data.push(cells);
            }
            for (r_idx, row_values) in table_data.iter().enumerate() {
                let is_header = r_idx == 0;
                let cells: Vec<XlsxCell> = row_values
                    .iter()
                    .enumerate()
                    .map(|(c_idx, val)| XlsxCell {
                        col: c_idx + 1,
                        value: if is_header {
                            XlsxCellValue::Text(val.clone())
                        } else {
                            coerce_excel_value(val)
                        },
                        style: if is_header {
                            XlsxStyle::TableHeader
                        } else {
                            XlsxStyle::TableCell
                        },
                    })
                    .collect();
                let line_count = row_values
                    .iter()
                    .map(|v| v.matches('\n').count() + 1)
                    .max()
                    .unwrap_or(1);
                let base_h = if is_header { 24.0_f32 } else { 20.0_f32 };
                sheets[cur_idx].rows.push(XlsxRow {
                    row_num: current_row + r_idx,
                    height: Some(base_h.max((line_count as f32) * 16.0)),
                    cells,
                });
            }
            if !table_data.is_empty() {
                current_row += table_data.len() + 1;
                sheet_has_content = true;
            }
            continue;
        }

        flush_pending_title(
            &mut sheets,
            cur_idx,
            &mut current_row,
            &mut pending_doc_title,
            &mut sheet_has_content,
        );
        sheets[cur_idx].rows.push(XlsxRow {
            row_num: current_row,
            height: None,
            cells: vec![XlsxCell {
                col: 1,
                value: XlsxCellValue::Text(line.to_owned()),
                style: XlsxStyle::Normal,
            }],
        });
        current_row += 1;
        sheet_has_content = true;
        idx += 1;
    }

    if !sheet_has_content && pending_doc_title.is_some() {
        flush_pending_title(
            &mut sheets,
            cur_idx,
            &mut current_row,
            &mut pending_doc_title,
            &mut sheet_has_content,
        );
    }

    write_xlsx_workbook(&sheets, &out_file)?;
    Ok(out_file)
}

/// Converts CSV/TSV to a styled Excel (`.xlsx`) workbook preserving leading zeros.
pub fn csv_to_excel(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("CSV file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("xlsx")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let delim = CsvTranslator::detect_delimiter(src, &content);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delim)
        .has_headers(false)
        .flexible(true)
        .from_reader(content.as_bytes());

    let sheet_title = unique_sheet_name(
        src.file_stem().and_then(|s| s.to_str()).unwrap_or("Sheet1"),
        &[],
    );
    let mut sheet = XlsxSheet::new(sheet_title);

    for (r_idx, record) in reader.records().flatten().enumerate() {
        let is_header = r_idx == 0;
        let cells: Vec<XlsxCell> = record
            .iter()
            .enumerate()
            .map(|(c_idx, val)| {
                let trimmed = val.trim();
                XlsxCell {
                    col: c_idx + 1,
                    value: if is_header {
                        XlsxCellValue::Text(trimmed.to_owned())
                    } else {
                        coerce_excel_value(trimmed)
                    },
                    style: if is_header {
                        XlsxStyle::TableHeader
                    } else {
                        XlsxStyle::TableCell
                    },
                }
            })
            .collect();
        sheet.rows.push(XlsxRow {
            row_num: r_idx + 1,
            height: None,
            cells,
        });
    }

    write_xlsx_workbook(&[sheet], &out_file)?;
    Ok(out_file)
}

/// Exports the first non-empty worksheet of an Excel (`.xlsx`) file to UTF-8-SIG CSV.
pub fn excel_to_csv(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Excel file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("csv")),
    };

    let mut chosen_rows: Vec<Vec<String>> = Vec::new();
    for (_, raw_rows) in read_xlsx_worksheets(src)? {
        let non_empty: Vec<Vec<String>> = raw_rows
            .into_iter()
            .filter(|r| r.iter().any(|c| !c.trim().is_empty()))
            .collect();
        if !non_empty.is_empty() {
            chosen_rows = non_empty;
            break;
        }
    }

    write_csv_utf8_bom(&out_file, &chosen_rows)?;
    Ok(out_file)
}

/// Converts CSV/TSV to a GitHub Flavored Markdown table.
pub fn csv_to_markdown(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("CSV file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("md")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let delim = CsvTranslator::detect_delimiter(src, &content);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delim)
        .has_headers(false)
        .flexible(true)
        .from_reader(content.as_bytes());

    let mut rows = Vec::new();
    for record in reader.records().flatten() {
        if record.iter().any(|c| !c.trim().is_empty()) {
            rows.push(record.iter().map(escape_md_cell).collect::<Vec<_>>());
        }
    }

    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("data");
    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    if rows.is_empty() {
        std::fs::write(&out_file, format!("# {stem}\n\n*Empty CSV dataset*\n"))?;
        return Ok(out_file);
    }

    let mut md_lines = vec![format!("# {stem}\n")];
    md_lines.extend(render_markdown_table(&rows, false));
    std::fs::write(&out_file, format!("{}\n", md_lines.join("\n").trim()))?;
    Ok(out_file)
}

/// Extracts GFM tables outside fenced code blocks from Markdown into UTF-8-SIG CSV.
pub fn markdown_to_csv(src: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    if !src.exists() {
        return Err(RakuTransError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Markdown file not found: {}", src.display()),
        )));
    }
    let out_file = match output_path {
        Some(p) => p.to_path_buf(),
        None => get_unique_output_path(&src.with_extension("csv")),
    };

    let (content, _) = read_text_file_auto_encoding(src)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut idx = 0usize;
    let mut open_fence: Option<(char, usize)> = None;

    while idx < lines.len() {
        let raw_line = lines[idx];
        if let Some((fc, fl)) = open_fence {
            if is_code_fence_close(raw_line, fc, fl) {
                open_fence = None;
            }
            idx += 1;
            continue;
        }
        if let Some(opened) = match_code_fence_open(raw_line) {
            open_fence = Some(opened);
            idx += 1;
            continue;
        }
        if is_md_table_line(raw_line) {
            let mut block_idx = 0usize;
            while idx < lines.len() && is_md_table_line(lines[idx]) {
                let cells = split_md_table_row(lines[idx]);
                if !is_md_separator_row(&cells, block_idx) {
                    table_rows.push(cells);
                }
                block_idx += 1;
                idx += 1;
            }
            continue;
        }
        idx += 1;
    }

    write_csv_utf8_bom(&out_file, &table_rows)?;
    Ok(out_file)
}
