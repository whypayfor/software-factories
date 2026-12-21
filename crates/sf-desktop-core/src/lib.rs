//! Core library for the desktop shell: loopback proxy, saved instances and credentials.

mod credentials;
mod instance;
mod proxy;

pub use credentials::{CredentialError, CredentialStore, MemoryCredentialStore};
pub use instance::{InstanceEntry, InstanceList, InstanceListError, InstanceUrl, InstanceUrlError};
pub use proxy::{DesktopProxy, ProxyConfig, ProxyError, RunningProxy, ShutdownHandle};
