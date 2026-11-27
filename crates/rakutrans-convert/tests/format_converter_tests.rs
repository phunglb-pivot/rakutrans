//! Comprehensive port of Python `test_format_converter.py`:
//! Verifies all 19 pure-Rust cross-format conversions, edge cases (escaped pipes, leading zeros,
//! formulas, inline backticks, SDTs, merged table cells, literal XML in MuPDF fallback,
//! chartsheets, soffice timeout scaling, cancellation, and real Japanese PDF -> Markdown).

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use mupdf::TextPageFlags;
use mupdf::pdf::PdfDocument;
use rakutrans_convert::{
    DocxBlock, XlsxCell, XlsxCellValue, XlsxRow, XlsxSheet, XlsxStyle, compute_soffice_timeout,
    convert_file_direct, csv_to_excel, csv_to_markdown, docx_to_markdown, docx_to_pdf_with_options,
    docx_to_text, excel_to_csv, excel_to_markdown, get_convert_options, get_convertible_extensions,
    is_convert_supported, markdown_to_csv, markdown_to_docx, markdown_to_excel, pdf_to_docx,
    pdf_to_markdown, pdf_to_text, pptx_to_markdown, pptx_to_text, text_to_docx, text_to_markdown,
    write_docx_document, write_xlsx_workbook,
};
use rakutrans_core::RakuTransError;
use rakutrans_pdf::{PdfDocElement, render_elements_to_flow_pdf};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn write_zip(path: &Path, entries: &[(&str, &str)]) {
    let file = File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, content) in entries {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
}

#[test]
fn test_registry_options_and_convertible_extensions() {
    assert_eq!(get_convert_options("pdf"), vec!["docx", "md", "txt"]);
    assert_eq!(get_convert_options(".xlsx"), vec!["csv", "md"]);
    assert_eq!(get_convert_options("csv"), vec!["xlsx", "md"]);
    assert_eq!(get_convert_options(".docx"), vec!["pdf", "md", "txt"]);
    assert_eq!(get_convert_options("pptx"), vec!["md", "txt"]);
    assert_eq!(get_convert_options("md"), vec!["docx", "xlsx", "csv"]);
    assert_eq!(get_convert_options("txt"), vec!["md", "docx"]);
    assert!(get_convert_options("unknown").is_empty());
    // Extensionless path inside dotted directory returns empty
    assert!(get_convert_options("/tmp/v1.0/README").is_empty());

    let exts = get_convertible_extensions();
    assert!(exts.contains(&".pdf".to_owned()));
    assert!(exts.contains(&".xlsx".to_owned()));
    assert!(!exts.contains(&".json".to_owned()));
    assert!(!is_convert_supported("locale.json"));
    assert!(is_convert_supported("report.pdf"));
}

