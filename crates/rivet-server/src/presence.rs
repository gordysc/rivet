//! Tracks who is here across every server, and announces changes.
//!
//! Servers hold no lasting presence state. Each open gateway connection has a row in the unlogged
//! `connections` table, refreshed per server in one query about every 20 seconds; a row unseen for
//! 60 seconds is dead and removed by the sweeper. A member is active when they haven't set
//! themselves away (`members.away`) and have at least one live active connection.
//!
//! # Which half uses [`Change`]
//!
//! - **Manual away** (`presence.set`, stored in `members.away`) is a lasting workspace choice that
//!   every one of the member's devices needs to stay in sync on, even when the member already
//!   looks away. It goes through [`Change`] and logs [`Event::AwayUpdated`] to [`Audience::Member`]
//!   whenever the value actually changes.
//! - **Live connections** (`connections`, heartbeats, idle updates, sweeps and `member_presence`)
//!   are transient and happen far too often to sit behind the workspace row lock. They write
//!   directly without a [`Change`]; concurrent transitions for one member serialize on that
//!   member's row in `member_presence` instead.
//!
//! # Concurrent servers and healing
//!
//! When two devices open and close on different servers at the same time, locking the member's
//! `member_presence` row puts their transitions in one order, and each flip takes a monotonic
//! number from the `presence_version` sequence. Each gateway feed drops any presence notice older
//! than the last version it saw for that member, so out-of-order bus delivery can't leave a stale
//! state behind. If a bus notice is lost outright (for instance while Redis reconnects), clients
//! heal on the member's next transition or when they reconnect and read `Ready.active` from
//! Postgres.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rivet_core::event::{Presence as State, Signal};
use rivet_core::presence::Set;
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, Empty, Event, MemberId, WorkspaceId};
use sqlx::{PgConnection, PgPool};
use tokio::sync::RwLock;
use tokio::task::AbortHandle;
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::auth::Actor;
use crate::bus::{Bus, Notice, SignalAudience};
use crate::change::{Audience, Change};
use crate::metrics::{Metrics, Worker};
use crate::ops::Drain;
use crate::rpc::Rpc;
use crate::{App, Result};

/// How often presence refreshes, sweeps dead connections, waits for reconnects, and limits
/// client presence frames.
#[derive(Clone, Copy, Debug)]
pub struct PresenceTimings {
    /// How often this server refreshes `seen_at` on its own connections.
    pub refresh: Duration,
    /// How old a connection's `seen_at` can be before it counts as dead.
    pub stale: Duration,
    /// How often this server sweeps dead connections and expired grace periods.
    pub sweep: Duration,
    /// How long to wait after a member's last connection closes before announcing them away.
    pub grace: Duration,
    /// The least time between database writes from one connection's `ClientFrame::Presence`
    /// changes. A change that arrives inside the window is applied when it ends.
    pub change_gap: Duration,
}

impl Default for PresenceTimings {
    fn default() -> Self {
        Self {
            refresh: Duration::from_secs(20),
            stale: Duration::from_secs(60),
            sweep: Duration::from_secs(15),
            grace: Duration::from_secs(5),
            change_gap: Duration::from_secs(1),
        }
    }
}

/// The methods of [`rivet_core::presence`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(set)
}

/// Sets the caller's manual `away` preference in a [`Change`], logging [`Event::AwayUpdated`]
/// for the caller's own devices only when the value actually changes.
///
/// # Errors
///
/// When the database fails before the preference change commits.
async fn set(app: App, actor: Actor, req: Set) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let updated = sqlx::query("update members set away = $2 where id = $1 and workspace_id = $3 and away <> $2")
        .bind(actor.member)
        .bind(req.away)
        .bind(actor.workspace)
        .execute(change.db())
        .await?;
    if updated.rows_affected() == 0 {
        // Returning early drops `change` without `commit()`, so its `Drop` rolls back the
        // transaction and leaves `event_seq` untouched. Still retry any pending reconcile queued
        // after an earlier transient failure.
        drop(change);
        app.presence.retry_if_dirty(actor.member).await;
        return Ok(Empty {});
    }
    change.log(Audience::Member(actor.member), &Event::AwayUpdated { away: req.away }).await?;
    change.commit().await?;
    // `members.away` is already committed; if the live presence reconcile fails transiently, queue
    // it for retry instead of reporting failure for a saved preference.
    if let Err(error) = app.presence.reconcile(actor.workspace, actor.member).await {
        tracing::warn!(%error, member = %actor.member, "couldn't announce presence after presence.set; queued for retry");
    }
    Ok(Empty {})
}

