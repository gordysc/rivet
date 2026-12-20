//! Sends each client the events it may see, as they're logged.
//!
//! Every workspace with someone connected has one `Feed`. A task reads the workspace's log from
//! the database whenever it grows, and broadcasts each event to the workspace's connections, which
//! pick out what their member may see. So however many people are connected, an event is read and
//! turned into text once on each server.
//!
//! The database is what's followed, not the notices: they only say when to look. That's why events
//! can't be lost or arrive out of order, whatever happens to the bus.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::Context as _;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message as Frame, Utf8Bytes, WebSocket, WebSocketUpgrade, close_code};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use jiff::Timestamp;
use rivet_core::apps::{BotScope, BotScopes};
use rivet_core::event::{ClientFrame, Presence, ServerFrame, Signal};
use rivet_core::workspace::Role;
use rivet_core::{
    ApiError, BotAppId, BotTokenId, CanvasId, ChannelId, ErrorCode, Event, EventSeq, ListId, MemberId, SessionId, WorkspaceId,
};
use sqlx::PgPool;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::AbortHandle;
use tokio::time::{self, Instant, MissedTickBehavior};
use uuid::Uuid;

use crate::auth::{Actor, ActorAuth, BotAuth};
use crate::bus::{Bus, Notice, SignalAudience};
use crate::change::Audience;
use crate::metrics::Metrics;
use crate::{App, Error, Result, canvases, lists, members, rpc};

/// Events a connection may fall behind by before it reads them from the database instead.
const BACKLOG: usize = 1024;
/// Events read from the log at once.
const BATCH: i64 = 500;
/// The most events to send a client that was away. Past this, loading afresh is quicker.
const MAX_REPLAY: i64 = 2000;
/// How often to look at the log without being told to, in case a notice was lost.
const LOOK_ANYWAY: Duration = Duration::from_secs(5);
/// How long a new connection has to say hello, and a slow one to take a frame.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often a connection checks that the client is there and its session hasn't ended.
const CHECK_UP: Duration = Duration::from_secs(30);
/// The least time between one client's typing signals.
const TYPING_GAP: Duration = Duration::from_secs(1);
/// The largest frame a client may send.
const MAX_FRAME: usize = 16 * 1024;

/// The feeds of the workspaces with someone connected to this server.
#[derive(Debug)]
pub struct Hub {
    /// Database pool shared by workspace log readers.
    db: PgPool,
    /// Weak handles to active workspace feeds so idle workspaces stop automatically.
    feeds: Mutex<HashMap<WorkspaceId, Weak<Feed>>>,
    /// Open connections keyed by session, so ending a session closes all of its sockets immediately.
    sessions: Mutex<HashMap<SessionId, watch::Sender<bool>>>,
    /// Open connections keyed by `(workspace, member)`, so deactivating a member closes only their
    /// sockets in that workspace without ending their sessions in other workspaces.
    members: Mutex<HashMap<(WorkspaceId, MemberId), watch::Sender<bool>>>,
    /// Open connections keyed by bot token, so revoking one token closes its sockets immediately.
    bot_tokens: Mutex<HashMap<BotTokenId, watch::Sender<bool>>>,
    /// Open connections keyed by bot app, bumped when app scopes change so sockets reload.
    bot_apps: Mutex<HashMap<BotAppId, watch::Sender<u64>>>,
    /// Background bus-listener task, aborted when the hub drops so its `PgPool` clone is released.
    listener: Mutex<Option<AbortHandle>>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        if let Ok(mut listener) = self.listener.lock()
            && let Some(handle) = listener.take()
        {
            handle.abort();
        }
    }
}

/// Watches whether a session has been ended, and cleans up the hub entry when dropped.
pub(crate) struct SessionWatch {
    /// Owning hub whose `sessions` map this guard cleans up on drop.
    hub: Arc<Hub>,
    /// The session ID being watched.
    session: SessionId,
    /// Level-triggered receiver: becomes `true` once the session ends, even before `wait_ended` is polled.
    ended: watch::Receiver<bool>,
}

