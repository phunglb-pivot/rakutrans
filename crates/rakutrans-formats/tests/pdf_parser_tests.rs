//! Port of Python `test_pdf_parser.py` for the Rust v2 MuPDF in-place `PdfTranslator`:
//! inspection, registry integration, async in-place translation with caching, bilingual
//! interleaved output, cancellation, and scanned image-only PDF detection.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mupdf::pdf::{InsertImageOptions, PageImageSource, PdfDocument};
use mupdf::shape::{PdfColor, Shape, TextboxOptions};
use mupdf::{Colorspace, Pixmap, Rect, Size, TextPageFlags};
use rakutrans_cache::TranslationCache;
use rakutrans_core::{
    AppConfig, MemorySecretStore, RakuTransError, Result, TranslationOptions,
    count_words_multilingual, should_translate_text,
};
use rakutrans_formats::{
    DocumentTranslator, PdfTranslator, TranslateRequest, TranslationContext, TranslatorRegistry,
};
use rakutrans_llm::{BoxFuture, CompletionRequest, LlmClient, LlmManager, ModelsCache};
use rakutrans_pdf::{PdfDocElement, inspect_pdf, render_elements_to_flow_pdf};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct PdfBatchMockClient {
    call_count: AtomicUsize,
    prefix: String,
}

impl PdfBatchMockClient {
    fn new(prefix: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            call_count: AtomicUsize::new(0),
            prefix: prefix.into(),
        })
    }

    fn calls(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }
}

impl LlmClient for PdfBatchMockClient {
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
            let out: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    let idx = item["i"].as_u64().unwrap_or(0);
                    let text = item["t"].as_str().unwrap_or("");
                    json!({"i": idx, "t": format!("{}{}", self.prefix, text)})
                })
                .collect();
            Ok(serde_json::to_string(&out).unwrap())
        })
    }
}

fn make_ctx(dir: &Path, client: Arc<dyn LlmClient>, cache_name: &str) -> TranslationContext {
    let mut cfg = AppConfig::default();
    cfg.set_active_model("mock-model");
    let secrets = Arc::new(MemorySecretStore::new());
    let models_cache = Arc::new(ModelsCache::new(dir.join("models_cache.json")));
    let llm = Arc::new(
        LlmManager::with_client(cfg.clone(), secrets, models_cache, client)
            .with_retry_delay_scale(0.0),
    );
    let cache = Arc::new(TranslationCache::open(dir.join(cache_name)).unwrap());
    TranslationContext::new(cfg, llm, cache)
}

fn create_two_page_sample_pdf(path: &Path) {
    let mut doc = PdfDocument::new();

    // Page 1
    {
        let mut p1 = doc.new_page(Size::A4).unwrap();
        let mut s1 = Shape::new(&mut p1).unwrap();
        let h_opts = TextboxOptions {
            fontsize: 18.0,
            fill: Some(PdfColor::rgb(0.0, 0.0, 0.0)),
            ..Default::default()
        };
        let b_opts = TextboxOptions {
            fontsize: 12.0,
            fill: Some(PdfColor::rgb(0.0, 0.0, 0.0)),
            ..Default::default()
        };
        s1.insert_textbox(
            Rect::new(50.0, 60.0, 500.0, 100.0),
            "Introduction to Project",
            &h_opts,
        )
        .unwrap();
        s1.insert_textbox(
            Rect::new(50.0, 120.0, 500.0, 180.0),
            "This is the first section of the document.",
            &b_opts,
        )
        .unwrap();
        s1.commit(&mut doc, true).unwrap();
    }

    // Page 2
    {
        let mut p2 = doc.new_page(Size::A4).unwrap();
        let mut s2 = Shape::new(&mut p2).unwrap();
        let h_opts = TextboxOptions {
            fontsize: 18.0,
            fill: Some(PdfColor::rgb(0.0, 0.0, 0.0)),
            ..Default::default()
        };
        let b_opts = TextboxOptions {
            fontsize: 12.0,
            fill: Some(PdfColor::rgb(0.0, 0.0, 0.0)),
            ..Default::default()
        };
        s2.insert_textbox(
            Rect::new(50.0, 60.0, 500.0, 100.0),
            "Architecture Overview",
            &h_opts,
        )
        .unwrap();
        s2.insert_textbox(
            Rect::new(50.0, 120.0, 500.0, 180.0),
            "The system consists of frontend and backend modules.",
            &b_opts,
        )
        .unwrap();
        s2.insert_textbox(Rect::new(50.0, 220.0, 200.0, 250.0), "123.45", &b_opts)
            .unwrap();
        s2.commit(&mut doc, true).unwrap();
    }

    doc.save(&path.to_string_lossy()).unwrap();
}