/// One open gateway connection owned by this server, kept locally so [`refresh_once`] can restore
/// its row if `connections` is cleared or swept.
#[derive(Clone, Copy, Debug)]
struct LocalConnection {
    /// The workspace the connection belongs to.
    workspace: WorkspaceId,
    /// The member who owns the connection.
    member: MemberId,
    /// Whether this device is currently active (not idle).
    active: bool,
}

/// A member whose presence still needs to be reconciled after a transient error or batch update.
#[derive(Clone, Copy, Debug)]
struct DirtyMember {
    /// The workspace the member belongs to.
    workspace: WorkspaceId,
    /// Whether at least one queued update came from sweeping a dead active connection row.
    from_sweep: bool,
    /// Monotonic generation bumped on every enqueue so a finishing reconcile never removes a newer
    /// queued update for the same member.
    generation: u64,
}

/// Shared retry queue of members waiting to be reconciled, protected by a short-held mutex.
#[derive(Debug, Default)]
struct DirtyQueue {
    /// Unfinished members keyed by ID.
    entries: Mutex<HashMap<MemberId, DirtyMember>>,
    /// Monotonic counter assigning a unique generation to each enqueue.
    next_gen: AtomicU64,
}

impl DirtyQueue {
    /// Queues `member` for reconciliation, preserving `from_sweep = true` if already set.
    fn enqueue(&self, workspace: WorkspaceId, member: MemberId, from_sweep: bool) {
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.entries.lock().expect("the dirty presence lock is never poisoned");
        entries
            .entry(member)
            .and_modify(|entry| {
                entry.workspace = workspace;
                entry.from_sweep |= from_sweep;
                entry.generation = generation;
            })
            .or_insert(DirtyMember { workspace, from_sweep, generation });
    }

    /// Returns a copy of all queued members without holding the lock across `.await`.
    fn snapshot(&self) -> Vec<(MemberId, DirtyMember)> {
        let entries = self.entries.lock().expect("the dirty presence lock is never poisoned");
        entries.iter().map(|(&member, &entry)| (member, entry)).collect()
    }

    /// Returns the queued entry for one member, if any.
    fn get(&self, member: MemberId) -> Option<DirtyMember> {
        self.entries.lock().expect("the dirty presence lock is never poisoned").get(&member).copied()
    }

    /// Removes `member` only if no newer update was queued since `generation`.
    fn clear_if_unchanged(&self, member: MemberId, generation: u64) {
        let mut entries = self.entries.lock().expect("the dirty presence lock is never poisoned");
        if entries.get(&member).is_some_and(|entry| entry.generation == generation) {
            entries.remove(&member);
        }
    }
}

/// This server's view of presence: heartbeats, sweeping, and disconnect grace timers.
#[derive(Debug)]
pub struct Presence {
    /// Shared Postgres pool.
    db: PgPool,
    /// Shared notice bus for announcing presence signals to every server.
    bus: Bus,
    /// Unique identifier for this server process, stored in `connections.node`.
    node: Uuid,
    /// Configured heartbeat, stale, sweep, grace, and rate-limit intervals.
    timings: PresenceTimings,
    /// Open connections owned by this server so refresh ticks can heal missing database rows.
    connections: Arc<Mutex<HashMap<Uuid, LocalConnection>>>,
    /// Serialises [`refresh_once`]'s snapshot-and-upsert (write lock) against concurrent
    /// [`try_disconnect`](Self::try_disconnect) deletes (read locks), so a refresh can never
    /// re-insert a connection that has already been closed and deleted.
    refresh_gate: Arc<RwLock<()>>,
    /// Members whose presence still needs reconciliation after a batch update or transient error.
    dirty: Arc<DirtyQueue>,
    /// Local grace timers keyed by member so a reconnect on this server cancels them at once.
    /// The counter stops an older finishing task from removing a newer timer's entry.
    pending: Arc<Mutex<HashMap<MemberId, (u64, AbortHandle)>>>,
    /// Monotonic counter giving each spawned grace timer a unique tag.
    next_timer: AtomicU64,
    /// Background refresh and sweep loops, aborted when the server stops.
    tasks: Vec<AbortHandle>,
}

impl Drop for Presence {
    fn drop(&mut self) {
        // Abort background loops and local grace timers when the last `Arc<Presence>` drops so
        // stopped servers (and finished tests) release their `PgPool` clones immediately.
        for task in &self.tasks {
            task.abort();
        }
        if let Ok(mut pending) = self.pending.lock() {
            for (_, (_, handle)) in pending.drain() {
                handle.abort();
            }
        }
    }
}