impl SessionWatch {
    /// Resolves once the session has ended.
    pub(crate) async fn wait_ended(&mut self) {
        if self.ended.wait_for(|ended| *ended).await.is_err() {
            // Only possible if the sender was dropped without ending the session.
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        let mut sessions = self.hub.sessions.lock().expect("the sessions lock is never poisoned");
        // Only remove if this was the last receiver on the entry currently registered.
        if sessions.get(&self.session).is_some_and(|tx| tx.receiver_count() <= 1) {
            sessions.remove(&self.session);
        }
    }
}

/// Watches whether a member lost access to one workspace, cleaning up the hub entry on drop.
pub(crate) struct MemberWatch {
    /// Owning hub whose `members` map this guard cleans up on drop.
    hub: Arc<Hub>,
    /// The `(workspace, member)` pair being watched.
    key: (WorkspaceId, MemberId),
    /// Level-triggered receiver: becomes `true` once the member loses access to this workspace.
    ended: watch::Receiver<bool>,
}

impl MemberWatch {
    /// Resolves once the member has been deactivated or left this workspace.
    pub(crate) async fn wait_ended(&mut self) {
        if self.ended.wait_for(|ended| *ended).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for MemberWatch {
    fn drop(&mut self) {
        let mut members = self.hub.members.lock().expect("the members lock is never poisoned");
        if members.get(&self.key).is_some_and(|tx| tx.receiver_count() <= 1) {
            members.remove(&self.key);
        }
    }
}

/// Watches whether a bot token has been revoked, cleaning up the hub entry on drop.
struct BotTokenWatch {
    /// Owning hub whose `bot_tokens` map this guard cleans up on drop.
    hub: Arc<Hub>,
    /// The bot token ID being watched.
    token: BotTokenId,
    /// Level-triggered receiver: becomes `true` once the token is revoked.
    ended: watch::Receiver<bool>,
}

impl BotTokenWatch {
    /// Resolves once the bot token has been revoked.
    async fn wait_ended(&mut self) {
        if self.ended.wait_for(|ended| *ended).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for BotTokenWatch {
    fn drop(&mut self) {
        let mut tokens = self.hub.bot_tokens.lock().expect("the bot_tokens lock is never poisoned");
        if tokens.get(&self.token).is_some_and(|tx| tx.receiver_count() <= 1) {
            tokens.remove(&self.token);
        }
    }
}

/// Watches whether a bot app's scopes changed, so open gateway connections reload immediately.
struct BotAppWatch {
    /// Owning hub whose `bot_apps` map this guard cleans up on drop.
    hub: Arc<Hub>,
    /// The app ID being watched.
    app: BotAppId,
    /// Generation counter incremented whenever the app's scopes change.
    changed: watch::Receiver<u64>,
}

impl BotAppWatch {
    /// Resolves when the app's scopes change after this watch was registered.
    async fn wait_changed(&mut self) {
        if self.changed.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for BotAppWatch {
    fn drop(&mut self) {
        let mut apps = self.hub.bot_apps.lock().expect("the bot_apps lock is never poisoned");
        if apps.get(&self.app).is_some_and(|tx| tx.receiver_count() <= 1) {
            apps.remove(&self.app);
        }
    }
}

/// One workspace's events, as they happen. It stops when the last connection lets go of it.
#[derive(Debug)]
struct Feed {
    /// Broadcast channel carrying pre-serialised frames to every connection in the workspace.
    items: broadcast::Sender<Item>,
    /// Woken when the log may have grown.
    grew: Arc<Notify>,
    /// The newest presence version forwarded per member, so older notices are dropped.
    presence_versions: Mutex<HashMap<MemberId, i64>>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        // Wake `follow` so it exits right away instead of waiting for `LOOK_ANYWAY`.
        self.grew.notify_one();
    }
}

/// Something to pass to the connections that may see it.
#[derive(Clone, Debug)]
struct Item {
    /// Who is allowed to receive this item.
    target: Target,
    /// Whether this item is a durable log event or an ephemeral signal.
    kind: ItemKind,
    /// Required [`BotScope`] for a bot connection to receive this frame, or `None` when bots
    /// never receive it (denied by default).
    bot_scope: Option<BotScope>,
    /// A whole [`ServerFrame`], as JSON.
    frame: Utf8Bytes,
}

/// Who may see an item, checked in one place by [`Connection::may_see`].
#[derive(Clone, Debug)]
enum Target {
    /// Audience of a durable event from the `events` table.
    Event(Audience),
    /// Audience of a transient signal from the bus.
    Signal(SignalAudience),
}

/// Distinguishes durable workspace log events from ephemeral signals.
#[derive(Clone, Debug)]
enum ItemKind {
    /// An event, at its position.
    Event(EventSeq, Effect),
    /// A live signal, optionally skipped for one member or one connection.
    Signal {
        /// A member whose own devices should not receive this signal (for example typing).
        skip_member: Option<MemberId>,
        /// One connection that should not receive this signal (for example the one that just got `Ready`).
        skip_connection: Option<Uuid>,
        /// Parsed member and state when this signal is [`Signal::Presence`], so guest connections
        /// keep `known_active` in step without re-parsing JSON.
        presence: Option<(MemberId, Presence)>,
    },
}

/// What an event changes about who sees what.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    /// Membership and permissions did not change.
    Nothing,
    /// The member joined this channel.
    Joined(ChannelId),
    /// This channel's metadata or membership changed.
    ChannelUpdated(ChannelId),
    /// The member left this channel.
    Left(ChannelId),
    /// This channel was deleted, or became private without this member.
    Deleted(ChannelId),
    /// A list became visible (or its metadata updated) for recipients of this event.
    ListGained(ListId),
    /// A list was deleted or became inaccessible to recipients of this event.
    ListLost(ListId),
    /// A bulk workspace import finished; open connections must reload via `workspaces.boot`.
    Reload,
    /// A member's role, guest end date, or whether they're still here, may have changed.
    Member {
        /// Which member changed.
        id: MemberId,
        /// Their updated workspace role.
        role: Role,
        /// Whether they were deactivated.
        deactivated: bool,
        /// Optional end date when the member is a guest.
        guest_expires_at: Option<Timestamp>,
    },
}

impl Hub {
    /// A hub with nobody connected.
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            feeds: Mutex::default(),
            sessions: Mutex::default(),
            members: Mutex::default(),
            bot_tokens: Mutex::default(),
            bot_apps: Mutex::default(),
            listener: Mutex::default(),
        }
    }

    /// Starts forwarding bus notices into this hub until the hub is dropped.
    pub(crate) fn attach(self: &Arc<Self>, bus: Bus) {
        // Downgrade to `Weak<Hub>` so the spawned listener task does not keep `Hub` alive once
        // `App` is dropped; `Hub::drop` aborts this task.
        let handle = tokio::spawn(listen_weak(bus, Arc::downgrade(self))).abort_handle();
        let mut listener = self.listener.lock().expect("the listener lock is never poisoned");
        if let Some(previous) = listener.replace(handle) {
            previous.abort();
        }
    }

    /// Registers a gateway connection for `session` so it wakes if that session is ended.
    pub(crate) fn watch_session(self: &Arc<Self>, session: SessionId) -> SessionWatch {
        let mut sessions = self.sessions.lock().expect("the sessions lock is never poisoned");
        let ended = sessions.entry(session).or_insert_with(|| watch::channel(false).0).subscribe();
        SessionWatch { hub: Arc::clone(self), session, ended }
    }

    /// Signals every open gateway connection belonging to one of `ended` to close.
    fn end_sessions(&self, ended: &[SessionId]) {
        let mut sessions = self.sessions.lock().expect("the sessions lock is never poisoned");
        for id in ended {
            if let Some(tx) = sessions.remove(id) {
                let _ = tx.send(true);
            }
        }
    }

    /// Registers a gateway connection for `(workspace, member)` so it wakes if that member loses
    /// workspace access.
    pub(crate) fn watch_member(self: &Arc<Self>, workspace: WorkspaceId, member: MemberId) -> MemberWatch {
        let key = (workspace, member);
        let mut members = self.members.lock().expect("the members lock is never poisoned");
        let ended = members.entry(key).or_insert_with(|| watch::channel(false).0).subscribe();
        MemberWatch { hub: Arc::clone(self), key, ended }
    }

    /// Signals every open gateway connection for `member` in `workspace` to close.
    fn end_member(&self, workspace: WorkspaceId, member: MemberId) {
        let mut members = self.hub_members();
        if let Some(tx) = members.remove(&(workspace, member)) {
            let _ = tx.send(true);
        }
    }

    /// Locks the `members` map cleanly.
    fn hub_members(&self) -> std::sync::MutexGuard<'_, HashMap<(WorkspaceId, MemberId), watch::Sender<bool>>> {
        self.members.lock().expect("the members lock is never poisoned")
    }

    /// Registers a gateway connection for a bot `token` so it closes if that token is revoked.
    fn watch_bot_token(self: &Arc<Self>, token: BotTokenId) -> BotTokenWatch {
        let mut tokens = self.bot_tokens.lock().expect("the bot_tokens lock is never poisoned");
        let ended = tokens.entry(token).or_insert_with(|| watch::channel(false).0).subscribe();
        BotTokenWatch { hub: Arc::clone(self), token, ended }
    }

    /// Signals every open gateway connection using `token` to close.
    fn end_bot_token(&self, token: BotTokenId) {
        let mut tokens = self.bot_tokens.lock().expect("the bot_tokens lock is never poisoned");
        if let Some(tx) = tokens.remove(&token) {
            let _ = tx.send(true);
        }
    }

    /// Registers a gateway connection for a bot `app` so it reloads if the app's scopes change.
    fn watch_bot_app(self: &Arc<Self>, app: BotAppId) -> BotAppWatch {
        let mut apps = self.bot_apps.lock().expect("the bot_apps lock is never poisoned");
        let mut changed = apps.entry(app).or_insert_with(|| watch::channel(0).0).subscribe();
        // Mark the current generation as seen so only updates after subscription trigger reload.
        changed.borrow_and_update();
        BotAppWatch { hub: Arc::clone(self), app, changed }
    }

    /// Notifies open gateway connections for `app` that its scopes changed.
    fn update_bot_app(&self, app: BotAppId) {
        let apps = self.bot_apps.lock().expect("the bot_apps lock is never poisoned");
        if let Some(tx) = apps.get(&app) {
            tx.send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    /// The feed of a workspace, starting it if this is the first connection.
    async fn feed(&self, workspace: WorkspaceId) -> Result<Arc<Feed>> {
        // Read before the feed is made. Whoever asked for it looks at the log afterwards, so they
        // can't be ahead of where the feed starts.
        let seq: EventSeq =
            sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(workspace).fetch_one(&self.db).await?;
        let mut feeds = self.feeds.lock().expect("the feeds lock is never poisoned");
        if let Some(feed) = feeds.get(&workspace).and_then(Weak::upgrade) {
            return Ok(feed);
        }
        feeds.retain(|_, feed| feed.strong_count() > 0);
        let feed = Arc::new(Feed { items: broadcast::Sender::new(BACKLOG), grew: Arc::default(), presence_versions: Mutex::default() });
        feeds.insert(workspace, Arc::downgrade(&feed));
        tokio::spawn(follow(self.db.clone(), workspace, seq, Arc::downgrade(&feed), Arc::clone(&feed.grew)));
        Ok(feed)
    }

    /// The feed of a workspace, if anyone's connected to it.
    fn existing(&self, workspace: WorkspaceId) -> Option<Arc<Feed>> {
        self.feeds.lock().expect("the feeds lock is never poisoned").get(&workspace)?.upgrade()
    }
}

impl Feed {
    /// Records `version` for `member` if it is newer than the last one forwarded.
    fn accept_presence(&self, member: MemberId, version: i64) -> bool {
        let mut versions = self.presence_versions.lock().expect("the presence versions lock is never poisoned");
        let last = versions.entry(member).or_insert(0);
        if version <= *last {
            return false;
        }
        *last = version;
        true
    }
}

/// Passes what the bus says to the feeds it concerns, for as long as the server runs.
pub async fn listen(bus: Bus, hub: Arc<Hub>) {
    listen_weak(bus, Arc::downgrade(&hub)).await;
}

/// Forwards bus notices into `hub` until either the bus closes or `hub` is dropped.
async fn listen_weak(bus: Bus, hub: Weak<Hub>) {
    let mut notices = bus.listen();
    loop {
        match notices.recv().await {
            Ok(Notice::Grew { workspace }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(workspace) {
                    feed.grew.notify_one();
                }
            }
            Ok(Notice::Signal { workspace, audience, skip_member, skip_connection, version, signal }) => {
                let Some(hub) = hub.upgrade() else { return };
                if let Some(feed) = hub.existing(workspace) {
                    let presence = match &signal {
                        Signal::Presence { member, presence } => Some((*member, *presence)),
                        Signal::Typing { .. }
                        | Signal::EphemeralMessage { .. }
                        | Signal::ModalOpened { .. }
                        | Signal::ModalUpdated { .. }
                        | Signal::ModalClosed { .. }
                        | Signal::Unknown => None,
                    };
                    if let (Some(version), Some((member, _))) = (version, presence)
                        && !feed.accept_presence(member, version)
                    {
                        continue;
                    }
                    let bot_scope = match &signal {
                        Signal::Typing { .. } => Some(BotScope::MessagesRead),
                        Signal::Presence { .. } => Some(BotScope::PeopleRead),
                        Signal::EphemeralMessage { .. }
                        | Signal::ModalOpened { .. }
                        | Signal::ModalUpdated { .. }
                        | Signal::ModalClosed { .. }
                        | Signal::Unknown => None,
                    };
                    match to_frame(&ServerFrame::Signal { signal }) {
                        Ok(frame) => drop(feed.items.send(Item {
                            target: Target::Signal(audience),
                            kind: ItemKind::Signal { skip_member, skip_connection, presence },
                            bot_scope,
                            frame,
                        })),
                        Err(error) => tracing::error!(%error, "couldn't pass on a signal"),
                    }
                }
            }
            Ok(Notice::SessionsEnded { sessions }) => {
                let Some(hub) = hub.upgrade() else { return };
                hub.end_sessions(&sessions);
            }
            Ok(Notice::MemberEnded { workspace, member }) => {
                let Some(hub) = hub.upgrade() else { return };
                hub.end_member(workspace, member);
            }
            Ok(Notice::BotTokenEnded { token }) => {
                let Some(hub) = hub.upgrade() else { return };
                hub.end_bot_token(token);
            }
            Ok(Notice::BotAppUpdated { app }) => {
                let Some(hub) = hub.upgrade() else { return };
                hub.update_bot_app(app);
            }
            // Canvas live-sync notices are consumed by `canvases::live::CanvasHub`.
            Ok(
                Notice::CanvasGrew { .. }
                | Notice::CanvasCursor { .. }
                | Notice::CanvasViewer { .. }
                | Notice::CanvasAccessChanged { .. }
                | Notice::CanvasChannelChanged { .. }
                | Notice::CanvasMemberAccessChanged { .. }
                | Notice::CanvasCommentsChanged { .. },
            ) => {}
            // Each feed looks at its log by itself before long.
            Err(broadcast::error::RecvError::Lagged(missed)) => tracing::warn!(missed, "fell behind the bus"),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Reads a workspace's log as it grows and broadcasts it, until nobody's connected.
async fn follow(db: PgPool, workspace: WorkspaceId, mut seq: EventSeq, feed: Weak<Feed>, grew: Arc<Notify>) {
    loop {
        // Either way there's a look at the log, so it doesn't matter which it was.
        let _ = time::timeout(LOOK_ANYWAY, grew.notified()).await;
        let Some(feed) = feed.upgrade() else { return };
        loop {
            let logged = match read_log(&db, workspace, seq).await {
                Ok(logged) => logged,
                Err(error) => {
                    tracing::warn!(%error, %workspace, "couldn't read the log");
                    break;
                }
            };
            let last = logged.len() < BATCH as usize;
            for row in logged {
                seq = row.seq;
                // With nobody connected this fails, and the feed is about to stop.
                let _ = feed.items.send(row.into_item());
            }
            if last {
                break;
            }
        }
    }
}

/// A row of the log.
#[derive(Debug, sqlx::FromRow)]
struct Logged {
    /// Position of the event in its workspace log.
    seq: EventSeq,
    /// Audience kind stored in Postgres.
    audience: String,
    /// Channel or member ID when the audience targets one.
    audience_id: Option<Uuid>,
    /// Raw JSON text of the logged [`Event`].
    payload: String,
}

impl Logged {
    /// Converts a database log row into a broadcast [`Item`] with its audience and membership effect.
    fn into_item(self) -> Item {
        let audience = Audience::from_columns(&self.audience, self.audience_id).unwrap_or_else(|| {
            tracing::error!(seq = %self.seq, audience = self.audience, "an event is for nobody");
            // Nobody has this ID, so nobody is sent it.
            Audience::Member(MemberId(Uuid::nil()))
        });
        // Channel-scoped events are mostly messages and reactions; `channel_updated` can signal
        // that another member joined a channel a guest is already in, while `list_updated` /
        // `list_removed` add or remove a list from a connection's visible list set.
        let tag = event_tag(&self.payload);
        let bot_scope = tag.and_then(bot_scope_for_event_tag);
        let effect = match audience {
            Audience::Channel(channel) if tag == Some("channel_updated") => Effect::ChannelUpdated(channel),
            Audience::Channel(_) if matches!(tag, Some("list_updated" | "list_removed")) => effect(&self.payload),
            Audience::Channel(_) | Audience::List(_) => Effect::Nothing,
            _ => effect(&self.payload),
        };
        Item { target: Target::Event(audience), kind: ItemKind::Event(self.seq, effect), bot_scope, frame: self.frame() }
    }

    /// The event as a [`ServerFrame::Event`], without reading it and writing it again.
    fn frame(&self) -> Utf8Bytes {
        format!(r#"{{"type":"event","seq":{},"event":{}}}"#, self.seq, self.payload).into()
    }
}

/// Reads only the `"type"` tag of a stored event JSON object without deserialising its full body.
fn event_tag(payload: &str) -> Option<&str> {
    /// Minimal view of an event JSON object borrowing its `"type"` tag directly from `payload`.
    #[derive(serde::Deserialize)]
    struct Tag<'a> {
        /// The serde event tag name.
        #[serde(rename = "type")]
        kind: &'a str,
    }
    serde_json::from_str::<Tag<'_>>(payload).ok().map(|tag| tag.kind)
}

/// Maps a stored event's `"type"` tag to the [`BotScope`] required to deliver it to a bot gateway
/// connection. Unlisted and personal events return `None` (denied by default).
fn bot_scope_for_event_tag(tag: &str) -> Option<BotScope> {
    match tag {
        "message_posted"
        | "message_updated"
        | "messages_purged"
        | "link_previews_updated"
        | "reaction_updated"
        | "pin_added"
        | "pin_removed"
        | "thread_updated"
        | "emoji_added"
        | "emoji_updated"
        | "emoji_removed" => Some(BotScope::MessagesRead),
        "channel_updated"
        | "channel_joined"
        | "channel_left"
        | "channel_deleted"
        | "bookmark_added"
        | "bookmark_updated"
        | "bookmark_removed"
        | "bookmarks_reordered" => Some(BotScope::ChannelsRead),
        "member_updated" | "member_removed" => Some(BotScope::PeopleRead),
        _ => None,
    }
}

/// Inspects an event's JSON payload for changes to channel membership or member roles.
fn effect(payload: &str) -> Effect {
    match serde_json::from_str(payload) {
        Ok(Event::ChannelJoined { entry }) => Effect::Joined(entry.channel.id),
        Ok(Event::ChannelLeft { channel }) => Effect::Left(channel),
        Ok(Event::ChannelDeleted { channel }) => Effect::Deleted(channel),
        Ok(Event::ListUpdated { list, .. }) => Effect::ListGained(list.id),
        Ok(Event::ListRemoved { list }) => Effect::ListLost(list),
        Ok(Event::WorkspaceImported) => Effect::Reload,
        Ok(Event::MemberUpdated { member }) => {
            Effect::Member { id: member.id, role: member.role, deactivated: member.deactivated, guest_expires_at: member.guest_expires_at }
        }
        _ => Effect::Nothing,
    }
}

/// Fetches the next batch of workspace log rows after `after`.
async fn read_log(db: &PgPool, workspace: WorkspaceId, after: EventSeq) -> sqlx::Result<Vec<Logged>> {
    sqlx::query_as(
        "select seq, audience, audience_id, payload::text as payload from events
          where workspace_id = $1 and seq > $2 order by seq limit $3",
    )
    .bind(workspace)
    .bind(after)
    .bind(BATCH)
    .fetch_all(db)
    .await
}

/// `GET /gateway`: opens the WebSocket described in [`rivet_core::event`]. It takes the same headers
/// as a method of the API.
pub async fn connect(State(app): State<App>, actor: Actor, upgrade: WebSocketUpgrade) -> Response {
    if app.drain.is_stopping() {
        return (StatusCode::SERVICE_UNAVAILABLE, "draining").into_response();
    }
    upgrade.max_message_size(MAX_FRAME).on_upgrade(move |socket| async move {
        // Hold both guards across the whole connection task so open-connection gauges and graceful
        // drain tracking always decrement even on early return or panic.
        let _metric_guard = app.metrics.track_gateway();
        let _drain_guard = app.drain.track_gateway();
        let mut connection = Connection {
            id: Uuid::now_v7(),
            socket,
            actor,
            metrics: Arc::clone(&app.metrics),
            guest_expires_at: None,
            channels: HashSet::new(),
            lists: HashSet::new(),
            known_active: HashSet::new(),
            seq: EventSeq::ZERO,
            typed: None,
            presence_applied: true,
            presence_written_at: None,
            presence_pending: None,
            registered: false,
        };
        let result = connection.run(&app).await;
        if connection.registered {
            app.presence.disconnect(connection.id, actor.workspace, actor.member).await;
        }
        match result {
            Ok(()) => {}
            Err(Ended::Gone) => tracing::debug!("a gateway client disconnected"),
            Err(Ended::Draining) => connection.say_draining().await,
            Err(Ended::Reload) => connection.say_goodbye(&ServerFrame::Reload).await,
            Err(Ended::Failed(error)) => {
                let error = match error {
                    Error::Api(error) => error,
                    Error::Internal(error) => {
                        tracing::error!(error = format!("{error:#}"), "a gateway connection failed");
                        ApiError::new(ErrorCode::Internal, "Something went wrong on the server.")
                    }
                };
                connection.say_goodbye(&ServerFrame::Closing { error }).await;
            }
        }
    })
}

/// Why a connection ended.
enum Ended {
    /// The client closed it or stopped answering.
    Gone,
    /// The server is shutting down and told the client to reconnect with close code `1001`.
    Draining,
    /// The client has to load everything again.
    Reload,
    /// Something went wrong, which the client is told.
    Failed(Error),
}

impl<E: Into<Error>> From<E> for Ended {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

/// The error a client gets when its session is over.
fn session_ended() -> ApiError {
    ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again.")
}

/// The error a client gets when its workspace membership ended.
fn member_ended() -> ApiError {
    ApiError::forbidden("You're no longer a member of this workspace.")
}

/// The error a bot client gets when its token was revoked.
fn bot_token_ended() -> ApiError {
    ApiError::new(ErrorCode::Unauthenticated, "That bot token is no longer valid.")
}

/// The error a bot client gets when its app was disabled.
fn app_disabled() -> ApiError {
    ApiError::forbidden("This app has been disabled.")
}

/// One client's WebSocket.
struct Connection {
    /// Identifies this connection's row in the `connections` table.
    id: Uuid,
    /// Underlying Axum WebSocket stream.
    socket: WebSocket,
    /// Authenticated workspace member and session behind this socket.
    actor: Actor,
    /// Shared server metrics for counting delivered events and slow-client drops.
    metrics: Arc<Metrics>,
    /// Optional end date when `actor` is a guest; delivery stops the moment `app.clock` passes it.
    guest_expires_at: Option<Timestamp>,
    /// The channels the member is in, kept in step with the events sent.
    channels: HashSet<ChannelId>,
    /// The work-tracking lists the member may currently read, kept in step with events sent.
    lists: HashSet<ListId>,
    /// Active members this guest connection already knows are active, so newly shared channels
    /// announce active peers once without duplicating known ones. Unused for non-guests.
    known_active: HashSet<MemberId>,
    /// The last event sent, or skipped because the member may not see it.
    seq: EventSeq,
    /// When the member was last passed on as typing.
    typed: Option<Instant>,
    /// The last `active` state written to Postgres for this connection.
    presence_applied: bool,
    /// When the last `ClientFrame::Presence` change was written to Postgres.
    presence_written_at: Option<Instant>,
    /// A newer `active` state waiting for the rate-limit window to end so the last state wins.
    presence_pending: Option<bool>,
    /// Whether this connection has been registered with presence.
    registered: bool,
}

impl Connection {
    /// Reports whether this connection belongs to a guest whose access end date has passed at `now`.
    fn is_expired(&self, now: Timestamp) -> bool {
        self.actor.role == Role::Guest && self.guest_expires_at.is_some_and(|until| now >= until)
    }

    /// Serves the client until the socket, workspace access, or session/token ends.
    async fn run(&mut self, app: &App) -> Result<(), Ended> {
        // Watch before checking the database so a notice arriving during the upgrade handshake
        // cannot be missed.
        let mut member_watch = app.hub.watch_member(self.actor.workspace, self.actor.member);
        match self.actor.auth {
            ActorAuth::Session(signed_in) => {
                let mut session_watch = app.hub.watch_session(signed_in.session);
                self.check_session(&app.db, app.now()).await?;

                // Ending the session or workspace membership drops `serve` wherever it waits.
                // `biased` checks termination watches first each time there's something to do.
                tokio::select! {
                    biased;
                    () = session_watch.wait_ended() => Err(session_ended().into()),
                    () = member_watch.wait_ended() => Err(member_ended().into()),
                    result = self.serve(app) => result,
                }
            }
            ActorAuth::Bot(bot) => {
                let mut token_watch = app.hub.watch_bot_token(bot.token);
                let mut app_watch = app.hub.watch_bot_app(bot.app);
                self.check_session(&app.db, app.now()).await?;

                tokio::select! {
                    biased;
                    () = token_watch.wait_ended() => Err(bot_token_ended().into()),
                    () = member_watch.wait_ended() => Err(app_disabled().into()),
                    () = app_watch.wait_changed() => Err(Ended::Reload),
                    result = self.serve(app) => result,
                }
            }
        }
    }

    /// Returns whether this connection's bot scopes allow sending an event or signal requiring
    /// `required`. Human connections always return `true`.
    fn bot_allows_scope(&self, required: Option<BotScope>) -> bool {
        match self.actor.auth {
            ActorAuth::Session(_) => true,
            ActorAuth::Bot(bot) => required.is_some_and(|scope| bot.scopes.contains(scope)),
        }
    }

    /// Runs the handshake, sends missed events, then passes on live ones until the socket closes.
    ///
    /// `?` inside this method converts `Error`, `ApiError`, and `sqlx::Error` into `Ended::Failed`
    /// via `From<E> for Ended`.
    async fn serve(&mut self, app: &App) -> Result<(), Ended> {
        let hello = tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return Err(Ended::Draining),
            res = time::timeout(PATIENCE, self.receive()) => res.map_err(|_| Ended::Gone)??,
        };
        let ClientFrame::Hello { seq } = hello else {
            return Err(ApiError::invalid("Say hello first.").into());
        };
        self.seq = seq;

        let feed = app.hub.feed(self.actor.workspace).await?;
        // Listen before catching up, so there's no gap between the two.
        let mut items = feed.items.subscribe();
        self.catch_up(app).await?;
        // Bots do not appear in human presence lists.
        if !self.actor.is_bot() {
            self.registered = true;
            app.presence.connect(self.id, self.actor.workspace, self.actor.member).await?;
        }
        let active =
            if self.actor.has_scope(BotScope::PeopleRead) { app.presence.active(&self.actor, &self.channels).await? } else { Vec::new() };
        if self.actor.role == Role::Guest {
            self.known_active = active.iter().copied().collect();
        }
        if self.is_expired(app.now()) {
            return Err(member_ended().into());
        }
        self.send(&ServerFrame::Ready { seq: self.seq, active }).await?;

        let mut check_up = time::interval(CHECK_UP);
        check_up.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard_from = Instant::now();
        // Once shutdown enters `Stopping`, schedule a jittered close time so clients reconnect
        // across the drain window instead of all at once.
        let mut drain_at: Option<Instant> = None;
        loop {
            if self.is_expired(app.now()) {
                return Err(member_ended().into());
            }
            // Compute the fixed deadline when a rate-limited presence change is waiting, or stay
            // inert (`pending`) when none is queued so other branches don't reset the timer.
            let flush_at = self.presence_pending.and_then(|_| self.presence_written_at.map(|at| at + app.presence.change_gap()));
            // Re-read the guest expiry deadline on every iteration so live updates via
            // `Event::MemberUpdated` shorten, extend, or clear the timer without reconnecting.
            let expires_at = (self.actor.role == Role::Guest).then_some(self.guest_expires_at).flatten();
            tokio::select! {
                () = async {
                    if drain_at.is_none() {
                        app.drain.wait_stopping().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let delay = app.drain.gateway_drain_delay();
                    if delay.is_zero() {
                        return Err(Ended::Draining);
                    }
                    drain_at = Some(Instant::now() + delay);
                }
                () = async {
                    match drain_at {
                        Some(at) => time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    return Err(Ended::Draining);
                }
                () = async {
                    match expires_at {
                        Some(until) => app.clock.sleep_until(until).await,
                        None => std::future::pending().await,
                    }
                } => {
                    return Err(member_ended().into());
                }
                item = items.recv() => match item {
                    Ok(item) => self.pass_on(app, item).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        match self.catch_up(app).await {
                            Ok(()) => self.sync_guest_peers(app).await?,
                            Err(Ended::Reload) => {
                                self.metrics.record_gateway_slow_client_dropped();
                                return Err(Ended::Reload);
                            }
                            Err(other) => return Err(other),
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Err(Ended::Gone),
                },
                frame = self.receive() => {
                    heard_from = Instant::now();
                    self.handle(app, frame?).await?;
                }
                () = async {
                    match flush_at {
                        Some(at) => time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(active) = self.presence_pending.take() {
                        self.apply_presence(app, active).await?;
                    }
                }
                _ = check_up.tick() => {
                    if heard_from.elapsed() > CHECK_UP * 3 {
                        return Err(Ended::Gone);
                    }
                    self.check_session(&app.db, app.now()).await?;
                }
            }
        }
    }

    /// Sends every event between the last one handled and now.
    async fn catch_up(&mut self, app: &App) -> Result<(), Ended> {
        // One snapshot so position, channels, guest-visible peers, and missed events all agree.
        let mut tx = app.snapshot().await?;
        let found: Option<(EventSeq, Role, Option<jiff_sqlx::Timestamp>, Vec<ChannelId>, Option<EventSeq>)> = sqlx::query_as(
            "select w.event_seq, m.role, m.guest_expires_at,
                    array(select channel_id from channel_members where member_id = m.id),
                    (select min(seq) from events where workspace_id = w.id)
               from workspaces w join members m on m.workspace_id = w.id
              where w.id = $1 and m.id = $2
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)",
        )
        .bind(self.actor.workspace)
        .bind(self.actor.member)
        .bind(jiff_sqlx::Timestamp::from(app.now()))
        .fetch_optional(&mut *tx)
        .await?;
        let Some((now, role, guest_expires_at, channels, oldest)) = found else {
            return Err(if self.actor.is_bot() { app_disabled().into() } else { member_ended().into() });
        };
        if let ActorAuth::Bot(bot) = self.actor.auth {
            let live_scopes: Option<Vec<String>> = sqlx::query_scalar(
                "select a.scopes
                   from bot_tokens bt
                   join apps a on a.id = bt.app_id
                  where bt.id = $1 and a.id = $2 and a.workspace_id = $3
                    and bt.revoked_at is null and a.disabled_at is null",
            )
            .bind(bot.token)
            .bind(bot.app)
            .bind(self.actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(live_scopes) = live_scopes else {
                return Err(bot_token_ended().into());
            };
            self.actor.auth = ActorAuth::Bot(BotAuth { scopes: BotScopes::from_strings(&live_scopes), ..bot });
        }
        self.actor.role = role;
        self.guest_expires_at = (role == Role::Guest).then_some(guest_expires_at.map(|t| t.to_jiff())).flatten();
        self.channels = channels.into_iter().collect();
        self.lists = if self.actor.is_bot() {
            HashSet::new()
        } else {
            lists::visible_list_ids(&mut tx, self.actor.workspace, self.actor.member, role > Role::Guest).await?
        };

        // Old events are deleted in time, and a restored database can be behind its clients.
        let deleted = self.seq < now && oldest.is_none_or(|oldest| oldest.0 > self.seq.0 + 1);
        if deleted || self.seq > now {
            return Err(Ended::Reload);
        }
        // Only guests need current peer filtering during replay; regular members see everyone.
        let visible_peers = if role == Role::Guest {
            Some(members::visible_peer_ids(&mut tx, self.actor.workspace, self.actor.member).await?)
        } else {
            None
        };
        let visible_list_vec: Vec<ListId> = self.lists.iter().copied().collect();
        let missed: Vec<Logged> = sqlx::query_as(
            "select seq, audience, audience_id, payload::text as payload from events
              where workspace_id = $1 and seq > $2 and seq <= $3
                and (audience = 'workspace'
                     or (audience = 'regulars' and $4)
                     or (audience = 'member' and audience_id = $5)
                     or (audience = 'channel' and exists(select from channel_members where channel_id = audience_id and member_id = $5))
                     or (audience = 'outsiders' and $4
                         and not exists(select from channel_members where channel_id = audience_id and member_id = $5))
                     or (audience = 'list' and audience_id = any($7)))
              order by seq limit $6",
        )
        .bind(self.actor.workspace)
        .bind(self.seq)
        .bind(now)
        .bind(role > Role::Guest)
        .bind(self.actor.member)
        .bind(MAX_REPLAY + 1)
        .bind(&visible_list_vec)
        .fetch_all(&mut *tx)
        .await?;
        if missed.len() > MAX_REPLAY as usize {
            return Err(Ended::Reload);
        }
        // A channel share can end before a new member joins that channel. Check the canvases named
        // in old events against today's shares, in the same snapshot as the events.
        let named: Vec<CanvasId> = missed.iter().filter_map(updated_canvas).collect();
        let readable_canvases = canvases::readable_ids(&mut tx, &self.actor, &named).await?;
        // Release the database connection before awaiting WebSocket writes to the client.
        tx.commit().await?;

        for event in missed {
            if self.is_expired(app.now()) {
                return Err(member_ended().into());
            }
            if event_tag(&event.payload) == Some("workspace_imported") {
                return Err(Ended::Reload);
            }
            if self.actor.is_bot() && !self.bot_allows_scope(event_tag(&event.payload).and_then(bot_scope_for_event_tag)) {
                continue;
            }
            if let Some(peers) = &visible_peers
                && is_hidden_member_update(&event, peers)
            {
                continue;
            }
            // Grants can target a member or channel. Content events already pass the list
            // audience check in the query above. Both checks use the same snapshot.
            if event_tag(&event.payload) == Some("list_updated")
                && !matches!(effect(&event.payload), Effect::ListGained(id) if self.lists.contains(&id))
            {
                continue;
            }
            if updated_canvas(&event).is_some_and(|canvas| !readable_canvases.contains(&canvas)) {
                continue;
            }
            // Suppress broad `regulars`/`outsiders` `ListRemoved` frames when the member still has
            // access to that list through another share or ownership.
            if is_suppressed_list_removed(&event, &self.lists) {
                continue;
            }
            self.send_text(event.frame()).await?;
            self.metrics.record_events_delivered(1);
        }
        self.seq = now;
        Ok(())
    }

    /// Sends an item if the member may see it, and takes note of what it changes.
    async fn pass_on(&mut self, app: &App, item: Item) -> Result<(), Ended> {
        // Check expiry before delivering any event or signal, even if the deadline timer hasn't
        // polled yet in the `select!` loop.
        if self.is_expired(app.now()) {
            return Err(member_ended().into());
        }
        let wanted = match item.kind {
            // Already sent while catching up.
            ItemKind::Event(seq, _) if seq <= self.seq => return Ok(()),
            // A bulk workspace import finished: ask every open client to reload from `workspaces.boot`.
            ItemKind::Event(_, Effect::Reload) => return Err(Ended::Reload),
            // Stop before forwarding the event itself so the client immediately receives `Closing`.
            ItemKind::Event(_, Effect::Member { id, deactivated: true, .. }) if id == self.actor.member => {
                return Err(if self.actor.is_bot() { app_disabled().into() } else { member_ended().into() });
            }
            ItemKind::Event(..) => true,
            ItemKind::Signal { skip_member, skip_connection, .. } => {
                skip_member != Some(self.actor.member) && skip_connection != Some(self.id)
            }
        };
        // Apply a live guest-deadline update before sending `MemberUpdated` so the new deadline is
        // active by the time the client sees the frame (and an already-elapsed deadline closes at once).
        if let ItemKind::Event(_, Effect::Member { id, role, deactivated: false, guest_expires_at }) = item.kind
            && id == self.actor.member
            && (role == Role::Guest) == (self.actor.role == Role::Guest)
        {
            self.actor.role = role;
            self.guest_expires_at = (role == Role::Guest).then_some(guest_expires_at).flatten();
            if self.is_expired(app.now()) {
                return Err(member_ended().into());
            }
        }
        let mut visible = self.may_see(&item.target) && !self.is_hidden_workspace_member(&item);
        // When a broad audience (`regulars` or `outsiders`) receives `ListRemoved`, skip members
        // who didn't have that list or who still retain access through ownership or another share.
        if visible
            && let ItemKind::Event(_, Effect::ListLost(list_id)) = item.kind
            && matches!(item.target, Target::Event(Audience::Regulars | Audience::Outsiders(_)))
        {
            if !self.lists.contains(&list_id) {
                visible = false;
            } else {
                let mut conn = app.db.acquire().await?;
                if lists::member_can_read(&mut conn, self.actor.workspace, self.actor.member, self.actor.role > Role::Guest, list_id)
                    .await?
                {
                    visible = false;
                }
            }
        }
        if wanted && visible && self.bot_allows_scope(item.bot_scope) {
            self.send_text(item.frame).await?;
            if matches!(item.kind, ItemKind::Event(..)) {
                self.metrics.record_events_delivered(1);
            }
            if self.actor.role == Role::Guest
                && let ItemKind::Signal { presence: Some((member, state)), .. } = item.kind
            {
                match state {
                    Presence::Active => drop(self.known_active.insert(member)),
                    Presence::Away => drop(self.known_active.remove(&member)),
                }
            }
        }
        let ItemKind::Event(seq, effect) = item.kind else { return Ok(()) };
        self.seq = seq;
        let for_me = matches!(item.target, Target::Event(Audience::Member(id)) if id == self.actor.member);
        match effect {
            Effect::Joined(channel) if for_me => {
                self.channels.insert(channel);
                self.announce_new_peers(app, channel).await?;
            }
            Effect::ChannelUpdated(channel) if visible && self.channels.contains(&channel) => {
                self.announce_new_peers(app, channel).await?;
            }
            Effect::Left(channel) if for_me => {
                self.channels.remove(&channel);
                self.refresh_known_active(app).await?;
            }
            Effect::Deleted(channel) if visible => {
                self.channels.remove(&channel);
                self.refresh_known_active(app).await?;
            }
            Effect::ListGained(list) if visible && !self.actor.is_bot() => {
                self.lists.insert(list);
            }
            Effect::ListLost(list) if visible => {
                self.lists.remove(&list);
            }
            Effect::Member { id, role, deactivated, guest_expires_at } if id == self.actor.member => {
                if deactivated {
                    return Err(member_ended().into());
                }
                // Becoming a guest, or ceasing to be one, changes which channels exist for them.
                if (role == Role::Guest) != (self.actor.role == Role::Guest) {
                    return Err(Ended::Reload);
                }
                self.actor.role = role;
                self.guest_expires_at = (role == Role::Guest).then_some(guest_expires_at).flatten();
            }
            _ => {}
        }
        Ok(())
    }

    /// Sends [`Signal::Presence`] (`Active`) to a guest for any currently active member of
    /// `channel` that this connection hasn't already learned is active.
    async fn announce_new_peers(&mut self, app: &App, channel: ChannelId) -> Result<(), Ended> {
        if self.actor.role != Role::Guest {
            return Ok(());
        }
        for member in app.presence.active_in_channel(self.actor.workspace, channel).await? {
            if member != self.actor.member && self.known_active.insert(member) {
                self.send(&ServerFrame::Signal { signal: Signal::Presence { member, presence: Presence::Active } }).await?;
            }
        }
        Ok(())
    }

    /// Updates `known_active` for a guest after leaving a channel without emitting extra frames,
    /// so rejoining a channel with a former peer announces them again if they are active.
    async fn refresh_known_active(&mut self, app: &App) -> Result<(), Ended> {
        if self.actor.role != Role::Guest {
            return Ok(());
        }
        self.known_active = app.presence.active(&self.actor, &self.channels).await?.into_iter().collect();
        Ok(())
    }

    /// Reconciles a guest's visible active peers after catching up from a lagged broadcast feed.
    async fn sync_guest_peers(&mut self, app: &App) -> Result<(), Ended> {
        if self.actor.role != Role::Guest {
            return Ok(());
        }
        let active: HashSet<MemberId> = app.presence.active(&self.actor, &self.channels).await?.into_iter().collect();
        for &member in &active {
            if member != self.actor.member && !self.known_active.contains(&member) {
                self.send(&ServerFrame::Signal { signal: Signal::Presence { member, presence: Presence::Active } }).await?;
            }
        }
        self.known_active = active;
        Ok(())
    }

    /// The one place that decides whether this connection may see an event or signal.
    fn may_see(&self, target: &Target) -> bool {
        match target {
            Target::Event(Audience::Workspace) => true,
            Target::Event(Audience::Regulars) => self.actor.role > Role::Guest,
            Target::Event(Audience::Channel(id)) | Target::Signal(SignalAudience::Channel { channel: id }) => self.channels.contains(id),
            Target::Event(Audience::Outsiders(id)) => self.actor.role > Role::Guest && !self.channels.contains(id),
            Target::Event(Audience::Member(id)) | Target::Signal(SignalAudience::Member { member: id }) => *id == self.actor.member,
            Target::Event(Audience::List(id)) => self.lists.contains(id),
            Target::Signal(SignalAudience::Peers { member, channels }) => {
                self.actor.role > Role::Guest || *member == self.actor.member || channels.iter().any(|id| self.channels.contains(id))
            }
        }
    }

    /// Suppresses legacy `Audience::Workspace` `MemberUpdated` broadcasts for guests.
    fn is_hidden_workspace_member(&self, item: &Item) -> bool {
        self.actor.role == Role::Guest
            && matches!(item.target, Target::Event(Audience::Workspace))
            && matches!(item.kind, ItemKind::Event(_, Effect::Member { id, .. }) if id != self.actor.member)
    }

    /// Processes one inbound [`ClientFrame`] from the WebSocket.
    async fn handle(&mut self, app: &App, frame: ClientFrame) -> Result<(), Ended> {
        if self.is_expired(app.now()) {
            return Err(member_ended().into());
        }
        match frame {
            ClientFrame::Hello { .. } => return Err(ApiError::invalid("You've already said hello.").into()),
            ClientFrame::Ping => self.send(&ServerFrame::Pong).await?,
            ClientFrame::Typing { channel, thread } => {
                if self.actor.is_bot() && !self.actor.has_scope(BotScope::MessagesWrite) {
                    return Ok(());
                }
                let soon = self.typed.is_some_and(|at| at.elapsed() < TYPING_GAP);
                if !soon && self.channels.contains(&channel) {
                    self.typed = Some(Instant::now());
                    let member = self.actor.member;
                    let signal = Signal::Typing { channel, thread, member };
                    app.bus
                        .publish(Notice::Signal {
                            workspace: self.actor.workspace,
                            audience: SignalAudience::Channel { channel },
                            skip_member: Some(member),
                            skip_connection: None,
                            version: None,
                            signal,
                        })
                        .await;
                }
            }
            ClientFrame::Presence { presence } => {
                if self.actor.is_bot() {
                    return Ok(());
                }
                let active = presence == Presence::Active;
                let current = self.presence_pending.unwrap_or(self.presence_applied);
                if active == current {
                    return Ok(());
                }
                // Flipping back to what's already stored cancels any queued write.
                if active == self.presence_applied {
                    self.presence_pending = None;
                    return Ok(());
                }
                let remaining = self.presence_written_at.and_then(|at| app.presence.change_gap().checked_sub(at.elapsed()));
                if remaining.is_some_and(|wait| !wait.is_zero()) {
                    // Inside the limit window: keep the newest state so it applies when the window ends.
                    self.presence_pending = Some(active);
                } else {
                    self.apply_presence(app, active).await?;
                }
            }
        }
        Ok(())
    }

    /// Writes a connection's `active` change to Postgres and starts the next rate-limit window.
    async fn apply_presence(&mut self, app: &App, active: bool) -> Result<(), Ended> {
        if self.is_expired(app.now()) {
            return Err(member_ended().into());
        }
        app.presence.set_active(self.id, self.actor.workspace, self.actor.member, active).await?;
        self.presence_applied = active;
        self.presence_written_at = Some(Instant::now());
        self.presence_pending = None;
        Ok(())
    }

    /// Ends the connection once its session or bot token ends or the member loses access to this
    /// workspace, and reconciles cached guest end dates or bot scopes from Postgres.
    async fn check_session(&mut self, db: &PgPool, now: Timestamp) -> Result<(), Ended> {
        let now_sql = jiff_sqlx::Timestamp::from(now);
        match self.actor.auth {
            ActorAuth::Session(signed_in) => {
                let (session_alive, role, guest_expires_at): (bool, Option<Role>, Option<jiff_sqlx::Timestamp>) = sqlx::query_as(
                    "select exists(select from sessions where id = $1 and expires_at > $4),
                            m.role,
                            m.guest_expires_at
                       from (select 1) as probe
                       left join members m
                         on m.workspace_id = $2
                        and m.id = $3
                        and not m.is_bot
                        and m.deactivated_at is null
                        and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)",
                )
                .bind(signed_in.session)
                .bind(self.actor.workspace)
                .bind(self.actor.member)
                .bind(now_sql)
                .fetch_one(db)
                .await?;
                if !session_alive {
                    return Err(session_ended().into());
                }
                let Some(role) = role else {
                    return Err(member_ended().into());
                };
                if self.registered && (role == Role::Guest) != (self.actor.role == Role::Guest) {
                    return Err(Ended::Reload);
                }
                self.actor.role = role;
                self.guest_expires_at = (role == Role::Guest).then_some(guest_expires_at.map(|t| t.to_jiff())).flatten();
                Ok(())
            }
            ActorAuth::Bot(bot) => {
                let found: Option<(bool, bool, Vec<String>)> = sqlx::query_as(
                    "select bt.revoked_at is null,
                            a.disabled_at is null and m.deactivated_at is null and m.is_bot,
                            a.scopes
                       from bot_tokens bt
                       join apps a on a.id = bt.app_id
                       join members m on m.id = a.bot_member_id
                      where bt.id = $1 and a.id = $2 and a.workspace_id = $3 and m.id = $4",
                )
                .bind(bot.token)
                .bind(bot.app)
                .bind(self.actor.workspace)
                .bind(self.actor.member)
                .fetch_optional(db)
                .await?;
                let Some((token_alive, app_enabled, live_scopes)) = found else {
                    return Err(bot_token_ended().into());
                };
                if !token_alive {
                    return Err(bot_token_ended().into());
                }
                if !app_enabled {
                    return Err(app_disabled().into());
                }
                let live_scopes = BotScopes::from_strings(&live_scopes);
                if live_scopes != bot.scopes {
                    return Err(Ended::Reload);
                }
                Ok(())
            }
        }
    }

    /// The client's next frame. Dropping this before it finishes loses nothing.
    async fn receive(&mut self) -> Result<ClientFrame, Ended> {
        loop {
            match self.socket.recv().await {
                Some(Ok(Frame::Text(text))) => {
                    return serde_json::from_str(&text)
                        .map_err(|e| ApiError::invalid(format!("That frame made no sense: {}", rpc::explain(&e))).into());
                }
                Some(Ok(Frame::Ping(_) | Frame::Pong(_))) => {}
                Some(Ok(Frame::Binary(_))) => return Err(ApiError::invalid("Frames are text.").into()),
                Some(Ok(Frame::Close(_)) | Err(_)) | None => return Err(Ended::Gone),
            }
        }
    }

    /// Serialises and sends one [`ServerFrame`] to the client.
    async fn send(&mut self, frame: &ServerFrame) -> Result<(), Ended> {
        self.send_text(to_frame(frame)?).await
    }

    /// Writes a pre-serialised JSON text frame with a timeout so slow clients do not stall tasks.
    async fn send_text(&mut self, text: Utf8Bytes) -> Result<(), Ended> {
        match time::timeout(PATIENCE, self.socket.send(Frame::Text(text))).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(Ended::Gone),
            Err(_) => {
                self.metrics.record_gateway_slow_client_dropped();
                Err(Ended::Gone)
            }
        }
    }

    /// Sends a last frame and closes the connection, whether or not the client is still there.
    async fn say_goodbye(mut self, frame: &ServerFrame) {
        if self.send(frame).await.is_ok() {
            let _ = time::timeout(PATIENCE, self.socket.send(Frame::Close(None))).await;
        }
    }

    /// Sends RFC 6455 close code `1001` (`Going Away`) during graceful drain so clients reconnect
    /// and resume from their last event sequence without forcing a full reload.
    async fn say_draining(mut self) {
        let close = CloseFrame { code: close_code::AWAY, reason: Utf8Bytes::from_static("server shutting down") };
        let _ = time::timeout(PATIENCE, self.socket.send(Frame::Close(Some(close)))).await;
    }
}

/// Reports whether a replayed event is a [`Event::MemberUpdated`] for someone outside
/// `visible_peers` (such as a pre-change `workspace` event or a `member` event logged before the
/// guest lost their last shared channel with that person).
fn is_hidden_member_update(event: &Logged, visible_peers: &HashSet<MemberId>) -> bool {
    if event.audience != "workspace" && event.audience != "member" {
        return false;
    }
    matches!(serde_json::from_str::<Event>(&event.payload), Ok(Event::MemberUpdated { member }) if !visible_peers.contains(&member.id))
}

/// Reports whether a replayed event is a broad `regulars`/`outsiders` [`Event::ListRemoved`] for
/// a list the member still has access to (through ownership or another share).
fn is_suppressed_list_removed(event: &Logged, visible_lists: &HashSet<ListId>) -> bool {
    if event.audience != "regulars" && event.audience != "outsiders" {
        return false;
    }
    matches!(serde_json::from_str::<Event>(&event.payload), Ok(Event::ListRemoved { list }) if visible_lists.contains(&list))
}

/// Returns the canvas whose title and owner a [`Event::CanvasUpdated`] shows, or `None` for any
/// other event.
fn updated_canvas(event: &Logged) -> Option<CanvasId> {
    // Read the tag first, so replay decodes only the few events that need it.
    if event_tag(&event.payload) != Some("canvas_updated") {
        return None;
    }
    match serde_json::from_str(&event.payload) {
        Ok(Event::CanvasUpdated { canvas }) => Some(canvas.id),
        _ => None,
    }
}

/// Serialises a [`ServerFrame`] to a WebSocket UTF-8 text payload.
fn to_frame(frame: &ServerFrame) -> Result<Utf8Bytes> {
    Ok(serde_json::to_string(frame).context("couldn't write a frame as JSON")?.into())
}
