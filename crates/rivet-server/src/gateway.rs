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
use axum::extract::ws::{Message as Frame, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use jiff::Timestamp;
use rivet_core::event::{ClientFrame, ServerFrame, Signal};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, ErrorCode, Event, EventSeq, MemberId, SessionId, WorkspaceId};
use sqlx::PgPool;
use tokio::sync::{Notify, broadcast, watch};
use tokio::time::{self, Instant, MissedTickBehavior};
use uuid::Uuid;

use crate::auth::Actor;
use crate::bus::{Bus, Notice};
use crate::change::Audience;
use crate::{App, Error, Result, members, rpc};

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
}

/// Watches whether a session has been ended, and cleans up the hub entry when dropped.
struct SessionWatch {
    /// Owning hub whose `sessions` map this guard cleans up on drop.
    hub: Arc<Hub>,
    /// The session ID being watched.
    session: SessionId,
    /// Level-triggered receiver: becomes `true` once the session ends, even before `wait_ended` is polled.
    ended: watch::Receiver<bool>,
}

impl SessionWatch {
    /// Resolves once the session has ended.
    async fn wait_ended(&mut self) {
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

/// One workspace's events, as they happen. It stops when the last connection lets go of it.
#[derive(Debug)]
struct Feed {
    /// Broadcast channel carrying pre-serialised frames to every connection in the workspace.
    items: broadcast::Sender<Item>,
    /// Woken when the log may have grown.
    grew: Arc<Notify>,
}

/// Something to pass to the connections that may see it.
#[derive(Clone, Debug)]
struct Item {
    /// Who is allowed to receive this item.
    audience: Audience,
    /// Whether this item is a durable log event or an ephemeral signal.
    kind: ItemKind,
    /// A whole [`ServerFrame`], as JSON.
    frame: Utf8Bytes,
}

/// Distinguishes durable workspace log events from ephemeral signals.
#[derive(Clone, Debug)]
enum ItemKind {
    /// An event, at its position.
    Event(EventSeq, Effect),
    /// A signal from this member, who needn't be told.
    Signal(MemberId),
}

/// What an event changes about who sees what.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    /// Membership and permissions did not change.
    Nothing,
    /// The member joined this channel.
    Joined(ChannelId),
    /// The member left this channel.
    Left(ChannelId),
    /// This channel was deleted.
    Deleted(ChannelId),
    /// A member's role, or whether they're still here, may have changed.
    Member {
        /// Which member changed.
        id: MemberId,
        /// Their updated workspace role.
        role: Role,
        /// Whether they were deactivated.
        deactivated: bool,
    },
}

impl Hub {
    /// A hub with nobody connected.
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self { db, feeds: Mutex::default(), sessions: Mutex::default() }
    }

    /// Registers a gateway connection for `session` so it wakes if that session is ended.
    fn watch_session(self: &Arc<Self>, session: SessionId) -> SessionWatch {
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
        let feed = Arc::new(Feed { items: broadcast::Sender::new(BACKLOG), grew: Arc::default() });
        feeds.insert(workspace, Arc::downgrade(&feed));
        tokio::spawn(follow(self.db.clone(), workspace, seq, Arc::downgrade(&feed), Arc::clone(&feed.grew)));
        Ok(feed)
    }

    /// The feed of a workspace, if anyone's connected to it.
    fn existing(&self, workspace: WorkspaceId) -> Option<Arc<Feed>> {
        self.feeds.lock().expect("the feeds lock is never poisoned").get(&workspace)?.upgrade()
    }
}

