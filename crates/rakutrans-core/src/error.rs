//! Structured error taxonomy and user-facing diagnostic classification.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::i18n::I18nManager;

const GENERAL_MSG_MAX_CHARS: usize = 180;

/// Core typed error enum shared across RakuTrans AI v2 crates.
#[derive(Debug, Error)]
pub enum RakuTransError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("File is locked or permission denied: {0}")]
    FileLocked(String),

    #[error("Operation cancelled by user")]
    Cancelled,

    #[error("Authentication failed (HTTP {status:?}): {message}")]
    Auth {
        status: Option<u16>,
        code: Option<String>,
        message: String,
    },

    #[error("Billing or quota credits exhausted (HTTP {status:?}): {message}")]
    Billing {
        status: Option<u16>,
        code: Option<String>,
        message: String,
    },

    #[error("Rate limit exceeded (HTTP {status:?}): {message}")]
    RateLimit {
        status: Option<u16>,
        code: Option<String>,
        retry_after_secs: Option<f64>,
        message: String,
    },

    #[error("Network or timeout error: {0}")]
    Network(String),

    #[error("Structured output format mismatch: {0}")]
    Format(String),

    #[error("Model or endpoint not found (HTTP {status:?}): {message}")]
    ModelNotFound {
        status: Option<u16>,
        message: String,
    },

    #[error("Unsupported file format: {0}")]
    UnsupportedFormat(String),

    #[error("Scanned image-only PDF detected (no selectable text layer)")]
    ScannedPdf,

    #[error("Secret store error: {0}")]
    SecretStore(String),

    #[error("Cache error: {0}")]
    Cache(String),

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, RakuTransError>;

/// High-level diagnostic category rendered by the UI error modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCategory {
    Quota,
    Auth,
    Network,
    FileLock,
    Format,
    Cancelled,
    General,
}

/// Actionable, localized diagnostic summary derived from an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticInfo {
    pub category: DiagnosticCategory,
    pub title: String,
    pub message: String,
    pub action_advice: String,
    pub can_retry: bool,
    pub requires_settings: bool,
    pub technical_details: String,
}

const AUTH_ERROR_CODES: &[&str] = &[
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "unauthenticated",
    "permission_denied",
];

const BILLING_ERROR_CODES: &[&str] = &[
    "insufficient_quota",
    "billing_hard_limit_reached",
    "credit_balance_too_low",
];

const RATE_LIMIT_ERROR_CODES: &[&str] = &[
    "resource_exhausted",
    "rate_limit_exceeded",
    "rate_limit_error",
    "overloaded_error",
];

const NOT_FOUND_ERROR_CODES: &[&str] = &[
    "not_found",
    "not_found_error",
    "model_not_found",
    "model_not_selected",
];

/// Classifies an HTTP provider error (status + optional structured provider error code + message)
/// into the appropriate [`RakuTransError`] variant.
pub fn classify_provider_http_error(
    status: Option<u16>,
    error_code: Option<&str>,
    retry_after_secs: Option<f64>,
    message: impl Into<String>,
) -> RakuTransError {
    let msg = message.into();
    let norm_code = error_code.map(|c| c.trim().to_ascii_lowercase());
    let code_ref = norm_code.as_deref();

    if matches!(status, Some(401 | 403)) || code_ref.is_some_and(|c| AUTH_ERROR_CODES.contains(&c))
    {
        return RakuTransError::Auth {
            status,
            code: norm_code,
            message: msg,
        };
    }

    if status == Some(402) || code_ref.is_some_and(|c| BILLING_ERROR_CODES.contains(&c)) {
        return RakuTransError::Billing {
            status,
            code: norm_code,
            message: msg,
        };
    }

    if matches!(status, Some(429 | 529))
        || code_ref.is_some_and(|c| RATE_LIMIT_ERROR_CODES.contains(&c))
    {
        return RakuTransError::RateLimit {
            status,
            code: norm_code,
            retry_after_secs,
            message: msg,
        };
    }

    if status == Some(404) || code_ref.is_some_and(|c| NOT_FOUND_ERROR_CODES.contains(&c)) {
        return RakuTransError::ModelNotFound {
            status,
            message: msg,
        };
    }

    if matches!(status, Some(408 | 504)) {
        return RakuTransError::Network(msg);
    }

    RakuTransError::Other(msg)
}

fn truncate_general_message(raw: &str) -> String {
    if raw.chars().count() < GENERAL_MSG_MAX_CHARS {
        raw.to_owned()
    } else {
        let prefix: String = raw.chars().take(GENERAL_MSG_MAX_CHARS).collect();
        format!("{prefix}...")
    }
}

