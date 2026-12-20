//! Where uploaded bytes live: a local folder or anything that speaks S3.
//!
//! Keys are random and hold nothing people typed, so there's no path traversal and no name clashes.
//! Files, thumbnails, avatars, workspace icons and custom emoji all share this store.

use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::body::Bytes;
use futures_util::stream::BoxStream;
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::signer::{Method as SignMethod, Signer};
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt as _, PutPayloadMut, WriteMultipart};

use crate::config::Config;

/// Part size for multipart uploads: 5 MiB, the minimum S3 and R2 allow.
const PART_SIZE: usize = 5 * 1024 * 1024;
/// How many parts may be uploading at once. Keeps memory bounded on large uploads.
const MAX_IN_FLIGHT_PARTS: usize = 2;

/// A stream of bytes read from storage.
pub type ByteStream = BoxStream<'static, object_store::Result<Bytes>>;

/// Object storage for files and previews. Clones are cheap and share the backend.
#[derive(Clone, Debug)]
pub struct Storage {
    /// Dynamic dispatch lets local folders, S3 and in-memory test stores share one `Storage` type.
    store: Arc<dyn ObjectStore>,
    /// Present for S3 backends, which can sign time-limited download URLs.
    signer: Option<Arc<dyn Signer>>,
}

impl Storage {
    /// Opens the backend named by `config`: S3 when a bucket is set, otherwise a local folder.
    ///
    /// # Errors
    ///
    /// When the local folder can't be created or the S3 settings are invalid.
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        match &config.s3_bucket {
            Some(bucket) => Self::s3(
                bucket,
                config.s3_region.as_deref(),
                config.s3_endpoint.as_deref(),
                config.s3_access_key.as_ref().map(|s| s.expose()),
                config.s3_secret_key.as_ref().map(|s| s.expose()),
                config.s3_path_style,
            ),
            None => Self::local(&config.files),
        }
    }

    /// Stores files in a local folder, creating it if it doesn't exist. Writes go to a temporary
    /// file and are renamed into place once complete.
    ///
    /// # Errors
    ///
    /// When the folder can't be created or opened.
    pub fn local(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        let root = root.as_ref();
        std::fs::create_dir_all(root).with_context(|| format!("couldn't create files folder {}", root.display()))?;
        let fs = LocalFileSystem::new_with_prefix(root)
            .with_context(|| format!("couldn't open files folder {}", root.display()))?
            .with_automatic_cleanup(true);
        Ok(Self { store: Arc::new(fs), signer: None })
    }

    /// Stores files in an S3-compatible bucket.
    ///
    /// # Errors
    ///
    /// When the S3 client can't be built from these settings.
    pub fn s3(
        bucket: &str,
        region: Option<&str>,
        endpoint: Option<&str>,
        access_key: Option<&str>,
        secret_key: Option<&str>,
        path_style: bool,
    ) -> anyhow::Result<Self> {
        let mut builder = AmazonS3Builder::new().with_bucket_name(bucket);
        let region = region.unwrap_or("us-east-1");
        builder = builder.with_region(region);
        if let Some(endpoint) = endpoint {
            builder = builder.with_endpoint(endpoint);
            if endpoint.starts_with("http://") {
                builder = builder.with_allow_http(true);
            }
        }
        if let Some(key) = access_key {
            builder = builder.with_access_key_id(key);
        }
        if let Some(secret) = secret_key {
            builder = builder.with_secret_access_key(secret);
        }
        if path_style {
            builder = builder.with_virtual_hosted_style_request(false);
        }
        let s3 = Arc::new(builder.build().context("couldn't configure S3 storage")?);
        // Upcast the same `Arc<AmazonS3>` to both trait objects so one client serves reads/writes
        // and presigned URLs without cloning the HTTP pool.
        let store: Arc<dyn ObjectStore> = s3.clone();
        let signer: Arc<dyn Signer> = s3;
        Ok(Self { store, signer: Some(signer) })
    }

    /// Stores files in memory, for tests that don't need disk or S3.
    #[must_use]
    pub fn memory() -> Self {
        Self { store: Arc::new(InMemory::new()), signer: None }
    }

    /// Wraps a custom [`ObjectStore`] implementation without S3 presigning, for tests that inject
    /// delays or faults into storage operations.
    #[must_use]
    pub fn from_store(store: Arc<dyn ObjectStore>) -> Self {
        Self { store, signer: None }
    }

    /// A new random key under `prefix` (such as `"blobs"` or `"thumbs"`), sharded by its first
    /// two hex digits so local folders stay shallow. Contains nothing people typed.
    #[must_use]
    pub fn new_key(prefix: &str) -> String {
        let bytes: [u8; 16] = rand::random();
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(hex, "{byte:02x}");
        }
        format!("{prefix}/{}/{hex}", &hex[..2])
    }

    /// Starts a streaming upload to `key`. Call [`Upload::finish`] to publish it, or
    /// [`Upload::abort`] to discard it.
    ///
    /// # Errors
    ///
    /// When `key` isn't a valid object path.
    pub fn start_upload(&self, key: &str) -> anyhow::Result<Upload> {
        let path = parse_key(key)?;
        // `Arc::clone` bumps the reference count rather than cloning the backend.
        Ok(Upload { store: Arc::clone(&self.store), path, state: UploadState::Buffered(PutPayloadMut::new()) })
    }

    /// Writes a small object atomically.
    ///
    /// # Errors
    ///
    /// When storage fails.
    pub async fn put(&self, key: &str, bytes: Bytes) -> anyhow::Result<()> {
        let path = parse_key(key)?;
        self.store.put(&path, bytes.into()).await.with_context(|| format!("couldn't write {key}"))?;
        Ok(())
    }

    /// Reads an object in full, or `None` when it doesn't exist.
    ///
    /// # Errors
    ///
    /// When storage fails for any reason other than missing bytes.
    pub async fn get_bytes(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
        let path = parse_key(key)?;
        match self.store.get(&path).await {
            Ok(result) => Ok(Some(result.bytes().await.with_context(|| format!("couldn't read {key}"))?)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("couldn't read {key}")),
        }
    }

    /// Streams an object, or a byte range of it, returning `None` when it doesn't exist.
    ///
    /// # Errors
    ///
    /// When storage fails for any reason other than missing bytes.
    pub async fn get_stream(&self, key: &str, range: Option<Range<u64>>) -> anyhow::Result<Option<ByteStream>> {
        let path = parse_key(key)?;
        let options = match range {
            Some(range) => GetOptions::new().with_range(Some(GetRange::Bounded(range))),
            None => GetOptions::new(),
        };
        match self.store.get_opts(&path, options).await {
            Ok(result) => Ok(Some(result.into_stream())),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("couldn't read {key}")),
        }
    }

    /// Removes an object. Missing objects count as already removed.
    ///
    /// # Errors
    ///
    /// When storage fails to remove an object that exists.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        let path = parse_key(key)?;
        match self.store.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error).with_context(|| format!("couldn't delete {key}")),
        }
    }

    /// A time-limited download URL when backed by S3, or `None` for local storage.
    ///
    /// # Errors
    ///
    /// When signing fails.
    pub async fn presigned_get(&self, key: &str, expires_in: Duration) -> anyhow::Result<Option<String>> {
        let Some(signer) = &self.signer else {
            return Ok(None);
        };
        let path = parse_key(key)?;
        let url = signer.signed_url(SignMethod::GET, &path, expires_in).await.with_context(|| format!("couldn't sign {key}"))?;
        Ok(Some(url.to_string()))
    }
}

