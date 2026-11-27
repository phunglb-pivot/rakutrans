//! Thread-safe SQLite WAL translation memory cache for RakuTrans AI v2.
//!
//! Uses a clean v2 schema storing `provider`, `model`, `prompt_version`, `mode`,
//! canonicalized language pairs, and deterministic `blake3` hashes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rakutrans_core::{TranslationOptions, get_app_data_dir, normalize_language_name};
use rusqlite::{Connection, ErrorCode, params_from_iter};
use thiserror::Error;

pub const CACHE_DB_FILE_NAME: &str = "translation_cache.db";
pub const CACHE_SCHEMA_VERSION: i32 = 1;
pub const PROMPT_VERSION: &str = "v2.0";

const SQL_CHUNK_SIZE: usize = 400;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 10_000;
const SQLITE_WRITE_MAX_RETRIES: usize = 4;
const SQLITE_RETRY_BASE_DELAY_MS: u64 = 50;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Cache write lock poisoned")]
    LockPoisoned,
}

pub type Result<T> = std::result::Result<T, CacheError>;

/// Result of a batch cache lookup: `(cached_by_index, uncached_index_text_pairs)`.
pub type BatchLookupResult = (HashMap<usize, String>, Vec<(usize, String)>);

/// Translation mode affecting prompt formatting and cache isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CacheMode {
    #[default]
    Batch,
    Markdown,
    PlainText,
}

impl CacheMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            CacheMode::Batch => "batch",
            CacheMode::Markdown => "markdown",
            CacheMode::PlainText => "plain_text",
        }
    }
}

/// Parameters scoping a cache lookup or write.
#[derive(Debug, Clone)]
pub struct CacheScope<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub prompt_version: &'a str,
    pub mode: CacheMode,
    pub source_lang: Option<&'a str>,
    pub target_lang: &'a str,
    pub options: &'a TranslationOptions,
}

impl<'a> CacheScope<'a> {
    pub fn new(
        provider: &'a str,
        model: &'a str,
        target_lang: &'a str,
        options: &'a TranslationOptions,
    ) -> Self {
        Self {
            provider,
            model,
            prompt_version: PROMPT_VERSION,
            mode: CacheMode::Batch,
            source_lang: None,
            target_lang,
            options,
        }
    }

    pub fn with_source_lang(mut self, source_lang: Option<&'a str>) -> Self {
        self.source_lang = source_lang;
        self
    }

    pub fn with_mode(mut self, mode: CacheMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_prompt_version(mut self, prompt_version: &'a str) -> Self {
        self.prompt_version = prompt_version;
        self
    }
}

/// Normalizes `(source_lang, target_lang)` so CLI/GUI aliases share cache entries.
pub fn normalize_cache_langs(source_lang: Option<&str>, target_lang: &str) -> (String, String) {
    let src_raw = source_lang.unwrap_or("").trim();
    let norm_src = if src_raw.is_empty() || src_raw.eq_ignore_ascii_case("auto") {
        "auto".to_owned()
    } else {
        normalize_language_name(Some(src_raw))
    };

    let tgt_raw = target_lang.trim();
    let norm_tgt = if tgt_raw.is_empty() {
        String::new()
    } else {
        normalize_language_name(Some(tgt_raw))
    };

    (norm_src, norm_tgt)
}

/// Computes a deterministic 32-hex-char (`blake3`) digest of options + provider + model + mode + prompt version.
pub fn compute_options_hash(scope: &CacheScope<'_>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(scope.prompt_version.trim().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(scope.provider.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(scope.model.trim().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(scope.mode.as_str().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(if scope.options.keep_it_terms {
        b"1"
    } else {
        b"0"
    });
    hasher.update(b"\x1f");
    hasher.update(if scope.options.append_original_words {
        b"1"
    } else {
        b"0"
    });
    hasher.update(b"\x1f");
    hasher.update(scope.options.custom_context.trim().as_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
}

