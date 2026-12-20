//! Carries notices between servers.
//!
//! Nothing here has to arrive. A lost [`Notice::Grew`] only delays events until the gateway next
//! looks at the log by itself, and a lost [`Notice::Signal`] was about a moment that has passed.

use std::time::Duration;

use futures_util::StreamExt as _;
use redis::AsyncCommands as _;
use redis::aio::ConnectionManager;
use rivet_core::canvas::CanvasCursor;
use rivet_core::event::Signal;
use rivet_core::{BotAppId, BotTokenId, CanvasId, ChannelId, MemberId, SessionId, WorkspaceId};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

/// The Redis channel every server listens to.
const CHANNEL: &str = "rivet:notices";
/// How many notices may wait for a slow listener before it misses some.
const BACKLOG: usize = 4096;
/// How long to wait before connecting to Redis again.
const RETRY: Duration = Duration::from_secs(1);

/// Who may receive a live [`Signal`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignalAudience {
    /// Members of this channel.
    Channel {
        /// The channel.
        channel: ChannelId,
    },
    /// Everyone in the workspace, except guests who share no channel with `member`.
    Peers {
        /// Whose state changed; they always see it on their own devices.
        member: MemberId,
        /// The channels that member is in, so a guest in any of them sees it too.
        channels: Vec<ChannelId>,
    },
    /// Exactly one member on all of their open connections, never any other member or bot.
    Member {
        /// The sole recipient member.
        member: MemberId,
    },
}

/// Kind of ephemeral viewer presence notice for a live canvas session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasViewerNotice {
    /// A connection opened the canvas; other servers reply with [`Self::Present`] for local viewers.
    Join,
    /// Heartbeat or reply announcing that a connection is currently viewing the canvas.
    Present,
    /// A connection closed the canvas.
    Leave,
}

/// Something for every server to know.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notice {
    /// A workspace's log has new events.
    Grew {
        /// Which workspace.
        workspace: WorkspaceId,
    },
    /// Something is happening right now, for clients to know.
    Signal {
        /// The workspace it's in.
        workspace: WorkspaceId,
        /// Who may know.
        audience: SignalAudience,
        /// A member whose own devices aren't told, such as someone typing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_member: Option<MemberId>,
        /// One connection that isn't told, such as the one that just received `Ready`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_connection: Option<Uuid>,
        /// Monotonic order for presence signals, so an older notice never overwrites a newer one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<i64>,
        /// What it is.
        signal: Signal,
    },
    /// These sessions have ended, so any open gateway connections using them should close.
    SessionsEnded {
        /// The ended session IDs.
        sessions: Vec<SessionId>,
    },
    /// A member lost access to one workspace, so open gateway connections for them there should
    /// close without touching their other workspaces or sessions.
    MemberEnded {
        /// The workspace they lost access to.
        workspace: WorkspaceId,
        /// The deactivated or departed member.
        member: MemberId,
    },
    /// One scoped bot token was revoked, so open gateway connections using it should close at once.
    BotTokenEnded {
        /// The revoked bot token ID.
        token: BotTokenId,
    },
    /// A workspace app's scopes changed, so open gateway connections for that app should reload.
    BotAppUpdated {
        /// The updated app ID.
        app: BotAppId,
    },
    /// A canvas's per-canvas operation log grew; wake live canvas feeds on every server.
    CanvasGrew {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Canvas whose log grew.
        canvas: CanvasId,
    },
    /// Ephemeral collaborator cursor movement on an open canvas. Never stored.
    CanvasCursor {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Target canvas.
        canvas: CanvasId,
        /// Collaborator who moved their cursor.
        member: MemberId,
        /// Sending socket ID, skipped so the sender does not receive its own cursor back.
        skip_connection: Uuid,
        /// New cursor position, or `None` when cleared.
        cursor: Option<CanvasCursor>,
    },
    /// Ephemeral viewer arrival, heartbeat, or departure on an open canvas. Never stored.
    CanvasViewer {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Target canvas.
        canvas: CanvasId,
        /// Viewing member.
        member: MemberId,
        /// Socket identifier so multiple tabs from one member track cleanly.
        connection: Uuid,
        /// Arrival, heartbeat/reply, or departure.
        kind: CanvasViewerNotice,
    },
    /// A canvas was deleted or its shares changed; live sockets must re-verify access at once.
    CanvasAccessChanged {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Affected canvas.
        canvas: CanvasId,
    },
    /// A channel's membership, privacy, archive state, or existence changed; live canvas sockets
    /// in that workspace must re-verify access at once.
    CanvasChannelChanged {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Affected channel.
        channel: ChannelId,
    },
    /// A member's workspace role or guest expiry changed; live canvas sockets for that member must
    /// re-verify access at once.
    CanvasMemberAccessChanged {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Affected member.
        member: MemberId,
    },
    /// Comments on a canvas were added or updated.
    CanvasCommentsChanged {
        /// Owning workspace.
        workspace: WorkspaceId,
        /// Affected canvas.
        canvas: CanvasId,
    },
}

