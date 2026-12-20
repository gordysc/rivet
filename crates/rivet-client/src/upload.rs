//! Streaming file uploads to `/files` with progress updates and cancellation.
//!
//! Files on disk are read in fixed-size chunks over a bounded channel so large uploads never load
//! into memory at once. Uploads reuse [`Api`]'s validated address, TLS policy, redirect policy,
//! and workspace authentication headers. Dropping [`UploadHandle`] aborts the upload immediately.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use futures_util::Stream;
use rivet_core::file::File;
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::{ApiError, ErrorCode};
use tokio::fs::File as TokioFile;
use tokio::io::AsyncReadExt as _;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::api::{Api, transport_error};

/// Size of each piece read from disk or memory during a streaming upload (64 KiB).
const CHUNK_BYTES: usize = 64 * 1024;
/// Bounded in-flight chunk queue between the file reader and the HTTP request body.
///
/// Keeping only two chunks queued caps per-upload memory around 128 KiB regardless of file size.
const STREAM_BUFFER: usize = 2;
/// Capacity of the event channel carrying progress snapshots and the final result to the caller.
const EVENT_BUFFER: usize = 32;

/// Where a streaming upload reads its bytes from.
///
/// Custom `Debug` omits file paths and raw bytes so neither can reach a log.
#[derive(Clone)]
pub enum UploadSource {
    /// Streams chunks from a file on disk without reading the whole file into memory.
    Path(PathBuf),
    /// Streams chunks from bytes already in memory, such as a pasted clipboard image.
    Bytes(Arc<[u8]>),
    /// Streams the rest of a file that is already open, so nobody can replace it before the upload.
    ///
    /// Clones share one position in the file. Upload it once.
    Open(Arc<std::fs::File>),
}

/// Opens the regular file at `path` without following a link in any part of the path.
///
/// Each folder is opened inside the one before it. Pass the result to [`UploadSource::Open`], so that
/// the upload reads this file and not what another program puts at `path` later.
///
/// # Errors
///
/// Returns an error if `path` is relative or holds `..` or a link, if it can't be read, or if it is not
/// a regular file. A folder gives [`io::ErrorKind::IsADirectory`].
pub fn open_without_links(path: &Path) -> io::Result<std::fs::File> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let folder = crate::download::open_folder(folder)?;
    // Without `nonblock`, opening a named pipe waits for another program to write to it.
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file = folder.open_with(name, &options)?.into_std();
    let kind = file.metadata()?.file_type();
    if kind.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !kind.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

// Custom `Debug` avoids printing file paths or byte payloads into logs.
impl fmt::Debug for UploadSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(_) => f.write_str("UploadSource::Path(…)"),
            Self::Bytes(bytes) => f.debug_tuple("UploadSource::Bytes").field(&bytes.len()).finish(),
            Self::Open(_) => f.write_str("UploadSource::Open(…)"),
        }
    }
}

/// Progress snapshot for a running file upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadProgress {
    /// Bytes handed to the HTTP request stream so far.
    pub sent: u64,
    /// Total bytes expected from the source.
    pub total: u64,
}

/// One update emitted by [`upload`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadEvent {
    /// Upload progress changed.
    Progress(UploadProgress),
    /// The upload finished with the server's [`File`] record, or failed with an [`ApiError`].
    Finished(Result<File, ApiError>),
}

/// Controls a running file upload. Dropping it cancels the upload and closes its connection.
#[derive(Debug)]
pub struct UploadHandle {
    /// Background task driving the HTTP upload; aborted on [`Self::cancel`] or [`Drop`].
    task: JoinHandle<()>,
}

impl UploadHandle {
    /// Stops the upload immediately and closes its connection and file handle.
    pub fn cancel(self) {
        // Dropping `self` runs `Drop`, which aborts the task.
        drop(self);
    }
}

impl Drop for UploadHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Aborts a child tokio task when this guard drops, ensuring the file reader stops if the parent
/// upload task is cancelled or finishes early.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One message from the task that reads the source to the HTTP request body.
enum Piece {
    /// The next bytes of the file.
    Chunk(Vec<u8>),
    /// Reading failed, so the request must fail too.
    Failed(io::Error),
    /// Every byte was sent.
    End,
}

