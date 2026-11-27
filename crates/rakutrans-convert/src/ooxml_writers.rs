//! Lightweight, spec-compliant OOXML `.xlsx` and `.docx` writers built purely on `zip`.
//!
//! Avoids heavy external spreadsheet/word builder dependencies while producing clean files
//! that open without warnings in Microsoft Office, LibreOffice, `openpyxl`, and `python-docx`.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use rakutrans_core::Result;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Escapes XML text/attribute content and strips invalid XML 1.0 control characters.
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 => {} // strip invalid XML 1.0 control chars
            c => out.push(c),
        }
    }
    out
}

/// Converts a 1-based column index to Excel column letters (`1 -> "A"`, `27 -> "AA"`).
pub fn col_letter(mut col_1based: usize) -> String {
    let mut letters = Vec::new();
    while col_1based > 0 {
        let rem = (col_1based - 1) % 26;
        letters.push((b'A' + rem as u8) as char);
        col_1based = (col_1based - 1) / 26;
    }
    letters.into_iter().rev().collect()
}

// ============================================================================
// Styled XLSX Writer
// ============================================================================

#[derive(Debug, Clone)]
pub enum XlsxCellValue {
    Text(String),
    Int(i64),
    Float(f64, Option<String>),
    Formula(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XlsxStyle {
    Normal = 0,
    TableHeader = 1,
    TableCell = 2,
    Title = 3,
    Subhead = 4,
    Code = 5,
    Float2Dec = 6,
}

#[derive(Debug, Clone)]
pub struct XlsxCell {
    pub col: usize, // 1-based
    pub value: XlsxCellValue,
    pub style: XlsxStyle,
}

#[derive(Debug, Clone)]
pub struct XlsxRow {
    pub row_num: usize, // 1-based
    pub height: Option<f32>,
    pub cells: Vec<XlsxCell>,
}

#[derive(Debug, Clone)]
pub struct XlsxSheet {
    pub title: String,
    pub rows: Vec<XlsxRow>,
}

impl XlsxSheet {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
        }
    }
}

