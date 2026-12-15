//! Filesystem-backed blob store.

use std::path::PathBuf;

use async_trait::async_trait;
use bytes::Bytes;
use sf_core::store::{BlobStore, StoreError, StoreResult};
use uuid::Uuid;

/// A filesystem implementation of [`BlobStore`].
pub struct FsBlobStore {
    root: PathBuf,
}

impl FsBlobStore {
    /// Creates a blob store rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path_for(&self, key: &str) -> StoreResult<PathBuf> {
        validate_key(key)?;
        let mut path = self.root.clone();
        for segment in key.split('/') {
            path.push(segment);
        }
        Ok(path)
    }
}

fn validate_key(key: &str) -> StoreResult<()> {
    if key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.contains('\0')
        || key.contains('\\')
        || key
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(StoreError::Conflict("invalid blob key".to_owned()));
    }
    Ok(())
}

fn backend(err: std::io::Error) -> StoreError {
    StoreError::Backend(Box::new(err))
}

#[async_trait]
impl BlobStore for FsBlobStore {
    async fn put(&self, key: &str, data: Bytes) -> StoreResult<()> {
        let path = self.path_for(key)?;
        let parent = path.parent().unwrap_or(&self.root);
        tokio::fs::create_dir_all(parent).await.map_err(backend)?;
        let tmp = parent.join(format!(".tmp-{}", Uuid::now_v7().simple()));
        if let Err(err) = tokio::fs::write(&tmp, &data).await {
            return Err(backend(err));
        }
        if let Err(err) = tokio::fs::rename(&tmp, &path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(backend(err));
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> StoreResult<Bytes> {
        let path = self.path_for(key)?;
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Bytes::from(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            Err(err) => Err(backend(err)),
        }
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        let path = self.path_for(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(backend(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sf-blob-{label}-{}", Uuid::now_v7().simple()))
    }

    fn is_invalid_key<T>(result: StoreResult<T>) -> bool {
        matches!(result, Err(StoreError::Conflict(ref msg)) if msg == "invalid blob key")
    }

    #[tokio::test]
    async fn put_get_overwrite_and_delete_round_trip() {
        let root = temp_root("roundtrip");
        let store = FsBlobStore::new(&root);
        let key = "nested/dir/blob.bin";

        let first = Bytes::from_static(b"first");
        store.put(key, first.clone()).await.expect("put succeeds");
        assert_eq!(store.get(key).await.expect("get succeeds"), first);

        let second = Bytes::from(vec![1_u8, 2, 3, 4]);
        store
            .put(key, second.clone())
            .await
            .expect("overwrite succeeds");
        assert_eq!(
            store.get(key).await.expect("get overwritten succeeds"),
            second
        );

        store.delete(key).await.expect("delete succeeds");
        assert!(matches!(store.get(key).await, Err(StoreError::NotFound)));

        store.delete(key).await.expect("deleting again succeeds");
        assert!(matches!(
            store.get("missing/key").await,
            Err(StoreError::NotFound)
        ));

        tokio::fs::remove_dir_all(&root)
            .await
            .expect("removes temp dir");
    }

    #[tokio::test]
    async fn invalid_keys_are_rejected_and_write_nothing_outside_root() {
        let root = temp_root("invalid");
        let store = FsBlobStore::new(&root);
        let marker = Uuid::now_v7().simple().to_string();
        let escaped_path = std::env::temp_dir().join(format!("sf-blob-escape-{marker}.txt"));
        let absolute_path = std::env::temp_dir().join(format!("sf-blob-absolute-{marker}.txt"));
        let invalid_keys = [
            String::new(),
            "/leading".to_owned(),
            "trailing/".to_owned(),
            "a//b".to_owned(),
            "a/./b".to_owned(),
            "a/../b".to_owned(),
            ".".to_owned(),
            "..".to_owned(),
            "nul\0byte".to_owned(),
            "back\\slash".to_owned(),
            format!("../sf-blob-escape-{marker}.txt"),
            format!("nested/../../sf-blob-escape-{marker}.txt"),
            absolute_path.to_string_lossy().into_owned(),
        ];

        for key in invalid_keys {
            assert!(
                is_invalid_key(store.put(&key, Bytes::from_static(b"data")).await),
                "put should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.get(&key).await),
                "get should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.delete(&key).await),
                "delete should reject {key:?}"
            );
        }

        assert!(!root.exists());
        assert!(!Path::new(&escaped_path).exists());
        assert!(!Path::new(&absolute_path).exists());
    }
}