/// Adapts a channel of [`Piece`]s into a [`Stream`] for [`reqwest::Body::wrap_stream`].
///
/// The channel also closes when the reader is stopped early. That is an error here, not the end of
/// the body: otherwise the server could store the first part of a file as if it were all of it.
struct PieceStream {
    /// Pieces from the reader.
    pieces: mpsc::Receiver<Piece>,
    /// Whether the last item was given, after which the stream stays at its end.
    done: bool,
}

impl Stream for PieceStream {
    type Item = io::Result<Vec<u8>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        // `ready!` returns `Poll::Pending` from here when no piece has arrived yet.
        let item = match ready!(self.pieces.poll_recv(cx)) {
            Some(Piece::Chunk(bytes)) => return Poll::Ready(Some(Ok(bytes))),
            Some(Piece::Failed(error)) => Some(Err(error)),
            Some(Piece::End) => None,
            None => Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the upload stopped before the end of the file"))),
        };
        self.done = true;
        Poll::Ready(item)
    }
}

/// Starts a streaming upload of `source` to `POST /files?name=<name>` on the current tokio runtime.
///
/// The returned receiver yields [`UploadEvent::Progress`] updates followed by one
/// [`UploadEvent::Finished`] event, unless [`UploadHandle`] is dropped first to cancel it.
///
/// # Panics
///
/// When called outside a tokio runtime.
#[must_use]
pub fn upload(api: Api, name: String, source: UploadSource) -> (UploadHandle, mpsc::Receiver<UploadEvent>) {
    let (events_tx, events_rx) = mpsc::channel(EVENT_BUFFER);
    // `tokio::spawn` requires a `Send + 'static` future so the runtime can poll it on any worker.
    let task = tokio::spawn(async move {
        let progress = events_tx.clone();
        let outcome = run_upload(api, "files", name, source, move |p| {
            let _ = progress.try_send(UploadEvent::Progress(p));
        })
        .await;
        let _ = events_tx.send(UploadEvent::Finished(outcome)).await;
    });
    (UploadHandle { task }, events_rx)
}

impl Api {
    /// Streams `source` to `POST /files?name=<name>` using this client's address, TLS policy,
    /// bearer token, and workspace header.
    ///
    /// Dropping the returned [`UploadHandle`] stops the upload immediately.
    ///
    /// # Panics
    ///
    /// When called outside a tokio runtime.
    #[must_use]
    pub fn upload(&self, name: String, source: UploadSource) -> (UploadHandle, mpsc::Receiver<UploadEvent>) {
        upload(self.clone(), name, source)
    }
}

/// Streams a Slack ZIP to the workspace import endpoint. Drop the future to stop the transfer.
///
/// # Errors
///
/// Returns an error if the path is unreadable, the connection fails or the server refuses the archive.
///
/// # Panics
///
/// The caller must poll this future on a Tokio runtime.
pub async fn upload_import(
    api: Api,
    path: PathBuf,
    progress: impl Fn(UploadProgress) + Send + 'static,
) -> Result<rivet_core::imports::WorkspaceImport, ApiError> {
    if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
        return Err(ApiError::invalid("Choose a ZIP archive from Slack."));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    run_upload(api, "imports", name, UploadSource::Path(path), progress).await
}

