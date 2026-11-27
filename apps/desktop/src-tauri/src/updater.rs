//! Async GitHub Releases update checker for RakuTrans AI v2.

use std::cmp::Ordering;
use std::time::Duration;

use rakutrans_core::{APP_VERSION, GITHUB_REPO, I18nManager, UiLanguage};
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;

const UPDATE_TIMEOUT_SECS: u64 = 8;

/// Release metadata returned when checking GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub download_url: String,
    pub asset_name: String,
    pub release_notes: String,
    pub published_at: String,
}

/// Structured result of an application update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateCheckResult {
    /// `"update_available"` | `"up_to_date"` | `"error"`
    pub status: String,
    pub info: Option<UpdateInfo>,
    pub error_message: String,
}

pub fn latest_release_api_url() -> String {
    format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
}

pub fn releases_page_url() -> String {
    format!("https://github.com/{GITHUB_REPO}/releases")
}

/// Strips whitespace and a leading `v`/`V` prefix from a semantic version string.
pub fn normalize_version_str(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .map(str::trim)
        .unwrap_or(trimmed)
        .to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreToken {
    Num(u64),
    Text(String),
}

impl Ord for PreToken {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreToken::Num(a), PreToken::Num(b)) => a.cmp(b),
            (PreToken::Num(_), PreToken::Text(_)) => Ordering::Less,
            (PreToken::Text(_), PreToken::Num(_)) => Ordering::Greater,
            (PreToken::Text(a), PreToken::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreToken {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_version(version_str: &str) -> (Vec<u64>, Vec<PreToken>) {
    let cleaned = normalize_version_str(version_str);
    if cleaned.is_empty() {
        return (vec![0], Vec::new());
    }

    let without_build = cleaned.split('+').next().unwrap_or("").trim();
    let (core_part, pre_part) = match without_build.split_once('-') {
        Some((core, pre)) => (core, pre),
        None => (without_build, ""),
    };

    let mut core_nums = Vec::new();
    for seg in core_part.split('.') {
        let digits: String = seg
            .trim()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let val = digits.parse::<u64>().unwrap_or(0);
        core_nums.push(val);
    }
    if core_nums.is_empty() {
        core_nums.push(0);
    }

    let mut pre_tokens = Vec::new();
    if !pre_part.trim().is_empty() {
        for tok in pre_part
            .trim()
            .split(['.', '-', '_'])
            .filter(|s| !s.is_empty())
        {
            if tok.chars().all(|c| c.is_ascii_digit()) {
                pre_tokens.push(PreToken::Num(tok.parse::<u64>().unwrap_or(0)));
            } else {
                pre_tokens.push(PreToken::Text(tok.to_ascii_lowercase()));
            }
        }
    }

    (core_nums, pre_tokens)
}

/// Returns `true` if `latest` represents a strictly newer semantic version than `current`.
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    let (mut l_core, l_pre) = parse_version(latest);
    let (mut c_core, c_pre) = parse_version(current);

    let max_len = l_core.len().max(c_core.len());
    l_core.resize(max_len, 0);
    c_core.resize(max_len, 0);

    match l_core.cmp(&c_core) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => match (l_pre.is_empty(), c_pre.is_empty()) {
            (true, false) => true,  // Stable release beats prerelease
            (false, true) => false, // Prerelease does not beat stable
            _ => l_pre > c_pre,
        },
    }
}

pub fn is_safe_https_url(url: &str) -> bool {
    url.trim().to_ascii_lowercase().starts_with("https://")
}

/// Picks the best installer download URL and filename for the given OS (`"macos"`, `"windows"`, `"linux"`).
pub fn pick_platform_asset(assets: &[Value], os_name: &str) -> (String, String) {
    let valid: Vec<(String, String)> = assets
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.trim();
            let url = item.get("browser_download_url")?.as_str()?.trim();
            if !name.is_empty() && is_safe_https_url(url) {
                Some((name.to_owned(), url.to_owned()))
            } else {
                None
            }
        })
        .collect();

    if valid.is_empty() {
        return (String::new(), String::new());
    }

    let find_best = |predicates: &[fn(&str) -> bool]| -> (String, String) {
        for pred in predicates {
            for (name, url) in &valid {
                if pred(&name.to_ascii_lowercase()) {
                    return (url.clone(), name.clone());
                }
            }
        }
        (String::new(), String::new())
    };

    match os_name.to_ascii_lowercase().as_str() {
        "macos" | "darwin" => find_best(&[
            |n| {
                n.ends_with(".dmg")
                    && (n.contains("mac")
                        || n.contains("darwin")
                        || n.contains("osx")
                        || n.contains("aarch64")
                        || n.contains("universal"))
            },
            |n| n.ends_with(".dmg"),
            |n| n.ends_with(".pkg"),
            |n| n.ends_with(".zip") && (n.contains("mac") || n.contains("darwin")),
        ]),
        "windows" => find_best(&[
            |n| {
                n.ends_with(".exe")
                    && (n.contains("setup") || n.contains("installer") || n.contains("win"))
            },
            |n| n.ends_with(".exe"),
            |n| n.ends_with(".msi"),
            |n| n.ends_with(".zip") && n.contains("win"),
        ]),
        _ => find_best(&[
            |n| n.ends_with(".appimage"),
            |n| n.ends_with(".deb"),
            |n| n.ends_with(".rpm"),
            |n| n.ends_with(".tar.gz"),
            |n| n.ends_with(".zip"),
        ]),
    }
}

