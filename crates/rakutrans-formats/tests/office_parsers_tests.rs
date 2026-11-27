//! Port of Python `test_docx_parser.py`, `test_pptx_parser.py`, and `test_excel_parser.py`
//! plus golden parity checks against `tests/golden/{inputs,expected}/sample.{docx,pptx,xlsx}`.

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ooxml_patch::{
    DRAWING_NS, SPREADSHEET_NS, WORD_NS, extract_direct_text, extract_ooxml_texts,
    find_direct_child, find_direct_children, get_attr, is_docx_text_part, is_element_named,
    is_pptx_text_part, parse_xml, read_archive_entry,
};
use rakutrans_cache::TranslationCache;
use rakutrans_core::{AppConfig, MemorySecretStore, RakuTransError, Result, TranslationOptions};
use rakutrans_formats::{
    DocumentTranslator, DocxTranslator, ExcelTranslator, PptxTranslator, TranslateRequest,
    TranslationContext, unique_orig_sheet_title,
};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use serde_json::{Value, json};
use tempfile::TempDir;

type BatchItemFn = dyn Fn(&str) -> String + Send + Sync;

struct BatchMockClient {
    call_count: AtomicUsize,
    seen_texts: Mutex<Vec<String>>,
    transform: Box<BatchItemFn>,
}

impl BatchMockClient {
    fn prefix(prefix: impl Into<String>) -> Arc<Self> {
        let p = prefix.into();
        Self::custom(move |s| format!("{p}{s}"))
    }

    fn custom(f: impl Fn(&str) -> String + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            call_count: AtomicUsize::new(0),
            seen_texts: Mutex::new(Vec::new()),
            transform: Box::new(f),
        })
    }

    fn calls(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<String> {
        self.seen_texts.lock().unwrap().clone()
    }
}

impl LlmClient for BatchMockClient {
    fn generate_completion(&self, req: CompletionRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let json_part = req
                .user_prompt
                .rsplit_once('\n')
                .map(|(_, tail)| tail)
                .unwrap_or(&req.user_prompt);
            let items: Vec<Value> = serde_json::from_str(json_part)
                .map_err(|e| RakuTransError::Format(e.to_string()))?;
            let mut out = Vec::with_capacity(items.len());
            let mut seen_guard = self.seen_texts.lock().unwrap();
            for item in items {
                let idx = item["i"].as_u64().unwrap_or(0);
                let text = item["t"].as_str().unwrap_or("");
                seen_guard.push(text.to_owned());
                let translated = (self.transform)(text);
                out.push(json!({"i": idx, "t": translated}));
            }
            Ok(serde_json::to_string(&out).unwrap())
        })
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn make_ctx(
    dir: &Path,
    mut cfg: AppConfig,
    client: Arc<dyn LlmClient>,
    cache_name: &str,
) -> TranslationContext {
    if cfg.get_active_model().is_empty() {
        cfg.set_active_model("mock-model");
    }
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(dir.join("models_cache.json")));
    let llm = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, client)
            .with_retry_delay_scale(0.0),
    );
    let cache = Arc::new(TranslationCache::open(dir.join(cache_name)).unwrap());
    TranslationContext::new(cfg, llm, cache)
}