fn create_scanned_pdf(path: &Path, optional_watermark: Option<&str>) {
    let mut doc = PdfDocument::new();
    let mut page = doc.new_page(Size::A4).unwrap();
    let mut pix = Pixmap::new_with_w_h(&Colorspace::device_rgb(), 80, 80, false).unwrap();
    pix.clear_with(240).unwrap();
    page.insert_image(
        &mut doc,
        Rect::new(50.0, 50.0, 400.0, 400.0),
        PageImageSource::Pixmap(&pix),
        InsertImageOptions::default(),
    )
    .unwrap();
    if let Some(wm) = optional_watermark {
        let mut shape = Shape::new(&mut page).unwrap();
        let opts = TextboxOptions {
            fontsize: 10.0,
            fill: Some(PdfColor::rgb(0.3, 0.3, 0.3)),
            ..Default::default()
        };
        shape
            .insert_textbox(Rect::new(280.0, 780.0, 320.0, 810.0), wm, &opts)
            .unwrap();
        shape.commit(&mut doc, true).unwrap();
    }
    doc.save(&path.to_string_lossy()).unwrap();
}

#[test]
fn test_pdf_translatability_cjk_word_count_and_inspect() {
    assert!(should_translate_text("Hello world", false));
    assert!(should_translate_text("Tiếng Việt", false));
    assert!(should_translate_text("日本語", false));
    assert!(!should_translate_text("", false));
    assert!(!should_translate_text("   ", false));
    assert!(!should_translate_text("12345", false));
    assert!(!should_translate_text("99.99", false));
    assert!(!should_translate_text("$100", false));
    assert!(!should_translate_text("---", false));
    assert!(count_words_multilingual("AIが直して人が判断") >= 8);
    assert_eq!(count_words_multilingual("Hello world test"), 3);

    let tmp = TempDir::new().unwrap();
    let sample_pdf = tmp.path().join("sample.pdf");
    create_two_page_sample_pdf(&sample_pdf);

    let reg = TranslatorRegistry::with_builtin_formats();
    assert!(reg.is_supported(".pdf"));
    assert!(reg.supports_bilingual(&sample_pdf.to_string_lossy()));

    let info = reg.inspect(&sample_pdf);
    assert_eq!(info.doc_type, "pdf");
    assert_eq!(info.page_count, Some(2));
    assert!(info.word_count.unwrap_or(0) > 10);
    assert!(info.char_count.unwrap_or(0) > 50);
    assert!(info.translatable_segments.unwrap_or(0) >= 3);

    let missing = PdfTranslator::inspect(Path::new("/nonexistent/file.pdf"));
    assert_eq!(missing.doc_type, "pdf");
    assert!(missing.is_err());
}

