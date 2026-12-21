//! Credential storage for the desktop shell.

use sf_desktop_core::{CredentialError, CredentialStore, InstanceUrl};

/// The service name used for entries in the system credential store.
#[cfg(any(windows, test))]
pub(crate) const KEYRING_SERVICE: &str = "sf-desktop";

/// Returns the credential store account name for an instance.
#[cfg(any(windows, test))]
pub(crate) fn keyring_account(instance: &InstanceUrl) -> String {
    instance.as_str().to_owned()
}

/// Stores instance tokens in the Windows Credential Manager.
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct KeyringCredentialStore {
    _private: (),
}

#[cfg(windows)]
impl KeyringCredentialStore {
    fn entry(instance: &InstanceUrl) -> Result<keyring::Entry, CredentialError> {
        let account = keyring_account(instance);
        keyring::Entry::new(KEYRING_SERVICE, &account).map_err(map_keyring_error)
    }
}

#[cfg(windows)]
fn map_keyring_error(error: keyring::Error) -> CredentialError {
    CredentialError::Store(format!("keyring error: {error}"))
}

#[cfg(windows)]
impl CredentialStore for KeyringCredentialStore {
    fn get(&self, instance: &InstanceUrl) -> Result<Option<String>, CredentialError> {
        match Self::entry(instance)?.get_password() {
            Ok(token) => Ok(Some(token)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn set(&self, instance: &InstanceUrl, token: &str) -> Result<(), CredentialError> {
        Self::entry(instance)?
            .set_password(token)
            .map_err(map_keyring_error)
    }

    fn delete(&self, instance: &InstanceUrl) -> Result<(), CredentialError> {
        match Self::entry(instance)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_keyring_error(error)),
        }
    }
}

/// Stores instance tokens in memory on non-Windows targets.
#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct KeyringCredentialStore {
    memory: sf_desktop_core::MemoryCredentialStore,
}

#[cfg(not(windows))]
impl CredentialStore for KeyringCredentialStore {
    fn get(&self, instance: &InstanceUrl) -> Result<Option<String>, CredentialError> {
        self.memory.get(instance)
    }

    fn set(&self, instance: &InstanceUrl, token: &str) -> Result<(), CredentialError> {
        self.memory.set(instance, token)
    }

    fn delete(&self, instance: &InstanceUrl) -> Result<(), CredentialError> {
        self.memory.delete(instance)
    }
}

#[cfg(test)]
mod tests {
    use sf_desktop_core::InstanceUrl;

    use super::{KEYRING_SERVICE, keyring_account};

    #[test]
    fn keyring_account_is_the_normalised_instance_url() {
        let instance = InstanceUrl::parse("https://Example.COM/").expect("url parses");
        assert_eq!(keyring_account(&instance), "https://example.com");
        let local = InstanceUrl::parse("http://127.0.0.1:8080").expect("url parses");
        assert_eq!(keyring_account(&local), "http://127.0.0.1:8080");
        assert_eq!(KEYRING_SERVICE, "sf-desktop");
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_store_round_trips_tokens_in_memory() {
        use sf_desktop_core::CredentialStore;

        let store = super::KeyringCredentialStore::default();
        let instance = InstanceUrl::parse("https://example.test").expect("url parses");
        assert_eq!(store.get(&instance).expect("get succeeds"), None);
        store.set(&instance, "secret").expect("set succeeds");
        assert_eq!(
            store.get(&instance).expect("get succeeds").as_deref(),
            Some("secret")
        );
        store.delete(&instance).expect("delete succeeds");
        assert_eq!(store.get(&instance).expect("get succeeds"), None);
    }
}
