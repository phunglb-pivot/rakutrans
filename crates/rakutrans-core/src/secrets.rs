//! Secure credential storage abstraction backed by OS Keychain / Credential Manager.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::{RakuTransError, Result};

/// Service namespace used in macOS Keychain / Windows Credential Manager / Linux Secret Service.
pub const KEYRING_SERVICE_NAME: &str = "com.rakutrans.desktop";

/// Trait abstracting secret storage so production uses the OS keyring while tests use an
/// isolated in-memory store without prompting the OS keychain.
pub trait SecretStore: Send + Sync {
    fn get_secret(&self, account: &str) -> Result<Option<String>>;
    fn set_secret(&self, account: &str, value: &str) -> Result<()>;
    fn delete_secret(&self, account: &str) -> Result<()>;
}

/// Production secret store backed by the native OS credential vault (`keyring`).
#[derive(Debug, Clone)]
pub struct OsKeyringStore {
    service: String,
}

impl Default for OsKeyringStore {
    fn default() -> Self {
        Self::new(KEYRING_SERVICE_NAME)
    }
}

impl OsKeyringStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl SecretStore for OsKeyringStore {
    fn get_secret(&self, account: &str) -> Result<Option<String>> {
        let entry = keyring::Entry::new(&self.service, account)
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        match entry.get_password() {
            Ok(pw) => {
                let trimmed = pw.trim().to_owned();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed))
                }
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(RakuTransError::SecretStore(e.to_string())),
        }
    }

    fn set_secret(&self, account: &str, value: &str) -> Result<()> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return self.delete_secret(account);
        }
        let entry = keyring::Entry::new(&self.service, account)
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        entry
            .set_password(trimmed)
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))
    }

    fn delete_secret(&self, account: &str) -> Result<()> {
        let entry = keyring::Entry::new(&self.service, account)
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(RakuTransError::SecretStore(e.to_string())),
        }
    }
}

/// Thread-safe in-memory secret store for deterministic tests and headless environments.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    inner: Mutex<HashMap<String, String>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn get_secret(&self, account: &str) -> Result<Option<String>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        Ok(guard.get(account).cloned())
    }

    fn set_secret(&self, account: &str, value: &str) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            guard.remove(account);
        } else {
            guard.insert(account.to_owned(), trimmed.to_owned());
        }
        Ok(())
    }

    fn delete_secret(&self, account: &str) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| RakuTransError::SecretStore(e.to_string()))?;
        guard.remove(account);
        Ok(())
    }
}
