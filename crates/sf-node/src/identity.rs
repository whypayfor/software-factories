//! Persistent node identity.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sf_core::ids::NodeId;

/// The node's registered identity: its id and shared secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// Id assigned by the control plane.
    pub node_id: NodeId,
    /// Secret used to authenticate reconnects.
    pub secret: String,
}

/// Why an identity file could not be loaded or saved.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// Reading or writing the file failed.
    #[error("identity i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The file did not contain valid identity JSON.
    #[error("invalid identity file: {0}")]
    Json(#[from] serde_json::Error),
}

impl Identity {
    /// Loads the identity from `path`, returning `None` when the file does not exist.
    pub fn load(path: impl AsRef<Path>) -> Result<Option<Self>, IdentityError> {
        let path = path.as_ref();
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Saves the identity to `path` atomically with mode `0600`.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), IdentityError> {
        let path = path.as_ref();
        let json = serde_json::to_vec(self)?;
        let temp_path = temp_path(path);
        match fs::remove_file(&temp_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)?;
        file.write_all(&json)?;
        file.sync_all()?;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temp_path, path)?;
        Ok(())
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    fn temp_identity_path(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-node-identity-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("identity.json")
    }

    #[test]
    fn missing_file_loads_as_none() {
        let path = temp_identity_path("missing");
        assert_eq!(Identity::load(&path).expect("load"), None);
    }

    #[test]
    fn save_and_load_round_trip_with_private_mode() {
        let path = temp_identity_path("round-trip");
        let identity = Identity {
            node_id: NodeId::new(),
            secret: "s3cret".to_owned(),
        };

        identity.save(&path).expect("save");
        let metadata = fs::metadata(&path).expect("metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(Identity::load(&path).expect("load"), Some(identity));
    }

    #[test]
    fn saving_over_an_existing_identity_replaces_it() {
        let path = temp_identity_path("overwrite");
        let first = Identity {
            node_id: NodeId::new(),
            secret: "first".to_owned(),
        };
        let second = Identity {
            node_id: NodeId::new(),
            secret: "second".to_owned(),
        };

        first.save(&path).expect("save first");
        second.save(&path).expect("save second");
        assert_eq!(Identity::load(&path).expect("load"), Some(second));
    }
}
