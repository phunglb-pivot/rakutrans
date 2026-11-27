use rakutrans_core::{
    DiagnosticCategory, I18nManager, RakuTransError, UiLanguage, classify_provider_http_error,
    diagnose_error,
};

#[test]
fn diagnoses_quota_auth_lock_network_and_cancel_in_vietnamese() {
    let i18n = I18nManager::new(UiLanguage::Vi);

    let quota = diagnose_error(
        &RakuTransError::Other("429 Resource has been exhausted (check quota)".into()),
        &i18n,
    );
    assert_eq!(quota.category, DiagnosticCategory::Quota);
    assert!(quota.can_retry);
    assert!(quota.requires_settings);
    assert!(quota.title.contains("429"));

    let auth = diagnose_error(
        &RakuTransError::Other("401 Unauthorized: API_KEY_INVALID provided".into()),
        &i18n,
    );
    assert_eq!(auth.category, DiagnosticCategory::Auth);
    assert!(auth.requires_settings);
    assert!(auth.title.contains("API"));

    let lock = diagnose_error(
        &RakuTransError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied: sample.xlsx",
        )),
        &i18n,
    );
    assert_eq!(lock.category, DiagnosticCategory::FileLock);
    assert!(lock.can_retry);
    assert!(!lock.requires_settings);
    assert!(lock.title.to_lowercase().contains("khóa"));

    let net = diagnose_error(
        &RakuTransError::Network("Connection timed out".into()),
        &i18n,
    );
    assert_eq!(net.category, DiagnosticCategory::Network);
    assert!(net.can_retry);
    assert!(net.title.to_lowercase().contains("mạng"));

    let cancel = diagnose_error(&RakuTransError::Cancelled, &i18n);
    assert_eq!(cancel.category, DiagnosticCategory::Cancelled);
    assert!(cancel.title.to_lowercase().contains("hủy"));
}

#[test]
fn classifies_structured_http_provider_errors_precisely() {
    let i18n = I18nManager::new(UiLanguage::Vi);

    let auth_err = classify_provider_http_error(Some(401), None, None, "Upstream failure");
    assert_eq!(
        diagnose_error(&auth_err, &i18n).category,
        DiagnosticCategory::Auth
    );

    let quota_err = classify_provider_http_error(Some(429), None, Some(12.5), "Slow down");
    assert_eq!(
        diagnose_error(&quota_err, &i18n).category,
        DiagnosticCategory::Quota
    );

    let billing_err = classify_provider_http_error(
        Some(402),
        Some("RESOURCE_EXHAUSTED"),
        None,
        "402 RESOURCE_EXHAUSTED: Your prepayment credits are depleted.",
    );
    let billing_diag = diagnose_error(&billing_err, &i18n);
    assert_eq!(billing_diag.category, DiagnosticCategory::Quota);
    assert!(billing_diag.requires_settings);
    assert!(billing_diag.message.contains("402"));
    assert!(!billing_diag.title.contains("429"));

    let fmt_err = RakuTransError::Format("Output cut off".into());
    assert_eq!(
        diagnose_error(&fmt_err, &i18n).category,
        DiagnosticCategory::Format
    );

    // Server 500 mentioning "cancelled" must NOT be misclassified as user cancel
    let srv_err = classify_provider_http_error(
        Some(500),
        None,
        None,
        "Request cancelled by upstream gateway",
    );
    assert_eq!(
        diagnose_error(&srv_err, &i18n).category,
        DiagnosticCategory::General
    );

    // 404 model not found sets requires_settings = true
    let nf_err = classify_provider_http_error(Some(404), Some("model_not_found"), None, "No model");
    let nf_diag = diagnose_error(&nf_err, &i18n);
    assert_eq!(nf_diag.category, DiagnosticCategory::General);
    assert!(nf_diag.requires_settings);
}