/// Converts a structured [`RakuTransError`] into localized, actionable [`DiagnosticInfo`].
pub fn diagnose_error(err: &RakuTransError, i18n: &I18nManager) -> DiagnosticInfo {
    let raw = err.to_string();

    match err {
        RakuTransError::Cancelled => DiagnosticInfo {
            category: DiagnosticCategory::Cancelled,
            title: i18n.t("err_diag_cancel_title"),
            message: i18n.t("err_diag_cancel_msg"),
            action_advice: i18n.t("err_diag_cancel_advice"),
            can_retry: true,
            requires_settings: false,
            technical_details: raw,
        },
        RakuTransError::FileLocked(_) => DiagnosticInfo {
            category: DiagnosticCategory::FileLock,
            title: i18n.t("err_diag_lock_title"),
            message: i18n.t("err_diag_lock_msg"),
            action_advice: i18n.t("err_diag_lock_advice"),
            can_retry: true,
            requires_settings: false,
            technical_details: raw,
        },
        RakuTransError::Io(io_err)
            if io_err.kind() == std::io::ErrorKind::PermissionDenied
                || matches!(io_err.raw_os_error(), Some(13 | 16 | 26 | 32 | 33)) =>
        {
            DiagnosticInfo {
                category: DiagnosticCategory::FileLock,
                title: i18n.t("err_diag_lock_title"),
                message: i18n.t("err_diag_lock_msg"),
                action_advice: i18n.t("err_diag_lock_advice"),
                can_retry: true,
                requires_settings: false,
                technical_details: raw,
            }
        }
        RakuTransError::Auth { .. } => DiagnosticInfo {
            category: DiagnosticCategory::Auth,
            title: i18n.t("err_diag_auth_title"),
            message: i18n.t("err_diag_auth_msg"),
            action_advice: i18n.t("err_diag_auth_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw,
        },
        RakuTransError::Billing { .. } => DiagnosticInfo {
            category: DiagnosticCategory::Quota,
            title: i18n.t("err_diag_billing_title"),
            message: i18n.t("err_diag_billing_msg"),
            action_advice: i18n.t("err_diag_billing_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw,
        },
        RakuTransError::RateLimit { .. } => DiagnosticInfo {
            category: DiagnosticCategory::Quota,
            title: i18n.t("err_diag_quota_title"),
            message: i18n.t("err_diag_quota_msg"),
            action_advice: i18n.t("err_diag_quota_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw,
        },
        RakuTransError::Network(_) => DiagnosticInfo {
            category: DiagnosticCategory::Network,
            title: i18n.t("err_diag_network_title"),
            message: i18n.t("err_diag_network_msg"),
            action_advice: i18n.t("err_diag_network_advice"),
            can_retry: true,
            requires_settings: false,
            technical_details: raw,
        },
        RakuTransError::Format(_) => DiagnosticInfo {
            category: DiagnosticCategory::Format,
            title: i18n.t("err_diag_format_title"),
            message: i18n.t("err_diag_format_msg"),
            action_advice: i18n.t("err_diag_format_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw,
        },
        RakuTransError::ModelNotFound { .. } => DiagnosticInfo {
            category: DiagnosticCategory::General,
            title: i18n.t("err_diag_general_title"),
            message: truncate_general_message(&raw),
            action_advice: i18n.t("err_diag_general_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw,
        },
        RakuTransError::ScannedPdf => DiagnosticInfo {
            category: DiagnosticCategory::General,
            title: i18n.t("err_diag_general_title"),
            message: i18n.t("err_scanned_pdf_ocr"),
            action_advice: i18n.t("err_diag_general_advice"),
            can_retry: false,
            requires_settings: false,
            technical_details: raw,
        },
        RakuTransError::Io(_)
        | RakuTransError::UnsupportedFormat(_)
        | RakuTransError::SecretStore(_)
        | RakuTransError::Cache(_)
        | RakuTransError::InvalidInput(_)
        | RakuTransError::Other(_) => diagnose_unstructured_fallback(&raw, i18n),
    }
}

fn diagnose_unstructured_fallback(raw: &str, i18n: &I18nManager) -> DiagnosticInfo {
    let lower = raw.to_ascii_lowercase();

    if [
        "permission denied",
        "errno 13",
        "sharing violation",
        "used by another process",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return DiagnosticInfo {
            category: DiagnosticCategory::FileLock,
            title: i18n.t("err_diag_lock_title"),
            message: i18n.t("err_diag_lock_msg"),
            action_advice: i18n.t("err_diag_lock_advice"),
            can_retry: true,
            requires_settings: false,
            technical_details: raw.to_owned(),
        };
    }

    if [
        "prepayment credits",
        "credits are depleted",
        "credit_balance_too_low",
        "billing_hard_limit_reached",
        "insufficient_quota",
        "credit balance",
        "billing",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return DiagnosticInfo {
            category: DiagnosticCategory::Quota,
            title: i18n.t("err_diag_billing_title"),
            message: i18n.t("err_diag_billing_msg"),
            action_advice: i18n.t("err_diag_billing_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw.to_owned(),
        };
    }

    if [
        "429",
        "resource_exhausted",
        "quota",
        "rate limit",
        "rate_limit",
        "too many requests",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return DiagnosticInfo {
            category: DiagnosticCategory::Quota,
            title: i18n.t("err_diag_quota_title"),
            message: i18n.t("err_diag_quota_msg"),
            action_advice: i18n.t("err_diag_quota_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw.to_owned(),
        };
    }

    if [
        "401",
        "403",
        "api_key",
        "unauthorized",
        "forbidden",
        "invalid api key",
        "api_key_invalid",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return DiagnosticInfo {
            category: DiagnosticCategory::Auth,
            title: i18n.t("err_diag_auth_title"),
            message: i18n.t("err_diag_auth_msg"),
            action_advice: i18n.t("err_diag_auth_advice"),
            can_retry: true,
            requires_settings: true,
            technical_details: raw.to_owned(),
        };
    }

    if [
        "connection",
        "timeout",
        "timed out",
        "network",
        "socket",
        "dns",
        "getaddrinfo",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return DiagnosticInfo {
            category: DiagnosticCategory::Network,
            title: i18n.t("err_diag_network_title"),
            message: i18n.t("err_diag_network_msg"),
            action_advice: i18n.t("err_diag_network_advice"),
            can_retry: true,
            requires_settings: false,
            technical_details: raw.to_owned(),
        };
    }

    DiagnosticInfo {
        category: DiagnosticCategory::General,
        title: i18n.t("err_diag_general_title"),
        message: truncate_general_message(raw),
        action_advice: i18n.t("err_diag_general_advice"),
        can_retry: true,
        requires_settings: false,
        technical_details: raw.to_owned(),
    }
}