/// Helper to create a minimal valid OOXML ZIP file from `(entry_name, xml_content)` pairs.
fn write_synthetic_zip(path: &Path, entries: &[(&str, &str)]) {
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

// ============================================================================
// DOCX TESTS
// ============================================================================

#[tokio::test]
async fn test_docx_golden_inspect_translation_and_caching() {
    let root = workspace_root();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("tests/golden/manifest.json")).unwrap(),
    )
    .unwrap();
    let docx_in = root.join(manifest["docx"]["input"].as_str().unwrap());

    // 1. Inspect must match Python v1 golden manifest identically
    let info = DocxTranslator::inspect(&docx_in);
    assert_eq!(
        serde_json::to_value(&info).unwrap(),
        manifest["docx"]["inspect"]
    );

    // 2. Translate & check content + raw-copied preservation + caching
    let tmp = TempDir::new().unwrap();
    let client = BatchMockClient::prefix("[VI] ");
    let ctx = make_ctx(tmp.path(), AppConfig::default(), client.clone(), "docx.db");

    let req = TranslateRequest::new(&docx_in)
        .with_source_lang("English")
        .with_target_lang("Vietnamese")
        .with_options(TranslationOptions {
            bilingual_mode: true, // Must be clamped to false for DOCX
            ..Default::default()
        })
        .with_custom_output_path(tmp.path().join("sample_vi.docx"));

    let out1 = DocxTranslator.process_file(&ctx, &req).await.unwrap();
    assert!(out1.exists());
    let first_calls = client.calls();
    assert!(first_calls > 0);

    let texts = extract_ooxml_texts(&out1, WORD_NS, is_docx_text_part).unwrap();
    let joined = texts.join(" ");
    assert!(joined.contains("[VI] Architecture Specification"));
    assert!(joined.contains("[VI] Confidential Header"));
    assert!(joined.contains("[VI] Module"));
    assert!(joined.contains("[VI] Core Team"));
    // Styled paragraph & hyperlink paragraph preserved inline (<s0>/<s1>) without duplicating text
    assert!(joined.contains("[VI] Visit "));
    assert_eq!(
        texts
            .iter()
            .filter(|t| t.contains("Official Website"))
            .count(),
        1
    );
    // Untouched binary asset (thumbnail) copied verbatim
    assert_eq!(
        read_archive_entry(&docx_in, "docProps/thumbnail.jpeg").unwrap(),
        read_archive_entry(&out1, "docProps/thumbnail.jpeg").unwrap()
    );

    // 2nd run hits cache (0 extra calls)
    let req2 = TranslateRequest::new(&docx_in)
        .with_source_lang("English")
        .with_target_lang("Vietnamese")
        .with_custom_output_path(tmp.path().join("sample_vi_2.docx"));
    DocxTranslator.process_file(&ctx, &req2).await.unwrap();
    assert_eq!(client.calls(), first_calls);

    // 3rd run with different options does NOT reuse cache
    let req3 = TranslateRequest::new(&docx_in)
        .with_source_lang("English")
        .with_target_lang("Vietnamese")
        .with_options(TranslationOptions {
            append_original_words: true,
            ..Default::default()
        })
        .with_custom_output_path(tmp.path().join("sample_vi_3.docx"));
    DocxTranslator.process_file(&ctx, &req3).await.unwrap();
    assert!(client.calls() > first_calls);
}