impl Presence {
    /// Starts the heartbeat and sweep tasks for this server. Must be called inside a Tokio runtime.
    #[must_use]
    pub fn start(db: PgPool, bus: Bus, timings: PresenceTimings) -> Self {
        Self::start_with_ops(db, bus, timings, Arc::default(), Arc::default())
    }

    /// Starts the heartbeat and sweep tasks wired to shared server `metrics` and graceful `drain`.
    #[must_use]
    pub(crate) fn start_with_ops(db: PgPool, bus: Bus, timings: PresenceTimings, metrics: Arc<Metrics>, drain: Arc<Drain>) -> Self {
        let node = Uuid::now_v7();
        let connections = Arc::new(Mutex::new(HashMap::new()));
        let refresh_gate = Arc::new(RwLock::new(()));
        let dirty = Arc::new(DirtyQueue::default());
        // Background tasks take clones of `db`, `bus`, `connections`, `refresh_gate`, and `dirty`
        // (never `Arc<Presence>`) so dropping `App` can drop `Presence` and abort them cleanly.
        let refresh = tokio::spawn(refresh_loop(
            db.clone(),
            bus.clone(),
            node,
            timings,
            Arc::clone(&connections),
            Arc::clone(&refresh_gate),
            Arc::clone(&dirty),
            Arc::clone(&metrics),
            Arc::clone(&drain),
        ))
        .abort_handle();
        let sweep = tokio::spawn(sweep_loop(db.clone(), bus.clone(), timings, Arc::clone(&dirty), metrics, drain)).abort_handle();
        Self {
            db,
            bus,
            node,
            timings,
            connections,
            refresh_gate,
            dirty,
            pending: Arc::default(),
            next_timer: AtomicU64::new(0),
            tasks: vec![refresh, sweep],
        }
    }

    /// The minimum time between database writes from one connection's `ClientFrame::Presence`
    /// changes.
    #[must_use]
    pub fn change_gap(&self) -> Duration {
        self.timings.change_gap
    }

