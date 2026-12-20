//! How the app talks to a server without waiting for it.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use rivet_client::api::Api;
use rivet_client::download::{self, DownloadEvent, DownloadHandle, DownloadProgress};
use rivet_client::gateway::{self, GatewayHandle, Update};
use rivet_client::upload::{self, UploadEvent, UploadHandle, UploadProgress, UploadSource};
use rivet_core::emoji::MAX_IMAGE_BYTES;
use rivet_core::event::ClientFrame;
use rivet_core::file::File;
use rivet_core::{ApiError, EmojiId, EventSeq, ExportId, FileId, Method, WorkspaceId};
use rune::{AppHandle, ColorScheme, Pixels, Tx};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::runtime::Handle;

use crate::app::App;

/// The window's handle. It's filled in once the window exists, which is after the app's state does.
pub type Window = Arc<OnceLock<AppHandle<App>>>;

/// Type-erased callback for a held-back [`Backend::Null`] call, taking a JSON-encoded response.
type Deliver = Box<dyn FnOnce(&mut App, Result<serde_json::Value, ApiError>) + Send>;

/// Type-erased background task queued on [`Backend::Null`] so tests can drive it on demand.
pub type BackgroundJob = Box<dyn FnOnce(&mut App) + Send>;

/// One API call held back by [`Backend::Null`] so tests can inspect it and deliver its answer late.
pub struct PendingCall {
    /// API method name, such as `"workspaces.boot"`.
    pub method: &'static str,
    /// Serialized JSON body of the request.
    pub request: serde_json::Value,
    /// Workspace targeted by the call, whether active or overridden via [`Backend::call_in`].
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the call started.
    session: u64,
    /// Whether delivering this call also runs [`App::changed`].
    refresh: bool,
    /// Callback that decodes the JSON response and applies it to [`App`].
    deliver: Deliver,
}

impl fmt::Debug for PendingCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingCall")
            .field("method", &self.method)
            .field("workspace", &self.workspace)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl PendingCall {
    /// Whether delivering this call triggers a window refresh via [`App::changed`].
    #[must_use]
    pub const fn refreshes_window(&self) -> bool {
        self.refresh
    }

    /// Delivers `answer` to `app` when the session that started this call is still current.
    ///
    /// Uses the same central session check as [`Backend::Live`], so answers arriving after
    /// signing out or switching workspaces are silently ignored.
    ///
    /// # Panics
    ///
    /// Panics if `answer` fails to serialize to JSON or does not match the method's output type.
    pub fn deliver<T: Serialize>(self, app: &mut App, answer: Result<T, ApiError>) {
        if !app.backend.is_session(self.session) {
            return;
        }
        let json = answer.map(|value| serde_json::to_value(value).expect("API outputs always serialize to JSON"));
        (self.deliver)(app, json);
    }

    /// Delivers `error` to `app` when the session that started this call is still current.
    pub fn deliver_err(self, app: &mut App, error: ApiError) {
        self.deliver::<serde_json::Value>(app, Err(error));
    }
}

/// Type-erased callback for a held-back [`Backend::Null`] upload progress update.
type DeliverProgress = Box<dyn Fn(&mut App, UploadProgress) + Send>;

/// Type-erased callback for a held-back [`Backend::Null`] upload completion.
type DeliverUpload = Box<dyn FnOnce(&mut App, Result<File, ApiError>) + Send>;

/// One streaming file upload held back by [`Backend::Null`] so tests can drive progress,
/// completion, failure, and cancellation without talking to a server.
pub struct PendingUpload {
    /// Local attachment identifier in the composer.
    pub id: u64,
    /// Display filename sent to the server.
    pub name: String,
    /// Expected byte count of the upload.
    pub size: u64,
    /// Workspace targeted by the upload.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the upload started.
    session: u64,
    /// Shared cancellation flag flipped when the app cancels this upload or switches sessions.
    cancelled: Arc<AtomicBool>,
    /// Callback invoked on simulated progress updates.
    on_progress: DeliverProgress,
    /// Callback invoked once when the simulated upload finishes or fails.
    on_done: DeliverUpload,
}

// Custom `Debug` omits the filename so file names never reach logs.
impl fmt::Debug for PendingUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingUpload")
            .field("id", &self.id)
            .field("size", &self.size)
            .field("workspace", &self.workspace)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl PendingUpload {
    /// Whether the app cancelled this upload or left the session that started it.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Delivers a progress snapshot to `app` when the upload has not been cancelled and its
    /// session is still current.
    pub fn progress(&self, app: &mut App, sent: u64, total: u64) {
        if self.is_cancelled() || !app.backend.is_session(self.session) {
            return;
        }
        (self.on_progress)(app, UploadProgress { sent, total });
    }

    /// Delivers the final upload result to `app` when the upload has not been cancelled and its
    /// session is still current.
    pub fn finish(self, app: &mut App, answer: Result<File, ApiError>) {
        if self.is_cancelled() || !app.backend.is_session(self.session) {
            return;
        }
        if let Backend::Null(null) = &mut app.backend {
            null.upload_cancels.remove(&self.id);
        }
        (self.on_done)(app, answer);
        app.changed();
    }
}

/// One delayed callback queued by [`Backend::delay`] on [`Backend::Null`] so tests can fire
/// timer callbacks alongside [`App::tick`] without wall-clock sleeps.
pub struct DelayedTask {
    /// Whether the callback can change what the window shows.
    refresh: bool,
    /// Session generation captured when the timer was scheduled.
    session: u64,
    /// Callback to run on the UI thread when the timer fires.
    run: Box<dyn FnOnce(&mut App) + Send>,
}

impl DelayedTask {
    /// Runs the delayed callback against `app` when the session that scheduled it is still current.
    pub fn run(self, app: &mut App) {
        if app.backend.is_session(self.session) {
            (self.run)(app);
            if self.refresh {
                app.changed();
            }
        }
    }
}

/// Type-erased callback for a held-back [`Backend::Null`] preview-image fetch.
type DeliverImage = Box<dyn FnOnce(&mut App, Result<Pixels, ApiError>) + Send>;

/// One preview-image fetch held back by [`Backend::Null`] so tests can deliver decoded pixels or
/// simulate a failure without talking to a server.
pub struct PendingImage {
    /// Server-relative preview image path, such as `/links/images/{id}`.
    pub path: String,
    /// Workspace targeted by the fetch.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the fetch started.
    session: u64,
    /// Callback invoked on the UI thread with the decoded pixels or an error.
    deliver: DeliverImage,
}

impl fmt::Debug for PendingImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingImage").field("workspace", &self.workspace).field("session", &self.session).finish_non_exhaustive()
    }
}

