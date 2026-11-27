use rakutrans_core::{
    AppConfig, I18nManager, MemorySecretStore, Provider, RateLimitPreset, SecretStore, ThemeMode,
    TranslationOptions, UiLanguage, get_all_languages, get_target_lang_code,
    normalize_language_name,
};
use tempfile::tempdir;

#[test]
fn languages_catalogue_sorted_and_normalization_works() {
    let langs = get_all_languages();
    assert!(langs.len() >= 70);
    for pair in langs.windows(2) {
        assert!(
            pair[0].name.to_lowercase() <= pair[1].name.to_lowercase(),
            "Languages must be alphabetically sorted by English name"
        );
    }

    assert_eq!(
        normalize_language_name(Some("vi")),
        "Tiếng Việt (Vietnamese)"
    );
    assert_eq!(
        normalize_language_name(Some("Vietnamese")),
        "Tiếng Việt (Vietnamese)"
    );
    assert_eq!(
        normalize_language_name(Some("Tiếng Việt")),
        "Tiếng Việt (Vietnamese)"
    );
    assert_eq!(
        normalize_language_name(Some("zh-tw")),
        "繁體中文 (Chinese (Traditional))"
    );
    assert_eq!(
        normalize_language_name(Some("繁體中文 (Chinese (Traditional))")),
        "繁體中文 (Chinese (Traditional))"
    );
    assert_eq!(normalize_language_name(None), "English (English)");
    assert_eq!(normalize_language_name(Some("   ")), "English (English)");
    assert_eq!(normalize_language_name(Some("Klingon")), "Klingon");

    assert_eq!(get_target_lang_code(Some("Tiếng Việt (Vietnamese)")), "vi");
    assert_eq!(get_target_lang_code(Some("Japanese")), "ja");
    assert_eq!(get_target_lang_code(Some("日本語")), "ja");
    assert_eq!(
        get_target_lang_code(Some("繁體中文 (Chinese (Traditional))")),
        "zh-tw"
    );
    assert_eq!(get_target_lang_code(Some("Klingon")), "kli");
    assert_eq!(get_target_lang_code(None), "en");
}

#[test]
fn config_save_load_clamps_values_and_omits_api_keys_from_json() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");

    let mut cfg = AppConfig {
        ui_language: UiLanguage::Vi,
        theme_mode: ThemeMode::Light,
        active_provider: Provider::Claude,
        temperature: Some(99.0),
        request_timeout: 1.0,
        batch_size: 9999,
        max_concurrent_requests: 0,
        target_language: "ja".to_owned(),
        translation_options: TranslationOptions {
            keep_it_terms: false,
            append_original_words: true,
            custom_context: "Fintech".to_owned(),
            bilingual_mode: true,
        },
        ..Default::default()
    };
    cfg.selected_models
        .insert(Provider::Claude, "  claude-sonnet-4-5  ".to_owned());
    cfg.base_urls
        .insert(Provider::OpenAi, "  http://localhost:11434/v1 ".to_owned());
    cfg.record_recent_target_language("fr");
    cfg.record_recent_target_language("vi");

    cfg.save_to(&cfg_path).unwrap();

    // Ensure api_keys are never persisted as plaintext in config.json
    let raw_json = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!raw_json.contains("api_keys"));

    let loaded = AppConfig::load_from(&cfg_path).unwrap();
    assert_eq!(loaded.ui_language, UiLanguage::Vi);
    assert_eq!(loaded.theme_mode, ThemeMode::Light);
    assert_eq!(loaded.active_provider, Provider::Claude);
    assert_eq!(loaded.temperature, Some(2.0));
    assert_eq!(loaded.request_timeout, 5.0);
    assert_eq!(loaded.batch_size, 500);
    assert_eq!(loaded.max_concurrent_requests, 1);
    assert_eq!(loaded.target_language, "日本語 (Japanese)");
    assert_eq!(loaded.get_active_model(), "claude-sonnet-4-5");
    assert_eq!(
        loaded.get_effective_base_url(Some(Provider::OpenAi)),
        "http://localhost:11434/v1"
    );
    assert_eq!(loaded.rate_limit_preset, RateLimitPreset::Custom);
    assert!(
        loaded
            .recent_target_languages
            .contains(&"日本語 (Japanese)".to_owned())
    );
    assert!(loaded.recent_target_languages.len() <= 3);
}

