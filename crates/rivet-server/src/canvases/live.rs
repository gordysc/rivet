//! Real-time WebSocket hub for collaborative canvases (`GET /canvases/{id}/live`).
//!
//! Each open canvas has one in-memory `CanvasFeed` on any server with connected viewers. A
//! background task follows that canvas's `canvas_ops` table in Postgres and fans out serialized
//! frames to local sockets. Ephemeral cursors and viewer presence travel only through
//! [`crate::bus::Bus`] and process memory, never touching the database, and every socket
//! immediately re-verifies access when shares, channel membership, or member status change.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::Context as _;
use axum::extract::ws::{CloseFrame, Message as Frame, Utf8Bytes, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use jiff::Timestamp;
use rivet_core::canvas::{CanvasAccess, CanvasClientFrame, CanvasServerFrame, MAX_LIVE_FRAME};
use rivet_core::canvas_crdt::CanvasLogEntry;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, CanvasId, CanvasSeq, ErrorCode, MemberId, WorkspaceId};
use sqlx::PgPool;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::AbortHandle;
use tokio::time::{self, Instant, MissedTickBehavior};
use uuid::Uuid;

use crate::auth::{Actor, ActorAuth};
use crate::bus::{Bus, CanvasViewerNotice, Notice};
use crate::canvases::{MAX_OP_REPLAY, apply_batch, check_live_access, load_access, not_found, read_ops};
use crate::{App, Error, Result, rpc};

/// Broadcast capacity per active canvas feed before slow sockets catch up from Postgres.
const FEED_BACKLOG: usize = 256;
/// Operations read from `canvas_ops` per batch when following a canvas log.
const OP_BATCH: i64 = 200;
/// Fallback poll interval for `canvas_ops` in case a Redis notice is lost.
const LOOK_ANYWAY: Duration = Duration::from_secs(5);
/// Timeout for the `Hello` handshake and slow outbound WebSocket writes.
const LIVE_PATIENCE: Duration = Duration::from_secs(10);
/// Periodic session and access verification interval for open canvas sockets.
const LIVE_CHECK_UP: Duration = Duration::from_secs(30);
/// Minimum interval between cursor frames forwarded from one socket (~12.5 updates/sec).
pub(crate) const CURSOR_GAP: Duration = Duration::from_millis(80);
/// Maximum concurrent viewer entries tracked in memory per canvas.
const MAX_VIEWERS_PER_CANVAS: usize = 200;
/// Lifetime of an ephemeral viewer entry without a heartbeat before automatic expiry.
const VIEWER_TTL: Duration = Duration::from_secs(45);
/// Interval at which an open canvas socket refreshes its ephemeral viewer presence.
const VIEWER_HEARTBEAT: Duration = Duration::from_secs(20);

/// Tracks active per-canvas feeds and workspace access-change watchers on one server process.
#[derive(Debug)]
pub struct CanvasHub {
    /// Database pool shared by canvas op-log readers.
    db: PgPool,
    /// Weak handles to active canvas feeds so idle canvases stop automatically.
    feeds: Mutex<HashMap<CanvasId, Weak<CanvasFeed>>>,
    /// Generation counters keyed by workspace, bumped when channel or member access changes.
    workspace_access: Mutex<HashMap<WorkspaceId, watch::Sender<u64>>>,
    /// Bus listener task aborted when [`CanvasHub`] drops.
    listener: Mutex<Option<AbortHandle>>,
}

impl Drop for CanvasHub {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.listener.lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
    }
}

/// Active viewer entry kept purely in memory with an expiry timestamp.
#[derive(Clone, Copy, Debug)]
struct ViewerEntry {
    /// Member behind this open socket.
    member: MemberId,
    /// `true` when this socket lives on the current server (used to answer cross-server `Join`).
    local: bool,
    /// Monotonic time this viewer was last heard from.
    seen_at: Instant,
}

/// One open canvas's live broadcast feed. Stops when the last socket drops its `Arc`.
#[derive(Debug)]
struct CanvasFeed {
    /// Broadcast channel carrying pre-serialized [`LiveItem`]s to local viewers.
    items: broadcast::Sender<LiveItem>,
    /// Woken when `canvas_ops` grew.
    grew: Arc<Notify>,
    /// Generation counter bumped when this canvas's shares change or it is deleted.
    access_changed: watch::Sender<u64>,
    /// Ephemeral viewers keyed by connection UUID, bounded to [`MAX_VIEWERS_PER_CANVAS`].
    viewers: Mutex<HashMap<Uuid, ViewerEntry>>,
}

