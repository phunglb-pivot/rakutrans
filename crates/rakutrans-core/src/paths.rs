//! OS-standard application directory resolution, smart output paths, and lock-safe saving.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use directories::ProjectDirs;
use regex::Regex;

use crate::languages::get_target_lang_code;

const SAFE_OUTPUT_PATH_MAX_ATTEMPTS: usize = 1000;
const SAFE_SAVE_MAX_ATTEMPTS: usize = 50;

static INDEXED_STEM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)\s*\((\d+)\)$").expect("valid regex"));

/// Returns the OS-standard application config directory, honoring `RAKUTRANS_HOME` when set.
pub fn get_app_config_dir() -> PathBuf {
    if let Ok(env_home) = std::env::var("RAKUTRANS_HOME") {
        let trimmed = env_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(proj) = ProjectDirs::from("com", "rakutrans", "RakuTrans AI") {
        return proj.config_dir().to_path_buf();
    }
    PathBuf::from(".rakutrans")
}

/// Returns the OS-standard application local data directory (for SQLite cache, model cache),
/// honoring `RAKUTRANS_HOME` when set.
pub fn get_app_data_dir() -> PathBuf {
    if let Ok(env_home) = std::env::var("RAKUTRANS_HOME") {
        let trimmed = env_home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(proj) = ProjectDirs::from("com", "rakutrans", "RakuTrans AI") {
        return proj.data_local_dir().to_path_buf();
    }
    PathBuf::from(".rakutrans")
}

fn split_indexed_stem(stem: &str) -> (String, usize) {
    if let Some(caps) = INDEXED_STEM_RE.captures(stem)
        && let (Some(base), Some(num)) = (caps.get(1), caps.get(2))
        && let Ok(parsed) = num.as_str().parse::<usize>()
    {
        return (base.as_str().trim_end().to_owned(), parsed + 1);
    }
    (stem.to_owned(), 1)
}

fn format_path_parts(parent: &Path, stem: &str, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        parent.join(stem)
    } else {
        parent.join(format!("{stem}{suffix}"))
    }
}

fn split_stem_and_dot_suffix(path: &Path) -> (String, String) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output")
        .to_owned();
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    (stem, suffix)
}

/// If `target_path` does not exist on disk, returns it unchanged.
/// Otherwise returns the first non-colliding indexed variant: `name (1).ext`, `name (2).ext`, etc.,
/// avoiding nested `name (1) (1).ext`.
pub fn get_unique_output_path(target_path: &Path) -> PathBuf {
    if !target_path.exists() {
        return target_path.to_path_buf();
    }

    let parent = target_path.parent().unwrap_or_else(|| Path::new(""));
    let (stem, suffix) = split_stem_and_dot_suffix(target_path);
    let (base_stem, mut counter) = split_indexed_stem(&stem);

    for _ in 0..SAFE_OUTPUT_PATH_MAX_ATTEMPTS {
        let candidate = format_path_parts(parent, &format!("{base_stem} ({counter})"), &suffix);
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format_path_parts(parent, &format!("{base_stem} ({nanos:x})"), &suffix)
}

/// Computes an intelligent, non-colliding output path for translation or format conversion.
///
/// - Translation mode (`target_lang = Some(...)`):
///   `report.xlsx` -> `report_vi.xlsx` (or `report_vi (1).xlsx` if exists).
///   Avoids double language suffixes (`report_vi.xlsx` -> `report_vi (1).xlsx`).
///   Appends `_bilingual` when `is_bilingual` is true.
/// - Convert mode (`target_lang = None`): keeps original stem with `target_format`.
pub fn get_smart_output_path(
    source_path: &Path,
    target_lang: Option<&str>,
    target_format: Option<&str>,
    is_bilingual: bool,
    custom_output_path: Option<&Path>,
) -> PathBuf {
    if let Some(custom) = custom_output_path {
        return custom.to_path_buf();
    }

    let parent = source_path.parent().unwrap_or_else(|| Path::new(""));
    let (src_stem, src_suffix) = split_stem_and_dot_suffix(source_path);
    let suffix = match target_format.map(str::trim).filter(|s| !s.is_empty()) {
        Some(fmt) if fmt.starts_with('.') => fmt.to_owned(),
        Some(fmt) => format!(".{fmt}"),
        None => src_suffix,
    };

    let stem_base = if let Some(lang) = target_lang {
        let code = get_target_lang_code(Some(lang));
        let tag = format!("_{code}");
        let mut base = if src_stem.ends_with(&tag) {
            src_stem
        } else {
            format!("{src_stem}{tag}")
        };
        if is_bilingual {
            base.push_str("_bilingual");
        }
        base
    } else {
        src_stem
    };

    let desired = format_path_parts(parent, &stem_base, &suffix);
    get_unique_output_path(&desired)
}

fn is_file_lock_io_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    // Unix: EACCES (13), EPERM (1), EBUSY (16), ETXTBSY (26)
    // Windows: ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
    matches!(err.raw_os_error(), Some(1 | 13 | 16 | 26 | 32 | 33))
}

/// Runs `save_fn(path)`. If the destination is locked/busy (e.g. open in Excel/Word),
/// automatically retries with `name (1).ext`, `name (2).ext`, etc. up to 50 attempts.
pub fn safe_save_file<F>(mut save_fn: F, target_path: &Path) -> io::Result<PathBuf>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let parent = target_path.parent().unwrap_or_else(|| Path::new(""));
    let (stem, suffix) = split_stem_and_dot_suffix(target_path);
    let (base_stem, mut counter) = split_indexed_stem(&stem);

    let mut candidate = target_path.to_path_buf();
    for attempt in 0..=SAFE_SAVE_MAX_ATTEMPTS {
        if let Some(p) = candidate.parent()
            && !p.as_os_str().is_empty()
        {
            std::fs::create_dir_all(p)?;
        }
        match save_fn(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if is_file_lock_io_error(&err) && attempt < SAFE_SAVE_MAX_ATTEMPTS => {
                candidate = format_path_parts(parent, &format!("{base_stem} ({counter})"), &suffix);
                counter += 1;
            }
            Err(err) => return Err(err),
        }
    }

    unreachable!("loop returns on final attempt")
}