/// The route determines the type of record the server returns after it stores the bytes.
async fn run_upload<T: serde::de::DeserializeOwned>(
    api: Api,
    route: &str,
    name: String,
    source: UploadSource,
    progress: impl Fn(UploadProgress) + Send + 'static,
) -> Result<T, ApiError> {
    // Check required workspace auth locally before opening files or touching the network.
    let token = api.token().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?.expose().to_owned();
    let workspace = api.workspace().ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;

    let (chunk_tx, chunk_rx) = mpsc::channel::<Piece>(STREAM_BUFFER);
    let reader = match source {
        UploadSource::Path(path) => {
            let meta = tokio::fs::metadata(&path)
                .await
                .map_err(|_| ApiError::invalid("Couldn't read that file. Check that it still exists and try again."))?;
            if !meta.is_file() {
                return Err(ApiError::invalid("Choose a regular file to upload."));
            }
            let total = meta.len();
            let file = TokioFile::open(&path)
                .await
                .map_err(|_| ApiError::invalid("Couldn't open that file. Check your permissions and try again."))?;
            progress(UploadProgress { sent: 0, total });
            tokio::spawn(stream_file(file, total, chunk_tx, progress))
        }
        UploadSource::Open(file) => {
            let unreadable = |_| ApiError::invalid("Couldn't read that file. Check that it still exists and try again.");
            let file = TokioFile::from_std(file.try_clone().map_err(unreadable)?);
            let total = file.metadata().await.map_err(unreadable)?.len();
            progress(UploadProgress { sent: 0, total });
            tokio::spawn(stream_file(file, total, chunk_tx, progress))
        }
        UploadSource::Bytes(bytes) => {
            let total = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            progress(UploadProgress { sent: 0, total });
            tokio::spawn(stream_bytes(bytes, total, chunk_tx, progress))
        }
    };
    // Guard ensures the file/bytes producer stops as soon as `run_upload` exits or is aborted.
    let _reader_guard = AbortOnDrop(reader);

    let mut url = api.endpoint(&[route]);
    url.query_pairs_mut().append_pair("name", &name);

    let body = reqwest::Body::wrap_stream(PieceStream { pieces: chunk_rx, done: false });
    let response = api
        .http()
        .post(url)
        .bearer_auth(token)
        .header(WORKSPACE_HEADER, workspace.to_string())
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(body)
        .send()
        .await
        .map_err(transport_error)?;

    let status = response.status();
    let body = response.bytes().await.map_err(|_| {
        ApiError::new(ErrorCode::Unreachable, "The connection to the server was lost before the answer arrived. Try again.")
    })?;

    if status.is_success() {
        serde_json::from_slice(&body).map_err(|_| {
            ApiError::new(
                ErrorCode::Unreachable,
                "The server sent an answer this app couldn't read. Check the server address and try again.",
            )
        })
    } else {
        let error = serde_json::from_slice::<ApiError>(&body).unwrap_or_else(|_| {
            ApiError::new(ErrorCode::Unreachable, "The server sent an answer this app couldn't read. Try again in a moment.")
        });
        Err(error)
    }
}

/// Reads `file` in [`CHUNK_BYTES`] pieces and feeds them into `tx`, reporting progress without
/// blocking the transfer when `events` is full.
async fn stream_file(mut file: TokioFile, total: u64, tx: mpsc::Sender<Piece>, progress: impl Fn(UploadProgress)) {
    let mut sent: u64 = 0;
    let mut last_reported: u64 = 0;
    let report_step = (total / 100).max(CHUNK_BYTES as u64);

    loop {
        let mut buf = vec![0u8; CHUNK_BYTES];
        match file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                buf.truncate(n);
                if tx.send(Piece::Chunk(buf)).await.is_err() {
                    // The HTTP request ended early or was cancelled.
                    return;
                }
                sent = sent.saturating_add(u64::try_from(n).unwrap_or(0));
                if sent >= total || sent.saturating_sub(last_reported) >= report_step {
                    last_reported = sent;
                    progress(UploadProgress { sent, total: total.max(sent) });
                }
            }
            Err(error) => {
                let _ = tx.send(Piece::Failed(error)).await;
                return;
            }
        }
    }
    let _ = tx.send(Piece::End).await;

    if sent != last_reported {
        progress(UploadProgress { sent, total: total.max(sent) });
    }
}