impl Drop for CanvasFeed {
    fn drop(&mut self) {
        self.grew.notify_one();
    }
}

/// One item broadcast over a [`CanvasFeed`].
#[derive(Clone, Debug)]
struct LiveItem {
    /// Sequence number when this item carries committed ops, or `None` for ephemeral frames.
    seq: Option<CanvasSeq>,
    /// Connection UUID to skip (so a sender does not receive its own cursor or presence echo).
    skip_connection: Option<Uuid>,
    /// Serialized frame, or a request to catch up across a gap or cleanup.
    frame: Option<Utf8Bytes>,
}

/// Watches workspace-level access changes (channel or member role changes) and cleans up on drop.
struct WorkspaceAccessWatch {
    /// Owning hub.
    hub: Arc<CanvasHub>,
    /// Workspace being watched.
    workspace: WorkspaceId,
    /// Generation receiver.
    changed: watch::Receiver<u64>,
}

impl WorkspaceAccessWatch {
    /// Resolves whenever channel or member access changes in this workspace.
    async fn wait_changed(&mut self) {
        if self.changed.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for WorkspaceAccessWatch {
    fn drop(&mut self) {
        let mut map = self.hub.workspace_access.lock().expect("the canvas workspace_access lock is never poisoned");
        if map.get(&self.workspace).is_some_and(|tx| tx.receiver_count() <= 1) {
            map.remove(&self.workspace);
        }
    }
}

impl CanvasHub {
    /// Creates an empty hub with no active canvas feeds.
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self { db, feeds: Mutex::default(), workspace_access: Mutex::default(), listener: Mutex::default() }
    }

    /// Starts forwarding canvas bus notices into this hub until it is dropped.
    pub(crate) fn attach(self: &Arc<Self>, bus: Bus) {
        let handle = tokio::spawn(listen_weak(bus, Arc::downgrade(self))).abort_handle();
        let mut listener = self.listener.lock().expect("the canvas listener lock is never poisoned");
        if let Some(previous) = listener.replace(handle) {
            previous.abort();
        }
    }

    /// Returns the live [`CanvasFeed`] for `canvas`, starting its log follower if needed.
    async fn feed(&self, workspace: WorkspaceId, canvas: CanvasId) -> Result<Arc<CanvasFeed>> {
        // Read current sequence before creating the feed so the follower starts where Postgres is.
        let seq: CanvasSeq = sqlx::query_scalar("select seq from canvases where id = $1 and workspace_id = $2 and deleted_at is null")
            .bind(canvas)
            .bind(workspace)
            .fetch_optional(&self.db)
            .await?
            .ok_or_else(not_found)?;

        let mut feeds = self.feeds.lock().expect("the canvas feeds lock is never poisoned");
        if let Some(existing) = feeds.get(&canvas).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        feeds.retain(|_, weak| weak.strong_count() > 0);
        let feed = Arc::new(CanvasFeed {
            items: broadcast::Sender::new(FEED_BACKLOG),
            grew: Arc::default(),
            access_changed: watch::channel(0).0,
            viewers: Mutex::default(),
        });
        feeds.insert(canvas, Arc::downgrade(&feed));
        tokio::spawn(follow(self.db.clone(), canvas, seq, Arc::downgrade(&feed), Arc::clone(&feed.grew)));
        Ok(feed)
    }

    /// Looks up an already-running feed for `canvas`.
    fn existing(&self, canvas: CanvasId) -> Option<Arc<CanvasFeed>> {
        self.feeds.lock().expect("the canvas feeds lock is never poisoned").get(&canvas)?.upgrade()
    }

    /// Subscribes a live socket to workspace-level channel and role access changes.
    fn watch_workspace(self: &Arc<Self>, workspace: WorkspaceId) -> WorkspaceAccessWatch {
        let mut map = self.workspace_access.lock().expect("the canvas workspace_access lock is never poisoned");
        let mut changed = map.entry(workspace).or_insert_with(|| watch::channel(0).0).subscribe();
        changed.borrow_and_update();
        WorkspaceAccessWatch { hub: Arc::clone(self), workspace, changed }
    }

    /// Notifies all open canvas sockets in `workspace` to re-check access immediately.
    fn notify_workspace(&self, workspace: WorkspaceId) {
        let map = self.workspace_access.lock().expect("the canvas workspace_access lock is never poisoned");
        if let Some(tx) = map.get(&workspace) {
            tx.send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }
}

impl CanvasFeed {
    /// Subscribes to per-canvas access changes (share edits or deletion).
    fn watch_access(&self) -> watch::Receiver<u64> {
        let mut rx = self.access_changed.subscribe();
        rx.borrow_and_update();
        rx
    }

    /// Bumps the per-canvas access change counter.
    fn notify_access_changed(&self) {
        self.access_changed.send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    /// Records a viewer connection and returns `true` if `member` just transitioned from absent to present.
    fn record_viewer(&self, connection: Uuid, member: MemberId, local: bool) -> bool {
        let now = Instant::now();
        let mut map = self.viewers.lock().expect("the canvas viewers lock is never poisoned");
        map.retain(|_, entry| now.duration_since(entry.seen_at) < VIEWER_TTL);
        let was_present = map.values().any(|entry| entry.member == member);
        let keep_local = local || map.get(&connection).is_some_and(|e| e.local);
        if map.contains_key(&connection) || map.len() < MAX_VIEWERS_PER_CANVAS {
            map.insert(connection, ViewerEntry { member, local: keep_local, seen_at: now });
        }
        !was_present && map.values().any(|entry| entry.member == member)
    }

    /// Removes a viewer connection and returns `Some(member)` if `member` has no remaining sockets.
    fn remove_viewer(&self, connection: Uuid) -> Option<MemberId> {
        let mut map = self.viewers.lock().expect("the canvas viewers lock is never poisoned");
        let removed = map.remove(&connection)?;
        let still_here = map.values().any(|entry| entry.member == removed.member);
        (!still_here).then_some(removed.member)
    }

    /// Returns deduplicated currently-present member IDs (after pruning expired entries).
    fn active_members(&self) -> Vec<MemberId> {
        let now = Instant::now();
        let mut map = self.viewers.lock().expect("the canvas viewers lock is never poisoned");
        map.retain(|_, entry| now.duration_since(entry.seen_at) < VIEWER_TTL);
        let mut seen = HashSet::new();
        let mut members = Vec::new();
        for entry in map.values() {
            if seen.insert(entry.member) {
                members.push(entry.member);
            }
        }
        members.sort_unstable();
        members
    }

    /// Lists `(connection_id, member_id)` for local sockets currently open on this server.
    fn local_viewers(&self) -> Vec<(Uuid, MemberId)> {
        let now = Instant::now();
        let map = self.viewers.lock().expect("the canvas viewers lock is never poisoned");
        map.iter()
            .filter(|(_, entry)| entry.local && now.duration_since(entry.seen_at) < VIEWER_TTL)
            .map(|(&conn, entry)| (conn, entry.member))
            .collect()
    }

    /// Drops expired viewer entries and returns members who became completely absent.
    fn sweep_expired(&self) -> Vec<MemberId> {
        let now = Instant::now();
        let mut map = self.viewers.lock().expect("the canvas viewers lock is never poisoned");
        let before: HashSet<MemberId> = map.values().map(|e| e.member).collect();
        map.retain(|_, entry| now.duration_since(entry.seen_at) < VIEWER_TTL);
        let after: HashSet<MemberId> = map.values().map(|e| e.member).collect();
        before.into_iter().filter(|m| !after.contains(m)).collect()
    }

    /// Broadcasts one [`CanvasServerFrame`] to all local subscribers on this canvas.
    fn broadcast(&self, frame: &CanvasServerFrame, seq: Option<CanvasSeq>, skip_connection: Option<Uuid>) {
        match to_frame(frame) {
            Ok(text) => {
                let _ = self.items.send(LiveItem { seq, skip_connection, frame: Some(text) });
            }
            Err(error) => tracing::error!(%error, "couldn't serialize a canvas frame"),
        }
    }
}

/// Forwards canvas notices from [`Bus`] into `hub` until either closes.
async fn listen_weak(bus: Bus, hub: Weak<CanvasHub>) {
    let mut notices = bus.listen();
    loop {
        match notices.recv().await {
            Ok(Notice::CanvasGrew { canvas, .. }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(canvas) {
                    feed.grew.notify_one();
                }
            }
            Ok(Notice::CanvasCursor { canvas, member, skip_connection, cursor, .. }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(canvas) {
                    feed.broadcast(&CanvasServerFrame::Cursor { member, cursor }, None, Some(skip_connection));
                }
            }
            Ok(Notice::CanvasViewer { workspace, canvas, member, connection, kind }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(canvas) {
                    match kind {
                        CanvasViewerNotice::Join => {
                            let became_present = feed.record_viewer(connection, member, false);
                            if became_present {
                                feed.broadcast(&CanvasServerFrame::Viewer { member, present: true }, None, Some(connection));
                            }
                            // Reply with this server's local viewers so the joining socket on
                            // another server learns who is already here.
                            let locals = feed.local_viewers();
                            for (local_conn, local_member) in locals {
                                if local_conn != connection {
                                    bus.publish(Notice::CanvasViewer {
                                        workspace,
                                        canvas,
                                        member: local_member,
                                        connection: local_conn,
                                        kind: CanvasViewerNotice::Present,
                                    })
                                    .await;
                                }
                            }
                        }
                        CanvasViewerNotice::Present => {
                            if feed.record_viewer(connection, member, false) {
                                feed.broadcast(&CanvasServerFrame::Viewer { member, present: true }, None, Some(connection));
                            }
                        }
                        CanvasViewerNotice::Leave => {
                            if let Some(departed) = feed.remove_viewer(connection) {
                                feed.broadcast(&CanvasServerFrame::Viewer { member: departed, present: false }, None, Some(connection));
                            }
                        }
                    }
                }
            }
            Ok(Notice::CanvasAccessChanged { canvas, .. }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(canvas) {
                    feed.notify_access_changed();
                }
            }
            Ok(Notice::CanvasChannelChanged { workspace, .. } | Notice::CanvasMemberAccessChanged { workspace, .. }) => {
                let Some(hub) = hub.upgrade() else { return };
                hub.notify_workspace(workspace);
            }
            Ok(Notice::CanvasCommentsChanged { canvas, .. }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(canvas) {
                    feed.broadcast(&CanvasServerFrame::CommentsChanged, None, None);
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(missed)) => tracing::warn!(missed, "canvas hub lagged behind bus"),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Follows one canvas's `canvas_ops` log and periodically sweeps expired ephemeral viewers.
async fn follow(db: PgPool, canvas: CanvasId, mut seq: CanvasSeq, feed: Weak<CanvasFeed>, grew: Arc<Notify>) {
    loop {
        let _ = time::timeout(LOOK_ANYWAY, grew.notified()).await;
        let Some(feed) = feed.upgrade() else { return };
        for departed in feed.sweep_expired() {
            feed.broadcast(&CanvasServerFrame::Viewer { member: departed, present: false }, None, None);
        }
        loop {
            let rows = match read_ops(&db, canvas, seq, OP_BATCH).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(%error, %canvas, "couldn't read canvas ops");
                    break;
                }
            };
            let done = rows.len() < OP_BATCH as usize;
            for row in rows {
                let reload = row.seq.0 != seq.0 + 1 || row.ops_json.0.is_empty();
                seq = row.seq;
                if reload {
                    // Each socket checks its own permissions and replay position in a fresh snapshot.
                    let _ = feed.items.send(LiveItem { seq: Some(seq), skip_connection: None, frame: None });
                    continue;
                }
                let entry: CanvasLogEntry = row.into();
                feed.broadcast(&CanvasServerFrame::Ops { entry }, Some(seq), None);
            }
            if done {
                break;
            }
        }
    }
}

/// `GET /canvases/{id}/live`: upgrades to a live collaborative WebSocket for one canvas.
///
/// Bots are refused. Callers without read access receive `404 Not Found` before upgrading.
pub(super) async fn connect(
    State(app): State<App>,
    actor: Actor,
    Path(canvas): Path<CanvasId>,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    if app.drain.is_stopping() {
        return Ok((StatusCode::SERVICE_UNAVAILABLE, "draining").into_response());
    }
    if actor.is_bot() {
        return Err(ApiError::forbidden("Bot tokens can't open canvases.").into());
    }
    // Verify current session, membership, and canvas read access before upgrading.
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let initial_access = check_live_access(&mut tx, &actor, canvas).await?;
    let guest_expires_at = load_guest_expiry(&mut tx, actor.workspace, actor.member, actor.role).await?;
    tx.commit().await?;

    Ok(upgrade.max_message_size(MAX_LIVE_FRAME).on_upgrade(move |socket| async move {
        let _drain_guard = app.drain.track_gateway();
        let mut conn = LiveConnection {
            id: Uuid::now_v7(),
            socket,
            actor,
            canvas,
            access: initial_access,
            guest_expires_at,
            seq: CanvasSeq::ZERO,
            last_cursor: None,
        };
        let result = conn.run(&app).await;
        match result {
            Ok(()) | Err(LiveEnded::Gone) => tracing::debug!("a live canvas client disconnected"),
            Err(LiveEnded::Draining) => conn.say_draining().await,
            Err(LiveEnded::Failed(error)) => {
                let api = match error {
                    Error::Api(api) => api,
                    Error::Internal(err) => {
                        tracing::error!(error = format!("{err:#}"), "a live canvas connection failed");
                        ApiError::new(ErrorCode::Internal, "Something went wrong on the server.")
                    }
                };
                conn.say_goodbye(&CanvasServerFrame::Closing { error: api }).await;
            }
        }
    }))
}

/// Loads a guest's optional expiration timestamp.
async fn load_guest_expiry(db: &mut sqlx::PgConnection, workspace: WorkspaceId, member: MemberId, role: Role) -> Result<Option<Timestamp>> {
    if role != Role::Guest {
        return Ok(None);
    }
    let ts: Option<Option<jiff_sqlx::Timestamp>> =
        sqlx::query_scalar("select guest_expires_at from members where workspace_id = $1 and id = $2")
            .bind(workspace)
            .bind(member)
            .fetch_optional(db)
            .await?;
    Ok(ts.flatten().map(|t| t.to_jiff()))
}

/// Why a live canvas WebSocket ended.
enum LiveEnded {
    /// Client disconnected or stopped answering.
    Gone,
    /// Server entered graceful drain (`1001 Going Away`).
    Draining,
    /// Terminal error sent to the client inside [`CanvasServerFrame::Closing`].
    Failed(Error),
}

impl<E: Into<Error>> From<E> for LiveEnded {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

/// One client's open live WebSocket for a single canvas.
struct LiveConnection {
    /// Unique identifier for this socket.
    id: Uuid,
    /// Underlying Axum WebSocket stream.
    socket: WebSocket,
    /// Authenticated workspace member (human session only).
    actor: Actor,
    /// Open canvas ID.
    canvas: CanvasId,
    /// Latest verified access level for `actor` on `canvas`.
    access: CanvasAccess,
    /// Optional expiry deadline when `actor` is a guest.
    guest_expires_at: Option<Timestamp>,
    /// Last canvas op sequence delivered to this socket.
    seq: CanvasSeq,
    /// When the last cursor frame from this socket was forwarded, for rate limiting.
    last_cursor: Option<Instant>,
}

impl LiveConnection {
    /// Reports whether this guest's access deadline has passed at `now`.
    fn is_expired(&self, now: Timestamp) -> bool {
        self.actor.role == Role::Guest && self.guest_expires_at.is_some_and(|until| now >= until)
    }

    /// Runs the connection under session and member termination watches.
    async fn run(&mut self, app: &App) -> Result<(), LiveEnded> {
        let ActorAuth::Session(signed_in) = self.actor.auth else {
            return Err(ApiError::forbidden("Bot tokens can't open canvases.").into());
        };
        let mut session_watch = app.hub.watch_session(signed_in.session);
        let mut member_watch = app.hub.watch_member(self.actor.workspace, self.actor.member);
        tokio::select! {
            biased;
            () = session_watch.wait_ended() => Err(ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again.").into()),
            () = member_watch.wait_ended() => Err(ApiError::forbidden("You're no longer a member of this workspace.").into()),
            result = self.serve(app) => result,
        }
    }

    /// Runs the handshake, catches up missed ops, registers ephemeral viewer presence, and loops
    /// until disconnect or access revocation.
    async fn serve(&mut self, app: &App) -> Result<(), LiveEnded> {
        let hello = tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return Err(LiveEnded::Draining),
            res = time::timeout(LIVE_PATIENCE, self.receive()) => res.map_err(|_| LiveEnded::Gone)??,
        };
        let CanvasClientFrame::Hello { since } = hello else {
            return Err(ApiError::invalid("Say hello first.").into());
        };
        self.seq = since;

        let feed = app.canvases.feed(self.actor.workspace, self.canvas).await?;
        let mut items = feed.items.subscribe();
        let mut canvas_access_rx = feed.watch_access();
        let mut workspace_access_rx = app.canvases.watch_workspace(self.actor.workspace);

        self.catch_up(app, false).await?;

        // Announce ephemeral viewer presence locally and across servers.
        let became_present = feed.record_viewer(self.id, self.actor.member, true);
        if became_present {
            feed.broadcast(&CanvasServerFrame::Viewer { member: self.actor.member, present: true }, None, Some(self.id));
        }
        app.bus
            .publish(Notice::CanvasViewer {
                workspace: self.actor.workspace,
                canvas: self.canvas,
                member: self.actor.member,
                connection: self.id,
                kind: CanvasViewerNotice::Join,
            })
            .await;

        let viewers = feed.active_members();
        let ready = CanvasServerFrame::Ready { seq: self.seq, access: self.access, viewers };
        let loop_result = async {
            self.send(&ready).await?;
            self.event_loop(app, &feed, &mut items, &mut canvas_access_rx, &mut workspace_access_rx).await
        }
        .await;

        // Always remove local viewer presence and notify other servers on exit.
        if let Some(departed) = feed.remove_viewer(self.id) {
            feed.broadcast(&CanvasServerFrame::Viewer { member: departed, present: false }, None, Some(self.id));
        }
        app.bus
            .publish(Notice::CanvasViewer {
                workspace: self.actor.workspace,
                canvas: self.canvas,
                member: self.actor.member,
                connection: self.id,
                kind: CanvasViewerNotice::Leave,
            })
            .await;

        loop_result
    }

    /// Main live select loop: watches access changes, guest expiry, feed items, client frames,
    /// presence heartbeats, and periodic session checks.
    async fn event_loop(
        &mut self,
        app: &App,
        feed: &Arc<CanvasFeed>,
        items: &mut broadcast::Receiver<LiveItem>,
        canvas_access_rx: &mut watch::Receiver<u64>,
        workspace_access_rx: &mut WorkspaceAccessWatch,
    ) -> Result<(), LiveEnded> {
        let mut check_up = time::interval(LIVE_CHECK_UP);
        check_up.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heartbeat = time::interval(VIEWER_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut heard_from = Instant::now();

        loop {
            if self.is_expired(app.now()) {
                return Err(ApiError::forbidden("You're no longer a member of this workspace.").into());
            }
            let expires_at = (self.actor.role == Role::Guest).then_some(self.guest_expires_at).flatten();

            tokio::select! {
                biased;
                () = app.drain.wait_stopping() => return Err(LiveEnded::Draining),
                res = canvas_access_rx.changed() => {
                    if res.is_err() {
                        return Err(LiveEnded::Gone);
                    }
                    self.recheck_access(app).await?;
                }
                () = workspace_access_rx.wait_changed() => {
                    self.recheck_access(app).await?;
                }
                () = async {
                    match expires_at {
                        Some(until) => app.clock.sleep_until(until).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    return Err(ApiError::forbidden("You're no longer a member of this workspace.").into());
                }
                item = items.recv() => match item {
                    Ok(item) => {
                        if let Some(seq) = item.seq {
                            if seq <= self.seq {
                                continue;
                            }
                            if item.frame.is_none() || seq.0 != self.seq.0 + 1 {
                                self.catch_up(app, false).await?;
                                continue;
                            }
                            self.seq = seq;
                        }
                        if item.skip_connection == Some(self.id) {
                            continue;
                        }
                        if let Some(frame) = item.frame {
                            self.send_text(frame).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        self.catch_up(app, false).await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Err(LiveEnded::Gone),
                },
                frame = self.receive() => {
                    heard_from = Instant::now();
                    self.handle(app, frame?).await?;
                }
                _ = heartbeat.tick() => {
                    feed.record_viewer(self.id, self.actor.member, true);
                    app.bus.publish(Notice::CanvasViewer {
                        workspace: self.actor.workspace,
                        canvas: self.canvas,
                        member: self.actor.member,
                        connection: self.id,
                        kind: CanvasViewerNotice::Present,
                    }).await;
                }
                _ = check_up.tick() => {
                    if heard_from.elapsed() > LIVE_CHECK_UP * 3 {
                        return Err(LiveEnded::Gone);
                    }
                    self.recheck_access(app).await?;
                }
            }
        }
    }

    /// Catches this socket up from `self.seq` to the current Postgres state, sending either missed
    /// `Ops` frames or a full `Reload` snapshot.
    async fn catch_up(&mut self, app: &App, force_reload: bool) -> Result<(), LiveEnded> {
        let mut tx = app.snapshot().await?;
        let now = app.now();
        self.actor = self.actor.refresh(&mut tx, now).await?;
        let (row, access_level) = load_access(&mut tx, &self.actor, self.canvas, false).await?;
        self.access = access_level;
        self.guest_expires_at = load_guest_expiry(&mut tx, self.actor.workspace, self.actor.member, self.actor.role).await?;

        let behind = self.seq < row.min_replay_seq;
        let ahead = self.seq > row.seq;
        let too_many = row.seq.0.saturating_sub(self.seq.0) > MAX_OP_REPLAY;

        if force_reload || behind || ahead || too_many {
            tx.commit().await?;
            self.send(&CanvasServerFrame::Reload { seq: row.seq, snapshot: row.state_json.0 }).await?;
            self.seq = row.seq;
            return Ok(());
        }

        let op_rows: Vec<super::CanvasOpRow> = sqlx::query_as(
            "select seq, op_id, author_id, ops_json, created_at
               from canvas_ops
              where canvas_id = $1 and seq > $2 and seq <= $3
              order by seq",
        )
        .bind(self.canvas)
        .bind(self.seq)
        .bind(row.seq)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;

        let expected = usize::try_from(row.seq.0.saturating_sub(self.seq.0)).unwrap_or(usize::MAX);
        if op_rows.len() != expected {
            self.send(&CanvasServerFrame::Reload { seq: row.seq, snapshot: row.state_json.0 }).await?;
            self.seq = row.seq;
            return Ok(());
        }

        for op_row in op_rows {
            let seq = op_row.seq;
            let entry: CanvasLogEntry = op_row.into();
            self.send(&CanvasServerFrame::Ops { entry }).await?;
            self.seq = seq;
        }
        self.seq = row.seq;
        Ok(())
    }

    /// Re-verifies session validity, workspace membership, and canvas access in Postgres.
    ///
    /// Closes the socket if access was lost; sends [`CanvasServerFrame::Access`] if the access
    /// level changed (for example `Edit` downgraded to `View`).
    async fn recheck_access(&mut self, app: &App) -> Result<(), LiveEnded> {
        let ActorAuth::Session(signed_in) = self.actor.auth else {
            return Err(ApiError::forbidden("Bot tokens can't open canvases.").into());
        };
        let mut tx = app.snapshot().await?;
        let now = app.now();
        let session_alive: bool = sqlx::query_scalar("select exists(select from sessions where id = $1 and expires_at > $2)")
            .bind(signed_in.session)
            .bind(jiff_sqlx::Timestamp::from(now))
            .fetch_one(&mut *tx)
            .await?;
        if !session_alive {
            return Err(ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again.").into());
        }
        self.actor = self.actor.refresh(&mut tx, now).await?;
        self.guest_expires_at = load_guest_expiry(&mut tx, self.actor.workspace, self.actor.member, self.actor.role).await?;
        let new_access = check_live_access(&mut tx, &self.actor, self.canvas).await?;
        tx.commit().await?;

        if new_access != self.access {
            self.access = new_access;
            self.send(&CanvasServerFrame::Access { access: new_access }).await?;
        }
        Ok(())
    }

    /// Handles one inbound [`CanvasClientFrame`].
    async fn handle(&mut self, app: &App, frame: CanvasClientFrame) -> Result<(), LiveEnded> {
        match frame {
            CanvasClientFrame::Hello { .. } => return Err(ApiError::invalid("You've already said hello.").into()),
            CanvasClientFrame::Ping => self.send(&CanvasServerFrame::Pong).await?,
            CanvasClientFrame::Cursor { cursor } => {
                // Rate-limit cursors per connection so rapid movement never floods Redis or peers.
                let too_soon = self.last_cursor.is_some_and(|at| at.elapsed() < CURSOR_GAP);
                if too_soon {
                    return Ok(());
                }
                self.last_cursor = Some(Instant::now());
                // Copy the fields before awaiting so `&self` (which is `!Sync` because of
                // `WebSocket`) is never held across the `.await` point.
                let workspace = self.actor.workspace;
                let canvas = self.canvas;
                let member = self.actor.member;
                let skip_connection = self.id;
                app.bus.publish(Notice::CanvasCursor { workspace, canvas, member, skip_connection, cursor }).await;
            }
            CanvasClientFrame::Apply { op_id, ops } => {
                if !self.access.can_edit() {
                    let error = ApiError::forbidden("You only have view access to this canvas.");
                    self.send(&CanvasServerFrame::Error { op_id: Some(op_id), error }).await?;
                    return Ok(());
                }
                match apply_batch(app, self.actor, self.canvas, op_id, ops).await {
                    Ok(out) => {
                        self.send(&CanvasServerFrame::Ack { op_id, seq: out.seq }).await?;
                        if out.replayed {
                            // A lost acknowledgement can leave a now-deleted insert in the optimistic view.
                            self.catch_up(app, true).await?;
                        }
                    }
                    Err(Error::Api(api)) if api.code == ErrorCode::Conflict => self.catch_up(app, true).await?,
                    Err(Error::Api(api)) if api.code == ErrorCode::NotFound => {
                        return Err(LiveEnded::Failed(api.into()));
                    }
                    Err(Error::Api(api)) => {
                        self.send(&CanvasServerFrame::Error { op_id: Some(op_id), error: api }).await?;
                    }
                    Err(other) => return Err(LiveEnded::Failed(other)),
                }
            }
        }
        Ok(())
    }

    /// Reads and parses the next inbound [`CanvasClientFrame`].
    async fn receive(&mut self) -> Result<CanvasClientFrame, LiveEnded> {
        loop {
            match self.socket.recv().await {
                Some(Ok(Frame::Text(text))) => {
                    return serde_json::from_str(&text)
                        .map_err(|e| ApiError::invalid(format!("That frame made no sense: {}", rpc::explain(&e))).into());
                }
                Some(Ok(Frame::Ping(_) | Frame::Pong(_))) => {}
                Some(Ok(Frame::Binary(_))) => return Err(ApiError::invalid("Frames are text.").into()),
                Some(Ok(Frame::Close(_)) | Err(_)) | None => return Err(LiveEnded::Gone),
            }
        }
    }

    /// Serializes and sends one [`CanvasServerFrame`].
    async fn send(&mut self, frame: &CanvasServerFrame) -> Result<(), LiveEnded> {
        self.send_text(to_frame(frame)?).await
    }

    /// Writes a pre-serialized text frame with [`LIVE_PATIENCE`] timeout.
    async fn send_text(&mut self, text: Utf8Bytes) -> Result<(), LiveEnded> {
        match time::timeout(LIVE_PATIENCE, self.socket.send(Frame::Text(text))).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(LiveEnded::Gone),
        }
    }

    /// Sends a final frame and closes the WebSocket cleanly.
    async fn say_goodbye(mut self, frame: &CanvasServerFrame) {
        if self.send(frame).await.is_ok() {
            let _ = time::timeout(LIVE_PATIENCE, self.socket.send(Frame::Close(None))).await;
        }
    }

    /// Sends RFC 6455 close code `1001` (`Going Away`) during graceful shutdown.
    async fn say_draining(mut self) {
        let close = CloseFrame { code: close_code::AWAY, reason: Utf8Bytes::from_static("server shutting down") };
        let _ = time::timeout(LIVE_PATIENCE, self.socket.send(Frame::Close(Some(close)))).await;
    }
}

/// Serializes a [`CanvasServerFrame`] into WebSocket UTF-8 text.
fn to_frame(frame: &CanvasServerFrame) -> Result<Utf8Bytes> {
    Ok(serde_json::to_string(frame).context("couldn't write a canvas frame as JSON")?.into())
}
