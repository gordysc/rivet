//! How the app talks to a server without waiting for it.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use rivet_client::api::Api;
use rivet_client::gateway::{self, GatewayHandle, Update};
use rivet_client::upload::{self, UploadEvent, UploadHandle, UploadProgress, UploadSource};
use rivet_core::emoji::MAX_IMAGE_BYTES;
use rivet_core::event::ClientFrame;
use rivet_core::file::File;
use rivet_core::{ApiError, EmojiId, EventSeq, Method, WorkspaceId};
use rune::{AppHandle, Pixels};
use serde::Serialize;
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
        app.changed();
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
            app.changed();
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

/// Offline backend used by snapshots, demos, and tests.
///
/// Records method names, pending API calls, gateway follow state, streaming uploads, preview image
/// fetches, emoji image downloads, delayed timers, and background jobs so tests can inspect
/// requests and deliver answers in any order.
#[derive(Default)]
pub struct Null {
    /// What was called, oldest first.
    pub called: Vec<&'static str>,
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
    /// In-flight preview-image fetches waiting for a test to inspect or deliver them.
    images: Vec<PendingImage>,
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
    /// Running file uploads keyed by local attachment ID; dropping a handle stops its transfer.
    uploads: HashMap<u64, (UploadHandle, Arc<AtomicBool>)>,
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
        Self::Live(Live { runtime, window, api: None, gateway: None, gateway_generation: 0, session: 0, uploads: HashMap::new() })
    }

    /// Makes later calls with `api`: a server, an account and a workspace. `None` after signing out.
    ///
    /// Advances the session generation and cancels any running uploads so answers from the
    /// previous account or workspace are ignored.
    pub fn set_api(&mut self, api: Option<Api>) {
        self.cancel_all_uploads();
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
    /// Advances the session generation and cancels any running uploads so answers from the old
    /// workspace are ignored.
    pub fn set_workspace(&mut self, workspace: Option<WorkspaceId>) {
        self.cancel_all_uploads();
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
        self.call_with(None, request, done);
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
        self.call_with(Some(workspace), request, done);
    }

    /// Shared implementation for [`Self::call`] and [`Self::call_in`].
    fn call_with<M: Method>(
        &mut self,
        workspace_override: Option<WorkspaceId>,
        request: M,
        done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
    ) {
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
                    deliver: Box::new(move |app, answer| {
                        let typed =
                            answer.map(|value| serde_json::from_value::<M::Output>(value).expect("test answer matches method Output"));
                        done(app, typed);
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
                live.runtime.spawn(async move {
                    let answer = api.call(request).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, tx| {
                            if app.backend.is_session(session) {
                                done(app, answer);
                                app.changed();
                                app.sync_title(tx);
                            }
                        });
                    }
                });
            }
        }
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
                    let answer = match api.get_preview_image(&path, max_bytes).await {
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
        match self {
            Self::Null(null) => {
                null.delayed.push(DelayedTask { session: null.session, run: Box::new(done) });
            }
            Self::Live(live) => {
                let session = live.session;
                let window = Arc::clone(&live.window);
                live.runtime.spawn(async move {
                    tokio::time::sleep(delay).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            if app.backend.is_session(session) {
                                done(app);
                                app.changed();
                            }
                        });
                    }
                });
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
            null.delayed.clear();
            null.images.clear();
            null.emoji_fetches.clear();
        }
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
