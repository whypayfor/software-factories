//! Instance addresses and the saved instance list.

use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    str::FromStr,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::{Host, Url};

/// A validated, normalised instance address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceUrl(String);

/// Reasons an instance address was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstanceUrlError {
    /// The input is not a valid URL.
    #[error("url could not be parsed")]
    Parse,
    /// The scheme is neither https, nor http for a local or private host.
    #[error("url scheme must be https, or http for localhost or a local or private address")]
    Scheme,
    /// The URL contains user information.
    #[error("url must not contain user information")]
    UserInfo,
    /// The URL contains a path, query or fragment.
    #[error("url must not contain a path, query or fragment")]
    Components,
    /// The URL has no host.
    #[error("url has no host")]
    MissingHost,
    /// Plain http was used for a public host.
    #[error("http is only allowed for localhost or a local or private address")]
    InsecureHost,
}

impl InstanceUrl {
    /// Parses and normalises an instance address.
    pub fn parse(input: &str) -> Result<Self, InstanceUrlError> {
        if let Some((_, authority)) = input.split_once("://") {
            let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
            if authority.contains('@') {
                return Err(InstanceUrlError::UserInfo);
            }
            if authority.ends_with(':') {
                return Err(InstanceUrlError::Parse);
            }
        }
        let url = Url::parse(input).map_err(|_| InstanceUrlError::Parse)?;
        let scheme = match url.scheme() {
            "https" => "https",
            "http" => "http",
            _ => return Err(InstanceUrlError::Scheme),
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(InstanceUrlError::UserInfo);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(InstanceUrlError::Components);
        }
        let path = url.path();
        if !path.is_empty() && path != "/" {
            return Err(InstanceUrlError::Components);
        }
        let host = url.host().ok_or(InstanceUrlError::MissingHost)?;
        if scheme == "http" && !is_local_or_private(&host) {
            return Err(InstanceUrlError::InsecureHost);
        }
        let host_text = match host {
            Host::Domain(domain) => domain.to_ascii_lowercase(),
            Host::Ipv4(address) => address.to_string(),
            Host::Ipv6(address) => format!("[{address}]"),
        };
        let port = url
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        Ok(Self(format!("{scheme}://{host_text}{port}")))
    }

    /// Returns the normalised address text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the URL scheme, either `http` or `https`.
    pub fn scheme(&self) -> &str {
        self.0
            .split_once("://")
            .map(|(scheme, _)| scheme)
            .unwrap_or("")
    }

    /// Returns the host and optional port, without the scheme.
    pub fn authority(&self) -> &str {
        self.0
            .split_once("://")
            .map(|(_, authority)| authority)
            .unwrap_or("")
    }
}

impl fmt::Display for InstanceUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for InstanceUrl {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for InstanceUrl {
    type Err = InstanceUrlError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl TryFrom<&str> for InstanceUrl {
    type Error = InstanceUrlError;

    fn try_from(input: &str) -> Result<Self, Self::Error> {
        Self::parse(input)
    }
}

impl Serialize for InstanceUrl {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for InstanceUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

fn is_local_or_private(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(address) => is_local_or_private_v4(*address),
        Host::Ipv6(address) => *address == Ipv6Addr::LOCALHOST,
    }
}

fn is_local_or_private_v4(address: Ipv4Addr) -> bool {
    address.is_loopback() || address.is_private()
}

/// One saved instance entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceEntry {
    /// The normalised instance address.
    pub url: InstanceUrl,
    /// A display label chosen by the user.
    pub label: String,
    /// The account email associated with the instance.
    pub email: String,
}

/// Errors from loading or saving the instance list.
#[derive(Debug, thiserror::Error)]
pub enum InstanceListError {
    /// Reading or writing the list failed.
    #[error("instance list io error: {0}")]
    Io(#[from] std::io::Error),
    /// The file contents are not a valid instance list.
    #[error("instance list is not valid json: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Serialize, Deserialize)]
struct InstanceListFile {
    instances: Vec<InstanceEntry>,
    active: Option<InstanceUrl>,
}

/// A persisted list of saved instances and the active one.
pub struct InstanceList {
    path: PathBuf,
    instances: Vec<InstanceEntry>,
    active: Option<InstanceUrl>,
}

impl fmt::Debug for InstanceList {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstanceList")
            .field("path", &self.path)
            .field("instances", &self.instances)
            .field("active", &self.active)
            .finish()
    }
}

impl InstanceList {
    /// Loads the list from a JSON file, returning an empty list when missing.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, InstanceListError> {
        let path = path.into();
        match std::fs::read(&path) {
            Ok(bytes) => {
                let file: InstanceListFile = serde_json::from_slice(&bytes)?;
                Ok(Self {
                    path,
                    instances: file.instances,
                    active: file.active,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                path,
                instances: Vec::new(),
                active: None,
            }),
            Err(error) => Err(InstanceListError::Io(error)),
        }
    }

