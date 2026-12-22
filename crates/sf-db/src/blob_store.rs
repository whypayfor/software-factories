//! Filesystem and S3-compatible blob stores.

use std::{ops::Range, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use object_store::{
    ObjectStore, ObjectStoreExt, PutMultipartOptions, WriteMultipart,
    aws::{AmazonS3, AmazonS3Builder, S3CopyIfNotExists},
    path::Path as ObjectPath,
    signer::{Method, Signer},
};
use sf_core::store::{BlobStore, StoreError, StoreResult};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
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

/// Configuration for an S3-compatible blob store.
#[derive(Debug, Clone)]
pub struct S3BlobStoreConfig {
    /// Bucket that stores the objects.
    pub bucket: String,
    /// Optional key prefix inside the bucket.
    pub prefix: Option<String>,
    /// AWS region.
    pub region: String,
    /// Optional endpoint URL for S3-compatible services such as MinIO or R2.
    pub endpoint: Option<String>,
}

/// Why an S3-compatible blob store could not be created.
#[derive(Debug, thiserror::Error)]
pub enum S3BlobStoreError {
    /// A required AWS credential environment variable is missing.
    #[error("environment variable {0} is not set")]
    MissingCredential(&'static str),
    /// The object store rejected the configuration.
    #[error("s3 configuration failed: {0}")]
    Store(#[from] object_store::Error),
    /// The key prefix is not a valid blob key.
    #[error("invalid s3 key prefix")]
    InvalidPrefix,
}

/// An S3-compatible implementation of [`BlobStore`].
pub struct S3BlobStore {
    store: Arc<AmazonS3>,
    prefix: Option<String>,
}

impl S3BlobStore {
    /// Creates an S3-compatible blob store from `config`.
    ///
    /// Credentials come only from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`
    /// and the optional `AWS_SESSION_TOKEN` environment variables.
    pub fn new(config: S3BlobStoreConfig) -> Result<Self, S3BlobStoreError> {
        let access_key_id = environment("AWS_ACCESS_KEY_ID")
            .ok_or(S3BlobStoreError::MissingCredential("AWS_ACCESS_KEY_ID"))?;
        let secret_access_key = environment("AWS_SECRET_ACCESS_KEY")
            .ok_or(S3BlobStoreError::MissingCredential("AWS_SECRET_ACCESS_KEY"))?;
        let session_token = environment("AWS_SESSION_TOKEN");
        let prefix = normalize_prefix(config.prefix.as_deref())?;
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(config.bucket)
            .with_region(config.region)
            .with_access_key_id(access_key_id)
            .with_secret_access_key(secret_access_key)
            .with_copy_if_not_exists(S3CopyIfNotExists::Multipart);
        if let Some(token) = session_token {
            builder = builder.with_token(token);
        }
        builder = match config.endpoint {
            Some(endpoint) => builder
                .with_allow_http(endpoint.starts_with("http://"))
                .with_endpoint(endpoint)
                .with_virtual_hosted_style_request(false),
            None => builder.with_virtual_hosted_style_request(true),
        };
        let store = builder.build()?;
        Ok(Self {
            store: Arc::new(store),
            prefix,
        })
    }

    fn path_for(&self, key: &str) -> StoreResult<ObjectPath> {
        validate_key(key)?;
        let full = match &self.prefix {
            Some(prefix) => format!("{prefix}/{key}"),
            None => key.to_owned(),
        };
        ObjectPath::parse(full).map_err(|_| StoreError::Conflict("invalid blob key".to_owned()))
    }
}

fn environment(name: &'static str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn normalize_prefix(prefix: Option<&str>) -> Result<Option<String>, S3BlobStoreError> {
    let Some(prefix) = prefix.filter(|prefix| !prefix.is_empty()) else {
        return Ok(None);
    };
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    if prefix.is_empty() {
        return Ok(None);
    }
    validate_key(prefix).map_err(|_| S3BlobStoreError::InvalidPrefix)?;
    Ok(Some(prefix.to_owned()))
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

fn clamp_range(range: Range<u64>, size: u64) -> StoreResult<Range<u64>> {
    if range.start > range.end || range.start > size {
        return Err(StoreError::RangeNotSatisfiable);
    }
    Ok(range.start..range.end.min(size))
}

fn backend(err: std::io::Error) -> StoreError {
    StoreError::Backend(Box::new(err))
}

fn map_store_error(error: object_store::Error) -> StoreError {
    match error {
        object_store::Error::NotFound { .. } => StoreError::NotFound,
        other => StoreError::Backend(Box::new(other)),
    }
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

    async fn get_range(&self, key: &str, range: Range<u64>) -> StoreResult<Bytes> {
        let path = self.path_for(key)?;
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound);
            }
            Err(err) => return Err(backend(err)),
        };
        let size = file.metadata().await.map_err(backend)?.len();
        let range = clamp_range(range, size)?;
        if range.start == range.end {
            return Ok(Bytes::new());
        }
        file.seek(SeekFrom::Start(range.start))
            .await
            .map_err(backend)?;
        let mut data = Vec::new();
        let mut limited = file.take(range.end - range.start);
        limited.read_to_end(&mut data).await.map_err(backend)?;
        Ok(Bytes::from(data))
    }

    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> StoreResult<()> {
        let path = self.path_for(key)?;
        let parent = path.parent().unwrap_or(&self.root);
        tokio::fs::create_dir_all(parent).await.map_err(backend)?;
        let tmp = parent.join(format!(".tmp-{}", Uuid::now_v7().simple()));
        let mut file = match tokio::fs::File::create(&tmp).await {
            Ok(file) => file,
            Err(err) => return Err(backend(err)),
        };
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(err);
                }
            };
            if let Err(err) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(backend(err));
            }
        }
        if let Err(err) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(backend(err));
        }
        drop(file);
        if let Err(err) = tokio::fs::rename(&tmp, &path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(backend(err));
        }
        Ok(())
    }

    async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()> {
        let source_path = self.path_for(source)?;
        let destination_path = self.path_for(destination)?;
        match tokio::fs::metadata(&source_path).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound);
            }
            Err(err) => return Err(backend(err)),
        }
        let parent = destination_path.parent().unwrap_or(&self.root);
        tokio::fs::create_dir_all(parent).await.map_err(backend)?;
        match tokio::fs::hard_link(&source_path, &destination_path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(StoreError::Conflict("object already exists".to_owned()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            Err(err) => Err(backend(err)),
        }
    }

    async fn size(&self, key: &str) -> StoreResult<u64> {
        let path = self.path_for(key)?;
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(metadata.len()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            Err(err) => Err(backend(err)),
        }
    }

    async fn presign_get(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
        self.path_for(key)?;
        Ok(None)
    }

    async fn presign_put(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
        self.path_for(key)?;
        Ok(None)
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn put(&self, key: &str, data: Bytes) -> StoreResult<()> {
        let path = self.path_for(key)?;
        self.store
            .put(&path, data.into())
            .await
            .map_err(map_store_error)?;
        Ok(())
    }

    async fn get(&self, key: &str) -> StoreResult<Bytes> {
        let path = self.path_for(key)?;
        self.store
            .get(&path)
            .await
            .map_err(map_store_error)?
            .bytes()
            .await
            .map_err(map_store_error)
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        let path = self.path_for(key)?;
        match self.store.delete(&path).await {
            Ok(()) => Ok(()),
            Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(err) => Err(map_store_error(err)),
        }
    }

    async fn get_range(&self, key: &str, range: Range<u64>) -> StoreResult<Bytes> {
        let path = self.path_for(key)?;
        let size = self.store.head(&path).await.map_err(map_store_error)?.size;
        let range = clamp_range(range, size)?;
        if range.start == range.end {
            return Ok(Bytes::new());
        }
        self.store
            .get_range(&path, range)
            .await
            .map_err(map_store_error)
    }

    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> StoreResult<()> {
        let path = self.path_for(key)?;
        let upload = self
            .store
            .put_multipart_opts(&path, PutMultipartOptions::default())
            .await
            .map_err(map_store_error)?;
        let mut writer = WriteMultipart::new(upload);
        let mut wrote_data = false;
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    let _ = writer.abort().await;
                    return Err(err);
                }
            };
            if chunk.is_empty() {
                continue;
            }
            wrote_data = true;
            if let Err(err) = writer.wait_for_capacity(4).await {
                let _ = writer.abort().await;
                return Err(map_store_error(err));
            }
            writer.put(chunk);
        }
        if !wrote_data {
            let _ = writer.abort().await;
            self.store
                .put(&path, Bytes::new().into())
                .await
                .map_err(map_store_error)?;
            return Ok(());
        }
        writer.finish().await.map_err(map_store_error)?;
        Ok(())
    }

    async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()> {
        let source = self.path_for(source)?;
        let destination = self.path_for(destination)?;
        match self.store.copy_if_not_exists(&source, &destination).await {
            Ok(()) => Ok(()),
            Err(object_store::Error::NotFound { .. }) => Err(StoreError::NotFound),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => {
                Err(StoreError::Conflict("object already exists".to_owned()))
            }
            Err(error) => Err(map_store_error(error)),
        }
    }

    async fn size(&self, key: &str) -> StoreResult<u64> {
        let path = self.path_for(key)?;
        self.store
            .head(&path)
            .await
            .map(|meta| meta.size)
            .map_err(map_store_error)
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>> {
        let path = self.path_for(key)?;
        let url = Signer::signed_url(self.store.as_ref(), Method::GET, &path, ttl)
            .await
            .map_err(map_store_error)?;
        Ok(Some(url.to_string()))
    }

    async fn presign_put(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>> {
        let path = self.path_for(key)?;
        let url = Signer::signed_url(self.store.as_ref(), Method::PUT, &path, ttl)
            .await
            .map_err(map_store_error)?;
        Ok(Some(url.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use futures::{StreamExt, stream};
    use sf_core::memory::MemoryBlobStore;

    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sf-blob-{label}-{}", Uuid::now_v7().simple()))
    }

    fn is_invalid_key<T>(result: StoreResult<T>) -> bool {
        matches!(result, Err(StoreError::Conflict(ref msg)) if msg == "invalid blob key")
    }

    fn chunk_stream(chunks: Vec<StoreResult<Bytes>>) -> BoxStream<'static, StoreResult<Bytes>> {
        stream::iter(chunks).boxed()
    }

    async fn exercise_blob_store(store: &dyn BlobStore, presign_supported: bool) {
        let run = Uuid::now_v7().simple().to_string();
        let key = format!("tests/{run}/blob.bin");
        let streamed_key = format!("tests/{run}/streamed.bin");
        let copied_key = format!("tests/{run}/copied.bin");
        let failed_key = format!("tests/{run}/failed.bin");

        assert!(matches!(store.get(&key).await, Err(StoreError::NotFound)));
        assert!(matches!(store.size(&key).await, Err(StoreError::NotFound)));
        assert!(matches!(
            store.get_range(&key, 0..1).await,
            Err(StoreError::NotFound)
        ));
        store.delete(&key).await.expect("deleting missing succeeds");

        let first = Bytes::from_static(b"first value");
        store.put(&key, first.clone()).await.expect("put succeeds");
        assert_eq!(store.get(&key).await.expect("get succeeds"), first);
        assert_eq!(
            store.size(&key).await.expect("size succeeds"),
            first.len() as u64
        );

        let second = Bytes::from_static(b"0123456789");
        store
            .put(&key, second.clone())
            .await
            .expect("overwrite succeeds");
        assert_eq!(store.get(&key).await.expect("get succeeds"), second);
        assert_eq!(store.size(&key).await.expect("size succeeds"), 10);

        assert_eq!(
            store.get_range(&key, 0..4).await.expect("range succeeds"),
            Bytes::from_static(b"0123")
        );
        assert_eq!(
            store.get_range(&key, 4..10).await.expect("range succeeds"),
            Bytes::from_static(b"456789")
        );
        assert_eq!(
            store
                .get_range(&key, 4..100)
                .await
                .expect("past-end range is clamped"),
            Bytes::from_static(b"456789")
        );
        let error = store
            .get_range(&key, 11..20)
            .await
            .expect_err("range starting past the end fails");
        assert!(matches!(error, StoreError::RangeNotSatisfiable));

        store
            .put_stream(
                &streamed_key,
                chunk_stream(vec![
                    Ok(Bytes::from_static(b"one")),
                    Ok(Bytes::from_static(b"two")),
                    Ok(Bytes::from_static(b"three")),
                ]),
            )
            .await
            .expect("streamed put succeeds");
        assert_eq!(
            store.get(&streamed_key).await.expect("get succeeds"),
            Bytes::from_static(b"onetwothree")
        );
        assert_eq!(store.size(&streamed_key).await.expect("size succeeds"), 11);

        store
            .put_stream(
                &streamed_key,
                chunk_stream(vec![
                    Ok(Bytes::from_static(b"re")),
                    Ok(Bytes::from_static(b"placed")),
                ]),
            )
            .await
            .expect("streamed overwrite succeeds");
        assert_eq!(
            store.get(&streamed_key).await.expect("get succeeds"),
            Bytes::from_static(b"replaced")
        );

        store
            .copy_if_not_exists(&streamed_key, &copied_key)
            .await
            .expect("copy succeeds");
        store
            .put(&streamed_key, Bytes::from_static(b"changed source"))
            .await
            .expect("overwrite source succeeds");
        assert_eq!(
            store.get(&copied_key).await.expect("get copy succeeds"),
            Bytes::from_static(b"replaced")
        );
        let error = store
            .copy_if_not_exists(&streamed_key, &copied_key)
            .await
            .expect_err("copying onto an existing key fails");
        assert!(matches!(error, StoreError::Conflict(_)));
        assert_eq!(
            store.get(&copied_key).await.expect("get copy succeeds"),
            Bytes::from_static(b"replaced")
        );
        let error = store
            .copy_if_not_exists(&failed_key, &format!("tests/{run}/missing.bin"))
            .await
            .expect_err("copying a missing source fails");
        assert!(matches!(error, StoreError::NotFound));
        store
            .put_stream(
                &streamed_key,
                chunk_stream(vec![
                    Ok(Bytes::from_static(b"re")),
                    Ok(Bytes::from_static(b"placed")),
                ]),
            )
            .await
            .expect("streamed overwrite succeeds");

        let error = store
            .put_stream(
                &failed_key,
                chunk_stream(vec![
                    Ok(Bytes::from_static(b"partial")),
                    Err(StoreError::Conflict("stream failed".to_owned())),
                ]),
            )
            .await
            .expect_err("failing stream fails");
        assert!(matches!(error, StoreError::Conflict(_)));
        assert!(matches!(
            store.get(&failed_key).await,
            Err(StoreError::NotFound)
        ));
        assert!(matches!(
            store.size(&failed_key).await,
            Err(StoreError::NotFound)
        ));

        let error = store
            .put_stream(
                &streamed_key,
                chunk_stream(vec![
                    Ok(Bytes::from_static(b"new")),
                    Err(StoreError::Conflict("stream failed".to_owned())),
                ]),
            )
            .await
            .expect_err("failing stream fails");
        assert!(matches!(error, StoreError::Conflict(_)));
        assert_eq!(
            store.get(&streamed_key).await.expect("get succeeds"),
            Bytes::from_static(b"replaced")
        );
        assert_eq!(store.size(&streamed_key).await.expect("size succeeds"), 8);

        let get_url = store
            .presign_get(&streamed_key, Duration::from_secs(60))
            .await
            .expect("presign get succeeds");
        let put_url = store
            .presign_put(&streamed_key, Duration::from_secs(60))
            .await
            .expect("presign put succeeds");
        assert_eq!(get_url.is_some(), presign_supported);
        assert_eq!(put_url.is_some(), presign_supported);

        store.delete(&key).await.expect("delete succeeds");
        store.delete(&streamed_key).await.expect("delete succeeds");
        store.delete(&copied_key).await.expect("delete succeeds");
        assert!(matches!(store.get(&key).await, Err(StoreError::NotFound)));
        assert!(matches!(store.size(&key).await, Err(StoreError::NotFound)));
        assert!(matches!(
            store.get_range(&key, 0..1).await,
            Err(StoreError::NotFound)
        ));
        store.delete(&key).await.expect("deleting again succeeds");
    }

    async fn test_s3_store() -> Option<S3BlobStore> {
        let raw = std::env::var("SF_TEST_S3_URL")
            .ok()
            .filter(|value| !value.is_empty())?;
        let (base, query) = raw.split_once('?').unwrap_or((&raw, ""));
        let rest = base
            .strip_prefix("s3://")
            .expect("SF_TEST_S3_URL must start with s3://");
        let (bucket, prefix) = match rest.split_once('/') {
            Some((bucket, prefix)) => (bucket.to_owned(), Some(prefix.to_owned())),
            None => (rest.to_owned(), None),
        };
        let mut region = "us-east-1".to_owned();
        let mut endpoint = None;
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair
                .split_once('=')
                .unwrap_or_else(|| panic!("invalid SF_TEST_S3_URL parameter {pair}"));
            match name {
                "region" => region = value.to_owned(),
                "endpoint" => endpoint = Some(value.to_owned()),
                other => panic!("unknown SF_TEST_S3_URL parameter {other}"),
            }
        }
        let store = S3BlobStore::new(S3BlobStoreConfig {
            bucket,
            prefix: prefix.filter(|prefix| !prefix.is_empty()),
            region,
            endpoint,
        })
        .expect("builds s3 store from SF_TEST_S3_URL");
        Some(store)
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
            assert!(
                is_invalid_key(store.get_range(&key, 0..1).await),
                "get_range should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.size(&key).await),
                "size should reject {key:?}"
            );
            assert!(
                is_invalid_key(
                    store
                        .put_stream(&key, chunk_stream(vec![Ok(Bytes::from_static(b"data"))]))
                        .await
                ),
                "put_stream should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.presign_get(&key, Duration::from_secs(60)).await),
                "presign_get should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.presign_put(&key, Duration::from_secs(60)).await),
                "presign_put should reject {key:?}"
            );
            assert!(
                is_invalid_key(store.copy_if_not_exists(&key, "valid/dest").await),
                "copy_if_not_exists should reject source {key:?}"
            );
            assert!(
                is_invalid_key(store.copy_if_not_exists("valid/source", &key).await),
                "copy_if_not_exists should reject destination {key:?}"
            );
        }

        assert!(!root.exists());
        assert!(!Path::new(&escaped_path).exists());
        assert!(!Path::new(&absolute_path).exists());
    }

    #[tokio::test]
    async fn filesystem_store_satisfies_blob_store_behaviour() {
        let root = temp_root("behaviour");
        let store = FsBlobStore::new(&root);
        exercise_blob_store(&store, false).await;
        tokio::fs::remove_dir_all(&root)
            .await
            .expect("removes temp dir");
    }

    #[tokio::test]
    async fn memory_store_satisfies_blob_store_behaviour() {
        let store = MemoryBlobStore::default();
        exercise_blob_store(&store, false).await;
    }

    #[tokio::test]
    async fn s3_store_satisfies_blob_store_behaviour() {
        let Some(store) = test_s3_store().await else {
            return;
        };
        exercise_blob_store(&store, true).await;
    }

    #[tokio::test]
    async fn s3_presigned_get_and_put_work_with_plain_http_client() {
        let Some(store) = test_s3_store().await else {
            return;
        };
        let run = Uuid::now_v7().simple().to_string();
        let read_key = format!("tests/{run}/presign-read.txt");
        let write_key = format!("tests/{run}/presign-write.txt");
        let original = Bytes::from_static(b"presigned read body");
        store
            .put(&read_key, original.clone())
            .await
            .expect("put succeeds");

        let client = reqwest::Client::new();
        let get_url = store
            .presign_get(&read_key, Duration::from_secs(60))
            .await
            .expect("presign get succeeds")
            .expect("s3 presigns gets");
        let response = client
            .get(&get_url)
            .send()
            .await
            .expect("presigned get request succeeds");
        assert!(response.status().is_success());
        assert_eq!(response.bytes().await.expect("reads body"), original);

        let put_url = store
            .presign_put(&write_key, Duration::from_secs(60))
            .await
            .expect("presign put succeeds")
            .expect("s3 presigns puts");
        let response = client
            .put(&put_url)
            .body("uploaded through presigned put")
            .send()
            .await
            .expect("presigned put request succeeds");
        assert!(response.status().is_success());
        assert_eq!(
            store.get(&write_key).await.expect("get succeeds"),
            Bytes::from_static(b"uploaded through presigned put")
        );
        assert_eq!(store.size(&write_key).await.expect("size succeeds"), 30);

        store.delete(&read_key).await.expect("delete succeeds");
        store.delete(&write_key).await.expect("delete succeeds");
    }
}