/// Writes a styled multi-sheet `.xlsx` workbook cleanly to `dst`.
pub fn write_xlsx_workbook(sheets: &[XlsxSheet], dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let sheets_slice: Vec<XlsxSheet> = if sheets.is_empty() {
        vec![XlsxSheet::new("Sheet1")]
    } else {
        sheets.to_vec()
    };

    let file = File::create(dst)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. [Content_Types].xml
    let mut ct = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
"#,
    );
    for idx in 1..=sheets_slice.len() {
        ct.push_str(&format!(
            "  <Override PartName=\"/xl/worksheets/sheet{idx}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\n"
        ));
    }
    ct.push_str("</Types>");
    zip.start_file("[Content_Types].xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(ct.as_bytes())?;

    // 2. _rels/.rels
    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
    zip.start_file("_rels/.rels", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(root_rels.as_bytes())?;

    // 3. xl/workbook.xml & xl/_rels/workbook.xml.rels
    let mut wb = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
"#,
    );
    let mut wb_rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
"#,
    );
    for (idx, sh) in sheets_slice.iter().enumerate() {
        let n = idx + 1;
        wb.push_str(&format!(
            "    <sheet name=\"{}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>\n",
            xml_escape(&sh.title)
        ));
        wb_rels.push_str(&format!(
            "  <Relationship Id=\"rId{n}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>\n"
        ));
    }
    wb.push_str("  </sheets>\n</workbook>");
    let style_rid = sheets_slice.len() + 1;
    wb_rels.push_str(&format!(
        "  <Relationship Id=\"rId{style_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\n</Relationships>"
    ));

    zip.start_file("xl/workbook.xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(wb.as_bytes())?;
    zip.start_file("xl/_rels/workbook.xml.rels", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(wb_rels.as_bytes())?;

    // 4. xl/styles.xml (matches XlsxStyle indices 0..=6)
    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="5">
    <font><sz val="10"/><name val="Segoe UI"/></font>
    <font><b/><sz val="11"/><color rgb="FFFFFFFF"/><name val="Segoe UI"/></font>
    <font><b/><sz val="13"/><color rgb="FF1F4E79"/><name val="Segoe UI"/></font>
    <font><b/><sz val="11"/><color rgb="FF1F4E79"/><name val="Segoe UI"/></font>
    <font><sz val="10"/><name val="Consolas"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FF1F4E79"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="2">
    <border><left/><right/><top/><bottom/><diagonal/></border>
    <border>
      <left style="thin"><color rgb="FFD9D9D9"/></left>
      <right style="thin"><color rgb="FFD9D9D9"/></right>
      <top style="thin"><color rgb="FFD9D9D9"/></top>
      <bottom style="thin"><color rgb="FFD9D9D9"/></bottom>
      <diagonal/>
    </border>
  </borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="7">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment horizontal="left" vertical="center" wrapText="1"/></xf>
    <xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1" applyAlignment="1"><alignment horizontal="center" vertical="center" wrapText="1"/></xf>
    <xf numFmtId="0" fontId="0" fillId="0" borderId="1" xfId="0" applyFont="1" applyBorder="1" applyAlignment="1"><alignment horizontal="left" vertical="center" wrapText="1"/></xf>
    <xf numFmtId="0" fontId="2" fillId="0" borderId="0" xfId="0" applyFont="1"/>
    <xf numFmtId="0" fontId="3" fillId="0" borderId="0" xfId="0" applyFont="1"/>
    <xf numFmtId="0" fontId="4" fillId="0" borderId="0" xfId="0" applyFont="1" applyAlignment="1"><alignment horizontal="left" vertical="center" wrapText="1"/></xf>
    <xf numFmtId="2" fontId="0" fillId="0" borderId="1" xfId="0" applyNumberFormat="1" applyFont="1" applyBorder="1" applyAlignment="1"><alignment horizontal="left" vertical="center" wrapText="1"/></xf>
  </cellXfs>
</styleSheet>"#;
    zip.start_file("xl/styles.xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(styles_xml.as_bytes())?;

    // 5. Worksheets
    for (idx, sheet) in sheets_slice.iter().enumerate() {
        let n = idx + 1;
        let mut col_widths: Vec<usize> = Vec::new();
        for row in &sheet.rows {
            for cell in &row.cells {
                if cell.col > col_widths.len() {
                    col_widths.resize(cell.col, 0);
                }
                let display_len = match &cell.value {
                    XlsxCellValue::Text(s) | XlsxCellValue::Formula(s) => s
                        .split('\n')
                        .map(|ln| ln.chars().count())
                        .max()
                        .unwrap_or(0),
                    XlsxCellValue::Int(i) => i.to_string().len(),
                    XlsxCellValue::Float(f, _) => f.to_string().len(),
                };
                col_widths[cell.col - 1] = col_widths[cell.col - 1].max(display_len);
            }
        }

        let mut ws = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
"#,
        );
        if !col_widths.is_empty() {
            ws.push_str("  <cols>\n");
            for (c_idx, max_len) in col_widths.iter().enumerate() {
                let c = c_idx + 1;
                let width = (*max_len + 3).clamp(10, 50);
                ws.push_str(&format!(
                    "    <col min=\"{c}\" max=\"{c}\" width=\"{width}\" customWidth=\"1\"/>\n"
                ));
            }
            ws.push_str("  </cols>\n");
        }
        ws.push_str("  <sheetData>\n");
        for row in &sheet.rows {
            if let Some(h) = row.height {
                ws.push_str(&format!(
                    "    <row r=\"{}\" ht=\"{h:.1}\" customHeight=\"1\">\n",
                    row.row_num
                ));
            } else {
                ws.push_str(&format!("    <row r=\"{}\">\n", row.row_num));
            }
            for cell in &row.cells {
                let coord = format!("{}{}", col_letter(cell.col), row.row_num);
                let style_idx = match (&cell.value, cell.style) {
                    (XlsxCellValue::Float(_, Some(_)), XlsxStyle::TableCell) => {
                        XlsxStyle::Float2Dec as usize
                    }
                    (_, st) => st as usize,
                };
                match &cell.value {
                    XlsxCellValue::Text(s) => {
                        let space = if s.starts_with(char::is_whitespace)
                            || s.ends_with(char::is_whitespace)
                        {
                            " xml:space=\"preserve\""
                        } else {
                            ""
                        };
                        ws.push_str(&format!(
                            "      <c r=\"{coord}\" s=\"{style_idx}\" t=\"inlineStr\"><is><t{space}>{}</t></is></c>\n",
                            xml_escape(s)
                        ));
                    }
                    XlsxCellValue::Int(i) => {
                        ws.push_str(&format!(
                            "      <c r=\"{coord}\" s=\"{style_idx}\"><v>{i}</v></c>\n"
                        ));
                    }
                    XlsxCellValue::Float(f, _) => {
                        ws.push_str(&format!(
                            "      <c r=\"{coord}\" s=\"{style_idx}\"><v>{f}</v></c>\n"
                        ));
                    }
                    XlsxCellValue::Formula(expr) => {
                        let clean = expr.trim().strip_prefix('=').unwrap_or(expr.trim());
                        ws.push_str(&format!(
                            "      <c r=\"{coord}\" s=\"{style_idx}\"><f>{}</f></c>\n",
                            xml_escape(clean)
                        ));
                    }
                }
            }
            ws.push_str("    </row>\n");
        }
        ws.push_str("  </sheetData>\n</worksheet>");

        zip.start_file(format!("xl/worksheets/sheet{n}.xml"), opts)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        zip.write_all(ws.as_bytes())?;
    }

    zip.finish()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

// ============================================================================
// Styled DOCX Writer
// ============================================================================

#[derive(Debug, Clone)]
pub enum DocxBlock {
    Heading { level: u8, text: String },
    Paragraph(String),
    Bullet(String),
    Code(String),
    Table(Vec<Vec<String>>),
    PageBreak,
}

fn render_w_runs_with_breaks(text: &str, bold: bool, monospace: bool) -> String {
    let mut rpr = String::new();
    if bold || monospace {
        rpr.push_str("<w:rPr>");
        if bold {
            rpr.push_str("<w:b/>");
        }
        if monospace {
            rpr.push_str("<w:rFonts w:ascii=\"Courier New\" w:hAnsi=\"Courier New\"/>");
        }
        rpr.push_str("</w:rPr>");
    }

    let clean = text.replace("\r\n", "\n");
    let parts: Vec<&str> = clean.split('\n').collect();
    let mut out = String::new();
    out.push_str("<w:r>");
    out.push_str(&rpr);
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push_str("<w:br/>");
        }
        if !part.is_empty() {
            let space =
                if part.starts_with(char::is_whitespace) || part.ends_with(char::is_whitespace) {
                    " xml:space=\"preserve\""
                } else {
                    ""
                };
            out.push_str(&format!("<w:t{space}>{}</w:t>", xml_escape(part)));
        }
    }
    out.push_str("</w:r>");
    out
}