impl PendingImage {
    /// Delivers `answer` to `app` when the session that started this fetch is still current.
    pub fn deliver(self, app: &mut App, answer: Result<Pixels, ApiError>) {
        if !app.backend.is_session(self.session) {
            return;
        }
        (self.deliver)(app, answer);
        app.changed();
    }
}

/// Type-erased callback for a held-back [`Backend::Null`] custom emoji image download.
type DeliverEmojiImage = Box<dyn FnOnce(&mut App, Result<Vec<u8>, ApiError>) + Send>;

/// One custom emoji image download held back by [`Backend::Null`] so tests can deliver bytes,
/// simulate errors, or verify late-answer rejection across workspace switches.
pub struct PendingEmojiFetch {
    /// Custom emoji ID being downloaded from `GET /emoji/{id}`.
    pub id: EmojiId,
    /// Workspace targeted when the fetch started.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the fetch started.
    session: u64,
    /// Callback invoked on the UI thread when the download completes.
    deliver: DeliverEmojiImage,
}

impl fmt::Debug for PendingEmojiFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingEmojiFetch")
            .field("id", &self.id)
            .field("workspace", &self.workspace)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl PendingEmojiFetch {
    /// Delivers downloaded image `answer` to `app` when the session that started this fetch is
    /// still current.
    pub fn deliver(self, app: &mut App, answer: Result<Vec<u8>, ApiError>) {
        if !app.backend.is_session(self.session) {
            return;
        }
        (self.deliver)(app, answer);
        app.changed();
    }
}

/// Type-erased callback for a held-back [`Backend::Null`] file-text fetch.
type DeliverFileText = Box<dyn FnOnce(&mut App, Result<Vec<u8>, ApiError>) + Send>;

/// One workspace file image fetch (thumbnail or full resolution) held back by [`Backend::Null`].
pub struct PendingFileImage {
    /// File requested from `/files/{file}` or `/files/{file}/thumbnail`.
    pub file: FileId,
    /// Whether the thumbnail endpoint was requested (`true`) or the full file (`false`).
    pub thumbnail: bool,
    /// Workspace targeted by the fetch.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the fetch started.
    session: u64,
    /// Callback invoked on the UI thread with the decoded pixels or an error.
    deliver: DeliverImage,
}

impl fmt::Debug for PendingFileImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingFileImage")
            .field("file", &self.file)
            .field("thumbnail", &self.thumbnail)
            .field("workspace", &self.workspace)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl PendingFileImage {
    /// Delivers `answer` to `app` when the session that started this fetch is still current.
    pub fn deliver(self, app: &mut App, answer: Result<Pixels, ApiError>) {
        if !app.backend.is_session(self.session) {
            return;
        }
        (self.deliver)(app, answer);
        app.changed();
    }
}

/// One bounded workspace text/code file fetch held back by [`Backend::Null`].
pub struct PendingFileText {
    /// File requested from `/files/{file}`.
    pub file: FileId,
    /// Maximum bytes allowed for this fetch.
    pub max_bytes: usize,
    /// Workspace targeted by the fetch.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the fetch started.
    session: u64,
    /// Callback invoked on the UI thread with the raw bytes or an error.
    deliver: DeliverFileText,
}

impl fmt::Debug for PendingFileText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingFileText")
            .field("file", &self.file)
            .field("max_bytes", &self.max_bytes)
            .field("workspace", &self.workspace)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl PendingFileText {
    /// Delivers `answer` to `app` when the session that started this fetch is still current.
    pub fn deliver(self, app: &mut App, answer: Result<Vec<u8>, ApiError>) {
        if !app.backend.is_session(self.session) {
            return;
        }
        (self.deliver)(app, answer);
        app.changed();
    }
}

/// Type-erased callback for a held-back [`Backend::Null`] download progress update.
type DeliverDownloadProgress = Box<dyn Fn(&mut App, DownloadProgress) + Send>;

/// Type-erased callback for a held-back [`Backend::Null`] download completion.
type DeliverDownloadDone = Box<dyn FnOnce(&mut App, Result<PathBuf, ApiError>, Option<&mut Tx>) + Send>;

/// One streaming file download held back by [`Backend::Null`] so tests can drive progress,
/// completion, failure, and cancellation without talking to a server.
pub struct PendingDownload {
    /// Local download identifier.
    pub id: u64,
    /// File being downloaded.
    pub file: FileId,
    /// Destination directory where the file would be saved.
    pub dest_dir: PathBuf,
    /// Display filename requested by the download.
    pub name: String,
    /// Expected total bytes, if known.
    pub expected_size: Option<u64>,
    /// Workspace targeted by the download.
    pub workspace: Option<WorkspaceId>,
    /// Session generation captured when the download started.
    session: u64,
    /// Shared cancellation flag flipped when the app cancels this download or switches sessions.
    cancelled: Arc<AtomicBool>,
    /// Callback invoked on simulated progress updates.
    on_progress: DeliverDownloadProgress,
    /// Callback invoked once when the simulated download finishes or fails.
    on_done: DeliverDownloadDone,
}

// Custom `Debug` omits filenames and paths so neither can reach a log.
impl fmt::Debug for PendingDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingDownload")
            .field("id", &self.id)
            .field("file", &self.file)
            .field("expected_size", &self.expected_size)
            .field("workspace", &self.workspace)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl PendingDownload {
    /// Whether the app cancelled this download or left the session that started it.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Delivers a progress snapshot to `app` when the download has not been cancelled and its
    /// session is still current.
    pub fn progress(&self, app: &mut App, received: u64, total: Option<u64>) {
        if self.is_cancelled() || !app.backend.is_session(self.session) {
            return;
        }
        (self.on_progress)(app, DownloadProgress { received, total });
    }

    /// Delivers the final download result to `app` (and optional `tx`) when the download has not
    /// been cancelled and its session is still current.
    pub fn finish(self, app: &mut App, answer: Result<PathBuf, ApiError>, tx: Option<&mut Tx>) {
        if self.is_cancelled() || !app.backend.is_session(self.session) {
            return;
        }
        if let Backend::Null(null) = &mut app.backend {
            null.download_cancels.remove(&self.id);
        }
        (self.on_done)(app, answer, tx);
        app.changed();
    }
}

/// One ZIP upload or export download held back by [`Backend::Null`] so tests can drive
/// completion, failure, cancellation and late delivery after navigation or workspace switches.
pub struct PendingArchive {
    /// Export being downloaded, or `None` for a Slack import ZIP upload.
    pub export: Option<ExportId>,
    /// Callback that decodes the JSON result and delivers it to [`App`].
    deliver: Deliver,
}

