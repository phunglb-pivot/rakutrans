//! Shared managed application state for the Tauri desktop backend.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rakutrans_cache::TranslationCache;
use rakutrans_core::{AppConfig, OsKeyringStore, SecretStore};
use rakutrans_formats::TranslatorRegistry;
use rakutrans_llm::ModelsCache;
use tokio_util::sync::CancellationToken;

/// Central application state shared across all Tauri IPC commands.
pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub config_path: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
    pub cache: Arc<TranslationCache>,
    pub models_cache: Arc<ModelsCache>,
    pub registry: Arc<TranslatorRegistry>,
    pub active_cancel: Mutex<Option<CancellationToken>>,
}

impl AppState {
    /// Initializes production application state backed by OS-standard config/data directories
    /// and the native OS credential vault (`keyring`).
    pub fn initialize_default() -> Result<Self, String> {
        let config_path = AppConfig::default_config_path();
        let config = AppConfig::load_from(&config_path).unwrap_or_default();
        let cache = TranslationCache::open_default()
            .map_err(|e| format!("Failed to open translation cache: {e}"))?;
        let models_cache = Arc::new(ModelsCache::default_store());
        let secrets: Arc<dyn SecretStore> = Arc::new(OsKeyringStore::default());
        let registry = Arc::new(TranslatorRegistry::with_builtin_formats());

        Ok(Self {
            config: Mutex::new(config),
            config_path,
            secrets,
            cache: Arc::new(cache),
            models_cache,
            registry,
            active_cancel: Mutex::new(None),
        })
    }

    /// Returns a cloned snapshot of the current [`AppConfig`].
    pub fn snapshot_config(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Mutates, normalizes, and atomically persists [`AppConfig`].
    pub fn update_config<F>(&self, f: F) -> Result<AppConfig, String>
    where
        F: FnOnce(&mut AppConfig),
    {
        let mut guard = self.config.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
        guard
            .save_to(&self.config_path)
            .map_err(|e| e.to_string())?;
        Ok(guard.clone())
    }

    /// Installs a new [`CancellationToken`] for an active long-running task.
    /// Returns an error if another translation or conversion task is already in progress.
    pub fn begin_task(&self) -> Result<TaskGuard<'_>, String> {
        let mut guard = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Err("Another operation is already in progress.".to_owned());
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        Ok(TaskGuard {
            slot: &self.active_cancel,
            token,
        })
    }

    /// Signals cancellation for the currently active task, if any.
    pub fn cancel_active(&self) -> bool {
        let guard = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = guard.as_ref() {
            token.cancel();
            true
        } else {
            false
        }
    }
}

/// RAII guard that automatically clears `active_cancel` when a task exits or fails.
pub struct TaskGuard<'a> {
    slot: &'a Mutex<Option<CancellationToken>>,
    token: CancellationToken,
}

impl TaskGuard<'_> {
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for TaskGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}