/// Passes what the bus says to the feeds it concerns, for as long as the server runs.
pub async fn listen(bus: Bus, hub: Arc<Hub>) {
    let mut notices = bus.listen();
    loop {
        match notices.recv().await {
            Ok(Notice::Grew { workspace }) => {
                if let Some(feed) = hub.existing(workspace) {
                    feed.grew.notify_one();
                }
            }
            Ok(Notice::Signal { workspace, audience, from, signal }) => {
                if let Some(feed) = hub.existing(workspace) {
                    match to_frame(&ServerFrame::Signal { signal }) {
                        Ok(frame) => drop(feed.items.send(Item { audience, kind: ItemKind::Signal(from), frame })),
                        Err(error) => tracing::error!(%error, "couldn't pass on a signal"),
                    }
                }
            }
            Ok(Notice::SessionsEnded { sessions }) => hub.end_sessions(&sessions),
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
        // Channels have most of the events, and those never change who sees what.
        let effect = if matches!(audience, Audience::Channel(_)) { Effect::Nothing } else { effect(&self.payload) };
        Item { audience, kind: ItemKind::Event(self.seq, effect), frame: self.frame() }
    }

    /// The event as a [`ServerFrame::Event`], without reading it and writing it again.
    fn frame(&self) -> Utf8Bytes {
        format!(r#"{{"type":"event","seq":{},"event":{}}}"#, self.seq, self.payload).into()
    }
}

/// Inspects an event's JSON payload for changes to channel membership or member roles.
fn effect(payload: &str) -> Effect {
    match serde_json::from_str(payload) {
        Ok(Event::ChannelJoined { entry }) => Effect::Joined(entry.channel.id),
        Ok(Event::ChannelLeft { channel }) => Effect::Left(channel),
        Ok(Event::ChannelDeleted { channel }) => Effect::Deleted(channel),
        Ok(Event::MemberUpdated { member }) => Effect::Member { id: member.id, role: member.role, deactivated: member.deactivated },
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
    upgrade.max_message_size(MAX_FRAME).on_upgrade(move |socket| async move {
        let mut connection = Connection { socket, actor, channels: HashSet::new(), seq: EventSeq::ZERO, typed: None };
        match connection.run(&app).await {
            Ok(()) => {}
            Err(Ended::Gone) => tracing::debug!(member = %actor.member, "a client went away"),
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

/// One client's WebSocket.
struct Connection {
    /// Underlying Axum WebSocket stream.
    socket: WebSocket,
    /// Authenticated workspace member and session behind this socket.
    actor: Actor,
    /// The channels the member is in, kept in step with the events sent.
    channels: HashSet<ChannelId>,
    /// The last event sent, or skipped because the member may not see it.
    seq: EventSeq,
    /// When the member was last passed on as typing.
    typed: Option<Instant>,
}

impl Connection {
    /// Serves the client until the socket or the session ends.
    async fn run(&mut self, app: &App) -> Result<(), Ended> {
        // Watch before checking the database so an end-session notice arriving during the upgrade
        // handshake cannot be missed.
        let mut session_watch = app.hub.watch_session(self.actor.signed_in.session);
        self.check_session(&app.db, app.now()).await?;

        // Ending the session drops `serve` wherever it waits: for the hello, in the replay, or on a
        // slow client. `biased` looks at the session first each time there's something to do.
        tokio::select! {
            biased;
            () = session_watch.wait_ended() => Err(session_ended().into()),
            result = self.serve(app) => result,
        }
    }

    /// Runs the handshake, sends missed events, then passes on live ones until the socket closes.
    async fn serve(&mut self, app: &App) -> Result<(), Ended> {
        let hello = time::timeout(PATIENCE, self.receive()).await.map_err(|_| Ended::Gone)??;
        let ClientFrame::Hello { seq } = hello else {
            return Err(ApiError::invalid("Say hello first.").into());
        };
        self.seq = seq;

        let feed = app.hub.feed(self.actor.workspace).await?;
        // Listen before catching up, so there's no gap between the two.
        let mut items = feed.items.subscribe();
        self.catch_up(app).await?;
        self.send(&ServerFrame::Ready { seq: self.seq, active: Vec::new() }).await?;

        let mut check_up = time::interval(CHECK_UP);
        check_up.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard_from = Instant::now();
        loop {
            tokio::select! {
                item = items.recv() => match item {
                    Ok(item) => self.pass_on(item).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => self.catch_up(app).await?,
                    Err(broadcast::error::RecvError::Closed) => return Err(Ended::Gone),
                },
                frame = self.receive() => {
                    heard_from = Instant::now();
                    self.handle(app, frame?).await?;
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
        let (now, role, channels, oldest): (EventSeq, Role, Vec<ChannelId>, Option<EventSeq>) = sqlx::query_as(
            "select w.event_seq, m.role, array(select channel_id from channel_members where member_id = m.id),
                    (select min(seq) from events where workspace_id = w.id)
               from workspaces w join members m on m.workspace_id = w.id
              where w.id = $1 and m.id = $2",
        )
        .bind(self.actor.workspace)
        .bind(self.actor.member)
        .fetch_one(&mut *tx)
        .await?;
        self.actor.role = role;
        self.channels = channels.into_iter().collect();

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
        let missed: Vec<Logged> = sqlx::query_as(
            "select seq, audience, audience_id, payload::text as payload from events
              where workspace_id = $1 and seq > $2 and seq <= $3
                and (audience = 'workspace'
                     or (audience = 'regulars' and $4)
                     or (audience = 'member' and audience_id = $5)
                     or (audience = 'channel' and exists(select from channel_members where channel_id = audience_id and member_id = $5))
                     or (audience = 'outsiders' and $4
                         and not exists(select from channel_members where channel_id = audience_id and member_id = $5)))
              order by seq limit $6",
        )
        .bind(self.actor.workspace)
        .bind(self.seq)
        .bind(now)
        .bind(role > Role::Guest)
        .bind(self.actor.member)
        .bind(MAX_REPLAY + 1)
        .fetch_all(&mut *tx)
        .await?;
        // Release the database connection before awaiting WebSocket writes to the client.
        tx.commit().await?;

        if missed.len() > MAX_REPLAY as usize {
            return Err(Ended::Reload);
        }
        for event in missed {
            if let Some(peers) = &visible_peers
                && is_hidden_member_update(&event, peers)
            {
                continue;
            }
            self.send_text(event.frame()).await?;
        }
        self.seq = now;
        Ok(())
    }

    /// Sends an item if the member may see it, and takes note of what it changes.
    async fn pass_on(&mut self, item: Item) -> Result<(), Ended> {
        let wanted = match item.kind {
            // Already sent while catching up.
            ItemKind::Event(seq, _) if seq <= self.seq => return Ok(()),
            ItemKind::Event(..) => true,
            ItemKind::Signal(from) => from != self.actor.member,
        };
        let visible = self.may_see(item.audience) && !self.is_hidden_workspace_member(&item);
        if wanted && visible {
            self.send_text(item.frame).await?;
        }
        let ItemKind::Event(seq, effect) = item.kind else { return Ok(()) };
        self.seq = seq;
        match effect {
            Effect::Joined(channel) if item.audience == Audience::Member(self.actor.member) => drop(self.channels.insert(channel)),
            Effect::Left(channel) if item.audience == Audience::Member(self.actor.member) => drop(self.channels.remove(&channel)),
            Effect::Deleted(channel) if visible => drop(self.channels.remove(&channel)),
            Effect::Member { id, role, deactivated } if id == self.actor.member => {
                if deactivated {
                    return Err(ApiError::forbidden("You're no longer a member of this workspace.").into());
                }
                // Becoming a guest, or ceasing to be one, changes which channels exist for them.
                if (role == Role::Guest) != (self.actor.role == Role::Guest) {
                    return Err(Ended::Reload);
                }
                self.actor.role = role;
            }
            _ => {}
        }
        Ok(())
    }

    /// Reports whether this connection's member is permitted to see an item with `audience`.
    fn may_see(&self, audience: Audience) -> bool {
        match audience {
            Audience::Workspace => true,
            Audience::Regulars => self.actor.role > Role::Guest,
            Audience::Channel(id) => self.channels.contains(&id),
            Audience::Outsiders(id) => self.actor.role > Role::Guest && !self.channels.contains(&id),
            Audience::Member(id) => id == self.actor.member,
        }
    }

    /// Suppresses legacy `Audience::Workspace` `MemberUpdated` broadcasts for guests.
    fn is_hidden_workspace_member(&self, item: &Item) -> bool {
        self.actor.role == Role::Guest
            && item.audience == Audience::Workspace
            && matches!(item.kind, ItemKind::Event(_, Effect::Member { id, .. }) if id != self.actor.member)
    }

    /// Processes one inbound [`ClientFrame`] from the WebSocket.
    async fn handle(&mut self, app: &App, frame: ClientFrame) -> Result<(), Ended> {
        match frame {
            ClientFrame::Hello { .. } => return Err(ApiError::invalid("You've already said hello.").into()),
            ClientFrame::Ping => self.send(&ServerFrame::Pong).await?,
            ClientFrame::Typing { channel, thread } => {
                let soon = self.typed.is_some_and(|at| at.elapsed() < TYPING_GAP);
                if !soon && self.channels.contains(&channel) {
                    self.typed = Some(Instant::now());
                    let member = self.actor.member;
                    let signal = Signal::Typing { channel, thread, member };
                    let audience = Audience::Channel(channel);
                    app.bus.publish(Notice::Signal { workspace: self.actor.workspace, audience, from: member, signal }).await;
                }
            }
            ClientFrame::Presence { .. } => {}
        }
        Ok(())
    }

    /// Ends the connection once its session has: after signing out, say.
    async fn check_session(&mut self, db: &PgPool, now: Timestamp) -> Result<(), Ended> {
        let alive: bool = sqlx::query_scalar("select exists(select from sessions where id = $1 and expires_at > $2)")
            .bind(self.actor.signed_in.session)
            .bind(jiff_sqlx::Timestamp::from(now))
            .fetch_one(db)
            .await?;
        if alive { Ok(()) } else { Err(session_ended().into()) }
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
            Ok(Err(_)) | Err(_) => Err(Ended::Gone),
        }
    }

    /// Sends a last frame and closes the connection, whether or not the client is still there.
    async fn say_goodbye(mut self, frame: &ServerFrame) {
        if self.send(frame).await.is_ok() {
            let _ = time::timeout(PATIENCE, self.socket.send(Frame::Close(None))).await;
        }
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

/// Serialises a [`ServerFrame`] to a WebSocket UTF-8 text payload.
fn to_frame(frame: &ServerFrame) -> Result<Utf8Bytes> {
    Ok(serde_json::to_string(frame).context("couldn't write a frame as JSON")?.into())
}