impl fmt::Debug for PendingArchive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingArchive").field("export", &self.export).finish_non_exhaustive()
    }
}

impl PendingArchive {
    /// Delivers `answer` to `app`, matching the spawned worker callback on [`Backend::Live`].
    ///
    /// Like [`Backend::spawn`], this runs even after the account or workspace changes so the
    /// transfer callback itself must discard stale answers.
    ///
    /// # Panics
    ///
    /// Panics if `answer` fails to serialize to JSON or does not match the transfer output type.
    pub fn deliver<T: Serialize>(self, app: &mut App, answer: Result<T, ApiError>) {
        let json = answer.map(|value| serde_json::to_value(value).expect("transfer outputs always serialize to JSON"));
        (self.deliver)(app, json);
        app.changed();
    }

    /// Delivers `error` to `app`, simulating a failed ZIP upload or export download.
    pub fn deliver_err(self, app: &mut App, error: ApiError) {
        self.deliver::<serde_json::Value>(app, Err(error));
    }
}

/// Offline backend used by snapshots, demos, and tests.
///
/// Records method names, pending API calls, gateway follow state, streaming uploads, streaming
/// downloads, preview, file, and emoji fetches, delayed timers, and background jobs so tests can inspect
/// requests and deliver answers in any order.
#[derive(Default)]
pub struct Null {
    /// What was called, oldest first.
    pub called: Vec<&'static str>,
    /// The last window colour scheme requested outside a Rune event handler.
    pub color_scheme: Option<ColorScheme>,
    /// Monotonic session generation bumped whenever account or workspace credentials change.
    session: u64,
    /// Workspace currently targeted by [`Backend::call`].
    workspace: Option<WorkspaceId>,
    /// Active gateway subscription as `(workspace, from_seq)`, if [`Backend::follow`] was called.
    following: Option<(Option<WorkspaceId>, EventSeq)>,
    /// In-flight calls waiting for a test to inspect or deliver them.
    pending: Vec<PendingCall>,
    /// In-flight uploads waiting for a test to drive progress or finish them.
    uploads: Vec<PendingUpload>,
    /// Active upload cancellation flags indexed by attachment ID.
    upload_cancels: HashMap<u64, Arc<AtomicBool>>,
    /// In-flight downloads waiting for a test to drive progress or finish them.
    downloads: Vec<PendingDownload>,
    /// Active download cancellation flags indexed by download ID.
    download_cancels: HashMap<u64, Arc<AtomicBool>>,
    /// In-flight archive transfers waiting for a test to deliver or fail them.
    archives: Vec<PendingArchive>,
    /// In-flight preview-image fetches waiting for a test to inspect or deliver them.
    images: Vec<PendingImage>,
    /// In-flight workspace file image fetches waiting for a test to inspect or deliver them.
    file_images: Vec<PendingFileImage>,
    /// In-flight workspace file text fetches waiting for a test to inspect or deliver them.
    file_texts: Vec<PendingFileText>,
    /// In-flight custom emoji image downloads waiting for a test to deliver bytes or errors.
    emoji_fetches: Vec<PendingEmojiFetch>,
    /// Background closures queued by [`Backend::background`] for tests to run on demand.
    background: Vec<BackgroundJob>,
    /// Delayed callbacks queued by [`Backend::delay`] for tests to fire deterministically.
    delayed: Vec<DelayedTask>,
}

/// Where calls go.
pub enum Backend {
    /// Nowhere, for snapshots and tests. Remembers calls and lets tests deliver answers late.
    Null(Null),
    /// A server.
    Live(Live),
}

/// A connection to one server.
pub struct Live {
    /// Background tokio runtime that executes HTTP calls and the gateway task.
    runtime: Handle,
    /// Shared once-initialized handle back to Rune's UI thread.
    window: Window,
    /// HTTP client configured with the current server, token, and workspace.
    api: Option<Api>,
    /// Dropping it closes the connection.
    gateway: Option<GatewayHandle>,
    /// Which gateway connection is current, so that late news from an old one is ignored.
    gateway_generation: u64,
    /// Which account and workspace session is current, so late HTTP answers are ignored.
    session: u64,
    /// Only present while an agent starts an API request. Closing its sender cancels that request.
    pub(crate) agent: Option<tokio::sync::watch::Receiver<()>>,
    /// Running file uploads keyed by local attachment ID; dropping a handle stops its transfer.
    uploads: HashMap<u64, (UploadHandle, Arc<AtomicBool>)>,
    /// Running file downloads keyed by local download ID; dropping a handle stops its transfer.
    downloads: HashMap<u64, (DownloadHandle, Arc<AtomicBool>)>,
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null(null) => f.debug_struct("Null").field("called", &null.called).finish_non_exhaustive(),
            Self::Live(live) => f.debug_struct("Live").field("connected", &live.gateway.is_some()).finish_non_exhaustive(),
        }
    }
}

impl Backend {
    /// One that does nothing on the network and holds calls for tests.
    #[must_use]
    pub fn null() -> Self {
        Self::Null(Null::default())
    }

    /// One that calls a server from `runtime`, and reports back to `window`.
    #[must_use]
    pub fn live(runtime: Handle, window: Window) -> Self {
        Self::Live(Live {
            runtime,
            window,
            api: None,
            gateway: None,
            gateway_generation: 0,
            agent: None,
            session: 0,
            uploads: HashMap::new(),
            downloads: HashMap::new(),
        })
    }

    /// Updates the window frame when an action runs outside a Rune event handler.
    pub(crate) fn set_color_scheme(&mut self, scheme: ColorScheme) {
        match self {
            Self::Null(null) => null.color_scheme = Some(scheme),
            Self::Live(live) => {
                if let Some(window) = live.window.get() {
                    window.set_color_scheme(scheme);
                }
            }
        }
    }

    /// Makes later calls with `api`: a server, an account and a workspace. `None` after signing out.
    ///
    /// Advances the session generation and cancels any running uploads and downloads so answers
    /// from the previous account or workspace are ignored.
    pub fn set_api(&mut self, api: Option<Api>) {
        self.cancel_all_uploads();
        self.cancel_all_downloads();
        match self {
            Self::Null(null) => {
                null.workspace = api.as_ref().and_then(Api::workspace);
                null.session += 1;
            }
            Self::Live(live) => {
                live.api = api;
                live.session += 1;
            }
        }
    }