#[tokio::test]
async fn test_docx_inline_reordering_type3_coalescing_tabs_breaks_and_sdt() {
    let tmp = TempDir::new().unwrap();
    let doc_path = tmp.path().join("complex.docx");

    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Important</w:t></w:r>
      <w:r><w:rPr><w:color w:val="FF0000"/></w:rPr><w:t xml:space="preserve"> notice</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:rFonts w:ascii="Type3 (10 0 R)"/></w:rPr><w:t>A</w:t></w:r>
      <w:r><w:rPr><w:rFonts w:ascii="Type3 (11 0 R)"/></w:rPr><w:t>B</w:t></w:r>
      <w:r><w:rPr><w:rFonts w:ascii="Type3 (12 0 R)"/></w:rPr><w:t>C</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Bold</w:t></w:r>
      <w:r><w:t xml:space="preserve"> tail</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Title</w:t><w:tab/></w:r>
      <w:r><w:t>Value</w:t><w:br/></w:r>
      <w:r><w:t>Next line</w:t></w:r>
    </w:p>
    <w:sdt><w:sdtContent><w:p><w:r><w:t>SDT Text</w:t></w:r></w:p></w:sdtContent></w:sdt>
  </w:body>
</w:document>"#;

    write_synthetic_zip(&doc_path, &[("word/document.xml", doc_xml)]);

    let client = BatchMockClient::custom(|t| {
        if t.contains("<s0>Important</s0>") {
            "<s1>Thông báo </s1><s0>quan trọng</s0>".to_owned()
        } else if t.contains("<s0>Bold</s0>") {
            "Đậm đuôi".to_owned()
        } else {
            format!("TR:{t}")
        }
    });

    let ctx = make_ctx(
        tmp.path(),
        AppConfig::default(),
        client.clone(),
        "docx_inline.db",
    );
    let req = TranslateRequest::new(&doc_path)
        .with_target_lang("Vietnamese")
        .with_options(TranslationOptions {
            bilingual_mode: true,
            ..Default::default()
        });
    let out_path = DocxTranslator.process_file(&ctx, &req).await.unwrap();

    // Bilingual mode must be clamped to false for DOCX
    let out_name = out_path.file_name().unwrap().to_string_lossy();
    assert!(out_name.ends_with("_vi.docx"));
    assert!(!out_name.contains("_bilingual"));

    // Type3 font diffs must coalesce into plain "ABC" with zero <s0> tags
    let seen = client.seen();
    assert!(seen.contains(&"ABC".to_owned()));
    assert!(!seen.iter().any(|s| s.contains("<s0>A")));

    // Inspect patched XML DOM directly
    let patched_bytes = read_archive_entry(&out_path, "word/document.xml")
        .unwrap()
        .unwrap();
    let (xot, doc) = parse_xml(&patched_bytes, "word/document.xml").unwrap();
    let body =
        find_direct_child(&xot, xot.document_element(doc).unwrap(), WORD_NS, "body").unwrap();
    let body_ps = find_direct_children(&xot, body, WORD_NS, "p");

    // Paragraph 0: reordered grammar swapped rPr styles (slot 0 = red non-bold, slot 1 = bold)
    let p0_runs = find_direct_children(&xot, body_ps[0], WORD_NS, "r");
    let r0_text: String = find_direct_children(&xot, p0_runs[0], WORD_NS, "t")
        .into_iter()
        .map(|t| extract_direct_text(&xot, t))
        .collect();
    let r1_text: String = find_direct_children(&xot, p0_runs[1], WORD_NS, "t")
        .into_iter()
        .map(|t| extract_direct_text(&xot, t))
        .collect();
    assert_eq!(format!("{r0_text}{r1_text}"), "Thông báo quan trọng");
    let r0_rpr = find_direct_child(&xot, p0_runs[0], WORD_NS, "rPr").unwrap();
    assert!(find_direct_child(&xot, r0_rpr, WORD_NS, "b").is_none());
    let r0_color = find_direct_child(&xot, r0_rpr, WORD_NS, "color").unwrap();
    assert_eq!(
        get_attr(&xot, r0_color, Some(WORD_NS), "val").as_deref(),
        Some("FF0000")
    );
    let r1_rpr = find_direct_child(&xot, p0_runs[1], WORD_NS, "rPr").unwrap();
    assert!(find_direct_child(&xot, r1_rpr, WORD_NS, "b").is_some());

    // Paragraph 1: Type3 coalesced -> "TR:ABC"
    let p1_texts: String = xot
        .descendants(body_ps[1])
        .filter(|&n| is_element_named(&xot, n, WORD_NS, "t"))
        .map(|n| extract_direct_text(&xot, n))
        .collect();
    assert_eq!(p1_texts, "TR:ABC");

    // Paragraph 2: dropped tags fallback -> "Đậm đuôi"
    let p2_texts: String = xot
        .descendants(body_ps[2])
        .filter(|&n| is_element_named(&xot, n, WORD_NS, "t"))
        .map(|n| extract_direct_text(&xot, n))
        .collect();
    assert_eq!(p2_texts, "Đậm đuôi");

    // Paragraph 3: genuine <w:tab/> and <w:br/> emitted (exactly 1 each)
    let tab_count = xot
        .descendants(body_ps[3])
        .filter(|&n| is_element_named(&xot, n, WORD_NS, "tab"))
        .count();
    let br_count = xot
        .descendants(body_ps[3])
        .filter(|&n| is_element_named(&xot, n, WORD_NS, "br"))
        .count();
    assert_eq!(tab_count, 1);
    assert_eq!(br_count, 1);

    // SDT content translated cleanly
    let sdt = find_direct_child(&xot, body, WORD_NS, "sdt").unwrap();
    let sdt_text: String = xot
        .descendants(sdt)
        .filter(|&n| is_element_named(&xot, n, WORD_NS, "t"))
        .map(|n| extract_direct_text(&xot, n))
        .collect();
    assert_eq!(sdt_text, "TR:SDT Text");
}