/// Feeds an in-memory byte slice in [`CHUNK_BYTES`] pieces into `tx` with progress updates.
async fn stream_bytes(bytes: Arc<[u8]>, total: u64, tx: mpsc::Sender<Piece>, progress: impl Fn(UploadProgress)) {
    let mut sent: u64 = 0;
    let mut last_reported: u64 = 0;
    let report_step = (total / 100).max(CHUNK_BYTES as u64);

    for chunk in bytes.chunks(CHUNK_BYTES) {
        if tx.send(Piece::Chunk(chunk.to_vec())).await.is_err() {
            return;
        }
        sent = sent.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
        if sent >= total || sent.saturating_sub(last_reported) >= report_step {
            last_reported = sent;
            progress(UploadProgress { sent, total });
        }
    }
    let _ = tx.send(Piece::End).await;

    if sent != last_reported {
        progress(UploadProgress { sent, total });
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for streaming uploads using an in-process local server.

    use std::collections::HashMap;
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Json;
    use axum::routing::post;
    use futures_util::StreamExt as _;
    use jiff::Timestamp;
    use rivet_core::account::Secret;
    use rivet_core::file::FileKind;
    use rivet_core::{FileId, MemberId, WorkspaceId};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use url::Url;
    use uuid::Uuid;

    use super::*;

    /// Removes a temporary test file when dropped.
    struct TempFile(PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Creates a unique temporary file containing `bytes`.
    fn write_temp(bytes: &[u8]) -> TempFile {
        let path = std::env::temp_dir().join(format!("rivet-upload-test-{}.bin", Uuid::new_v4()));
        std::fs::write(&path, bytes).expect("write temp file");
        TempFile(path)
    }

    /// Starts an Axum router on a local loopback port and returns its base URL.
    async fn start_server(router: Router) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local test server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Url::parse(&format!("http://{addr}")).expect("valid server url")
    }

    /// Builds a sample [`File`] returned by mock upload endpoints.
    fn sample_file(name: String, size: i64) -> File {
        File {
            id: FileId::new(),
            name,
            size,
            media_type: "application/octet-stream".into(),
            kind: FileKind::Other,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: MemberId::new(),
            created_at: Timestamp::UNIX_EPOCH,
        }
    }

    /// Streams a multi-chunk file from disk, verifies headers, query name, byte equality, and progress.
    #[tokio::test]
    async fn streams_file_from_disk_with_progress_and_headers() {
        let workspace = WorkspaceId::new();
        let expected_workspace = workspace.to_string();
        let payload: Vec<u8> = (0..(CHUNK_BYTES * 4 + 123)).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let expected_payload = payload.clone();
        let temp = write_temp(&payload);

        let app = Router::new().route(
            "/files",
            post(move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>, body: Body| {
                let expected_workspace = expected_workspace.clone();
                let expected_payload = expected_payload.clone();
                async move {
                    assert_eq!(headers.get("authorization").and_then(|v| v.to_str().ok()), Some("Bearer rvs_test_tok"));
                    assert_eq!(headers.get(WORKSPACE_HEADER).and_then(|v| v.to_str().ok()), Some(expected_workspace.as_str()));
                    let name = query.get("name").cloned().unwrap_or_default();
                    assert_eq!(name, "report q1.bin");

                    let mut received = Vec::new();
                    let mut stream = body.into_data_stream();
                    while let Some(chunk) = stream.next().await {
                        received.extend_from_slice(&chunk.expect("body chunk"));
                    }
                    assert_eq!(received, expected_payload);
                    Json(sample_file(name, i64::try_from(received.len()).unwrap()))
                }
            }),
        );
        let url = start_server(app).await;
        let api = Api::new(url).unwrap().with_token(Secret::new("rvs_test_tok")).with_workspace(workspace);

        let (_handle, mut events) = api.upload("report q1.bin".into(), UploadSource::Path(temp.0.clone()));
        let mut progress = Vec::new();
        let mut finished = None;
        while let Some(event) = events.recv().await {
            match event {
                UploadEvent::Progress(p) => progress.push(p),
                UploadEvent::Finished(res) => {
                    finished = Some(res);
                    break;
                }
            }
        }

        let total = u64::try_from(payload.len()).unwrap();
        assert!(progress.len() >= 2, "expected multiple progress updates, got {progress:?}");
        assert!(progress.windows(2).all(|w| w[0].sent <= w[1].sent), "progress must be monotonic: {progress:?}");
        assert_eq!(progress.last(), Some(&UploadProgress { sent: total, total }));
        let file = finished.expect("finished event").expect("upload succeeded");
        assert_eq!(file.name, "report q1.bin");
        assert_eq!(file.size, i64::try_from(payload.len()).unwrap());
    }

    /// An open file goes out whole, although a link to another file takes its place before the upload.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_file_cannot_be_replaced() {
        // The temporary folder of macOS is behind a link, so use its real path.
        let folder = std::env::temp_dir().canonicalize().unwrap().join(format!("rivet-upload-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let (shown, secret) = (folder.join("shown.txt"), folder.join("secret.txt"));
        std::fs::write(&shown, "shown").unwrap();
        std::fs::write(&secret, "secret").unwrap();
        let open = open_without_links(&shown).unwrap();
        std::fs::remove_file(&shown).unwrap();
        std::os::unix::fs::symlink(&secret, &shown).unwrap();

        // A link is refused at the end of the path and in the middle of it. So is a folder.
        assert!(open_without_links(&shown).is_err());
        std::os::unix::fs::symlink(&folder, folder.join("again")).unwrap();
        assert!(open_without_links(&folder.join("again/secret.txt")).is_err());
        assert_eq!(open_without_links(&folder).unwrap_err().kind(), io::ErrorKind::IsADirectory);

        let app = Router::new().route(
            "/files",
            post(|body: axum::body::Bytes| async move {
                assert_eq!(&body[..], b"shown");
                Json(sample_file("shown.txt".into(), 5))
            }),
        );
        let api = Api::new(start_server(app).await).unwrap().with_token(Secret::new("rvs_test_tok")).with_workspace(WorkspaceId::new());
        let (_handle, mut events) = api.upload("shown.txt".into(), UploadSource::Open(Arc::new(open)));
        let mut finished = None;
        while let Some(event) = events.recv().await {
            if let UploadEvent::Finished(result) = event {
                finished = Some(result);
            }
        }
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(finished.expect("the upload ends with a result").unwrap().size, 5);
    }

    /// Dropping the upload handle stops the transfer before completion and closes the connection.
    #[tokio::test]
    async fn dropping_handle_cancels_upload() {
        // Far more than the sockets can hold, so the client can't have sent it all before the drop.
        const SIZE: u64 = 256 * 1024 * 1024;
        let temp = write_temp(&[]);
        // Setting only the length makes a sparse file, which takes no space on disk.
        std::fs::OpenOptions::new().write(true).open(&temp.0).unwrap().set_len(SIZE).unwrap();

        let (first_chunk_tx, first_chunk_rx) = oneshot::channel::<()>();
        let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
        let (ended_tx, ended_rx) = oneshot::channel::<(bool, u64)>();
        // The route may be called again as far as its type knows, so the one-use channels are taken
        // out of a shared slot by the first request.
        let channels = Arc::new(std::sync::Mutex::new(Some((first_chunk_tx, dropped_rx, ended_tx))));

        let app = Router::new().route(
            "/files",
            post(move |body: Body| {
                let channels = channels.lock().unwrap().take();
                async move {
                    let (first_chunk_tx, dropped_rx, ended_tx) = channels.expect("one request");
                    let mut stream = body.into_data_stream();
                    let mut received = u64::try_from(stream.next().await.unwrap().unwrap().len()).unwrap();
                    let _ = first_chunk_tx.send(());
                    // Read nothing more until the handle is gone, then drain what was on its way.
                    let _ = dropped_rx.await;
                    let mut failed = false;
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(chunk) => received += u64::try_from(chunk.len()).unwrap(),
                            Err(_) => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    let _ = ended_tx.send((failed, received));
                    StatusCode::OK
                }
            }),
        );
        let url = start_server(app).await;
        let api = Api::new(url).unwrap().with_token(Secret::new("tok")).with_workspace(WorkspaceId::new());

        let (handle, mut events) = api.upload("slow.bin".into(), UploadSource::Path(temp.0.clone()));
        tokio::time::timeout(Duration::from_secs(30), first_chunk_rx).await.expect("first chunk arrived").unwrap();
        drop(handle);
        dropped_tx.send(()).unwrap();

        let (failed, received) = tokio::time::timeout(Duration::from_secs(30), ended_rx).await.expect("server noticed abort").unwrap();
        assert!(failed, "the server must see a broken upload, not a complete one");
        assert!(received < SIZE, "the server received the whole file");

        // Draining any already-queued progress leaves no Ok(File) result.
        while let Some(event) = events.recv().await {
            assert!(!matches!(event, UploadEvent::Finished(Ok(_))), "cancelled upload must not succeed");
        }
    }

    /// A reader that stops early breaks the body, and one that finishes ends it.
    #[tokio::test]
    async fn body_ends_only_after_every_piece() {
        let (tx, pieces) = mpsc::channel(STREAM_BUFFER);
        tx.send(Piece::Chunk(vec![1])).await.ok().unwrap();
        drop(tx);
        let mut stopped = PieceStream { pieces, done: false };
        assert_eq!(stopped.next().await.unwrap().unwrap(), vec![1]);
        assert!(stopped.next().await.unwrap().is_err());
        assert!(stopped.next().await.is_none());

        let (tx, pieces) = mpsc::channel(STREAM_BUFFER);
        tx.send(Piece::Chunk(vec![1])).await.ok().unwrap();
        tx.send(Piece::End).await.ok().unwrap();
        drop(tx);
        let mut finished = PieceStream { pieces, done: false };
        assert_eq!(finished.next().await.unwrap().unwrap(), vec![1]);
        assert!(finished.next().await.is_none());
    }

    /// Server refusal returns its structured [`ApiError`].
    #[tokio::test]
    async fn server_refusal_returns_api_error() {
        let app = Router::new().route(
            "/files",
            post(|| async { (StatusCode::BAD_REQUEST, Json(ApiError::invalid("That file is too large. The limit is 1 MB."))) }),
        );
        let url = start_server(app).await;
        let api = Api::new(url).unwrap().with_token(Secret::new("tok")).with_workspace(WorkspaceId::new());

        let (_handle, mut events) = api.upload("big.bin".into(), UploadSource::Bytes(Arc::from(vec![1u8; 1024])));
        let mut finished = None;
        while let Some(event) = events.recv().await {
            if let UploadEvent::Finished(res) = event {
                finished = Some(res);
                break;
            }
        }
        let err = finished.expect("finished").unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        assert!(err.message.contains("1 MB"), "{err:?}");
    }

    /// Dropping the socket mid-upload maps to [`ErrorCode::Unreachable`].
    #[tokio::test]
    async fn broken_connection_returns_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            // Drop socket without sending any HTTP response.
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new());

        let (_handle, mut events) = api.upload("cut.bin".into(), UploadSource::Bytes(Arc::from(vec![7u8; 4096])));
        let mut finished = None;
        while let Some(event) = events.recv().await {
            if let UploadEvent::Finished(res) = event {
                finished = Some(res);
                break;
            }
        }
        let err = finished.expect("finished").unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
    }

    /// Missing auth fails locally, folders are refused, and `Debug` never prints paths.
    #[tokio::test]
    async fn local_validation_and_redacted_debug() {
        let dir = std::env::temp_dir();
        let source = UploadSource::Path(dir.clone());
        let debug = format!("{source:?}");
        assert!(!debug.contains(&dir.to_string_lossy().into_owned()), "path leaked in Debug: {debug}");

        let base = Api::new(Url::parse("http://127.0.0.1:1").unwrap()).unwrap();
        let (_h, mut ev) = base.upload("a.txt".into(), UploadSource::Bytes(Arc::from(&b"hi"[..])));
        let Some(UploadEvent::Finished(Err(err))) = ev.recv().await else { panic!("expected unauthenticated error") };
        assert_eq!(err.code, ErrorCode::Unauthenticated);

        let no_ws = base.with_token(Secret::new("tok"));
        let (_h, mut ev) = no_ws.upload("a.txt".into(), UploadSource::Bytes(Arc::from(&b"hi"[..])));
        let Some(UploadEvent::Finished(Err(err))) = ev.recv().await else { panic!("expected workspace error") };
        assert_eq!(err.code, ErrorCode::Invalid);

        let ready = no_ws.with_workspace(WorkspaceId::new());
        let (_h, mut ev) = ready.upload("folder".into(), UploadSource::Path(dir));
        let Some(UploadEvent::Finished(Err(err))) = ev.recv().await else { panic!("expected folder refusal") };
        assert_eq!(err.code, ErrorCode::Invalid);
    }
}