/// Writes a valid, styled `.docx` document from structured [`DocxBlock`] items.
pub fn write_docx_document(blocks: &[DocxBlock], dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let file = File::create(dst)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
</Types>"#;
    zip.start_file("[Content_Types].xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(content_types.as_bytes())?;

    let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
    zip.start_file("_rels/.rels", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(root_rels.as_bytes())?;

    let doc_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;
    zip.start_file("word/_rels/document.xml.rels", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(doc_rels.as_bytes())?;

    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/></w:style>
  <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="32"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="26"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="22"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading4"><w:name w:val="heading 4"/><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="20"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="ListBullet"><w:name w:val="List Bullet"/><w:basedOn w:val="Normal"/></w:style>
  <w:style w:type="table" w:styleId="TableGrid">
    <w:name w:val="Table Grid"/>
    <w:tblPr><w:tblBorders>
      <w:top w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
      <w:left w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
      <w:bottom w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
      <w:right w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
      <w:insideH w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
      <w:insideV w:val="single" w:sz="4" w:space="0" w:color="BFBFBF"/>
    </w:tblBorders></w:tblPr>
  </w:style>
</w:styles>"#;
    zip.start_file("word/styles.xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(styles_xml.as_bytes())?;

    let mut body = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
"#,
    );

    for block in blocks {
        match block {
            DocxBlock::Heading { level, text } => {
                let lvl = (*level).clamp(1, 4);
                body.push_str(&format!(
                    "    <w:p><w:pPr><w:pStyle w:val=\"Heading{lvl}\"/></w:pPr>{}</w:p>\n",
                    render_w_runs_with_breaks(text, false, false)
                ));
            }
            DocxBlock::Paragraph(text) => {
                body.push_str(&format!(
                    "    <w:p>{}</w:p>\n",
                    render_w_runs_with_breaks(text, false, false)
                ));
            }
            DocxBlock::Bullet(text) => {
                body.push_str(&format!(
                    "    <w:p><w:pPr><w:pStyle w:val=\"ListBullet\"/></w:pPr>{}</w:p>\n",
                    render_w_runs_with_breaks(text, false, false)
                ));
            }
            DocxBlock::Code(text) => {
                body.push_str(&format!(
                    "    <w:p>{}</w:p>\n",
                    render_w_runs_with_breaks(text, false, true)
                ));
            }
            DocxBlock::PageBreak => {
                body.push_str("    <w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>\n");
            }
            DocxBlock::Table(rows) => {
                if rows.is_empty() {
                    continue;
                }
                let num_cols = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
                body.push_str(
                    "    <w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/></w:tblPr>\n",
                );
                for (r_idx, row) in rows.iter().enumerate() {
                    body.push_str("      <w:tr>");
                    for c_idx in 0..num_cols {
                        let cell_txt = row.get(c_idx).map(String::as_str).unwrap_or("");
                        body.push_str(&format!(
                            "<w:tc><w:p>{}</w:p></w:tc>",
                            render_w_runs_with_breaks(cell_txt, r_idx == 0, false)
                        ));
                    }
                    body.push_str("</w:tr>\n");
                }
                body.push_str("    </w:tbl>\n");
            }
        }
    }

    body.push_str("    <w:sectPr/>\n  </w:body>\n</w:document>");
    zip.start_file("word/document.xml", opts)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    zip.write_all(body.as_bytes())?;

    zip.finish()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}