#[test]
fn config_rate_limit_presets_apply_and_detect() {
    let mut cfg = AppConfig::default();
    assert_eq!(cfg.detect_rate_limit_preset(), RateLimitPreset::Balanced);

    cfg.apply_rate_limit_preset(RateLimitPreset::SafeFree);
    assert_eq!(cfg.max_concurrent_requests, 1);
    assert_eq!(cfg.rpm_limit, 12);
    assert_eq!(cfg.tpm_limit, 100_000);
    assert_eq!(cfg.detect_rate_limit_preset(), RateLimitPreset::SafeFree);

    cfg.apply_rate_limit_preset(RateLimitPreset::FastPaid);
    assert_eq!(cfg.max_concurrent_requests, 4);
    assert_eq!(cfg.rpm_limit, 0);
    assert_eq!(cfg.detect_rate_limit_preset(), RateLimitPreset::FastPaid);

    cfg.batch_size = 42;
    assert_eq!(cfg.detect_rate_limit_preset(), RateLimitPreset::Custom);
}

#[test]
fn config_recovers_gracefully_from_corrupt_json() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("corrupt.json");
    std::fs::write(&cfg_path, "{ not valid json !!!").unwrap();

    let loaded = AppConfig::load_from(&cfg_path).unwrap();
    assert_eq!(loaded.active_provider, Provider::Gemini);
    assert_eq!(loaded.ui_language, UiLanguage::En);
}

#[test]
fn secret_store_manages_provider_api_keys_isolated() {
    let store = MemorySecretStore::new();
    let cfg = AppConfig::default();

    assert_eq!(
        store
            .get_secret(Provider::Gemini.keyring_account())
            .unwrap(),
        None
    );

    cfg.set_api_key(&store, Provider::Gemini, "  sk-test-gemini-123  ")
        .unwrap();
    assert_eq!(
        cfg.get_effective_api_key(&store, Some(Provider::Gemini))
            .unwrap(),
        "sk-test-gemini-123"
    );

    // Clearing key removes secret cleanly
    cfg.set_api_key(&store, Provider::Gemini, "   ").unwrap();
    assert_eq!(
        store
            .get_secret(Provider::Gemini.keyring_account())
            .unwrap(),
        None
    );
}

#[test]
fn i18n_catalogs_complete_and_format_placeholders() {
    let en_keys = I18nManager::export_catalog(UiLanguage::En);
    let ja_keys = I18nManager::export_catalog(UiLanguage::Ja);
    let vi_keys = I18nManager::export_catalog(UiLanguage::Vi);

    assert_eq!(en_keys.len(), 276);
    assert_eq!(ja_keys.len(), 276);
    assert_eq!(vi_keys.len(), 276);

    let mut i18n = I18nManager::new(UiLanguage::Vi);
    assert!(i18n.t("err_diag_quota_title").contains("429"));
    assert_eq!(
        i18n.t_fmt("progress_saved_file", &[("filename", "demo_vi.pdf")]),
        "Đã lưu: demo_vi.pdf"
    );

    // Unknown key returns itself
    assert_eq!(i18n.t("nonexistent_key_xyz"), "nonexistent_key_xyz");

    // Language switching works live
    i18n.set_language(UiLanguage::Ja);
    assert!(!i18n.t("err_diag_auth_title").is_empty());
    i18n.set_language(UiLanguage::En);
    assert!(i18n.t("err_diag_auth_title").contains("API"));
}