fn compute_row_cache_key(
    norm_src: &str,
    norm_tgt: &str,
    options_hash: &str,
    source_text: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(norm_src.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(norm_tgt.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(options_hash.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(source_text.as_bytes());
    hasher.finalize().to_hex().to_string()
}

fn unix_timestamp_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Thread-safe local translation memory cache backed by SQLite (WAL mode).
#[derive(Debug)]
pub struct TranslationCache {
    db_path: PathBuf,
    write_lock: Mutex<()>,
}

impl TranslationCache {
    /// Opens or creates the cache database at the default OS local data directory.
    pub fn open_default() -> Result<Self> {
        Self::open(get_app_data_dir().join(CACHE_DB_FILE_NAME))
    }

    /// Opens or creates a cache database at `db_path` and applies v2 schema initialization.
    pub fn open(db_path: impl Into<PathBuf>) -> Result<Self> {
        let cache = Self {
            db_path: db_path.into(),
            write_lock: Mutex::new(()),
        };
        cache.init_db()?;
        Ok(cache)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn connect(&self) -> Result<Connection> {
        if let Some(parent) = self.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
        Ok(conn)
    }

    fn run_write<T, F>(&self, mut op: F) -> Result<T>
    where
        F: FnMut(&mut Connection) -> rusqlite::Result<T>,
    {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| CacheError::LockPoisoned)?;
        let mut last_err: Option<rusqlite::Error> = None;

        for attempt in 0..SQLITE_WRITE_MAX_RETRIES {
            let mut conn = self.connect()?;
            match op(&mut conn) {
                Ok(val) => return Ok(val),
                Err(err)
                    if is_sqlite_busy_or_locked(&err) && attempt + 1 < SQLITE_WRITE_MAX_RETRIES =>
                {
                    last_err = Some(err);
                    let delay_ms = SQLITE_RETRY_BASE_DELAY_MS * (1u64 << attempt);
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
                Err(err) => return Err(CacheError::Sqlite(err)),
            }
        }

        Err(CacheError::Sqlite(
            last_err.expect("retry loop records error before exhaustion"),
        ))
    }

    fn init_db(&self) -> Result<()> {
        self.run_write(|conn| {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version < CACHE_SCHEMA_VERSION {
                conn.execute_batch(
                    "
                    CREATE TABLE IF NOT EXISTS translations (
                        cache_key       TEXT PRIMARY KEY,
                        provider        TEXT NOT NULL,
                        model           TEXT NOT NULL,
                        prompt_version  TEXT NOT NULL,
                        mode            TEXT NOT NULL,
                        source_lang     TEXT NOT NULL,
                        target_lang     TEXT NOT NULL,
                        options_hash    TEXT NOT NULL,
                        source_text     TEXT NOT NULL,
                        translated_text TEXT NOT NULL,
                        created_at      INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_lookup_exact
                        ON translations (source_lang, target_lang, options_hash, source_text);
                    CREATE INDEX IF NOT EXISTS idx_lookup_auto
                        ON translations (target_lang, options_hash, source_text);
                    ",
                )?;
                conn.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)?;
            }
            Ok(())
        })
    }

    /// Looks up a batch of source texts.
    ///
    /// Returns `(cached_map, uncached_list)`:
    /// - `cached_map`: `{original_index -> translated_text}`
    /// - `uncached_list`: `[(original_index, source_text)]`
    ///
    /// When `scope.source_lang` is `None` or `"auto"`, matches entries across any `source_lang`
    /// while prioritizing `"auto"` entries first, then most recently created.
    pub fn get_batch<S: AsRef<str>>(
        &self,
        texts: &[S],
        scope: &CacheScope<'_>,
    ) -> Result<BatchLookupResult> {
        if texts.is_empty() {
            return Ok((HashMap::new(), Vec::new()));
        }

        let (norm_src, norm_tgt) = normalize_cache_langs(scope.source_lang, scope.target_lang);
        let opt_hash = compute_options_hash(scope);

        let mut seen = HashSet::new();
        let mut unique_queries: Vec<&str> = Vec::new();
        for t in texts {
            let s = t.as_ref();
            if seen.insert(s) {
                unique_queries.push(s);
            }
        }

        let conn = self.connect()?;
        let mut db_map: HashMap<String, String> = HashMap::new();

        for chunk in unique_queries.chunks(SQL_CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            if norm_src == "auto" {
                let sql = format!(
                    "SELECT source_text, translated_text FROM translations
                     WHERE target_lang = ? AND options_hash = ? AND source_text IN ({placeholders})
                     ORDER BY (source_lang = 'auto') DESC, created_at DESC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut params: Vec<&str> = Vec::with_capacity(2 + chunk.len());
                params.push(&norm_tgt);
                params.push(&opt_hash);
                params.extend_from_slice(chunk);
                let mut rows = stmt.query(params_from_iter(params))?;
                while let Some(row) = rows.next()? {
                    let src: String = row.get(0)?;
                    let tr: String = row.get(1)?;
                    db_map.entry(src).or_insert(tr);
                }
            } else {
                let sql = format!(
                    "SELECT source_text, translated_text FROM translations
                     WHERE source_lang = ? AND target_lang = ? AND options_hash = ?
                       AND source_text IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut params: Vec<&str> = Vec::with_capacity(3 + chunk.len());
                params.push(&norm_src);
                params.push(&norm_tgt);
                params.push(&opt_hash);
                params.extend_from_slice(chunk);
                let mut rows = stmt.query(params_from_iter(params))?;
                while let Some(row) = rows.next()? {
                    let src: String = row.get(0)?;
                    let tr: String = row.get(1)?;
                    db_map.entry(src).or_insert(tr);
                }
            }
        }

        let mut cached_map = HashMap::new();
        let mut uncached = Vec::new();
        for (idx, text) in texts.iter().enumerate() {
            let s = text.as_ref();
            if let Some(tr) = db_map.get(s) {
                cached_map.insert(idx, tr.clone());
            } else {
                uncached.push((idx, s.to_owned()));
            }
        }

        Ok((cached_map, uncached))
    }

    /// Persists translated pairs atomically inside a single SQLite transaction.
    pub fn save_batch<S1: AsRef<str>, S2: AsRef<str>>(
        &self,
        source_texts: &[S1],
        translated_texts: &[S2],
        scope: &CacheScope<'_>,
    ) -> Result<()> {
        if source_texts.is_empty() || source_texts.len() != translated_texts.len() {
            return Ok(());
        }

        let (norm_src, norm_tgt) = normalize_cache_langs(scope.source_lang, scope.target_lang);
        let opt_hash = compute_options_hash(scope);
        let provider = scope.provider.trim();
        let model = scope.model.trim();
        let prompt_version = scope.prompt_version.trim();
        let mode = scope.mode.as_str();
        let now = unix_timestamp_secs();

        self.run_write(|conn| {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO translations
                     (cache_key, provider, model, prompt_version, mode, source_lang, target_lang,
                      options_hash, source_text, translated_text, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )?;
                for (src, tr) in source_texts.iter().zip(translated_texts.iter()) {
                    let src_s = src.as_ref();
                    let tr_s = tr.as_ref();
                    let key = compute_row_cache_key(&norm_src, &norm_tgt, &opt_hash, src_s);
                    stmt.execute((
                        &key,
                        provider,
                        model,
                        prompt_version,
                        mode,
                        &norm_src,
                        &norm_tgt,
                        &opt_hash,
                        src_s,
                        tr_s,
                        now,
                    ))?;
                }
            }
            tx.commit()
        })
    }

    /// Returns total number of cached translation rows.
    pub fn count(&self) -> Result<usize> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM translations", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Deletes all cached translations.
    pub fn clear(&self) -> Result<()> {
        self.run_write(|conn| {
            conn.execute("DELETE FROM translations", [])?;
            Ok(())
        })
    }
}