/// Reaches every server, this one included. Clones are cheap and share a connection.
#[derive(Clone, Debug)]
pub struct Bus {
    /// What this server has heard.
    heard: broadcast::Sender<Notice>,
    /// Where to publish. `None` when this server is the only one.
    redis: Option<ConnectionManager>,
}

impl Bus {
    /// A bus for a server on its own.
    #[must_use]
    pub fn local() -> Self {
        Self { heard: broadcast::Sender::new(BACKLOG), redis: None }
    }

    /// A bus shared with every server that uses the same Redis.
    ///
    /// # Errors
    ///
    /// When Redis can't be reached. Once it has been, later failures are retried.
    pub async fn redis(url: &str) -> redis::RedisResult<Self> {
        let client = redis::Client::open(url)?;
        let heard = broadcast::Sender::new(BACKLOG);
        let redis = ConnectionManager::new(client.clone()).await?;
        tokio::spawn(hear(client, heard.clone()));
        Ok(Self { heard, redis: Some(redis) })
    }

    /// Sends a notice to every server.
    pub async fn publish(&self, notice: Notice) {
        if let Some(redis) = &self.redis {
            let sent = match serde_json::to_string(&notice) {
                Ok(json) => redis.clone().publish::<_, _, ()>(CHANNEL, json).await.map_err(anyhow::Error::from),
                Err(error) => Err(error.into()),
            };
            match sent {
                // It comes back to this server as it does to the others.
                Ok(()) => return,
                Err(error) => tracing::warn!(%error, "couldn't reach the other servers"),
            }
        }
        // Nobody listening is fine.
        let _ = self.heard.send(notice);
    }

    /// Every notice from now on.
    #[must_use]
    pub fn listen(&self) -> broadcast::Receiver<Notice> {
        self.heard.subscribe()
    }

    /// A shared handle to Redis, when this bus is backed by one.
    #[must_use]
    pub fn redis_connection(&self) -> Option<ConnectionManager> {
        self.redis.clone()
    }
}

/// Passes on what Redis says for as long as anyone holds the bus, connecting again when it breaks.
async fn hear(client: redis::Client, heard: broadcast::Sender<Notice>) {
    loop {
        if let Err(error) = hear_until_it_breaks(&client, &heard).await {
            tracing::warn!(%error, "lost the connection to Redis");
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Passes on what Redis says over one connection. It returns `Ok` when Redis closes the connection.
///
/// # Errors
///
/// When Redis can't be reached or refuses the subscription.
async fn hear_until_it_breaks(client: &redis::Client, heard: &broadcast::Sender<Notice>) -> redis::RedisResult<()> {
    let mut pubsub = client.get_async_pubsub().await?;
    pubsub.subscribe(CHANNEL).await?;
    let mut messages = pubsub.on_message();
    while let Some(message) = messages.next().await {
        match serde_json::from_slice(message.get_payload_bytes()) {
            Ok(notice) => drop(heard.send(notice)),
            // A newer server may say things this one doesn't know, while they're being replaced.
            Err(error) => tracing::debug!(%error, "didn't understand a notice"),
        }
    }
    Ok(())
}