    /// Changes only the targeted workspace on the active session, keeping the server and token.
    ///
    /// Advances the session generation and cancels any running uploads and downloads so answers
    /// from the old workspace are ignored.
    pub fn set_workspace(&mut self, workspace: Option<WorkspaceId>) {
        self.cancel_all_uploads();
        self.cancel_all_downloads();
        match self {
            Self::Null(null) => {
                null.workspace = workspace;
                null.session += 1;
            }
            Self::Live(live) => {
                if let Some(api) = live.api.take() {
                    live.api = Some(match workspace {
                        Some(id) => api.with_workspace(id),
                        None => api.without_workspace(),
                    });
                }
                live.session += 1;
            }
        }
    }

    /// What calls are made with.
    #[must_use]
    pub fn api(&self) -> Option<&Api> {
        match self {
            Self::Null(_) => None,
            Self::Live(live) => live.api.as_ref(),
        }
    }

    /// The workspace currently targeted by [`Self::call`], if any.
    #[must_use]
    pub fn workspace(&self) -> Option<WorkspaceId> {
        match self {
            Self::Null(null) => null.workspace,
            Self::Live(live) => live.api.as_ref().and_then(Api::workspace),
        }
    }

    /// Calls a method. `done` runs on the UI thread with the answer, some frames later, provided
    /// the current account and workspace session has not changed in the meantime.
    ///
    /// `done` is `FnOnce` because it runs once per response, and `Send + 'static` because it
    /// moves into a spawned background task before returning to the UI thread.
    pub fn call<M: Method>(&mut self, request: M, done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static) {
        self.call_with(None, request, true, done);
    }

    /// Delivers a background query without a window update that could mark the visible channel read.
    pub(crate) fn read<M: Method>(&mut self, request: M, done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static) {
        self.call_with(None, request, false, done);
    }

    /// Calls a method targeting `workspace` without switching the active workspace or gateway.
    ///
    /// Used when booting a target workspace so the open workspace stays connected until the boot
    /// succeeds. Still bound to the current session generation, so signing out or changing
    /// workspaces drops late answers centrally.
    pub fn call_in<M: Method>(
        &mut self,
        workspace: WorkspaceId,
        request: M,
        done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
    ) {
        self.call_with(Some(workspace), request, true, done);
    }

    /// Shared implementation for [`Self::call`] and [`Self::call_in`].
    fn call_with<M: Method>(
        &mut self,
        workspace_override: Option<WorkspaceId>,
        request: M,
        refresh_window: bool,
        done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
    ) {
        // Both backends run this closure only after the session check.
        let deliver = move |app: &mut App, answer: Result<M::Output, ApiError>| {
            // Commands can start in different parts of the window. Deliver private answers
            // once, after the session check, even if their originating editor has closed.
            if workspace_override.is_none()
                && let Ok(output) = &answer
                && let Some(output) = (output as &dyn std::any::Any).downcast_ref::<rivet_core::commands::RunOutput>()
                && let Some(message) = &output.ephemeral
                && let Some(home) = &mut app.home
            {
                home.store.add_ephemeral(message.clone());
            }
            done(app, answer);
            if refresh_window {
                app.changed();
            }
        };
        match self {
            Self::Null(null) => {
                let request_json = serde_json::to_value(&request).expect("API requests always serialize to JSON");
                let session = null.session;
                let workspace = workspace_override.or(null.workspace);
                null.called.push(M::NAME);
                null.pending.push(PendingCall {
                    method: M::NAME,
                    request: request_json,
                    workspace,
                    session,
                    refresh: refresh_window,
                    deliver: Box::new(move |app, answer| {
                        let typed =
                            answer.map(|value| serde_json::from_value::<M::Output>(value).expect("test answer matches method Output"));
                        deliver(app, typed);
                    }),
                });
            }
            Self::Live(live) => {
                let Some(mut api) = live.api.clone() else { return };
                if let Some(id) = workspace_override {
                    api = api.with_workspace(id);
                }
                let session = live.session;
                // Clone the `Arc` pointer so the spawned task shares the `OnceLock` handle.
                let window = Arc::clone(&live.window);
                let mut agent = live.agent.clone();
                let trace = api.diagnostic_trace();
                let dispatched = trace.map(|trace| {
                    tracing::debug!(trace, method = M::NAME, "desktop dispatch");
                    std::time::Instant::now()
                });
                live.runtime.spawn(async move {
                    let answer = if let Some(cancel) = &mut agent {
                        tokio::select! {
                            biased;
                            _ = cancel.changed() => return,
                            result = api.call_traced(request,trace) => result,
                        }
                    } else {
                        api.call_traced(request, trace).await
                    };
                    if let Some(window) = window.get() {
                        window.update(move |app, tx| {
                            // Stop can race with a reply that is already in the window queue.
                            if app.backend.is_session(session) && agent.is_none_or(|rx| rx.has_changed().is_ok()) {
                                let start = trace.map(|_| std::time::Instant::now());
                                deliver(app, answer);
                                if let (Some(trace), Some(start), Some(dispatched)) = (trace, start, dispatched) {
                                    tracing::debug!(trace, elapsed_us = start.elapsed().as_micros() as u64, "desktop callback");
                                    tracing::debug!(
                                        trace,
                                        method = M::NAME,
                                        elapsed_us = dispatched.elapsed().as_micros() as u64,
                                        "desktop action"
                                    );
                                    if refresh_window {
                                        crate::profile::link(Some(trace), None);
                                    }
                                }
                                if refresh_window {
                                    app.sync_title(tx);
                                }
                            }
                        });
                    }
                });
            }
        }
    }

    /// Delivers a canvas update on the window thread before releasing the transport receipt.
    pub(crate) fn canvas_live(
        &self,
        canvas: rivet_core::CanvasId,
        doc: &rivet_client::CanvasDocument,
        generation: uuid::Uuid,
    ) -> Option<rivet_client::canvas_live::Handle> {
        let Self::Live(live) = self else { return None };
        let window = Arc::clone(&live.window);
        let guard = live.runtime.enter();
        let (handle, mut updates) = rivet_client::canvas_live::connect(live.api.clone()?, canvas, doc);
        drop(guard);
        live.runtime.spawn(async move {
            while let Some(delivery) = updates.recv().await {
                let Some(window) = window.get() else { return };
                // Capture the entire delivery. Its receipt must outlive the window callback.
                window.update(move |app, tx| {
                    if app.canvases.generation != generation {
                        return;
                    }
                    let before = app.canvases.open.as_ref().and_then(|o| o.editor.active);
                    delivery.consume(|update| app.canvas_update(update));
                    if let Some(o) = &app.canvases.open
                        && let Some(id) = o.editor.active
                        && before != Some(id)
                        && o.editor.fields.get(&id).is_some_and(|f| f.focused)
                        && !app.has_blocking_dialog()
                        && app.canvases.panel.is_none()
                    {
                        tx.focus_when_shown(crate::canvases::editor::key(id), false);
                    }
                });
            }
        });
        Some(handle)
    }