    /// Records an open gateway connection and announces the member if they just became active.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn connect(&self, id: Uuid, workspace: WorkspaceId, member: MemberId) -> Result<()> {
        self.cancel_pending(member);
        sqlx::query(
            "insert into connections (id, workspace_id, member_id, active, node, seen_at)
             values ($1, $2, $3, true, $4, now())",
        )
        .bind(id)
        .bind(workspace)
        .bind(member)
        .bind(self.node)
        .execute(&self.db)
        .await?;
        self.register_local(id, LocalConnection { workspace, member, active: true });
        if let Err(error) = reconcile(&self.db, &self.bus, self.timings, workspace, member, Some(id), false).await {
            self.dirty.enqueue(workspace, member, false);
            return Err(error);
        }
        Ok(())
    }

    /// Marks one connection active or idle, and announces if the member's overall state changed.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn set_active(&self, id: Uuid, workspace: WorkspaceId, member: MemberId, active: bool) -> Result<()> {
        if active {
            self.cancel_pending(member);
        }
        // Update the local registry before `.await` so a concurrent refresh tick sees the new state.
        self.set_local_active(id, active);
        sqlx::query(
            "insert into connections (id, workspace_id, member_id, active, node, seen_at)
             values ($1, $2, $3, $4, $5, now())
             on conflict (id) do update set active = excluded.active, seen_at = now()",
        )
        .bind(id)
        .bind(workspace)
        .bind(member)
        .bind(active)
        .bind(self.node)
        .execute(&self.db)
        .await?;
        if let Err(error) = reconcile(&self.db, &self.bus, self.timings, workspace, member, None, false).await {
            self.dirty.enqueue(workspace, member, false);
            return Err(error);
        }
        Ok(())
    }

    /// Recomputes and announces a member's presence right away, cancelling any pending grace timer.
    ///
    /// # Errors
    ///
    /// When the database does; the member stays queued for retry on the next sweep tick.
    pub async fn reconcile(&self, workspace: WorkspaceId, member: MemberId) -> Result<()> {
        self.cancel_pending(member);
        if let Err(error) = reconcile(&self.db, &self.bus, self.timings, workspace, member, None, false).await {
            self.dirty.enqueue(workspace, member, false);
            return Err(error);
        }
        Ok(())
    }

    /// Retries a queued reconciliation for `member` immediately if an earlier attempt failed.
    async fn retry_if_dirty(&self, member: MemberId) {
        let Some(entry) = self.dirty.get(member) else {
            return;
        };
        match reconcile(&self.db, &self.bus, self.timings, entry.workspace, member, None, entry.from_sweep).await {
            Ok(()) => self.dirty.clear_if_unchanged(member, entry.generation),
            Err(error) => tracing::warn!(%error, %member, "retry of presence reconcile failed; keeping queued"),
        }
    }

    /// Removes a closed connection and, if none remain, waits the grace period before announcing
    /// the member away so a quick reconnect makes no noise.
    pub async fn disconnect(&self, id: Uuid, workspace: WorkspaceId, member: MemberId) {
        if let Err(error) = self.try_disconnect(id, workspace, member).await {
            self.dirty.enqueue(workspace, member, false);
            tracing::warn!(%error, %member, "couldn't remove a closed connection; queued for retry");
        }
    }

    /// Inner implementation of [`disconnect`](Self::disconnect) so database errors can be logged
    /// once at the boundary.
    ///
    /// # Errors
    ///
    /// When the database does.
    async fn try_disconnect(&self, id: Uuid, workspace: WorkspaceId, member: MemberId) -> Result<()> {
        // Hold the shared read gate only across removing from the local registry and deleting the
        // row so `refresh_once` (which takes the write gate around snapshot + upsert) can never
        // bring back a connection that has already been closed. Concurrent disconnects run in
        // parallel, and the guard drops before opening the `member_presence` transaction.
        let was_active = {
            let _gate = self.refresh_gate.read().await;
            let local = self.remove_local(id);
            let was_conn_active: Option<bool> =
                sqlx::query_scalar("delete from connections where id = $1 returning active").bind(id).fetch_optional(&self.db).await?;
            was_conn_active.unwrap_or_else(|| local.is_some_and(|entry| entry.active))
        };
        if !was_active {
            return Ok(());
        }

        let mut tx = self.db.begin().await?;
        let was_active: Option<bool> = sqlx::query_scalar("select active from member_presence where member_id = $1 for update")
            .bind(member)
            .fetch_optional(&mut *tx)
            .await?;
        if was_active != Some(true) {
            tx.commit().await?;
            return Ok(());
        }
        let Some((eligible, has_connection)) = member_status(&mut tx, workspace, member, self.timings.stale).await? else {
            tx.commit().await?;
            return Ok(());
        };
        if eligible && has_connection {
            tx.commit().await?;
            return Ok(());
        }

        if self.timings.grace.is_zero() {
            let (version, channels) = record_flip(&mut tx, member, false).await?;
            tx.commit().await?;
            announce(&self.bus, workspace, member, channels, State::Away, None, version).await;
            return Ok(());
        }

        sqlx::query(
            "update member_presence set away_at = now() + make_interval(secs => $2)
              where member_id = $1",
        )
        .bind(member)
        .bind(self.timings.grace.as_secs_f64())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        self.schedule_grace(workspace, member);
        Ok(())
    }

    /// Active members of `actor`'s workspace that `actor` may see, in one query.
    ///
    /// Regular members see everyone who is active; guests see only themselves and people they
    /// share a channel with — the same rule [`gateway`](crate::gateway) uses for live signals.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn active(&self, actor: &Actor, channels: &HashSet<ChannelId>) -> Result<Vec<MemberId>> {
        let regular = actor.role > Role::Guest;
        let visible_channels: Vec<ChannelId> = if regular { Vec::new() } else { channels.iter().copied().collect() };
        let members: Vec<MemberId> = sqlx::query_scalar(
            "select active.member_id
               from (
                   select member_id from connections
                    where workspace_id = $1 and active and seen_at >= now() - make_interval(secs => $2)
                   union
                   select member_id from member_presence
                    where workspace_id = $1 and active and away_at > now()
               ) active
               join members m on m.id = active.member_id
              where not m.away
                and not m.is_bot
                and m.deactivated_at is null
                and (
                    $3
                    or active.member_id = $4
                    or active.member_id in (select cm.member_id from channel_members cm where cm.channel_id = any($5))
                )",
        )
        .bind(actor.workspace)
        .bind(self.timings.stale.as_secs_f64())
        .bind(regular)
        .bind(actor.member)
        .bind(&visible_channels)
        .fetch_all(&self.db)
        .await?;
        Ok(members)
    }

    /// Active members currently in `channel`, using the same staleness and grace rules as
    /// [`Self::active`]. Used when a guest's shared channels grow so newly visible peers are
    /// reported active right away.
    ///
    /// # Errors
    ///
    /// When the database does.
    pub async fn active_in_channel(&self, workspace: WorkspaceId, channel: ChannelId) -> Result<Vec<MemberId>> {
        let members: Vec<MemberId> = sqlx::query_scalar(
            "select active.member_id
               from (
                   select member_id from connections
                    where workspace_id = $1 and active and seen_at >= now() - make_interval(secs => $2)
                   union
                   select member_id from member_presence
                    where workspace_id = $1 and active and away_at > now()
               ) active
               join members m on m.id = active.member_id
               join channel_members cm on cm.member_id = active.member_id and cm.channel_id = $3
              where not m.away
                and not m.is_bot
                and m.deactivated_at is null",
        )
        .bind(workspace)
        .bind(self.timings.stale.as_secs_f64())
        .bind(channel)
        .fetch_all(&self.db)
        .await?;
        Ok(members)
    }

    /// Records one open connection in the local registry; the mutex guard drops before returning.
    fn register_local(&self, id: Uuid, entry: LocalConnection) {
        self.connections.lock().expect("the local connections lock is never poisoned").insert(id, entry);
    }

    /// Updates `active` on a connection in the local registry if it is still registered.
    fn set_local_active(&self, id: Uuid, active: bool) {
        if let Some(entry) = self.connections.lock().expect("the local connections lock is never poisoned").get_mut(&id) {
            entry.active = active;
        }
    }

    /// Removes and returns one connection from the local registry.
    fn remove_local(&self, id: Uuid) -> Option<LocalConnection> {
        self.connections.lock().expect("the local connections lock is never poisoned").remove(&id)
    }

    /// Aborts any pending local disconnect grace timer for `member`.
    fn cancel_pending(&self, member: MemberId) {
        let mut pending = self.pending.lock().expect("the pending presence lock is never poisoned");
        if let Some((_, handle)) = pending.remove(&member) {
            handle.abort();
        }
    }

    /// Spawns a local timer that finishes `member`'s disconnect grace period once `timings.grace`
    /// has elapsed, replacing any earlier timer for the same member.
    fn schedule_grace(&self, workspace: WorkspaceId, member: MemberId) {
        let timer_id = self.next_timer.fetch_add(1, Ordering::Relaxed);
        // Clone cheap handles (`PgPool`, `Bus`, `Arc`) so the spawned `'static` task owns them
        // without borrowing `&self` or keeping `Arc<Presence>` alive.
        let db = self.db.clone();
        let bus = self.bus.clone();
        let timings = self.timings;
        let pending = Arc::clone(&self.pending);

        // Hold the mutex across `tokio::spawn` and `insert` (non-blocking) so the spawned task can
        // never finish and attempt cleanup before its entry is inserted.
        let mut map = self.pending.lock().expect("the pending presence lock is never poisoned");
        let handle = tokio::spawn(async move {
            time::sleep(timings.grace).await;
            loop {
                match finish_grace(&db, &bus, timings, workspace, member).await {
                    Ok(Some(wait)) => time::sleep(wait).await,
                    Ok(None) => break,
                    Err(error) if is_pool_closed(&error) => break,
                    Err(error) => {
                        tracing::warn!(%error, %member, "couldn't finish a presence grace period");
                        break;
                    }
                }
            }
            let mut map = pending.lock().expect("the pending presence lock is never poisoned");
            if map.get(&member).is_some_and(|(stored, _)| *stored == timer_id) {
                map.remove(&member);
            }
        })
        .abort_handle();
        if let Some((_, previous)) = map.insert(member, (timer_id, handle)) {
            previous.abort();
        }
    }
}

