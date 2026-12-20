//! Changes a workspace: rows and the log of events, in one transaction.
//!
//! Every write to a workspace's data goes through a [`Change`], which holds the workspace's row
//! locked until it commits. That makes changes to one workspace happen one at a time, so:
//!
//! - events get their positions in the order they're committed. Someone reading the log never sees
//!   position 8 and later finds a 7 that wasn't there before;
//! - what a change checks, such as whether a channel is archived, stays true while it runs;
//! - two changes can't deadlock.
//!
//! The price is that nothing slow may happen between [`Change::begin`] and [`Change::commit`]: no
//! network, no hashing. Do that first.
//!
//! Use [`Change::db`] for every query in between, never `app.db`. Taking a second connection while
//! holding one can leave every request waiting for a connection that only another could give back.
//!
//! # Exceptions
//!
//! Four subsystems write outside [`Change`]:
//! - **Presence** (`presence.rs`): live connection heartbeats and idle updates write directly
//!   without locking the workspace (manual `away` via `presence.set` still uses [`Change`]).
//! - **File sweep** (`files.rs`): removes expired unshared uploads across workspaces with per-row
//!   locks; nobody sees an unshared upload expire.
//! - **Link preview worker** (`links/`): manages its private fetch queue, cache, and images with
//!   row leases; attaching a finished preview to a message still uses [`Change`].
//! - **Live canvas edits** (`canvases/`): high-frequency CRDT keystrokes, history checkpoints,
//!   and block comments lock only that canvas's own row (`select ... from
//!   canvases where id = $1 for no key update`) and append to the per-canvas `canvas_ops` log so
//!   collaborative typing never stalls the workspace lock or floods the workspace `events` log.
//!   Canvas metadata changes (create, rename, duplicate, share, restore, delete) still use [`Change`].

use std::sync::Arc;

use anyhow::Context as _;
use jiff::Timestamp;
use rivet_core::{ApiError, ChannelId, Event, EventSeq, ListId, MemberId, WorkspaceId};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::auth::Actor;
use crate::bus::{Bus, Notice};
use crate::metrics::Metrics;
use crate::{App, Result};

/// Who may know about an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Audience {
    /// Everyone in the workspace.
    Workspace,
    /// Everyone but guests, who don't get to know about public channels.
    Regulars,
    /// Those in the channel when it's sent.
    Channel(ChannelId),
    /// Everyone but guests who isn't in the channel. Used when a public channel goes private.
    Outsiders(ChannelId),
    /// One member, on all their devices.
    Member(MemberId),
    /// Everyone who currently has read access to this work-tracking list.
    List(ListId),
}

impl Audience {
    /// The two columns it's stored in.
    fn columns(self) -> (&'static str, Option<Uuid>) {
        match self {
            Self::Workspace => ("workspace", None),
            Self::Regulars => ("regulars", None),
            Self::Channel(id) => ("channel", Some(id.0)),
            Self::Outsiders(id) => ("outsiders", Some(id.0)),
            Self::Member(id) => ("member", Some(id.0)),
            Self::List(id) => ("list", Some(id.0)),
        }
    }

    /// Reads what [`columns`](Self::columns) wrote.
    pub(crate) fn from_columns(kind: &str, id: Option<Uuid>) -> Option<Self> {
        match (kind, id) {
            ("workspace", None) => Some(Self::Workspace),
            ("regulars", None) => Some(Self::Regulars),
            ("channel", Some(id)) => Some(Self::Channel(ChannelId(id))),
            ("outsiders", Some(id)) => Some(Self::Outsiders(ChannelId(id))),
            ("member", Some(id)) => Some(Self::Member(MemberId(id))),
            ("list", Some(id)) => Some(Self::List(ListId(id))),
            _ => None,
        }
    }
}

/// A transaction that changes one workspace. Dropping it without [`commit`](Self::commit) undoes
/// everything.
#[derive(Debug)]
pub struct Change {
    /// The open transaction. It holds the workspace's lock, and sqlx undoes it if this is dropped.
    /// `'static` means that it owns its connection instead of borrowing one.
    tx: Transaction<'static, Postgres>,
    /// Tells every server to look at the log, after the commit.
    bus: Bus,
    /// Records durable events published when this change commits.
    metrics: Arc<Metrics>,
    /// The workspace that changes.
    workspace: WorkspaceId,
    /// Log position when this change began, used to count events published on commit.
    initial_seq: EventSeq,
    /// The position of the last event in the log, counting those logged here.
    seq: EventSeq,
    /// Timestamp from `app.now()` stamped on events logged by this change.
    now: Timestamp,
    /// Earlier workspaces flushed in strictly ascending ID order before [`Self::advance_workspace`],
    /// paired with the number of events they logged. Empty for single-workspace changes.
    completed: Vec<(WorkspaceId, u64)>,
}