// ============================================================================
// PPTX TESTS
// ============================================================================

#[tokio::test]
async fn test_pptx_golden_inspect_translation_and_cache_isolation() {
    let root = workspace_root();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("tests/golden/manifest.json")).unwrap(),
    )
    .unwrap();
    let pptx_in = root.join(manifest["pptx"]["input"].as_str().unwrap());

    // 1. Inspect matches Python v1 golden manifest identically
    let info = PptxTranslator::inspect(&pptx_in);
    assert_eq!(
        serde_json::to_value(&info).unwrap(),
        manifest["pptx"]["inspect"]
    );

    // 2. Translate golden PPTX
    let tmp = TempDir::new().unwrap();
    let client = BatchMockClient::prefix("[VI] ");
    let ctx = make_ctx(tmp.path(), AppConfig::default(), client.clone(), "pptx.db");
    let out = PptxTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&pptx_in)
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_custom_output_path(tmp.path().join("sample_vi.pptx")),
        )
        .await
        .unwrap();

    let first_calls = client.calls();
    assert!(first_calls > 0);
    let texts = extract_ooxml_texts(&out, DRAWING_NS, is_pptx_text_part).unwrap();
    assert!(texts.iter().any(|t| t == "[VI] Quarterly Product Roadmap"));
    assert!(
        texts
            .iter()
            .any(|t| t == "[VI] Migration to Native Rust Engine")
    );
    assert!(texts.iter().any(|t| t == "[VI] Grouped Shape Text"));
    assert!(texts.iter().any(|t| t == "[VI] Milestone"));
    assert!(
        texts
            .iter()
            .any(|t| t == "[VI] Remember to demo live PDF redaction.")
    );

    // Different options bust cache
    PptxTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&pptx_in)
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_options(TranslationOptions {
                    append_original_words: true,
                    ..Default::default()
                })
                .with_custom_output_path(tmp.path().join("sample_vi_2.pptx")),
        )
        .await
        .unwrap();
    assert!(client.calls() > first_calls);
}