/// Refreshes `seen_at` for all of this server's connections in one upsert, healing any rows
/// dropped by a database restart or swept while this server was paused.
#[expect(clippy::too_many_arguments, reason = "background task owns cloned handles instead of Arc<Presence>")]
async fn refresh_loop(
    db: PgPool,
    bus: Bus,
    node: Uuid,
    timings: PresenceTimings,
    connections: Arc<Mutex<HashMap<Uuid, LocalConnection>>>,
    refresh_gate: Arc<RwLock<()>>,
    dirty: Arc<DirtyQueue>,
    metrics: Arc<Metrics>,
    drain: Arc<Drain>,
) {
    let _worker_guard = drain.track_worker();
    let mut tick = time::interval(timings.refresh);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tokio::select! {
            biased;
            () = drain.wait_stopping() => return,
            _ = tick.tick() => {}
        }
        if db.is_closed() || drain.is_stopping() {
            return;
        }
        let span = tracing::info_span!("worker.run", worker = Worker::PresenceRefresh.as_str());
        match refresh_once(&db, &bus, node, timings, &connections, &refresh_gate, &dirty).instrument(span).await {
            Ok(()) => metrics.record_worker_run(Worker::PresenceRefresh, true),
            Err(error) if is_pool_closed(&error) => return,
            Err(error) => {
                metrics.record_worker_run(Worker::PresenceRefresh, false);
                tracing::warn!(%error, "couldn't refresh presence heartbeats");
            }
        }
    }
}