/// An in-progress streaming upload.
///
/// Payloads under 5 MiB (including empty ones) go as a single atomic put; larger ones stream as
/// multipart parts with bounded concurrency so memory stays constant.
#[derive(Debug)]
pub struct Upload {
    /// Backend that receives the single put or multipart upload.
    store: Arc<dyn ObjectStore>,
    /// Target object path inside `store`.
    path: ObjectPath,
    /// Current phase of the upload; replaced with `Done` when finished, aborted or dropped.
    state: UploadState,
}

/// Where an [`Upload`] is in its lifecycle.
#[derive(Debug)]
enum UploadState {
    /// Holds chunks until either the upload ends or it crosses [`PART_SIZE`].
    Buffered(PutPayloadMut),
    /// Streaming 5 MiB parts to storage.
    Multipart(WriteMultipart),
    /// Already finished or aborted, so [`Drop`] has nothing to clean up.
    Done,
}

impl Upload {
    /// Appends a chunk, switching to multipart upload once past 5 MiB.
    ///
    /// # Errors
    ///
    /// When starting or writing a part fails.
    pub async fn write(&mut self, chunk: Bytes) -> anyhow::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        match &mut self.state {
            UploadState::Buffered(buf) if buf.content_length() + chunk.len() < PART_SIZE => {
                buf.push(chunk);
                Ok(())
            }
            UploadState::Buffered(buf) => {
                // `mem::take` moves the buffered chunks out while leaving an empty buffer in place.
                let first = std::mem::take(buf);
                let multipart = self.store.put_multipart(&self.path).await.context("couldn't start multipart upload")?;
                let mut writer = WriteMultipart::new_with_chunk_size(multipart, PART_SIZE);
                for piece in first.freeze() {
                    writer.put(piece);
                }
                writer.put(chunk);
                // Store `writer` before awaiting so `Drop` or `abort` cleans it up if the await fails.
                self.state = UploadState::Multipart(writer);
                if let UploadState::Multipart(writer) = &mut self.state {
                    writer.wait_for_capacity(MAX_IN_FLIGHT_PARTS).await.context("couldn't upload a part")?;
                }
                Ok(())
            }
            UploadState::Multipart(writer) => {
                writer.wait_for_capacity(MAX_IN_FLIGHT_PARTS).await.context("couldn't upload a part")?;
                writer.put(chunk);
                Ok(())
            }
            UploadState::Done => anyhow::bail!("upload has already ended"),
        }
    }

    /// Makes the uploaded object visible atomically.
    ///
    /// # Errors
    ///
    /// When finishing the upload fails.
    pub async fn finish(mut self) -> anyhow::Result<()> {
        // `mem::replace` moves the inner state out of `self` even though `Upload` implements `Drop`.
        match std::mem::replace(&mut self.state, UploadState::Done) {
            UploadState::Buffered(buf) => {
                self.store.put(&self.path, buf.freeze()).await.context("couldn't finish upload")?;
                Ok(())
            }
            UploadState::Multipart(writer) => {
                writer.finish().await.context("couldn't finish multipart upload")?;
                Ok(())
            }
            UploadState::Done => anyhow::bail!("upload has already ended"),
        }
    }

    /// Discards any uploaded parts without publishing the object.
    pub async fn abort(mut self) {
        if let UploadState::Multipart(writer) = std::mem::replace(&mut self.state, UploadState::Done)
            && let Err(error) = writer.abort().await
        {
            tracing::warn!(%error, path = %self.path, "couldn't abort multipart upload");
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // If the request's future is dropped mid-upload (client disconnected), abort any open
        // multipart upload in the background so S3 doesn't keep orphaned parts.
        if let UploadState::Multipart(writer) = std::mem::replace(&mut self.state, UploadState::Done)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let path = self.path.clone();
            handle.spawn(async move {
                if let Err(error) = writer.abort().await {
                    tracing::warn!(%error, %path, "couldn't abort dropped multipart upload");
                }
            });
        }
    }
}

