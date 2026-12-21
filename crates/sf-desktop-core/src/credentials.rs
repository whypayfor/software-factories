//! Credential storage for instance bearer tokens.

use std::{
    collections::HashMap,
    fmt,
    sync::{Mutex, MutexGuard},
};

use crate::InstanceUrl;

/// Errors from a credential store.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The underlying credential store failed.
    #[error("credential store error: {0}")]
    Store(String),
    /// The in-memory store lock is poisoned.
    #[error("credential store lock is poisoned")]
    Poisoned,
}

/// Stores one bearer token per instance.
pub trait CredentialStore: Send + Sync {
    /// Returns the stored token for an instance, if any.
    fn get(&self, instance: &InstanceUrl) -> Result<Option<String>, CredentialError>;

    /// Stores or replaces the token for an instance.
    fn set(&self, instance: &InstanceUrl, token: &str) -> Result<(), CredentialError>;

    /// Removes the token for an instance.
    fn delete(&self, instance: &InstanceUrl) -> Result<(), CredentialError>;
}

/// An in-memory credential store for tests and the first desktop step.
#[derive(Default)]
pub struct MemoryCredentialStore {
    entries: Mutex<HashMap<InstanceUrl, String>>,
}

impl MemoryCredentialStore {
    /// Creates an empty in-memory credential store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<MutexGuard<'_, HashMap<InstanceUrl, String>>, CredentialError> {
        self.entries.lock().map_err(|_| CredentialError::Poisoned)
    }
}

impl fmt::Debug for MemoryCredentialStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.lock().map(|entries| entries.len()).unwrap_or(0);
        formatter
            .debug_struct("MemoryCredentialStore")
            .field("entries", &count)
            .finish()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn get(&self, instance: &InstanceUrl) -> Result<Option<String>, CredentialError> {
        let entries = self.lock()?;
        Ok(entries.get(instance).cloned())
    }

    fn set(&self, instance: &InstanceUrl, token: &str) -> Result<(), CredentialError> {
        let mut entries = self.lock()?;
        entries.insert(instance.clone(), token.to_owned());
        Ok(())
    }

    fn delete(&self, instance: &InstanceUrl) -> Result<(), CredentialError> {
        let mut entries = self.lock()?;
        entries.remove(instance);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialError, CredentialStore, MemoryCredentialStore};
    use crate::InstanceUrl;

    fn instance() -> InstanceUrl {
        "https://example.test".parse().expect("instance url parses")
    }

    #[test]
    fn memory_store_round_trips_sets_and_deletes_tokens() {
        let store = MemoryCredentialStore::new();
        let instance = instance();
        assert_eq!(store.get(&instance).expect("get succeeds"), None);
        store.set(&instance, "secret-token").expect("set succeeds");
        assert_eq!(
            store.get(&instance).expect("get succeeds").as_deref(),
            Some("secret-token")
        );
        store.delete(&instance).expect("delete succeeds");
        assert_eq!(store.get(&instance).expect("get succeeds"), None);
    }

    #[test]
    fn memory_store_debug_never_prints_tokens() {
        let store = MemoryCredentialStore::new();
        store
            .set(&instance(), "top-secret-token")
            .expect("set succeeds");
        let output = format!("{store:?}");
        assert!(!output.contains("top-secret-token"));
        let error = CredentialError::Store("backend".to_owned());
        assert!(!format!("{error:?}").contains("top-secret-token"));
    }
}