    /// Follows the workspace's log after `from`, in place of whatever was being followed.
    pub fn follow(&mut self, from: EventSeq) {
        match self {
            Self::Null(null) => null.following = Some((null.workspace, from)),
            Self::Live(live) => {
                live.gateway_generation += 1;
                // Dropping the old handle closes its socket, even if there's nothing to follow in its place.
                live.gateway = None;
                let Some(api) = live.api.clone() else { return };
                let generation = live.gateway_generation;
                let window = Arc::clone(&live.window);
                // `gateway::connect` calls `tokio::spawn`, which needs a runtime active on this thread.
                // `guard` registers the runtime until `drop(guard)` runs right after `connect` returns.
                let guard = live.runtime.enter();
                let (handle, mut updates) = gateway::connect(api, from);
                drop(guard);
                live.gateway = Some(handle);
                live.runtime.spawn(async move {
                    while let Some(first) = updates.recv().await {
                        // One change to the window for everything that's arrived, so a burst costs one frame.
                        let mut batch: Vec<Update> = vec![first];
                        while let Ok(update) = updates.try_recv() {
                            batch.push(update);
                        }
                        let Some(window) = window.get() else { return };
                        window.update(move |app, tx| {
                            if app.backend.is_gateway_current(generation) {
                                batch.into_iter().for_each(|update| app.apply(update));
                                app.changed();
                                app.sync_title(tx);
                            }
                        });
                    }
                });
            }
        }
    }

    /// Stops following.
    pub fn unfollow(&mut self) {
        match self {
            Self::Null(null) => null.following = None,
            Self::Live(live) => {
                live.gateway_generation += 1;
                live.gateway = None;
            }
        }
    }

    /// Starts a streaming file upload identified by `id`, delivering progress snapshots to
    /// `on_progress` and the final answer to `on_done` on the UI thread.
    ///
    /// Starting a new upload with an existing `id` cancels the previous one first. Calling
    /// [`Self::cancel_upload`] drops the underlying [`UploadHandle`] and suppresses any late
    /// callbacks.
    pub fn upload(
        &mut self,
        id: u64,
        name: String,
        size: u64,
        source: UploadSource,
        on_progress: impl Fn(&mut App, UploadProgress) + Send + Sync + 'static,
        on_done: impl FnOnce(&mut App, Result<File, ApiError>) + Send + 'static,
    ) {
        self.cancel_upload(id);
        let cancelled = Arc::new(AtomicBool::new(false));
        match self {
            Self::Null(null) => {
                null.upload_cancels.insert(id, Arc::clone(&cancelled));
                null.uploads.push(PendingUpload {
                    id,
                    name,
                    size,
                    workspace: null.workspace,
                    session: null.session,
                    cancelled,
                    on_progress: Box::new(on_progress),
                    on_done: Box::new(on_done),
                });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                let guard = live.runtime.enter();
                let (handle, mut events) = upload::upload(api, name, source);
                drop(guard);
                live.uploads.insert(id, (handle, Arc::clone(&cancelled)));
                // Wrap `on_progress` in `Arc` so each progress update shares the closure across
                // queued UI updates without cloning captured state.
                let on_progress: Arc<dyn Fn(&mut App, UploadProgress) + Send + Sync> = Arc::new(on_progress);
                let mut on_done = Some(on_done);
                live.runtime.spawn(async move {
                    while let Some(event) = events.recv().await {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        match event {
                            UploadEvent::Progress(progress) => {
                                let Some(window) = window.get() else { return };
                                let on_progress = Arc::clone(&on_progress);
                                let cancelled = Arc::clone(&cancelled);
                                window.update(move |app, _| {
                                    if !cancelled.load(Ordering::Acquire) && app.backend.is_session(session) {
                                        on_progress(app, progress);
                                    }
                                });
                            }
                            UploadEvent::Finished(answer) => {
                                let Some(window) = window.get() else { return };
                                let done = on_done.take();
                                let cancelled = Arc::clone(&cancelled);
                                window.update(move |app, _| {
                                    if let Self::Live(live) = &mut app.backend
                                        && live.uploads.get(&id).is_some_and(|(_, flag)| Arc::ptr_eq(flag, &cancelled))
                                    {
                                        live.uploads.remove(&id);
                                    }
                                    if !cancelled.load(Ordering::Acquire)
                                        && app.backend.is_session(session)
                                        && let Some(done) = done
                                    {
                                        done(app, answer);
                                        app.changed();
                                    }
                                });
                                break;
                            }
                        }
                    }
                });
            }
        }
    }

    /// Cancels the running upload for `id`, dropping its handle immediately.
    pub fn cancel_upload(&mut self, id: u64) {
        match self {
            Self::Null(null) => {
                if let Some(flag) = null.upload_cancels.remove(&id) {
                    flag.store(true, Ordering::Release);
                }
            }
            Self::Live(live) => {
                if let Some((handle, flag)) = live.uploads.remove(&id) {
                    flag.store(true, Ordering::Release);
                    handle.cancel();
                }
            }
        }
    }

    /// Cancels every running upload on this backend.
    pub fn cancel_all_uploads(&mut self) {
        match self {
            Self::Null(null) => {
                for (_, flag) in null.upload_cancels.drain() {
                    flag.store(true, Ordering::Release);
                }
            }
            Self::Live(live) => {
                for (_, (handle, flag)) in live.uploads.drain() {
                    flag.store(true, Ordering::Release);
                    handle.cancel();
                }
            }
        }
    }

    /// Removes and returns the oldest held-back upload on [`Backend::Null`].
    pub fn take_upload(&mut self) -> Option<PendingUpload> {
        let Self::Null(null) = self else { return None };
        if null.uploads.is_empty() { None } else { Some(null.uploads.remove(0)) }
    }

    /// Removes and returns the held-back upload matching `id` on [`Backend::Null`].
    pub fn take_upload_by_id(&mut self, id: u64) -> Option<PendingUpload> {
        let Self::Null(null) = self else { return None };
        let pos = null.uploads.iter().position(|upload| upload.id == id)?;
        Some(null.uploads.remove(pos))
    }

    /// How many held-back uploads are currently waiting on [`Backend::Null`].
    #[must_use]
    pub fn upload_count(&self) -> usize {
        match self {
            Self::Null(null) => null.uploads.len(),
            Self::Live(_) => 0,
        }
    }

