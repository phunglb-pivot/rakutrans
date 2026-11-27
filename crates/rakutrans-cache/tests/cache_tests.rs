use std::sync::Arc;
use std::thread;

use rakutrans_cache::{CacheMode, CacheScope, TranslationCache};
use rakutrans_core::TranslationOptions;
use tempfile::tempdir;

#[test]
fn cache_miss_save_hit_and_partial_hit() {
    let dir = tempdir().unwrap();
    let cache = TranslationCache::open(dir.path().join("cache.db")).unwrap();
    let opts = TranslationOptions::default();
    let scope = CacheScope::new("Gemini", "gemini-2.5-flash", "Vietnamese", &opts)
        .with_source_lang(Some("English"));

    let texts = ["Apple", "Banana", "Cherry"];
    let (hits, misses) = cache.get_batch(&texts, &scope).unwrap();
    assert!(hits.is_empty());
    assert_eq!(misses.len(), 3);

    cache
        .save_batch(&texts, &["Quả táo", "Quả chuối", "Quả anh đào"], &scope)
        .unwrap();

    let (hits2, misses2) = cache.get_batch(&texts, &scope).unwrap();
    assert!(misses2.is_empty());
    assert_eq!(hits2.get(&0).map(String::as_str), Some("Quả táo"));
    assert_eq!(hits2.get(&1).map(String::as_str), Some("Quả chuối"));
    assert_eq!(hits2.get(&2).map(String::as_str), Some("Quả anh đào"));

    // Partial hit
    let (partial_hits, partial_misses) =
        cache.get_batch(&["Apple", "Dragonfruit"], &scope).unwrap();
    assert_eq!(partial_hits.len(), 1);
    assert_eq!(partial_hits.get(&0).map(String::as_str), Some("Quả táo"));
    assert_eq!(partial_misses, vec![(1, "Dragonfruit".to_owned())]);
}

#[test]
fn cache_isolates_options_provider_model_mode_and_normalizes_language_aliases() {
    let dir = tempdir().unwrap();
    let cache = TranslationCache::open(dir.path().join("iso.db")).unwrap();

    let opts1 = TranslationOptions {
        append_original_words: false,
        ..Default::default()
    };
    let opts2 = TranslationOptions {
        append_original_words: true,
        ..Default::default()
    };

    let scope_save =
        CacheScope::new("Gemini", "gemini-2.5-flash", "vi", &opts1).with_source_lang(Some("en"));
    cache
        .save_batch(&["Server"], &["Máy chủ"], &scope_save)
        .unwrap();

    // Alias language lookup hits same entry
    let scope_alias = CacheScope::new(
        "Gemini",
        "gemini-2.5-flash",
        "Tiếng Việt (Vietnamese)",
        &opts1,
    )
    .with_source_lang(Some("English"));
    let (hit, _) = cache.get_batch(&["Server"], &scope_alias).unwrap();
    assert_eq!(hit.get(&0).map(String::as_str), Some("Máy chủ"));

    // Auto source_lang also matches cached entry for same target_lang & options
    let scope_auto = CacheScope::new("Gemini", "gemini-2.5-flash", "Vietnamese", &opts1);
    let (hit_auto, _) = cache.get_batch(&["Server"], &scope_auto).unwrap();
    assert_eq!(hit_auto.get(&0).map(String::as_str), Some("Máy chủ"));

    // Different options -> miss
    let scope_diff_opts =
        CacheScope::new("Gemini", "gemini-2.5-flash", "vi", &opts2).with_source_lang(Some("en"));
    assert!(
        cache
            .get_batch(&["Server"], &scope_diff_opts)
            .unwrap()
            .0
            .is_empty()
    );

    // Different mode -> miss
    let scope_diff_mode = CacheScope::new("Gemini", "gemini-2.5-flash", "vi", &opts1)
        .with_source_lang(Some("en"))
        .with_mode(CacheMode::Markdown);
    assert!(
        cache
            .get_batch(&["Server"], &scope_diff_mode)
            .unwrap()
            .0
            .is_empty()
    );

    // Different provider/model -> miss
    let scope_diff_model =
        CacheScope::new("OpenAI", "gpt-4o", "vi", &opts1).with_source_lang(Some("en"));
    assert!(
        cache
            .get_batch(&["Server"], &scope_diff_model)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn cache_handles_large_chunked_batch_count_and_clear() {
    let dir = tempdir().unwrap();
    let cache = TranslationCache::open(dir.path().join("chunked.db")).unwrap();
    let opts = TranslationOptions::default();
    let scope = CacheScope::new("Gemini", "m1", "Vietnamese", &opts);

    let src: Vec<String> = (0..950).map(|i| format!("term_{i}")).collect();
    let tgt: Vec<String> = (0..950).map(|i| format!("dich_{i}")).collect();
    cache.save_batch(&src, &tgt, &scope).unwrap();
    assert_eq!(cache.count().unwrap(), 950);

    let mut query = src.clone();
    query.push("term_new".to_owned());
    let (hits, misses) = cache.get_batch(&query, &scope).unwrap();
    assert_eq!(hits.len(), 950);
    assert_eq!(misses, vec![(950, "term_new".to_owned())]);

    cache.clear().unwrap();
    assert_eq!(cache.count().unwrap(), 0);
}

#[test]
fn cache_supports_concurrent_wal_writes_and_reads() {
    let dir = tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path().join("wal.db")).unwrap());

    let mut handles = Vec::new();
    for tid in 0..6 {
        let cache_clone = Arc::clone(&cache);
        handles.push(thread::spawn(move || {
            let opts = TranslationOptions::default();
            let scope = CacheScope::new("Gemini", "m1", "Vietnamese", &opts);
            for j in 0..5 {
                let k = format!("src_{tid}_{j}");
                let v = format!("tgt_{tid}_{j}");
                cache_clone.save_batch(&[&k], &[&v], &scope).unwrap();
                let (hits, _) = cache_clone.get_batch(&[&k], &scope).unwrap();
                assert_eq!(hits.get(&0), Some(&v));
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(cache.count().unwrap(), 30);
}