#[tokio::test]
async fn test_pptx_inline_reordering_breaks_and_merged_table_dedup() {
    let tmp = TempDir::new().unwrap();
    let pptx_path = tmp.path().join("inline_br_merged.pptx");

    let slide_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>
      <p:grpSpPr/>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="TB1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr>
        <p:spPr/>
        <p:txBody>
          <a:bodyPr/>
          <a:p>
            <a:r><a:rPr b="1"/><a:t>Critical</a:t></a:r>
            <a:r><a:rPr><a:solidFill><a:srgbClr val="CC0000"/></a:solidFill></a:rPr><a:t> warning</a:t></a:r>
          </a:p>
          <a:p>
            <a:r><a:t>First line</a:t></a:r>
            <a:br/>
            <a:r><a:t>Second line</a:t></a:r>
          </a:p>
          <a:p>
            <a:fld id="{1234}" type="slidenum"><a:t>1</a:t></a:fld>
          </a:p>
        </p:txBody>
      </p:sp>
      <p:graphicFrame>
        <p:nvGraphicFramePr><p:cNvPr id="3" name="Tbl"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
        <a:graphic><a:graphicData>
          <a:tbl>
            <a:tr h="370840">
              <a:tc gridSpan="2"><a:txBody><a:bodyPr/><a:p><a:r><a:t>Merged Header</a:t></a:r></a:p></a:txBody></a:tc>
              <a:tc hMerge="1"><a:txBody><a:bodyPr/><a:p><a:r><a:t>Merged Header</a:t></a:r></a:p></a:txBody></a:tc>
            </a:tr>
            <a:tr h="370840">
              <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>Cell A</a:t></a:r></a:p></a:txBody></a:tc>
              <a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>Cell B</a:t></a:r></a:p></a:txBody></a:tc>
            </a:tr>
          </a:tbl>
        </a:graphicData></a:graphic>
      </p:graphicFrame>
    </p:spTree>
  </p:cSld>
</p:sld>"#;

    write_synthetic_zip(&pptx_path, &[("ppt/slides/slide1.xml", slide_xml)]);

    let info = PptxTranslator::inspect(&pptx_path);
    assert_eq!(info.slides, Some(1));
    assert_eq!(info.shapes, Some(2));
    assert_eq!(info.translatable_segments, Some(5)); // Critical warning, First\nSecond, Merged Header, Cell A, Cell B

    let client = BatchMockClient::custom(|t| {
        if t.contains("<s0>Critical</s0>") {
            "<s1>Cảnh báo </s1><s0>nghiêm trọng</s0>".to_owned()
        } else {
            format!("TR:{t}")
        }
    });
    let ctx = make_ctx(
        tmp.path(),
        AppConfig::default(),
        client.clone(),
        "pptx_br.db",
    );
    let out = PptxTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&pptx_path).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap();

    // Merged Header sent exactly once
    assert_eq!(
        client
            .seen()
            .iter()
            .filter(|s| s.as_str() == "Merged Header")
            .count(),
        1
    );

    let patched = read_archive_entry(&out, "ppt/slides/slide1.xml")
        .unwrap()
        .unwrap();
    let patched_str = std::str::from_utf8(&patched).unwrap();
    assert!(!patched_str.contains("_x000B_"));

    let (xot, doc) = parse_xml(&patched, "ppt/slides/slide1.xml").unwrap();
    let ps: Vec<_> = xot
        .descendants(doc)
        .filter(|&n| is_element_named(&xot, n, DRAWING_NS, "p"))
        .collect();

    // Paragraph 0: reordered bold & red color swapped cleanly
    let p0_runs = find_direct_children(&xot, ps[0], DRAWING_NS, "r");
    let r0_t = extract_direct_text(
        &xot,
        find_direct_child(&xot, p0_runs[0], DRAWING_NS, "t").unwrap(),
    );
    let r1_t = extract_direct_text(
        &xot,
        find_direct_child(&xot, p0_runs[1], DRAWING_NS, "t").unwrap(),
    );
    assert_eq!(format!("{r0_t}{r1_t}"), "Cảnh báo nghiêm trọng");
    let r0_rpr = find_direct_child(&xot, p0_runs[0], DRAWING_NS, "rPr").unwrap();
    assert_eq!(get_attr(&xot, r0_rpr, None, "b"), None);
    assert!(find_direct_child(&xot, r0_rpr, DRAWING_NS, "solidFill").is_some());
    let r1_rpr = find_direct_child(&xot, p0_runs[1], DRAWING_NS, "rPr").unwrap();
    assert_eq!(get_attr(&xot, r1_rpr, None, "b").as_deref(), Some("1"));

    // Paragraph 1: <a:br/> element emitted between "TR:First line" and "Second line"
    assert_eq!(find_direct_children(&xot, ps[1], DRAWING_NS, "br").len(), 1);
    let p1_non_empty: Vec<String> = find_direct_children(&xot, ps[1], DRAWING_NS, "r")
        .into_iter()
        .filter_map(|r| find_direct_child(&xot, r, DRAWING_NS, "t"))
        .map(|t| extract_direct_text(&xot, t))
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(p1_non_empty, vec!["TR:First line", "Second line"]);

    // Paragraph 2: dynamic <a:fld> preserved untouched
    let fld = find_direct_child(&xot, ps[2], DRAWING_NS, "fld").unwrap();
    assert_eq!(
        extract_direct_text(&xot, find_direct_child(&xot, fld, DRAWING_NS, "t").unwrap()),
        "1"
    );
}