/// Parses a storage key into an [`ObjectPath`].
fn parse_key(key: &str) -> anyhow::Result<ObjectPath> {
    ObjectPath::parse(key).with_context(|| format!("invalid storage key {key:?}"))
}

/// Unit tests for [`Storage`] and [`Upload`].
#[cfg(test)]
mod tests {
    use std::fmt;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::FutureExt as _;
    use futures_util::stream::BoxStream;
    use object_store::{
        GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
    };

    use super::*;

    /// Boxed `Send` future matching the signature generated by `async_trait` on `object_store` traits.
    type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    /// Minimal [`ObjectStore`] that records whether a multipart upload was aborted.
    #[derive(Debug)]
    struct SpyStore {
        /// Flipped to `true` when [`SpyUpload::abort`] runs.
        aborted: Arc<AtomicBool>,
    }

    impl fmt::Display for SpyStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("SpyStore")
        }
    }

    /// Multipart handle returned by [`SpyStore`].
    #[derive(Debug)]
    struct SpyUpload {
        /// Shared flag set when [`MultipartUpload::abort`] is called.
        aborted: Arc<AtomicBool>,
    }

    impl MultipartUpload for SpyUpload {
        fn put_part(&mut self, _data: PutPayload) -> UploadPart {
            futures_util::future::ready(Ok(())).boxed()
        }

        // The early-bound `'life0` and `'async_trait` lifetimes mirror `#[async_trait]`'s expansion
        // so this test doesn't pull `async-trait` into `rivet-server`'s dependencies.
        fn complete<'life0, 'async_trait>(&'life0 mut self) -> BoxFut<'async_trait, object_store::Result<PutResult>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(PutResult { e_tag: None, version: None, extensions: Default::default() }) })
        }

        fn abort<'life0, 'async_trait>(&'life0 mut self) -> BoxFut<'async_trait, object_store::Result<()>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async {
                self.aborted.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    impl ObjectStore for SpyStore {
        fn put_opts<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 ObjectPath,
            _: PutPayload,
            _: PutOptions,
        ) -> BoxFut<'async_trait, object_store::Result<PutResult>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            unreachable!()
        }

        fn put_multipart_opts<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 ObjectPath,
            _: PutMultipartOptions,
        ) -> BoxFut<'async_trait, object_store::Result<Box<dyn MultipartUpload>>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let aborted = Arc::clone(&self.aborted);
            Box::pin(async move { Ok(Box::new(SpyUpload { aborted }) as Box<dyn MultipartUpload>) })
        }

        fn get_opts<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: &'life1 ObjectPath,
            _: GetOptions,
        ) -> BoxFut<'async_trait, object_store::Result<GetResult>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            unreachable!()
        }

        fn delete_stream(
            &self,
            _: BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
            unreachable!()
        }

        fn list(&self, _: Option<&ObjectPath>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            unreachable!()
        }

        fn list_with_delimiter<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _: Option<&'life1 ObjectPath>,
        ) -> BoxFut<'async_trait, object_store::Result<ListResult>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            unreachable!()
        }

        fn copy_opts<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _: &'life1 ObjectPath,
            _: &'life2 ObjectPath,
            _: object_store::CopyOptions,
        ) -> BoxFut<'async_trait, object_store::Result<()>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            unreachable!()
        }
    }

    /// Dropping an active multipart [`Upload`] spawns an abort so remote backends don't leak parts.
    #[tokio::test]
    async fn dropping_multipart_upload_aborts_it() {
        let aborted = Arc::new(AtomicBool::new(false));
        let storage = Storage { store: Arc::new(SpyStore { aborted: Arc::clone(&aborted) }), signer: None };
        let mut upload = storage.start_upload("blobs/aa/test").unwrap();
        // Cross the 5 MiB threshold so the upload enters multipart mode.
        upload.write(Bytes::from(vec![0u8; PART_SIZE])).await.unwrap();
        drop(upload);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(aborted.load(Ordering::SeqCst), "dropping an active multipart upload must abort it");
    }
}