/// Checks GitHub Releases asynchronously for a newer version of RakuTrans AI.
pub async fn check_for_updates(ui_lang: UiLanguage) -> UpdateCheckResult {
    check_for_updates_from_url(
        APP_VERSION,
        &latest_release_api_url(),
        &releases_page_url(),
        std::env::consts::OS,
        ui_lang,
    )
    .await
}

pub async fn check_for_updates_from_url(
    current_version: &str,
    api_url: &str,
    releases_url: &str,
    os_name: &str,
    ui_lang: UiLanguage,
) -> UpdateCheckResult {
    let i18n = I18nManager::new(ui_lang);
    let norm_current = {
        let s = normalize_version_str(current_version);
        if s.is_empty() { "0.0.0".to_owned() } else { s }
    };

    let client = match Client::builder()
        .timeout(Duration::from_secs(UPDATE_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return UpdateCheckResult {
                status: "error".to_owned(),
                info: None,
                error_message: e.to_string(),
            };
        }
    };

    let resp = match client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", format!("RakuTransAI/{norm_current}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return UpdateCheckResult {
                status: "error".to_owned(),
                info: None,
                error_message: e.to_string(),
            };
        }
    };

    let status_code = resp.status();
    if status_code.as_u16() == 404 {
        return UpdateCheckResult {
            status: "up_to_date".to_owned(),
            info: Some(UpdateInfo {
                current_version: norm_current.clone(),
                latest_version: norm_current,
                has_update: false,
                release_url: releases_url.to_owned(),
                download_url: releases_url.to_owned(),
                asset_name: String::new(),
                release_notes: String::new(),
                published_at: String::new(),
            }),
            error_message: String::new(),
        };
    }
    if matches!(status_code.as_u16(), 403 | 429) {
        let code_str = status_code.as_u16().to_string();
        return UpdateCheckResult {
            status: "error".to_owned(),
            info: None,
            error_message: i18n.t_fmt("update_err_rate_limit", &[("code", &code_str)]),
        };
    }
    if !status_code.is_success() {
        let code_str = status_code.as_u16().to_string();
        let reason = status_code.canonical_reason().unwrap_or("Error");
        return UpdateCheckResult {
            status: "error".to_owned(),
            info: None,
            error_message: i18n.t_fmt(
                "update_err_http",
                &[("code", &code_str), ("reason", reason)],
            ),
        };
    }

    let payload: Value = match resp.json::<Value>().await {
        Ok(v) if v.is_object() => v,
        _ => {
            return UpdateCheckResult {
                status: "error".to_owned(),
                info: None,
                error_message: i18n.t("update_err_invalid_metadata"),
            };
        }
    };

    if payload.get("draft").and_then(Value::as_bool) == Some(true) {
        return UpdateCheckResult {
            status: "up_to_date".to_owned(),
            info: Some(UpdateInfo {
                current_version: norm_current.clone(),
                latest_version: norm_current,
                has_update: false,
                release_url: releases_url.to_owned(),
                download_url: releases_url.to_owned(),
                asset_name: String::new(),
                release_notes: String::new(),
                published_at: String::new(),
            }),
            error_message: String::new(),
        };
    }

    let raw_tag = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .or_else(|| payload.get("name").and_then(Value::as_str))
        .unwrap_or("");
    let latest_version = normalize_version_str(raw_tag);
    if latest_version.is_empty() {
        return UpdateCheckResult {
            status: "error".to_owned(),
            info: None,
            error_message: i18n.t("update_err_missing_tag"),
        };
    }

    let html_url = payload
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|u| is_safe_https_url(u))
        .unwrap_or(releases_url)
        .to_owned();

    let empty_assets = Vec::new();
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .unwrap_or(&empty_assets);
    let (asset_url, asset_name) = pick_platform_asset(assets, os_name);
    let download_url = if asset_url.is_empty() {
        html_url.clone()
    } else {
        asset_url
    };

    let release_notes = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let published_at = payload
        .get("published_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();

    let has_update = is_newer_version(&latest_version, &norm_current);
    UpdateCheckResult {
        status: if has_update {
            "update_available".to_owned()
        } else {
            "up_to_date".to_owned()
        },
        info: Some(UpdateInfo {
            current_version: norm_current,
            latest_version,
            has_update,
            release_url: html_url,
            download_url,
            asset_name,
            release_notes,
            published_at,
        }),
        error_message: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn semver_comparison_handles_prereleases_and_prefixes() {
        assert!(is_newer_version("v2.0.0", "2.0.0-alpha.0"));
        assert!(is_newer_version("2.0.1", "2.0.0"));
        assert!(is_newer_version("2.0.0-beta.1", "2.0.0-alpha.9"));
        assert!(!is_newer_version("2.0.0-alpha.0", "2.0.0"));
        assert!(!is_newer_version("v2.0.0", "2.0.0"));
        assert!(!is_newer_version("1.9.9", "2.0.0"));
    }

    #[test]
    fn picks_matching_platform_installer() {
        let assets = vec![
            json!({"name": "RakuTrans_2.0.0_x64-setup.exe", "browser_download_url": "https://example.com/win.exe"}),
            json!({"name": "RakuTrans_2.0.0_aarch64.dmg", "browser_download_url": "https://example.com/mac.dmg"}),
            json!({"name": "RakuTrans_2.0.0_amd64.AppImage", "browser_download_url": "https://example.com/linux.AppImage"}),
            json!({"name": "insecure.dmg", "browser_download_url": "http://insecure.example/mac.dmg"}),
        ];

        assert_eq!(
            pick_platform_asset(&assets, "macos"),
            (
                "https://example.com/mac.dmg".to_owned(),
                "RakuTrans_2.0.0_aarch64.dmg".to_owned()
            )
        );
        assert_eq!(
            pick_platform_asset(&assets, "windows"),
            (
                "https://example.com/win.exe".to_owned(),
                "RakuTrans_2.0.0_x64-setup.exe".to_owned()
            )
        );
        assert_eq!(
            pick_platform_asset(&assets, "linux"),
            (
                "https://example.com/linux.AppImage".to_owned(),
                "RakuTrans_2.0.0_amd64.AppImage".to_owned()
            )
        );
    }
}