// ============================================================================
// EXCEL TESTS
// ============================================================================

#[test]
fn test_excel_cell_filtering_and_unique_sheet_titles() {
    assert!(!ExcelTranslator::should_translate_cell("12345"));
    assert!(!ExcelTranslator::should_translate_cell("1,234.56"));
    assert!(!ExcelTranslator::should_translate_cell(""));
    assert!(!ExcelTranslator::should_translate_cell("   "));
    assert!(!ExcelTranslator::should_translate_cell("=SUM(A1:A10)"));
    assert!(!ExcelTranslator::should_translate_cell("=IF(B2>0, 1, 0)"));
    assert!(!ExcelTranslator::should_translate_cell("---"));
    assert!(ExcelTranslator::should_translate_cell(
        "User Authentication"
    ));
    assert!(ExcelTranslator::should_translate_cell("仕様書の確認"));
    assert!(ExcelTranslator::should_translate_cell("1,2,3"));

    // Long prefix collision avoids >31 chars and duplicates
    let mut existing: HashSet<String> = [
        "Project_Specification_Phase1".to_owned(),
        "Project_Specification_Phase2".to_owned(),
    ]
    .into_iter()
    .collect();
    let t1 = unique_orig_sheet_title("Project_Specification_Phase1", &existing);
    assert!(t1.chars().count() <= 31);
    assert!(t1.ends_with("_Orig"));
    existing.insert(t1.clone());

    let t2 = unique_orig_sheet_title("Project_Specification_Phase2", &existing);
    assert!(t2.chars().count() <= 31);
    assert_ne!(t1, t2);
    assert!(t2.ends_with("_Orig_1"));
}