/// Upserts every open connection registered on this server in one statement and queues any member
/// whose row had to be re-inserted for reconciliation.
async fn refresh_once(
    db: &PgPool,
    bus: &Bus,
    node: Uuid,
    timings: PresenceTimings,
    connections: &Mutex<HashMap<Uuid, LocalConnection>>,
    refresh_gate: &RwLock<()>,
    dirty: &DirtyQueue,
) -> Result<()> {
    // Fast path when no sockets are open: avoid acquiring the write gate or touching Postgres.
    if connections.lock().expect("the local connections lock is never poisoned").is_empty() {
        return Ok(());
    }

    // Hold the write gate across snapshotting `connections` and running the upsert so no
    // `try_disconnect` can delete a row concurrently and have this upsert bring it back. The gate
    // drops before `drain_dirty` so disconnects never wait on member reconciliations.
    let inserted_rows: Vec<(WorkspaceId, MemberId)> = {
        let _gate = refresh_gate.write().await;
        // Copy the map into column arrays before dropping the mutex so it is never held across `.await`.
        let (ids, workspaces, members, actives) = {
            let map = connections.lock().expect("the local connections lock is never poisoned");
            if map.is_empty() {
                return Ok(());
            }
            let mut ids = Vec::with_capacity(map.len());
            let mut workspaces = Vec::with_capacity(map.len());
            let mut members = Vec::with_capacity(map.len());
            let mut actives = Vec::with_capacity(map.len());
            for (&id, entry) in &*map {
                ids.push(id);
                workspaces.push(entry.workspace);
                members.push(entry.member);
                actives.push(entry.active);
            }
            (ids, workspaces, members, actives)
        };

        // Existing rows only update `seen_at` so a stale snapshot never clobbers a concurrent
        // `set_active`. `xmax = '0'::xid` is true in Postgres only for rows newly inserted here.
        let rows: Vec<(WorkspaceId, MemberId, bool)> = sqlx::query_as(
            "insert into connections (id, workspace_id, member_id, active, node, seen_at)
             select t.id, t.workspace_id, t.member_id, t.active, $5, now()
               from unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::bool[])
                    as t(id, workspace_id, member_id, active)
               join members m on m.id = t.member_id and m.workspace_id = t.workspace_id
             on conflict (id) do update set seen_at = now()
             returning connections.workspace_id, connections.member_id, (xmax = '0'::xid) as inserted",
        )
        .bind(&ids)
        .bind(&workspaces)
        .bind(&members)
        .bind(&actives)
        .bind(node)
        .fetch_all(db)
        .await?;

        rows.into_iter().filter(|(_, _, inserted)| *inserted).map(|(workspace, member, _)| (workspace, member)).collect()
    };

    for (workspace, member) in inserted_rows {
        dirty.enqueue(workspace, member, false);
    }
    drain_dirty(db, bus, timings, dirty).await
}

/// Periodically removes dead connections, finishes abandoned grace periods, and retries any
/// unfinished member reconciliations.
async fn sweep_loop(db: PgPool, bus: Bus, timings: PresenceTimings, dirty: Arc<DirtyQueue>, metrics: Arc<Metrics>, drain: Arc<Drain>) {
    let _worker_guard = drain.track_worker();
    let mut tick = time::interval(timings.sweep);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tokio::select! {
            biased;
            () = drain.wait_stopping() => return,
            _ = tick.tick() => {}
        }
        if db.is_closed() || drain.is_stopping() {
            return;
        }
        let span = tracing::info_span!("worker.run", worker = Worker::PresenceSweep.as_str());
        match sweep_once(&db, &bus, timings, &dirty, &metrics).instrument(span).await {
            Ok(()) => metrics.record_worker_run(Worker::PresenceSweep, true),
            Err(error) if is_pool_closed(&error) => return,
            Err(error) => {
                metrics.record_worker_run(Worker::PresenceSweep, false);
                tracing::warn!(%error, "couldn't sweep dead connections");
            }
        }
    }
}