#[tokio::test]
async fn test_pdf_async_in_place_translation_bilingual_and_caching() {
    let tmp = TempDir::new().unwrap();
    let sample_pdf = tmp.path().join("sample.pdf");
    create_two_page_sample_pdf(&sample_pdf);

    let client = PdfBatchMockClient::new("[Đã dịch] ");
    let ctx = make_ctx(tmp.path(), client.clone(), "pdf_cache.db");

    let progress_log: Arc<Mutex<Vec<(u8, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let log_clone = Arc::clone(&progress_log);
    let cb = Arc::new(move |pct: u8, msg: &str| {
        log_clone.lock().unwrap().push((pct, msg.to_owned()));
    });

    let req = TranslateRequest::new(&sample_pdf)
        .with_target_lang("Vietnamese")
        .with_progress(cb);
    let out_pdf = PdfTranslator.process_file(&ctx, &req).await.unwrap();

    assert!(out_pdf.exists());
    assert_eq!(out_pdf.file_name().unwrap(), "sample_vi.pdf");
    assert!(!progress_log.lock().unwrap().is_empty());

    let doc = PdfDocument::open(out_pdf.as_path()).unwrap();
    assert_eq!(doc.page_count().unwrap(), 2);
    let mut full_text = String::new();
    for i in 0..2 {
        full_text.push_str(
            &doc.load_pdf_page(i)
                .unwrap()
                .to_text_page(TextPageFlags::PRESERVE_WHITESPACE)
                .unwrap()
                .to_text()
                .unwrap(),
        );
    }
    let normalized = full_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        normalized.contains("[Đã dịch]"),
        "expected prefix in: {normalized}"
    );
    assert!(
        normalized.contains("Introduction to Project"),
        "expected title in: {normalized}"
    );
    assert!(
        normalized.contains("Architecture Overview"),
        "expected heading in: {normalized}"
    );
    // Pure number "123.45" should remain untranslated
    assert!(
        normalized.contains("123.45"),
        "expected untouched number in: {normalized}"
    );

    // Second run with bilingual mode hits cache (0 extra LLM calls) and interleaves 4 pages!
    let calls_after_1 = client.calls();
    assert!(calls_after_1 > 0);

    let bi_req = TranslateRequest::new(&sample_pdf)
        .with_target_lang("Vietnamese")
        .with_options(TranslationOptions {
            bilingual_mode: true,
            ..Default::default()
        });
    let bi_out = PdfTranslator.process_file(&ctx, &bi_req).await.unwrap();
    assert_eq!(bi_out.file_name().unwrap(), "sample_vi_bilingual.pdf");
    assert_eq!(client.calls(), calls_after_1);

    let bi_doc = PdfDocument::open(bi_out.as_path()).unwrap();
    assert_eq!(bi_doc.page_count().unwrap(), 4);
}

#[tokio::test]
async fn test_pdf_cancellation_and_scanned_detection() {
    let tmp = TempDir::new().unwrap();
    let sample_pdf = tmp.path().join("sample.pdf");
    render_elements_to_flow_pdf(
        &[PdfDocElement::Paragraph(
            "Simple paragraph to translate.".to_owned(),
        )],
        &sample_pdf,
    )
    .unwrap();

    let client = PdfBatchMockClient::new("[VI] ");
    let ctx = make_ctx(tmp.path(), client.clone(), "pdf_cancel.db");

    // 1. Cancellation aborts immediately
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = PdfTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&sample_pdf)
                .with_target_lang("Vietnamese")
                .with_cancel(cancel),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RakuTransError::Cancelled));
    assert_eq!(client.calls(), 0);

    // 2. Pure image PDF -> ScannedPdf error
    let scanned_pdf = tmp.path().join("scanned.pdf");
    create_scanned_pdf(&scanned_pdf, None);
    assert!(inspect_pdf(&scanned_pdf).unwrap().is_scanned);
    let err = PdfTranslator
        .process_file(
            &ctx,
            &TranslateRequest::new(&scanned_pdf).with_target_lang("Vietnamese"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RakuTransError::ScannedPdf));

    // 3. Image PDF with only page number watermark "1" -> still flagged as scanned!
    let scanned_wm_pdf = tmp.path().join("scanned_wm.pdf");
    create_scanned_pdf(&scanned_wm_pdf, Some("1"));
    assert!(inspect_pdf(&scanned_wm_pdf).unwrap().is_scanned);
}