#[tokio::test]
async fn test_excel_golden_inspect_standard_and_bilingual_modes() {
    let root = workspace_root();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("tests/golden/manifest.json")).unwrap(),
    )
    .unwrap();
    let xlsx_in = root.join(manifest["xlsx"]["input"].as_str().unwrap());

    // 1. Inspect matches Python v1 golden manifest identically
    let info = ExcelTranslator::inspect(&xlsx_in);
    assert_eq!(
        serde_json::to_value(&info).unwrap(),
        manifest["xlsx"]["inspect"]
    );

    let tmp = TempDir::new().unwrap();
    let client = BatchMockClient::prefix("[VI] ");
    let ctx = make_ctx(tmp.path(), AppConfig::default(), client.clone(), "xlsx.db");

    // 2. Non-bilingual mode
    let out_std = ExcelTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&xlsx_in)
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_custom_output_path(tmp.path().join("sample_vi.xlsx")),
        )
        .await
        .unwrap();

    // Check styles.xml copied byte-for-byte
    assert_eq!(
        read_archive_entry(&xlsx_in, "xl/styles.xml").unwrap(),
        read_archive_entry(&out_std, "xl/styles.xml").unwrap()
    );
    let sheet1_bytes = read_archive_entry(&out_std, "xl/worksheets/sheet1.xml")
        .unwrap()
        .unwrap();
    let sheet1_str = std::str::from_utf8(&sheet1_bytes).unwrap();
    assert!(sheet1_str.contains("[VI] Project Specification"));
    assert!(sheet1_str.contains("[VI] Database Migration"));
    assert!(sheet1_str.contains("<f>SUM(A2:A3)</f>"));
    assert!(sheet1_str.contains("<v>100</v>"));
    assert!(sheet1_str.contains("<v>250.75</v>"));

    let comment_bytes = read_archive_entry(&out_std, "xl/comments/comment1.xml")
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&comment_bytes)
            .unwrap()
            .contains("[VI] Review header before publishing")
    );

    // 3. Bilingual mode: clones original worksheets into Summary_Orig & Details_Orig
    let out_bi = ExcelTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&xlsx_in)
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_options(TranslationOptions {
                    bilingual_mode: true,
                    ..Default::default()
                })
                .with_custom_output_path(tmp.path().join("sample_vi_bilingual.xlsx")),
        )
        .await
        .unwrap();

    let bi_info = ExcelTranslator::inspect(&out_bi);
    assert_eq!(
        bi_info.sheet_names.unwrap(),
        vec!["Summary", "Details", "Summary_Orig", "Details_Orig"]
    );

    // Primary sheet1 has translated text; cloned sheet3 (Summary_Orig) preserves ORIGINAL text!
    let bi_s1 = std::str::from_utf8(
        &read_archive_entry(&out_bi, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    let bi_s3 = std::str::from_utf8(
        &read_archive_entry(&out_bi, "xl/worksheets/sheet3.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(bi_s1.contains("[VI] Project Specification"));
    assert!(bi_s3.contains(">Project Specification<"));
    assert!(!bi_s3.contains("[VI] Project Specification"));
    assert!(!bi_s3.contains("legacyDrawing"));
}

#[tokio::test]
async fn test_excel_shared_strings_richtext_arrayformula_chartsheet_and_bilingual() {
    let tmp = TempDir::new().unwrap();
    let xlsx_path = tmp.path().join("shared_rich_chart.xlsx");

    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/chartsheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.chartsheet+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
</Types>"#;

    let workbook_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="MainData" sheetId="1" r:id="rId1"/>
    <sheet name="ChartTab" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;

    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#;

    let shared_strings_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="2">
  <si><r><t xml:space="preserve">Hello </t></r><r><rPr><b/></rPr><t>RichText</t></r></si>
  <si><t>Status: Done</t></si>
</sst>"#;

    let sheet1_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="B1" t="s"><v>1</v></c>
      <c r="C1" t="s"><v>1</v></c>
    </row>
    <row r="2">
      <c r="A2"><f t="array" ref="A2:A3">SUM(B2:B3)</f><v>0</v></c>
    </row>
  </sheetData>
</worksheet>"#;

    let chartsheet_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<chartsheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#;

    write_synthetic_zip(
        &xlsx_path,
        &[
            ("[Content_Types].xml", content_types),
            ("xl/workbook.xml", workbook_xml),
            ("xl/_rels/workbook.xml.rels", workbook_rels),
            ("xl/sharedStrings.xml", shared_strings_xml),
            ("xl/worksheets/sheet1.xml", sheet1_xml),
            ("xl/chartsheets/sheet1.xml", chartsheet_xml),
        ],
    );

    // Inspect counts only worksheets (not chartsheets) and detects array formula
    let info = ExcelTranslator::inspect(&xlsx_path);
    assert_eq!(info.sheet_count, Some(1));
    assert_eq!(info.sheet_names.unwrap(), vec!["MainData"]);
    assert_eq!(info.translatable_cells, Some(3));
    assert_eq!(info.unique_texts, Some(2));
    assert_eq!(info.formula_count, Some(1));

    // Bilingual translation deduplicates "Status: Done" AND keeps original sharedStrings for MainData_Orig!
    let client = BatchMockClient::prefix("[VI] ");
    let ctx = make_ctx(tmp.path(), AppConfig::default(), client.clone(), "ss_bi.db");
    let out = ExcelTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&xlsx_path)
                .with_target_lang("Vietnamese")
                .with_options(TranslationOptions {
                    bilingual_mode: true,
                    ..Default::default()
                }),
        )
        .await
        .unwrap();

    // Only 2 unique texts sent to LLM despite 3 cells
    assert_eq!(client.seen().len(), 2);
    assert!(client.seen().contains(&"Hello RichText".to_owned()));
    assert!(client.seen().contains(&"Status: Done".to_owned()));

    // Output filename ends with _vi_bilingual.xlsx
    assert!(
        out.file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("_vi_bilingual.xlsx")
    );

    // MainData_Orig added; ChartTab NOT cloned
    let out_info = ExcelTranslator::inspect(&out);
    assert_eq!(
        out_info.sheet_names.unwrap(),
        vec!["MainData", "MainData_Orig"]
    );

    // Verify sharedStrings kept indices 0 & 1 original and appended indices 2 & 3 translated!
    let ss_bytes = read_archive_entry(&out, "xl/sharedStrings.xml")
        .unwrap()
        .unwrap();
    let (xot, doc) = parse_xml(&ss_bytes, "xl/sharedStrings.xml").unwrap();
    let root = xot.document_element(doc).unwrap();
    let sis = find_direct_children(&xot, root, SPREADSHEET_NS, "si");
    assert_eq!(sis.len(), 4);
    assert_eq!(
        get_attr(&xot, root, None, "uniqueCount").as_deref(),
        Some("4")
    );

    // Primary sheet1 cells point to remapped indices (2, 3, 3); cloned sheet2 points to original (0, 1, 1)
    let s1_str = std::str::from_utf8(
        &read_archive_entry(&out, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    let s2_str = std::str::from_utf8(
        &read_archive_entry(&out, "xl/worksheets/sheet2.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap()
    .to_owned();
    assert!(s1_str.contains("<v>2</v>"));
    assert!(s1_str.contains("<v>3</v>"));
    assert!(s1_str.contains("SUM(B2:B3)"));
    assert!(s2_str.contains("<v>0</v>"));
    assert!(s2_str.contains("<v>1</v>"));
}

/// Generates translated golden Office outputs under `poc_output/p4_office_qa/` for
/// external LibreOffice (`soffice`) and Office-reader compatibility QA.
#[tokio::test]
#[ignore = "Manual/CI external QA helper exporting files to poc_output/p4_office_qa"]
async fn qa_export_office_outputs_for_libreoffice() {
    let root = workspace_root();
    let out_dir = root.join("poc_output/p4_office_qa");
    std::fs::create_dir_all(&out_dir).unwrap();

    let tmp = TempDir::new().unwrap();
    let client = BatchMockClient::prefix("[VI] ");
    let ctx = make_ctx(tmp.path(), AppConfig::default(), client, "qa_export.db");

    DocxTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(root.join("tests/golden/inputs/sample.docx"))
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_custom_output_path(out_dir.join("sample_vi.docx")),
        )
        .await
        .unwrap();

    PptxTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(root.join("tests/golden/inputs/sample.pptx"))
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_custom_output_path(out_dir.join("sample_vi.pptx")),
        )
        .await
        .unwrap();

    ExcelTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(root.join("tests/golden/inputs/sample.xlsx"))
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_custom_output_path(out_dir.join("sample_vi.xlsx")),
        )
        .await
        .unwrap();

    ExcelTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(root.join("tests/golden/inputs/sample.xlsx"))
                .with_source_lang("English")
                .with_target_lang("Vietnamese")
                .with_options(TranslationOptions {
                    bilingual_mode: true,
                    ..Default::default()
                })
                .with_custom_output_path(out_dir.join("sample_vi_bilingual.xlsx")),
        )
        .await
        .unwrap();
}