/// Deletes connections older than `timings.stale`, queues every affected member for
/// reconciliation, finishes expired grace periods, and retries any previously failed reconciles.
///
/// # Errors
///
/// When the database does.
async fn sweep_once(db: &PgPool, bus: &Bus, timings: PresenceTimings, dirty: &DirtyQueue, metrics: &Metrics) -> Result<()> {
    // Indexed lookup on `connections_seen` reports how long the oldest stale row waited to be swept.
    let oldest_stale_secs: Option<f64> = sqlx::query_scalar(
        "select extract(epoch from (now() - make_interval(secs => $1) - min(seen_at)))::float8
           from connections
          where seen_at < now() - make_interval(secs => $1)",
    )
    .bind(timings.stale.as_secs_f64())
    .fetch_one(db)
    .await?;
    let due_age = oldest_stale_secs.filter(|s| s.is_finite() && *s > 0.0).map(Duration::from_secs_f64).unwrap_or(Duration::ZERO);
    metrics.set_worker_oldest_due_age(Worker::PresenceSweep, due_age);

    // `skip locked` lets several servers sweep at once without blocking or deadlocking.
    let dead: Vec<(WorkspaceId, MemberId)> = sqlx::query_as(
        "with dead as (
             select id from connections
              where seen_at < now() - make_interval(secs => $1)
                for update skip locked
         ),
         removed as (
             delete from connections c using dead d where c.id = d.id
             returning c.workspace_id, c.member_id, c.active
         )
         select distinct workspace_id, member_id from removed where active",
    )
    .bind(timings.stale.as_secs_f64())
    .fetch_all(db)
    .await?;
    // Queue every swept member before reconciling so a failure on one never drops the rest.
    for (workspace, member) in dead {
        dirty.enqueue(workspace, member, true);
    }

    // Also queue members whose durable `away` or `deactivated_at` contradicts `member_presence`,
    // covering a server that crashed after committing `presence.set` before calling `reconcile`.
    let mismatched: Vec<(WorkspaceId, MemberId)> = sqlx::query_as(
        "select p.workspace_id, p.member_id
           from member_presence p
           join members m on m.id = p.member_id
          where p.active
            and (m.away or m.deactivated_at is not null)",
    )
    .fetch_all(db)
    .await?;
    for (workspace, member) in mismatched {
        dirty.enqueue(workspace, member, false);
    }

    drain_dirty(db, bus, timings, dirty).await?;

    // Finish grace periods left behind by a server that crashed before its timer fired.
    let expired: Vec<(WorkspaceId, MemberId)> =
        sqlx::query_as("select workspace_id, member_id from member_presence where active and away_at <= now()").fetch_all(db).await?;
    for (workspace, member) in expired {
        if let Err(error) = finish_grace(db, bus, timings, workspace, member).await {
            if is_pool_closed(&error) {
                return Err(error);
            }
            tracing::warn!(%error, %member, "couldn't finish expired presence grace period; will retry");
        }
    }
    Ok(())
}

/// Attempts to reconcile every member currently queued in `dirty`, leaving failed ones queued so
/// the next tick retries them without dropping the rest of the batch.
async fn drain_dirty(db: &PgPool, bus: &Bus, timings: PresenceTimings, dirty: &DirtyQueue) -> Result<()> {
    let work = dirty.snapshot();
    for (member, entry) in work {
        match reconcile(db, bus, timings, entry.workspace, member, None, entry.from_sweep).await {
            Ok(()) => dirty.clear_if_unchanged(member, entry.generation),
            Err(error) if is_pool_closed(&error) => return Err(error),
            Err(error) => tracing::warn!(%error, %member, "couldn't reconcile member presence; keeping queued"),
        }
    }
    Ok(())
}