    /// Returns the path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the saved instances in file order.
    pub fn instances(&self) -> &[InstanceEntry] {
        &self.instances
    }

    /// Returns the active instance, if one is selected.
    pub fn active(&self) -> Option<&InstanceUrl> {
        self.active.as_ref()
    }

    /// Adds a new instance or replaces the existing entry with the same URL.
    pub fn add_or_update(&mut self, entry: InstanceEntry) {
        if let Some(existing) = self
            .instances
            .iter_mut()
            .find(|candidate| candidate.url == entry.url)
        {
            *existing = entry;
        } else {
            self.instances.push(entry);
        }
    }

    /// Removes an instance and clears it as active when it was active.
    pub fn remove(&mut self, url: &InstanceUrl) -> bool {
        let before = self.instances.len();
        self.instances.retain(|entry| &entry.url != url);
        if self.active.as_ref() == Some(url) {
            self.active = None;
        }
        self.instances.len() != before
    }

    /// Selects an instance as the active one.
    pub fn set_active(&mut self, url: &InstanceUrl) {
        self.active = Some(url.clone());
    }

    /// Clears the active instance.
    pub fn clear_active(&mut self) {
        self.active = None;
    }

    /// Writes the list atomically through a temporary file in the same directory.
    pub fn save(&self) -> Result<(), InstanceListError> {
        let file = InstanceListFile {
            instances: self.instances.clone(),
            active: self.active.clone(),
        };
        let data = serde_json::to_vec_pretty(&file)?;
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent)?;
        }
        let name = self.path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "instance list path has no file name",
            )
        })?;
        let mut random = [0u8; 8];
        rand::fill(&mut random);
        let temporary_name = format!(
            ".{}.{}.tmp",
            name.to_string_lossy(),
            URL_SAFE_NO_PAD.encode(random)
        );
        let temporary_path = match parent {
            Some(parent) => parent.join(temporary_name),
            None => PathBuf::from(temporary_name),
        };
        std::fs::write(&temporary_path, &data)?;
        if let Err(error) = std::fs::rename(&temporary_path, &self.path) {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(InstanceListError::Io(error));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{InstanceEntry, InstanceList, InstanceUrl, InstanceUrlError};
    use crate::{CredentialStore, MemoryCredentialStore};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sf-desktop-core-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn instance_url_accepts_and_normalises_valid_addresses() {
        let cases = [
            ("https://Example.COM/", "https://example.com"),
            ("https://example.com:443", "https://example.com"),
            ("https://example.com:8443", "https://example.com:8443"),
            ("http://localhost", "http://localhost"),
            ("http://localhost:80/", "http://localhost"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("http://127.1.2.3", "http://127.1.2.3"),
            ("http://10.20.30.40", "http://10.20.30.40"),
            ("http://172.16.0.1", "http://172.16.0.1"),
            ("http://172.31.255.254", "http://172.31.255.254"),
            ("http://192.168.1.10", "http://192.168.1.10"),
            ("http://[::1]:9000", "http://[::1]:9000"),
        ];
        for (input, expected) in cases {
            let parsed = InstanceUrl::parse(input).expect("valid url");
            assert_eq!(parsed.as_str(), expected, "input {input}");
        }
    }

    #[test]
    fn instance_url_refuses_invalid_addresses() {
        let cases = [
            "http://example.com",
            "http://172.32.0.1",
            "http://8.8.8.8",
            "ftp://example.com",
            "https://example.com/path",
            "https://example.com/?query=1",
            "https://example.com/#fragment",
            "https://user@example.com",
            "https://user:pass@example.com",
            "https://@example.com",
            "https://example.com:",
            "not a url",
            "https://",
        ];
        for input in cases {
            let error = InstanceUrl::parse(input).expect_err("url is refused");
            assert!(
                matches!(
                    error,
                    InstanceUrlError::Parse
                        | InstanceUrlError::Scheme
                        | InstanceUrlError::UserInfo
                        | InstanceUrlError::Components
                        | InstanceUrlError::MissingHost
                        | InstanceUrlError::InsecureHost
                ),
                "input {input}"
            );
        }
        assert!(matches!(
            InstanceUrl::parse("https://example.com/x"),
            Err(InstanceUrlError::Components)
        ));
        assert!(matches!(
            InstanceUrl::parse("https://user@example.com"),
            Err(InstanceUrlError::UserInfo)
        ));
        assert!(matches!(
            InstanceUrl::parse("http://example.com"),
            Err(InstanceUrlError::InsecureHost)
        ));
    }

    #[test]
    fn instance_list_round_trips_missing_and_corrupt_files() {
        let dir = TempDir::new("list");
        let path = dir.path.join("instances.json");
        let mut list = InstanceList::load(&path).expect("missing file loads empty");
        assert!(list.instances().is_empty());
        assert_eq!(list.active(), None);

        let first: InstanceUrl = "https://one.example".parse().expect("url parses");
        let second: InstanceUrl = "http://127.0.0.1:8080".parse().expect("url parses");
        list.add_or_update(InstanceEntry {
            url: first.clone(),
            label: "One".to_owned(),
            email: "one@example.com".to_owned(),
        });
        list.add_or_update(InstanceEntry {
            url: second.clone(),
            label: "Two".to_owned(),
            email: "two@example.com".to_owned(),
        });
        list.add_or_update(InstanceEntry {
            url: first.clone(),
            label: "One updated".to_owned(),
            email: "one@example.com".to_owned(),
        });
        list.set_active(&second);
        list.save().expect("saves");

        let loaded = InstanceList::load(&path).expect("loads saved list");
        assert_eq!(loaded.instances().len(), 2);
        assert_eq!(loaded.instances()[0].label, "One updated");
        assert_eq!(loaded.active(), Some(&second));

        let mut loaded = loaded;
        assert!(loaded.remove(&first));
        assert!(!loaded.remove(&first));
        assert_eq!(loaded.instances().len(), 1);
        loaded.remove(&second);
        assert_eq!(loaded.active(), None);
        loaded.save().expect("saves");

        std::fs::write(&path, "{ not json").expect("writes corrupt file");
        assert!(InstanceList::load(&path).is_err());
    }

    #[test]
    fn instance_list_file_never_contains_tokens() {
        let dir = TempDir::new("no-secrets");
        let path = dir.path.join("instances.json");
        let instance: InstanceUrl = "https://one.example".parse().expect("url parses");
        let store = MemoryCredentialStore::new();
        store
            .set(&instance, "token-must-not-be-saved")
            .expect("stores token");
        let mut list = InstanceList::load(&path).expect("loads empty");
        list.add_or_update(InstanceEntry {
            url: instance.clone(),
            label: "One".to_owned(),
            email: "one@example.com".to_owned(),
        });
        list.set_active(&instance);
        list.save().expect("saves");
        let contents = std::fs::read_to_string(&path).expect("reads file");
        assert!(!contents.contains("token-must-not-be-saved"));
        assert_eq!(
            store.get(&instance).expect("gets token").as_deref(),
            Some("token-must-not-be-saved")
        );
    }
}