    /// Fetches a stored preview image from `path` with the signed-in [`Api`], decodes it off the
    /// UI thread with `decode`, and delivers the result to `done` on the UI thread when the
    /// session is still current.
    ///
    /// Both the HTTP download (capped at `max_bytes`) and raster decoding run off the window's
    /// thread so images never stall rendering.
    pub fn fetch_image(
        &mut self,
        path: String,
        max_bytes: usize,
        decode: fn(&[u8]) -> Result<Pixels, ApiError>,
        done: impl FnOnce(&mut App, Result<Pixels, ApiError>) + Send + 'static,
    ) {
        match self {
            Self::Null(null) => {
                null.images.push(PendingImage { path, workspace: null.workspace, session: null.session, deliver: Box::new(done) });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                let runtime = live.runtime.clone();
                live.runtime.spawn(async move {
                    let bytes = if path.starts_with("/links/images/") {
                        api.get_preview_image(&path, max_bytes).await
                    } else {
                        api.get_block_image(&path, max_bytes).await
                    };
                    let answer = match bytes {
                        Ok(bytes) => match runtime.spawn_blocking(move || decode(&bytes)).await {
                            Ok(decoded) => decoded,
                            Err(_) => Err(ApiError::new(rivet_core::ErrorCode::Unreachable, "Couldn't decode the preview image.")),
                        },
                        Err(error) => Err(error),
                    };
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app, answer);
                                app.changed();
                            }
                        });
                    }
                });
            }
        }
    }

    /// Removes and returns the oldest held-back preview-image fetch on [`Backend::Null`].
    pub fn take_image(&mut self) -> Option<PendingImage> {
        let Self::Null(null) = self else { return None };
        if null.images.is_empty() { None } else { Some(null.images.remove(0)) }
    }

    /// How many held-back preview-image fetches are waiting on [`Backend::Null`].
    #[must_use]
    pub fn image_count(&self) -> usize {
        match self {
            Self::Null(null) => null.images.len(),
            Self::Live(_) => 0,
        }
    }

    /// Downloads the processed image bytes for custom emoji `id` off the UI thread, enforcing
    /// [`MAX_IMAGE_BYTES`] and ignoring late answers after switching sessions or workspaces.
    pub fn fetch_emoji_image(&mut self, id: EmojiId, done: impl FnOnce(&mut App, Result<Vec<u8>, ApiError>) + Send + 'static) {
        match self {
            Self::Null(null) => {
                let session = null.session;
                let workspace = null.workspace;
                null.emoji_fetches.push(PendingEmojiFetch { id, workspace, session, deliver: Box::new(done) });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                live.runtime.spawn(async move {
                    let answer = api.download_emoji(id, MAX_IMAGE_BYTES).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app, answer);
                                app.changed();
                            }
                        });
                    }
                });
            }
        }
    }

    /// Removes and returns the oldest held-back custom emoji image fetch on [`Backend::Null`].
    pub fn take_emoji_fetch(&mut self) -> Option<PendingEmojiFetch> {
        let Self::Null(null) = self else { return None };
        if null.emoji_fetches.is_empty() { None } else { Some(null.emoji_fetches.remove(0)) }
    }

    /// Removes and returns the held-back custom emoji fetch matching `id` on [`Backend::Null`].
    pub fn take_emoji_fetch_by_id(&mut self, id: EmojiId) -> Option<PendingEmojiFetch> {
        let Self::Null(null) = self else { return None };
        let pos = null.emoji_fetches.iter().position(|fetch| fetch.id == id)?;
        Some(null.emoji_fetches.remove(pos))
    }

    /// How many held-back custom emoji fetches are waiting on [`Backend::Null`].
    #[must_use]
    pub fn emoji_fetch_count(&self) -> usize {
        match self {
            Self::Null(null) => null.emoji_fetches.len(),
            Self::Live(_) => 0,
        }
    }

    /// Fetches a workspace file image (either its `/thumbnail` or the full `/files/{id}` bytes),
    /// decodes it off the UI thread with `decode`, and delivers the result to `done` on the UI
    /// thread when the session is still current.
    pub fn fetch_file_image(
        &mut self,
        file: FileId,
        thumbnail: bool,
        max_bytes: usize,
        decode: fn(&[u8]) -> Result<Pixels, ApiError>,
        done: impl FnOnce(&mut App, Result<Pixels, ApiError>) + Send + 'static,
    ) {
        match self {
            Self::Null(null) => {
                null.file_images.push(PendingFileImage {
                    file,
                    thumbnail,
                    workspace: null.workspace,
                    session: null.session,
                    deliver: Box::new(done),
                });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                let runtime = live.runtime.clone();
                live.runtime.spawn(async move {
                    let answer = match api.get_file_bytes(file, thumbnail, None, max_bytes).await {
                        Ok(bytes) => match runtime.spawn_blocking(move || decode(&bytes)).await {
                            Ok(decoded) => decoded,
                            Err(_) => Err(ApiError::new(rivet_core::ErrorCode::Unreachable, "Couldn't decode the image.")),
                        },
                        Err(error) => Err(error),
                    };
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app, answer);
                                app.changed();
                            }
                        });
                    }
                });
            }
        }
    }

    /// Removes and returns the oldest held-back workspace file image fetch on [`Backend::Null`].
    pub fn take_file_image(&mut self) -> Option<PendingFileImage> {
        let Self::Null(null) = self else { return None };
        if null.file_images.is_empty() { None } else { Some(null.file_images.remove(0)) }
    }

    /// Removes and returns the held-back workspace file image fetch matching `(file, thumbnail)`.
    pub fn take_file_image_for(&mut self, file: FileId, thumbnail: bool) -> Option<PendingFileImage> {
        let Self::Null(null) = self else { return None };
        let pos = null.file_images.iter().position(|req| req.file == file && req.thumbnail == thumbnail)?;
        Some(null.file_images.remove(pos))
    }

    /// How many held-back workspace file image fetches are waiting on [`Backend::Null`].
    #[must_use]
    pub fn file_image_count(&self) -> usize {
        match self {
            Self::Null(null) => null.file_images.len(),
            Self::Live(_) => 0,
        }
    }

    /// Fetches up to `max_bytes` of a workspace text or code file off the UI thread (sending an
    /// HTTP `Range` request and enforcing `max_bytes` client-side), delivering the bytes to `done`.
    pub fn fetch_file_text(
        &mut self,
        file: FileId,
        max_bytes: usize,
        done: impl FnOnce(&mut App, Result<Vec<u8>, ApiError>) + Send + 'static,
    ) {
        match self {
            Self::Null(null) => {
                null.file_texts.push(PendingFileText {
                    file,
                    max_bytes,
                    workspace: null.workspace,
                    session: null.session,
                    deliver: Box::new(done),
                });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                let range_end = max_bytes.saturating_sub(1);
                live.runtime.spawn(async move {
                    let answer = api.get_file_bytes(file, false, Some(range_end), max_bytes).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app, answer);
                                app.changed();
                            }
                        });
                    }
                });
            }
        }
    }

    /// Removes and returns the oldest held-back file-text fetch on [`Backend::Null`].
    pub fn take_file_text(&mut self) -> Option<PendingFileText> {
        let Self::Null(null) = self else { return None };
        if null.file_texts.is_empty() { None } else { Some(null.file_texts.remove(0)) }
    }

    /// Removes and returns the oldest held-back file-text fetch matching `file` on
    /// [`Backend::Null`].
    pub fn take_file_text_for(&mut self, file: FileId) -> Option<PendingFileText> {
        let Self::Null(null) = self else { return None };
        let pos = null.file_texts.iter().position(|pending| pending.file == file)?;
        Some(null.file_texts.remove(pos))
    }

    /// How many held-back file-text fetches are waiting on [`Backend::Null`].
    #[must_use]
    pub fn file_text_count(&self) -> usize {
        match self {
            Self::Null(null) => null.file_texts.len(),
            Self::Live(_) => 0,
        }
    }

    /// Starts a streaming file download identified by `id`, writing safely to a temporary file
    /// inside `dest_dir` and reporting progress and completion on the UI thread.
    #[expect(clippy::too_many_arguments, reason = "mirrors `Backend::upload` with file ID, destination, name, size, and callbacks")]
    pub fn download_file(
        &mut self,
        id: u64,
        file: FileId,
        dest_dir: impl Into<download::Destination>,
        name: String,
        expected_size: Option<u64>,
        on_progress: impl Fn(&mut App, DownloadProgress) + Send + Sync + 'static,
        on_done: impl FnOnce(&mut App, Result<PathBuf, ApiError>, Option<&mut Tx>) + Send + 'static,
    ) {
        let dest_dir = dest_dir.into();
        self.cancel_download(id);
        let cancelled = Arc::new(AtomicBool::new(false));
        match self {
            Self::Null(null) => {
                null.download_cancels.insert(id, Arc::clone(&cancelled));
                null.downloads.push(PendingDownload {
                    id,
                    file,
                    dest_dir: dest_dir.path().to_owned(),
                    name,
                    expected_size,
                    workspace: null.workspace,
                    session: null.session,
                    cancelled,
                    on_progress: Box::new(on_progress),
                    on_done: Box::new(on_done),
                });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let session = live.session;
                let window = Arc::clone(&live.window);
                let guard = live.runtime.enter();
                let (handle, mut events) = download::download(api, file, dest_dir, name, expected_size);
                drop(guard);
                live.downloads.insert(id, (handle, Arc::clone(&cancelled)));
                let on_progress: Arc<dyn Fn(&mut App, DownloadProgress) + Send + Sync> = Arc::new(on_progress);
                let mut on_done = Some(on_done);
                live.runtime.spawn(async move {
                    while let Some(event) = events.recv().await {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        match event {
                            DownloadEvent::Progress(progress) => {
                                let Some(window) = window.get() else { return };
                                let on_progress = Arc::clone(&on_progress);
                                let cancelled = Arc::clone(&cancelled);
                                window.update(move |app, _| {
                                    if !cancelled.load(Ordering::Acquire) && app.backend.is_session(session) {
                                        on_progress(app, progress);
                                    }
                                });
                            }
                            DownloadEvent::Finished(answer) => {
                                let Some(window) = window.get() else { return };
                                let done = on_done.take();
                                let cancelled = Arc::clone(&cancelled);
                                window.update(move |app, tx| {
                                    if let Self::Live(live) = &mut app.backend
                                        && live.downloads.get(&id).is_some_and(|(_, flag)| Arc::ptr_eq(flag, &cancelled))
                                    {
                                        live.downloads.remove(&id);
                                    }
                                    if !cancelled.load(Ordering::Acquire)
                                        && app.backend.is_session(session)
                                        && let Some(done) = done
                                    {
                                        done(app, answer, Some(tx));
                                        app.changed();
                                    }
                                });
                                break;
                            }
                        }
                    }
                });
            }
        }
    }

    /// Cancels the running download for `id`, dropping its handle and cleaning up its `.part` file.
    pub fn cancel_download(&mut self, id: u64) {
        match self {
            Self::Null(null) => {
                if let Some(flag) = null.download_cancels.remove(&id) {
                    flag.store(true, Ordering::Release);
                }
            }
            Self::Live(live) => {
                if let Some((handle, flag)) = live.downloads.remove(&id) {
                    flag.store(true, Ordering::Release);
                    handle.cancel();
                }
            }
        }
    }

    /// Cancels every running download on this backend.
    pub fn cancel_all_downloads(&mut self) {
        match self {
            Self::Null(null) => {
                for (_, flag) in null.download_cancels.drain() {
                    flag.store(true, Ordering::Release);
                }
            }
            Self::Live(live) => {
                for (_, (handle, flag)) in live.downloads.drain() {
                    flag.store(true, Ordering::Release);
                    handle.cancel();
                }
            }
        }
    }

    /// Removes and returns the oldest held-back download on [`Backend::Null`].
    pub fn take_download(&mut self) -> Option<PendingDownload> {
        let Self::Null(null) = self else { return None };
        if null.downloads.is_empty() { None } else { Some(null.downloads.remove(0)) }
    }

    /// Removes and returns the held-back download matching `file` on [`Backend::Null`].
    pub fn take_download_for(&mut self, file: FileId) -> Option<PendingDownload> {
        let Self::Null(null) = self else { return None };
        let pos = null.downloads.iter().position(|dl| dl.file == file)?;
        Some(null.downloads.remove(pos))
    }

    /// How many held-back downloads are currently waiting on [`Backend::Null`].
    #[must_use]
    pub fn download_count(&self) -> usize {
        match self {
            Self::Null(null) => null.downloads.len(),
            Self::Live(_) => 0,
        }
    }

    /// Tells the gateway something, if it's connected.
    pub fn tell(&self, frame: ClientFrame) {
        if let Self::Live(Live { gateway: Some(gateway), .. }) = self {
            gateway.send(frame);
        }
    }

    /// Does slow work, such as reading a file or the keychain, off the UI thread.
    ///
    /// Uses `spawn_blocking` so blocking OS calls do not stall tokio's async worker threads. On
    /// [`Backend::Null`], queues the job so tests can run it explicitly.
    pub fn background<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        match self {
            Self::Null(null) => {
                null.background.push(Box::new(move |app| {
                    let result = work();
                    done(app, result);
                    app.changed();
                }));
            }
            Self::Live(live) => {
                let window = Arc::clone(&live.window);
                live.runtime.spawn_blocking(move || {
                    let result = work();
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            done(app, result);
                            app.changed();
                        });
                    }
                });
            }
        }
    }

    /// Whether this backend can start a ZIP archive transfer right now.
    #[must_use]
    pub(crate) fn can_transfer(&self) -> bool {
        matches!(self, Self::Null(_)) || self.api().is_some()
    }

    /// Runs a ZIP archive transfer on [`Backend::Live`] or holds it in [`Backend::Null`] for tests.
    pub(crate) fn spawn_archive<T, F>(
        &mut self,
        export: Option<ExportId>,
        work: impl FnOnce(Api) -> F + Send + 'static,
        done: impl FnOnce(&mut App, Result<T, ApiError>) + Send + 'static,
    ) where
        T: DeserializeOwned + Send + 'static,
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        match self {
            Self::Null(null) => {
                null.archives.push(PendingArchive {
                    export,
                    deliver: Box::new(move |app, answer| {
                        let typed = answer.map(|value| serde_json::from_value::<T>(value).expect("test answer matches transfer output"));
                        done(app, typed);
                    }),
                });
            }
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                let window = Arc::clone(&live.window);
                live.runtime.spawn(async move {
                    let result = work(api).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            done(app, result);
                            app.changed();
                        });
                    }
                });
            }
        }
    }

    /// Runs `work`, which waits for something other than the server, such as another program. `done`
    /// runs on the UI thread with its result, also after the account or workspace changed.
    ///
    /// [`Backend::Null`] drops `work` without running it, so snapshots and tests never start a
    /// program or use the network. Tests give `App` the result themselves.
    pub fn spawn<T: Send + 'static>(
        &mut self,
        work: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let Self::Live(live) = self else { return };
        let window = Arc::clone(&live.window);
        live.runtime.spawn(async move {
            let result = work.await;
            if let Some(window) = window.get() {
                window.update(move |app, _| {
                    done(app, result);
                    app.changed();
                });
            }
        });
    }

    /// Runs `done` on the UI thread after `delay`, provided the current session has not changed.
    ///
    /// Used for short typing debounces so the live app responds in a fraction of a second while
    /// [`Backend::Null`] holds the callback for deterministic test execution via
    /// [`Backend::take_delayed`].
    pub fn delay(&mut self, delay: std::time::Duration, done: impl FnOnce(&mut App) + Send + 'static) {
        let _ = self.timer(delay, true, done);
    }

    /// A read deadline must leave the read position and the window alone.
    pub(crate) fn timer(
        &mut self,
        delay: std::time::Duration,
        refresh: bool,
        done: impl FnOnce(&mut App) + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        match self {
            Self::Null(null) => {
                null.delayed.push(DelayedTask { refresh, session: null.session, run: Box::new(done) });
                None
            }
            Self::Live(live) => {
                let session = live.session;
                let window = Arc::clone(&live.window);
                let task = live.runtime.spawn(async move {
                    tokio::time::sleep(delay).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app);
                                if refresh {
                                    app.changed();
                                }
                            }
                        });
                    }
                });
                Some(task.abort_handle())
            }
        }
    }

    /// Method names recorded on [`Backend::Null`], oldest first. Empty for [`Backend::Live`].
    #[must_use]
    pub fn called(&self) -> &[&'static str] {
        match self {
            Self::Null(null) => &null.called,
            Self::Live(_) => &[],
        }
    }

    /// Removes and returns the oldest held-back call matching `method` on [`Backend::Null`].
    pub fn take_call(&mut self, method: &str) -> Option<PendingCall> {
        let Self::Null(null) = self else { return None };
        let pos = null.pending.iter().position(|call| call.method == method)?;
        Some(null.pending.remove(pos))
    }

    /// How many held-back calls matching `method` are waiting on [`Backend::Null`].
    #[must_use]
    pub fn pending_count(&self, method: &str) -> usize {
        match self {
            Self::Null(null) => null.pending.iter().filter(|call| call.method == method).count(),
            Self::Live(_) => 0,
        }
    }

    /// Drops all recorded pending calls, uploads, preview-image fetches, delayed timers, and method names on
    /// [`Backend::Null`].
    pub fn clear_pending(&mut self) {
        if let Self::Null(null) = self {
            null.called.clear();
            null.pending.clear();
            null.uploads.clear();
            null.upload_cancels.clear();
            null.downloads.clear();
            null.download_cancels.clear();
            null.archives.clear();
            null.delayed.clear();
            null.images.clear();
            null.file_images.clear();
            null.file_texts.clear();
            null.emoji_fetches.clear();
        }
    }

    /// Removes and returns the oldest held-back archive transfer on [`Backend::Null`].
    pub fn take_archive(&mut self) -> Option<PendingArchive> {
        let Self::Null(null) = self else { return None };
        if null.archives.is_empty() { None } else { Some(null.archives.remove(0)) }
    }

    /// Removes and returns the oldest queued delayed callback on [`Backend::Null`].
    pub fn take_delayed(&mut self) -> Option<DelayedTask> {
        let Self::Null(null) = self else { return None };
        if null.delayed.is_empty() { None } else { Some(null.delayed.remove(0)) }
    }

    /// Active gateway subscription recorded on [`Backend::Null`] as `(workspace, from_seq)`.
    #[must_use]
    pub fn following(&self) -> Option<(Option<WorkspaceId>, EventSeq)> {
        match self {
            Self::Null(null) => null.following,
            Self::Live(_) => None,
        }
    }

    /// Removes and returns the oldest queued background job on [`Backend::Null`].
    pub fn take_background(&mut self) -> Option<BackgroundJob> {
        let Self::Null(null) = self else { return None };
        if null.background.is_empty() { None } else { Some(null.background.remove(0)) }
    }

    /// How many background jobs are currently queued on [`Backend::Null`].
    #[must_use]
    pub fn background_count(&self) -> usize {
        match self {
            Self::Null(null) => null.background.len(),
            Self::Live(_) => 0,
        }
    }

    /// Returns `true` when this backend is live and still on gateway `generation`.
    fn is_gateway_current(&self, generation: u64) -> bool {
        matches!(self, Self::Live(live) if live.gateway_generation == generation)
    }

    /// Returns `true` when this backend is still on HTTP call `session`.
    fn is_session(&self, session: u64) -> bool {
        match self {
            Self::Null(null) => null.session == session,
            Self::Live(live) => live.session == session,
        }
    }
}