impl Change {
    /// Starts changing a workspace on behalf of `actor`, once any change already under way has
    /// finished, and re-reads `actor` inside the lock so a concurrent role change, deactivation,
    /// or guest expiry cannot be skipped.
    ///
    /// # Errors
    ///
    /// When the workspace doesn't exist, or when `actor` is no longer an active member of it.
    pub async fn begin(app: &App, actor: Actor) -> Result<(Self, Actor)> {
        let mut change = Self::within(app, app.begin_db().await?, actor.workspace).await?;
        let actor = actor.refresh(change.db(), app.now()).await?;
        Ok((change, actor))
    }

    /// Starts changing a workspace for a background task (such as thumbnail generation) that has
    /// no calling [`Actor`].
    ///
    /// # Errors
    ///
    /// When there's no such workspace.
    pub async fn begin_background(app: &App, workspace: WorkspaceId) -> Result<Self> {
        Self::within(app, app.begin_db().await?, workspace).await
    }

    /// Starts changing a workspace if no other change holds its lock right now.
    ///
    /// Returns `None` when the workspace doesn't exist or another change is already running on it,
    /// so background tasks never block behind live traffic or collide across servers.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn try_begin(app: &App, workspace: WorkspaceId) -> Result<Option<Self>> {
        let mut tx = app.begin_db().await?;
        let seq = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update skip locked")
            .bind(workspace)
            .fetch_optional(&mut *tx)
            .await?;
        let now = app.now();
        Ok(seq.map(|seq| Self {
            tx,
            bus: app.bus.clone(),
            metrics: Arc::clone(&app.metrics),
            workspace,
            initial_seq: seq,
            seq,
            completed: Vec::new(),
            now,
        }))
    }

    /// Goes on from a transaction that has done something else first, such as adding the workspace.
    /// Everything in it commits together.
    ///
    /// # Errors
    ///
    /// When there's no such workspace.
    pub async fn within(app: &App, mut tx: Transaction<'static, Postgres>, workspace: WorkspaceId) -> Result<Self> {
        let started = std::time::Instant::now();
        // `no key update` lets rows that refer to the workspace be added meanwhile.
        let seq = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
            .bind(workspace)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ApiError::not_found("That workspace doesn't exist."))?;
        tracing::debug!(target: "rivet_probe", elapsed_us = started.elapsed().as_micros() as u64, "workspace lock");
        Ok(Self {
            tx,
            bus: app.bus.clone(),
            metrics: Arc::clone(&app.metrics),
            workspace,
            initial_seq: seq,
            seq,
            completed: Vec::new(),
            now: app.now(),
        })
    }

    /// Flushes the current workspace's `event_seq` and locks `next_workspace` inside the same
    /// transaction so multi-workspace writes (such as SCIM deactivation across an organisation)
    /// stay atomic and strictly follow ascending [`WorkspaceId`] order (Tier 5 of the global lock
    /// order documented on [`crate::sso::domain_lock_key`]).
    ///
    /// # Errors
    ///
    /// When `next_workspace` is not strictly greater than the current workspace ID, when
    /// `next_workspace` does not exist, or when Postgres fails.
    pub(crate) async fn advance_workspace(&mut self, next_workspace: WorkspaceId) -> Result<()> {
        if next_workspace <= self.workspace {
            return Err(anyhow::anyhow!("workspaces in one transaction must be locked in strictly ascending ID order").into());
        }
        sqlx::query("update workspaces set event_seq = $2 where id = $1")
            .bind(self.workspace)
            .bind(self.seq)
            .execute(&mut *self.tx)
            .await?;
        let published = u64::try_from(self.seq.0.saturating_sub(self.initial_seq.0)).unwrap_or(0);
        self.completed.push((self.workspace, published));
        let seq = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
            .bind(next_workspace)
            .fetch_optional(&mut *self.tx)
            .await?
            .ok_or_else(|| ApiError::not_found("That workspace doesn't exist."))?;
        self.workspace = next_workspace;
        self.initial_seq = seq;
        self.seq = seq;
        Ok(())
    }

    /// The transaction, to read and write rows with.
    pub fn db(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// The workspace that this change modifies.
    #[must_use]
    pub fn workspace(&self) -> WorkspaceId {
        self.workspace
    }

    /// The position of the newest event, those of this change included.
    #[must_use]
    pub fn position(&self) -> EventSeq {
        self.seq
    }

    /// The server clock timestamp captured when this change started.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.now
    }

    /// Takes the next position, for a row that must hold the position of its own event. Log that
    /// event with [`log_at`](Self::log_at).
    pub fn reserve(&mut self) -> EventSeq {
        self.seq = EventSeq(self.seq.0 + 1);
        self.seq
    }

    /// Logs an event at the next position.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn log(&mut self, audience: Audience, event: &Event) -> Result<()> {
        let seq = self.reserve();
        self.log_at_tagged(seq, audience, event, None).await
    }

    /// Logs an event at the next position with an optional outgoing app event tag (such as
    /// `"message.edited"` or `"channel.renamed"`), disambiguating overloaded internal events.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn log_tagged(&mut self, audience: Audience, event: &Event, app_event_kind: Option<&str>) -> Result<()> {
        let seq = self.reserve();
        self.log_at_tagged(seq, audience, event, app_event_kind).await
    }

    /// Logs an event at a position taken with [`reserve`](Self::reserve).
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn log_at(&mut self, seq: EventSeq, audience: Audience, event: &Event) -> Result<()> {
        self.log_at_tagged(seq, audience, event, None).await
    }

    /// Logs an event at a reserved position with an optional outgoing app event tag.
    ///
    /// # Errors
    ///
    /// When the database does.
    async fn log_at_tagged(&mut self, seq: EventSeq, audience: Audience, event: &Event, app_event_kind: Option<&str>) -> Result<()> {
        let payload = serde_json::to_string(event).context("couldn't write an event as JSON")?;
        let (kind, id) = audience.columns();
        sqlx::query(
            "insert into events (workspace_id, seq, audience, audience_id, payload, created_at, message_id, app_event_kind)
             values ($1, $2, $3, $4, $5::json, $6, $7, $8)",
        )
        .bind(self.workspace)
        .bind(seq)
        .bind(kind)
        .bind(id)
        .bind(payload)
        .bind(jiff_sqlx::Timestamp::from(self.now))
        .bind(event.message_id())
        .bind(app_event_kind)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Logs several events in order in a single `INSERT` statement, reserving consecutive positions.
    ///
    /// # Errors
    ///
    /// When event serialization or the database fails.
    pub async fn log_many(&mut self, entries: &[(Audience, Event)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut seqs = Vec::with_capacity(entries.len());
        let mut kinds = Vec::with_capacity(entries.len());
        let mut ids = Vec::with_capacity(entries.len());
        let mut payloads = Vec::with_capacity(entries.len());
        // Retention finds and scrubs the events of an expired message by this ID.
        let mut message_ids = Vec::with_capacity(entries.len());
        for (audience, event) in entries {
            let payload = serde_json::to_string(event).context("couldn't write an event as JSON")?;
            let (kind, id) = audience.columns();
            seqs.push(self.reserve());
            kinds.push(kind);
            ids.push(id);
            payloads.push(payload);
            message_ids.push(event.message_id());
        }
        sqlx::query(
            "insert into events (workspace_id, seq, audience, audience_id, payload, created_at, message_id)
             select $1, t.seq, t.audience, t.audience_id, t.payload::json, $7, t.message_id
               from unnest($2::bigint[], $3::text[], $4::uuid[], $5::text[], $6::uuid[])
                 as t(seq, audience, audience_id, payload, message_id)",
        )
        .bind(self.workspace)
        .bind(&seqs)
        .bind(&kinds)
        .bind(&ids)
        .bind(&payloads)
        .bind(&message_ids)
        .bind(jiff_sqlx::Timestamp::from(self.now))
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Makes the changes real, and has every server send the new events.
    ///
    /// # Errors
    ///
    /// When the database does, in which case nothing changed.
    pub async fn commit(mut self) -> Result<()> {
        sqlx::query("update workspaces set event_seq = $2 where id = $1")
            .bind(self.workspace)
            .bind(self.seq)
            .execute(&mut *self.tx)
            .await?;
        let started = std::time::Instant::now();
        self.tx.commit().await?;
        tracing::debug!(
            target: "rivet_probe",
            elapsed_us = started.elapsed().as_micros() as u64,
            first_seq = self.initial_seq.0.saturating_add(1),
            seq = self.seq.0,
            "database commit"
        );
        let current_published = u64::try_from(self.seq.0.saturating_sub(self.initial_seq.0)).unwrap_or(0);
        let mut total_published = current_published;
        for (workspace, published) in self.completed {
            total_published = total_published.saturating_add(published);
            self.bus.publish(Notice::Grew { workspace }).await;
        }
        self.metrics.record_events_published(total_published);
        self.bus.publish(Notice::Grew { workspace: self.workspace }).await;
        Ok(())
    }

    /// Undoes everything done in this change and releases the workspace lock immediately.
    pub async fn rollback(self) {
        let _ = self.tx.rollback().await;
    }
}