/// Checks a member's real state against `member_presence` and announces if it changed.
async fn reconcile(
    db: &PgPool,
    bus: &Bus,
    timings: PresenceTimings,
    workspace: WorkspaceId,
    member: MemberId,
    skip_connection: Option<Uuid>,
    from_sweep: bool,
) -> Result<()> {
    let mut tx = db.begin().await?;
    let inserted = sqlx::query(
        "insert into member_presence (member_id, workspace_id, active) values ($1, $2, false)
         on conflict (member_id) do nothing",
    )
    .bind(member)
    .bind(workspace)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    let was_active: bool =
        sqlx::query_scalar("select active from member_presence where member_id = $1 for update").bind(member).fetch_one(&mut *tx).await?;
    let Some((eligible, has_connection)) = member_status(&mut tx, workspace, member, timings.stale).await? else {
        tx.commit().await?;
        return Ok(());
    };
    let now_active = eligible && has_connection;
    // If the sweeper just removed a dead active row for a member with no `member_presence` row
    // (after a database crash, or a row written directly), announce them away once.
    let effective_was = was_active || (from_sweep && inserted && eligible);

    let announced = if effective_was != now_active {
        Some(record_flip(&mut tx, member, now_active).await?)
    } else {
        if now_active {
            sqlx::query("update member_presence set away_at = null where member_id = $1 and away_at is not null")
                .bind(member)
                .execute(&mut *tx)
                .await?;
        }
        None
    };
    tx.commit().await?;

    if let Some((version, channels)) = announced {
        let presence = if now_active { State::Active } else { State::Away };
        announce(bus, workspace, member, channels, presence, skip_connection, version).await;
    }
    Ok(())
}

/// Finishes a disconnect grace period once database time passes `away_at`. Returns how much longer
/// to wait if database time hasn't reached `away_at` yet.
async fn finish_grace(
    db: &PgPool,
    bus: &Bus,
    timings: PresenceTimings,
    workspace: WorkspaceId,
    member: MemberId,
) -> Result<Option<Duration>> {
    let mut tx = db.begin().await?;
    let row: Option<(bool, Option<f64>)> = sqlx::query_as(
        "select active, extract(epoch from (away_at - now()))::float8
           from member_presence where member_id = $1 for update",
    )
    .bind(member)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((true, Some(remaining))) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    let Some((eligible, has_connection)) = member_status(&mut tx, workspace, member, timings.stale).await? else {
        tx.commit().await?;
        return Ok(None);
    };
    if eligible && has_connection {
        sqlx::query("update member_presence set away_at = null where member_id = $1").bind(member).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(None);
    }
    if remaining > 0.0 {
        tx.commit().await?;
        return Ok(Some(Duration::from_secs_f64(remaining)));
    }
    let (version, channels) = record_flip(&mut tx, member, false).await?;
    tx.commit().await?;
    announce(bus, workspace, member, channels, State::Away, None, version).await;
    Ok(None)
}

/// Records a state flip on `member_presence`, returning its monotonic version and the member's
/// channels in one statement.
async fn record_flip(db: &mut PgConnection, member: MemberId, active: bool) -> sqlx::Result<(i64, Vec<ChannelId>)> {
    sqlx::query_as(
        "update member_presence set active = $2, away_at = null where member_id = $1
         returning nextval('presence_version'),
                   array(select channel_id from channel_members where member_id = $1)",
    )
    .bind(member)
    .bind(active)
    .fetch_one(db)
    .await
}

/// Returns whether `error` wraps [`sqlx::Error::PoolClosed`], used so background loops stop
/// quietly when a server or test pool shuts down.
fn is_pool_closed(error: &crate::Error) -> bool {
    matches!(error, crate::Error::Internal(err) if err.downcast_ref::<sqlx::Error>().is_some_and(|e| matches!(e, sqlx::Error::PoolClosed)))
}

/// Returns `(not away && not deactivated, has a live active connection)` for a member.
async fn member_status(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    member: MemberId,
    stale: Duration,
) -> sqlx::Result<Option<(bool, bool)>> {
    sqlx::query_as(
        "select not m.away and not m.is_bot and m.deactivated_at is null,
                exists(
                    select from connections c
                     where c.workspace_id = $1
                       and c.member_id = m.id
                       and c.active
                       and c.seen_at >= now() - make_interval(secs => $3)
                )
           from members m
          where m.id = $2",
    )
    .bind(workspace)
    .bind(member)
    .bind(stale.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// Publishes a versioned [`Signal::Presence`] notice for `member` across the bus.
async fn announce(
    bus: &Bus,
    workspace: WorkspaceId,
    member: MemberId,
    channels: Vec<ChannelId>,
    presence: State,
    skip_connection: Option<Uuid>,
    version: i64,
) {
    let signal = Signal::Presence { member, presence };
    let audience = SignalAudience::Peers { member, channels };
    bus.publish(Notice::Signal { workspace, audience, skip_member: None, skip_connection, version: Some(version), signal }).await;
}