#[test]
fn test_excel_markdown_csv_bidirectional_and_edge_cases() {
    let tmp = TempDir::new().unwrap();

    // 1. Build XLSX with leading zeros, pipe char, dash-only row, version string, formula
    let src_xlsx = tmp.path().join("edge.xlsx");
    let sheet = XlsxSheet {
        title: "DataSheet".to_owned(),
        rows: vec![
            XlsxRow {
                row_num: 1,
                height: None,
                cells: vec![
                    XlsxCell {
                        col: 1,
                        value: XlsxCellValue::Text("ID".to_owned()),
                        style: XlsxStyle::TableHeader,
                    },
                    XlsxCell {
                        col: 2,
                        value: XlsxCellValue::Text("Expr".to_owned()),
                        style: XlsxStyle::TableHeader,
                    },
                    XlsxCell {
                        col: 3,
                        value: XlsxCellValue::Text("Note".to_owned()),
                        style: XlsxStyle::TableHeader,
                    },
                    XlsxCell {
                        col: 4,
                        value: XlsxCellValue::Text("Calc".to_owned()),
                        style: XlsxStyle::TableHeader,
                    },
                ],
            },
            XlsxRow {
                row_num: 2,
                height: None,
                cells: vec![
                    XlsxCell {
                        col: 1,
                        value: XlsxCellValue::Text("001".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 2,
                        value: XlsxCellValue::Text("A | B".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 3,
                        value: XlsxCellValue::Text("---".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 4,
                        value: XlsxCellValue::Formula("=1+1".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                ],
            },
            XlsxRow {
                row_num: 3,
                height: None,
                cells: vec![
                    XlsxCell {
                        col: 1,
                        value: XlsxCellValue::Text("0912345678".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 2,
                        value: XlsxCellValue::Text("1.2.3".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 3,
                        value: XlsxCellValue::Text("ok".to_owned()),
                        style: XlsxStyle::TableCell,
                    },
                    XlsxCell {
                        col: 4,
                        value: XlsxCellValue::Float(10.50, Some("0.00".to_owned())),
                        style: XlsxStyle::TableCell,
                    },
                ],
            },
        ],
    };
    write_xlsx_workbook(&[sheet], &src_xlsx).unwrap();

    // Excel -> Markdown
    let md_path = excel_to_markdown(&src_xlsx, None).unwrap();
    let md_text = std::fs::read_to_string(&md_path).unwrap();
    assert!(md_text.contains("| ID | Expr | Note | Calc |"));
    assert!(md_text.contains("=1+1"));
    assert!(md_text.contains(r"A \| B"));

    // Markdown -> Excel roundtrip
    let rt_xlsx = markdown_to_excel(&md_path, None).unwrap();
    let rt_sheet1 = std::str::from_utf8(
        &ooxml_patch::read_archive_entry(&rt_xlsx, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(rt_sheet1.contains(">001<"));
    assert!(rt_sheet1.contains(">A | B<"));
    assert!(rt_sheet1.contains(">---<"));
    assert!(rt_sheet1.contains("<f>1+1</f>"));
    assert!(rt_sheet1.contains(">0912345678<"));
    assert!(rt_sheet1.contains(">1.2.3<"));

    // Excel -> CSV -> Excel
    let csv_path = excel_to_csv(&src_xlsx, None).unwrap();
    let csv_raw = std::fs::read(&csv_path).unwrap();
    assert!(csv_raw.starts_with(&[0xEF, 0xBB, 0xBF]));
    let csv_str = std::str::from_utf8(&csv_raw[3..]).unwrap();
    assert!(csv_str.contains("0912345678"));
    let xlsx_from_csv = csv_to_excel(&csv_path, None).unwrap();
    assert!(xlsx_from_csv.exists());

    // CSV -> Markdown -> CSV
    let ids_csv = tmp.path().join("ids.csv");
    std::fs::write(&ids_csv, "ID,Phone,Amount\n001,0912345678,12.50\n").unwrap();
    let ids_xlsx = csv_to_excel(&ids_csv, None).unwrap();
    let ids_s1 = std::str::from_utf8(
        &ooxml_patch::read_archive_entry(&ids_xlsx, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(ids_s1.contains(">001<"));
    assert!(ids_s1.contains(">0912345678<"));
    assert!(ids_s1.contains("<v>12.5</v>"));

    let md_from_csv = csv_to_markdown(&ids_csv, None).unwrap();
    assert!(
        std::fs::read_to_string(&md_from_csv)
            .unwrap()
            .contains("| ID | Phone | Amount |")
    );
    let csv_from_md = markdown_to_csv(&md_from_csv, None).unwrap();
    let csv_from_md_txt = std::fs::read_to_string(&csv_from_md).unwrap();
    assert!(csv_from_md_txt.contains("0912345678"));

    // Prose + ### heading + bullet + code fence preserved in markdown_to_excel
    let prose_md = tmp.path().join("prose.md");
    std::fs::write(
        &prose_md,
        "# Report\n\n### Overview\n\nIntro paragraph line.\n\n- Bullet one\n\n```bash\n# comment\necho ok\n```\n",
    )
    .unwrap();
    let prose_xlsx = markdown_to_excel(&prose_md, None).unwrap();
    let prose_s1 = std::str::from_utf8(
        &ooxml_patch::read_archive_entry(&prose_xlsx, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(prose_s1.contains("Overview"));
    assert!(prose_s1.contains("Intro paragraph line."));
    assert!(prose_s1.contains("- Bullet one"));
    assert!(prose_s1.contains("echo ok"));

    // Inline triple backticks must not hijack markdown_to_csv or markdown_to_excel
    let md_inline = tmp.path().join("inline_bt.md");
    std::fs::write(
        &md_inline,
        "```code``` is inline.\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n",
    )
    .unwrap();
    let inline_csv = markdown_to_csv(&md_inline, None).unwrap();
    assert!(
        std::fs::read_to_string(&inline_csv)
            .unwrap()
            .contains("1,2")
    );
    let inline_xlsx = markdown_to_excel(&md_inline, None).unwrap();
    let inline_s1 = std::str::from_utf8(
        &ooxml_patch::read_archive_entry(&inline_xlsx, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(inline_s1.contains("```code``` is inline."));
}

#[test]
fn test_docx_pptx_txt_conversions_and_mupdf_fallback() {
    let tmp = TempDir::new().unwrap();

    // 1. DOCX with heading, before-table, table, after-table, XML literals -> MD, TXT, PDF fallback
    let doc_path = tmp.path().join("ordered.docx");
    write_docx_document(
        &[
            DocxBlock::Heading {
                level: 1,
                text: "Project Report".to_owned(),
            },
            DocxBlock::Paragraph("Before table".to_owned()),
            DocxBlock::Paragraph("<br>Literal tag <tag>hello</tag> & ampersand".to_owned()),
            DocxBlock::Table(vec![
                vec!["ColA".to_owned(), "ColB".to_owned()],
                vec!["Row <1> & <br>".to_owned(), "X | Y".to_owned()],
            ]),
            DocxBlock::Paragraph("After table".to_owned()),
        ],
        &doc_path,
    )
    .unwrap();

    let md_out = docx_to_markdown(&doc_path, None).unwrap();
    let md_content = std::fs::read_to_string(&md_out).unwrap();
    assert!(md_content.find("Before table").unwrap() < md_content.find("ColA").unwrap());
    assert!(md_content.find("ColA").unwrap() < md_content.find("After table").unwrap());

    // Markdown -> DOCX roundtrip
    let md_to_doc = markdown_to_docx(&md_out, None).unwrap();
    assert!(md_to_doc.exists());
    let md_doc_txt = docx_to_text(&md_to_doc, None).unwrap();
    assert!(
        std::fs::read_to_string(&md_doc_txt)
            .unwrap()
            .contains("Project Report")
    );

    // DOCX -> PDF via built-in MuPDF fallback (try_soffice = false) preserves XML literals
    let fallback_pdf = tmp.path().join("fallback.pdf");
    docx_to_pdf_with_options(&doc_path, Some(&fallback_pdf), None, false).unwrap();
    let pdf_doc = PdfDocument::open(fallback_pdf.as_path()).unwrap();
    let pdf_text = pdf_doc
        .load_pdf_page(0)
        .unwrap()
        .to_text_page(TextPageFlags::PRESERVE_WHITESPACE)
        .unwrap()
        .to_text()
        .unwrap();
    assert!(pdf_text.contains("<tag>hello</tag>"));
    assert!(pdf_text.contains("<br>Literal tag"));
    assert!(pdf_text.contains("Row <1> & <br>"));

    // 2. DOCX with SDT + horizontally merged table cell dedup
    let sdt_docx = tmp.path().join("sdt_merged.docx");
    let sdt_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:sdt><w:sdtContent><w:p><w:r><w:t>SDT Content</w:t></w:r></w:p></w:sdtContent></w:sdt>
    <w:tbl>
      <w:tr>
        <w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Span Header</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    write_zip(&sdt_docx, &[("word/document.xml", sdt_xml)]);
    let sdt_md = std::fs::read_to_string(docx_to_markdown(&sdt_docx, None).unwrap()).unwrap();
    assert!(sdt_md.contains("SDT Content"));
    assert_eq!(sdt_md.matches("Span Header").count(), 1);

    // 3. Plain text -> DOCX must be literal (no Markdown headings/tables)
    let raw_txt = tmp.path().join("raw.txt");
    std::fs::write(&raw_txt, "# Not Heading\n\n| a | b |").unwrap();
    let txt_docx = convert_file_direct(&raw_txt, "docx", None).unwrap();
    let doc_xml = std::str::from_utf8(
        &ooxml_patch::read_archive_entry(&txt_docx, "word/document.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(!doc_xml.contains("<w:tbl>"));
    assert!(doc_xml.contains("# Not Heading"));
    assert!(doc_xml.contains("| a | b |"));

    let txt_md = text_to_markdown(&raw_txt, None).unwrap();
    assert!(std::fs::read_to_string(&txt_md).unwrap().contains("# raw"));
    let txt_docx2 = text_to_docx(&raw_txt, Some(&tmp.path().join("raw2.docx"))).unwrap();
    assert!(txt_docx2.exists());

    // 4. PPTX -> Markdown & Text on golden sample.pptx (including group shape, table, notes)
    let golden_pptx = workspace_root().join("tests/golden/inputs/sample.pptx");
    if golden_pptx.is_file() {
        let p_md = pptx_to_markdown(&golden_pptx, Some(&tmp.path().join("sample.md"))).unwrap();
        let p_md_txt = std::fs::read_to_string(&p_md).unwrap();
        assert!(p_md_txt.contains("Quarterly Product Roadmap"));
        assert!(p_md_txt.contains("Grouped Shape Text"));
        assert!(p_md_txt.contains("Remember to demo live PDF redaction."));
        assert!(!p_md_txt.contains('\x0b'));

        let p_txt = pptx_to_text(&golden_pptx, Some(&tmp.path().join("sample.txt"))).unwrap();
        let p_txt_str = std::fs::read_to_string(&p_txt).unwrap();
        assert!(p_txt_str.contains("=== Slide 1 ==="));
        assert!(p_txt_str.contains("[Notes] Remember to demo live PDF redaction."));
        assert!(!p_txt_str.contains('\x0b'));
    }
}

#[test]
fn test_pdf_conversions_timeout_scaling_and_cancellation() {
    let tmp = TempDir::new().unwrap();

    // 1. Synthetic PDF -> TXT / MD / DOCX
    let sample_pdf = tmp.path().join("doc.pdf");
    render_elements_to_flow_pdf(
        &[
            PdfDocElement::H1("Header Title In PDF".to_owned()),
            PdfDocElement::Paragraph("Body paragraph content inside test PDF.".to_owned()),
            PdfDocElement::Table(vec![
                vec!["Metric".to_owned(), "Value".to_owned()],
                vec!["Latency".to_owned(), "42ms".to_owned()],
            ]),
        ],
        &sample_pdf,
    )
    .unwrap();

    let txt_out = pdf_to_text(&sample_pdf, None).unwrap();
    let txt_str = std::fs::read_to_string(&txt_out).unwrap();
    assert!(txt_str.contains("Header Title In PDF"));
    assert!(txt_str.contains("Body paragraph content inside test PDF."));

    let md_out = pdf_to_markdown(&sample_pdf, None).unwrap();
    let md_str = std::fs::read_to_string(&md_out).unwrap();
    assert!(md_str.contains("Header Title In PDF"));
    assert!(md_str.contains("| --- |"));

    let docx_out = pdf_to_docx(&sample_pdf, None, None).unwrap();
    assert!(docx_out.exists());
    let roundtrip_txt = docx_to_text(&docx_out, Some(&tmp.path().join("rt.txt"))).unwrap();
    assert!(
        std::fs::read_to_string(&roundtrip_txt)
            .unwrap()
            .contains("Header Title In PDF")
    );

    // 2. Cancellation in pdf_to_docx
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = pdf_to_docx(
        &sample_pdf,
        Some(&tmp.path().join("cancel.docx")),
        Some(&cancel),
    )
    .unwrap_err();
    assert!(matches!(err, RakuTransError::Cancelled));

    // 3. Soffice timeout scales with file size
    let small_f = tmp.path().join("small.docx");
    std::fs::write(&small_f, vec![0u8; 1024]).unwrap();
    assert!(compute_soffice_timeout(&small_f) >= 90.0);

    let big_f = tmp.path().join("big.docx");
    std::fs::write(&big_f, vec![0u8; 20 * 1024 * 1024]).unwrap();
    let big_t = compute_soffice_timeout(&big_f);
    assert!(big_t > 300.0 && big_t <= 600.0);

    // 4. Real Japanese multi-page PDF in examples/ if present
    let examples_dir = workspace_root().join("examples");
    if let Ok(entries) = std::fs::read_dir(&examples_dir)
        && let Some(pdf_path) = entries
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("pdf"))
    {
        let jp_md = pdf_to_markdown(&pdf_path, Some(&tmp.path().join("example.md"))).unwrap();
        let jp_text = std::fs::read_to_string(&jp_md).unwrap();
        assert!(jp_text.contains("【社外向け】"));
        assert!(jp_text.contains("J.A.R.V.I.S."));
        assert!(jp_text.contains("| --- |"));
    }
}
