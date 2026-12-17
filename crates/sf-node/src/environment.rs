//! File digest caching and the environment a node reports to the control plane.

use std::{
    collections::HashMap,
    fmt::Write as _,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use sf_core::ids::{ComputerId, NodeId};
use sf_proto::{AcpAgentInfo, SessionEnvironment};
use sha2::{Digest, Sha256};

const HASH_BUFFER_BYTES: usize = 64 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn system_sha256(path: &Path) -> Option<String> {
    let output = Command::new("sha256sum")
        .arg("--")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let digest = stdout.split_whitespace().next()?;
    if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(digest.to_ascii_lowercase())
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedDigest {
    size: u64,
    modified: Option<SystemTime>,
    sha256: String,
}

/// Computes SHA-256 digests of files once and reuses them while path, size
/// and modification time are unchanged.
#[derive(Clone, Default)]
pub struct DigestCache {
    entries: Arc<Mutex<HashMap<PathBuf, CachedDigest>>>,
}

impl DigestCache {
    /// Creates an empty digest cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the lowercase hexadecimal SHA-256 of the file at `path`.
    pub fn sha256_file(&self, path: &Path) -> Result<String, String> {
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("failed to read metadata for {}: {error}", path.display()))?;
        let size = metadata.len();
        let modified = metadata.modified().ok();
        let mut entries = lock(&self.entries);
        if let Some(cached) = entries.get(path)
            && cached.size == size
            && cached.modified == modified
        {
            return Ok(cached.sha256.clone());
        }
        if let Some(hex) = system_sha256(path) {
            entries.insert(
                path.to_path_buf(),
                CachedDigest {
                    size,
                    modified,
                    sha256: hex.clone(),
                },
            );
            return Ok(hex);
        }
        let mut file = File::open(path)
            .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; HASH_BUFFER_BYTES];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        entries.insert(
            path.to_path_buf(),
            CachedDigest {
                size,
                modified,
                sha256: hex.clone(),
            },
        );
        Ok(hex)
    }
}

type BootDigestResolver = Arc<dyn Fn(ComputerId) -> Option<String> + Send + Sync>;

/// Sources the environment values a node reports when a session's agent starts.
#[derive(Clone, Default)]
pub struct NodeEnvironmentSource {
    cache: DigestCache,
    kernel_path: Option<PathBuf>,
    rootfs_path: Option<PathBuf>,
    agent_image_path: Option<PathBuf>,
    boot_digest: Option<BootDigestResolver>,
}

impl NodeEnvironmentSource {
    /// Creates a source for the node image files on disk.
    #[must_use]
    pub fn new(
        kernel_path: Option<PathBuf>,
        rootfs_path: Option<PathBuf>,
        agent_image_path: Option<PathBuf>,
    ) -> Self {
        Self {
            cache: DigestCache::new(),
            kernel_path,
            rootfs_path,
            agent_image_path,
            boot_digest: None,
        }
    }

    /// Adds the resolver for a computer's resolved OCI boot image digest.
    #[must_use]
    pub fn with_boot_digest_resolver<F>(mut self, resolver: F) -> Self
    where
        F: Fn(ComputerId) -> Option<String> + Send + Sync + 'static,
    {
        self.boot_digest = Some(Arc::new(resolver));
        self
    }

    /// Computes the digests once so the first session start does not wait on them.
    pub fn warm(&self) {
        for path in [
            self.kernel_path.as_deref(),
            self.rootfs_path.as_deref(),
            self.agent_image_path.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Err(error) = self.cache.sha256_file(path) {
                tracing::warn!(path = %path.display(), error = %error, "failed to hash node file");
            }
        }
    }

    fn digest(&self, path: Option<&Path>) -> Option<String> {
        let path = path?;
        match self.cache.sha256_file(path) {
            Ok(digest) => Some(digest),
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "failed to hash node file");
                None
            }
        }
    }

    /// Builds the environment report for one session start.
    #[must_use]
    pub fn environment(
        &self,
        node_id: NodeId,
        computer_id: Option<ComputerId>,
        guest_agent_version: Option<String>,
        acp_agent: Option<&AcpAgentInfo>,
    ) -> SessionEnvironment {
        SessionEnvironment {
            node_id: Some(node_id),
            node_agent_version: Some(crate::VERSION.to_owned()),
            kernel_sha256: self.digest(self.kernel_path.as_deref()),
            rootfs_sha256: self.digest(self.rootfs_path.as_deref()),
            agent_image_sha256: self.digest(self.agent_image_path.as_deref()),
            boot_digest: computer_id
                .and_then(|id| self.boot_digest.as_ref().and_then(|resolver| resolver(id))),
            guest_agent_version,
            acp_agent_name: acp_agent.and_then(|agent| agent.name.clone()),
            acp_agent_version: acp_agent.and_then(|agent| agent.version.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[test]
    fn digest_matches_known_sha256_and_rehashes_when_the_file_changes() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "sf-node-digest-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, b"abc").expect("writes file");
        let cache = DigestCache::new();
        assert_eq!(
            cache.sha256_file(&path).expect("hashes file"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            cache.sha256_file(&path).expect("cached digest"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::write(&path, b"abcd").expect("updates file");
        assert_eq!(
            cache.sha256_file(&path).expect("new digest"),
            "88d4266fd4e6338d13b845fcf289579d209c897823b9217da3e161936f031589"
        );
        let _ = std::fs::remove_file(&path);
    }
}
