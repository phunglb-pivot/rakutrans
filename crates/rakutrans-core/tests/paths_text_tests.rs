use std::io;
use std::path::PathBuf;

use encoding_rs::{SHIFT_JIS, UTF_8, UTF_16LE};
use rakutrans_core::{
    build_inline_tagged_text, contains_literal_inline_tags, count_words_multilingual,
    detect_bytes_encoding, get_smart_output_path, get_unique_output_path, parse_inline_tagged_text,
    read_text_file_auto_encoding, safe_save_file, should_translate_text, strip_inline_tags,
};
use tempfile::tempdir;

#[test]
fn smart_and_unique_output_paths_avoid_collisions_and_double_tags() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("report.xlsx");

    let out1 = get_smart_output_path(&src, Some("Vietnamese"), None, false, None);
    assert_eq!(out1, dir.path().join("report_vi.xlsx"));

    // Create report_vi.xlsx -> next should be report_vi (1).xlsx
    std::fs::write(&out1, b"x").unwrap();
    let out2 = get_smart_output_path(&src, Some("Vietnamese"), None, false, None);
    assert_eq!(out2, dir.path().join("report_vi (1).xlsx"));

    // Avoid nested (1) (1)
    std::fs::write(&out2, b"x").unwrap();
    let out3 = get_unique_output_path(&out2);
    assert_eq!(out3, dir.path().join("report_vi (2).xlsx"));

    // Avoid redundant _vi_vi suffix
    let already_vi = dir.path().join("guide_vi.docx");
    let out_vi = get_smart_output_path(&already_vi, Some("vi"), None, false, None);
    assert_eq!(out_vi, dir.path().join("guide_vi.docx"));

    // Bilingual suffix
    let bi = get_smart_output_path(&src, Some("vi"), None, true, None);
    assert_eq!(bi, dir.path().join("report_vi_bilingual.xlsx"));

    // Convert mode (target_lang = None)
    let conv = get_smart_output_path(&src, None, Some("md"), false, None);
    assert_eq!(conv, dir.path().join("report.md"));
}

#[test]
fn safe_save_file_falls_back_on_lock_errors() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("locked.xlsx");
    let mut attempts = 0usize;

    let saved = safe_save_file(
        |p| {
            attempts += 1;
            if attempts <= 2 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "locked by Excel",
                ));
            }
            std::fs::write(p, b"ok")
        },
        &target,
    )
    .unwrap();

    assert_eq!(attempts, 3);
    assert_eq!(saved, dir.path().join("locked (2).xlsx"));
    assert_eq!(std::fs::read(&saved).unwrap(), b"ok");

    // Non-lock error fails immediately without retrying
    let mut non_lock_attempts = 0usize;
    let err = safe_save_file(
        |_| {
            non_lock_attempts += 1;
            Err(io::Error::new(io::ErrorKind::InvalidData, "bad data"))
        },
        &PathBuf::from("any.txt"),
    )
    .unwrap_err();
    assert_eq!(non_lock_attempts, 1);
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn multilingual_word_count_and_translatable_filters() {
    assert_eq!(count_words_multilingual(""), 0);
    assert_eq!(count_words_multilingual("Hello world"), 2);
    assert_eq!(count_words_multilingual("AIが直して"), 5); // "AI" (1) + 4 JP chars = 5
    assert_eq!(count_words_multilingual("RakuTrans 翻訳"), 3);

    assert!(!should_translate_text("", true));
    assert!(!should_translate_text("   ", true));
    assert!(!should_translate_text("=SUM(A1:A10)", true));
    assert!(should_translate_text("=SUM(A1:A10)", false));
    assert!(!should_translate_text("12,345.67", true));
    assert!(!should_translate_text("$99.95", true));
    assert!(!should_translate_text("100%", true));
    assert!(!should_translate_text("https://example.com/docs", true));
    assert!(!should_translate_text("mailto:test@example.com", true));
    assert!(!should_translate_text("#ff00aa", true));
    assert!(!should_translate_text("2026-11-27 15:30:00", true));
    assert!(!should_translate_text("... --- !!!", true));

    assert!(should_translate_text("User Authentication", true));
    assert!(should_translate_text("仕様書の確認", true));
    assert!(should_translate_text("Xin chào thế giới", true));
}

#[test]
fn inline_style_tag_roundtrip_and_edge_cases() {
    let groups = vec![("normal", "Hello "), ("bold", "World")];
    let tagged = build_inline_tagged_text(&groups);
    assert_eq!(tagged, "<s0>Hello </s0><s1>World</s1>");
    assert!(contains_literal_inline_tags(&tagged));
    assert_eq!(strip_inline_tags(&tagged), "Hello World");

    // Reordered tags with extra text outside tags
    let parsed = parse_inline_tagged_text("Xin <s1>Thế giới</s1> của <s0>tôi</s0>!", 2).unwrap();
    assert_eq!(
        parsed,
        vec![(1, "Xin Thế giới của ".to_owned()), (0, "tôi!".to_owned()),]
    );

    // Missing index returns None
    assert_eq!(parse_inline_tagged_text("<s0>Only zero</s0>", 2), None);
    // Out-of-bounds index returns None
    assert_eq!(parse_inline_tagged_text("<s0>A</s0><s2>B</s2>", 2), None);
    // Multiline inner text works (DOTALL)
    let ml = parse_inline_tagged_text("<s0>Line1\nLine2</s0>", 1).unwrap();
    assert_eq!(ml, vec![(0, "Line1\nLine2".to_owned())]);
}

#[test]
fn encoding_detection_handles_bom_utf8_utf16_and_shift_jis() {
    let dir = tempdir().unwrap();

    // UTF-8 with BOM
    let p_bom = dir.path().join("utf8_bom.txt");
    let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
    bom_bytes.extend_from_slice("Xin chào".as_bytes());
    std::fs::write(&p_bom, &bom_bytes).unwrap();
    let (txt, enc) = read_text_file_auto_encoding(&p_bom).unwrap();
    assert_eq!(txt, "Xin chào");
    assert_eq!(enc.encoding, UTF_8);
    assert!(enc.has_bom);
    assert_eq!(enc.label(), "utf-8-sig");

    // UTF-16LE with BOM
    let p_u16 = dir.path().join("utf16le.txt");
    let mut u16_bytes = vec![0xFF, 0xFE];
    for unit in "日本語テスト".encode_utf16() {
        u16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&p_u16, &u16_bytes).unwrap();
    let (txt16, enc16) = read_text_file_auto_encoding(&p_u16).unwrap();
    assert_eq!(txt16, "日本語テスト");
    assert_eq!(enc16.encoding, UTF_16LE);
    assert!(enc16.has_bom);

    // Shift_JIS legacy Japanese CSV
    let jp_sample = "プロジェクト仕様書,担当者,状態\nデータベース移行,田中太郎,完了\n認証基盤の刷新,佐藤花子,進行中\n";
    let (sjis_bytes, _, had_unmapped) = SHIFT_JIS.encode(jp_sample);
    assert!(!had_unmapped);
    let det = detect_bytes_encoding(&sjis_bytes);
    assert_eq!(det.encoding, SHIFT_JIS);
    let p_sjis = dir.path().join("legacy_sjis.csv");
    std::fs::write(&p_sjis, &*sjis_bytes).unwrap();
    let (decoded, _) = read_text_file_auto_encoding(&p_sjis).unwrap();
    assert_eq!(decoded, jp_sample);
}
