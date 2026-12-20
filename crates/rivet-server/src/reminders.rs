//! Personal reminders and background due-time delivery for reminders, saved items and scheduled messages.

use std::collections::HashMap;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use rivet_core::reminders::{Complete, Create, Delete, List, ListOutput, MAX_TEXT, Reminder};
use rivet_core::saved::{SavedEntry, SavedState};
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, MemberId, MessageId, ReminderId, WorkspaceId};
use sqlx::{Postgres, QueryBuilder};
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::metrics::Worker;
use crate::rpc::Rpc;
use crate::{App, Error, Result, members, messages, scheduled, scheduled_statuses};

/// Converts an optional oldest due timestamp into a non-negative [`Duration`] relative to `now`.
pub(crate) fn due_age(now: Timestamp, oldest: Option<jiff_sqlx::Timestamp>) -> Duration {
    oldest.map_or(Duration::ZERO, |due| Duration::try_from(now.duration_since(due.to_jiff())).unwrap_or(Duration::ZERO))
}

/// Outcome of one batched due-work pass across workspaces.
pub(crate) struct DuePassOutcome {
    /// Whether more due rows likely remain to drain immediately.
    pub(crate) more: bool,
    /// Whether any workspace batch failed during this pass.
    pub(crate) had_failure: bool,
}

/// How often the background worker checks for due reminders, saved items and scheduled messages.
const DUE_INTERVAL: Duration = Duration::from_millis(200);
/// How many workspaces to inspect in one due-work pass.
pub(crate) const DUE_WORKSPACES: i64 = 20;
/// How many due rows to process inside one workspace transaction.
pub(crate) const DUE_BATCH: i64 = 50;
/// Minimum wait before retrying a workspace whose due-work pass failed.
const FAIL_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Maximum wait before retrying a workspace that keeps failing.
const FAIL_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Result of attempting one workspace inside a background due-work pass.
pub(crate) enum WorkspaceOutcome {
    /// Another transaction held the workspace lock, so this workspace was skipped.
    Busy,
    /// No due rows remained when the workspace lock was acquired.
    Empty,
    /// Due rows were processed and committed.
    Processed {
        /// How many rows were handled.
        count: usize,
        /// Whether the batch hit [`DUE_BATCH`], indicating more rows may still be due.
        full_batch: bool,
    },
}

/// Tracks workspaces whose due-work pass failed so repeated failures back off exponentially and
/// cannot starve other workspaces, even when more than [`DUE_WORKSPACES`] are due.
#[derive(Default)]
pub(crate) struct WorkspaceBackoff {
    /// Maps each failing workspace to `(consecutive_failures, retry_after)`.
    entries: HashMap<WorkspaceId, (u32, Timestamp)>,
}

impl WorkspaceBackoff {
    /// Returns workspaces still inside their cooldown at `now`, pruning entries whose cooldown
    /// expired at least [`FAIL_BACKOFF_MAX`] ago so deleted or idle workspaces don't accumulate.
    pub(crate) fn skipped(&mut self, now: Timestamp) -> Vec<WorkspaceId> {
        let stale = SignedDuration::try_from(FAIL_BACKOFF_MAX).unwrap_or_default();
        self.entries.retain(|_, &mut (_, retry_at)| now.duration_since(retry_at) < stale);
        self.entries.iter().filter(|(_, (_, retry_at))| *retry_at > now).map(|(&id, _)| id).collect()
    }

    /// Records a failure for `workspace` at `now` and backs off exponentially up to
    /// [`FAIL_BACKOFF_MAX`].
    pub(crate) fn record_failure(&mut self, workspace: WorkspaceId, now: Timestamp) {
        let failures = self.entries.get(&workspace).map_or(1, |(n, _)| n.saturating_add(1));
        let factor = 1u32.checked_shl(failures.saturating_sub(1).min(5)).unwrap_or(32);
        let delay = FAIL_BACKOFF_BASE.saturating_mul(factor).min(FAIL_BACKOFF_MAX);
        let retry_at = now.checked_add(SignedDuration::try_from(delay).unwrap_or_default()).unwrap_or(now);
        self.entries.insert(workspace, (failures, retry_at));
    }

    /// Clears any failure history for `workspace` after it runs without error.
    pub(crate) fn record_success(&mut self, workspace: WorkspaceId) {
        self.entries.remove(&workspace);
    }
}

/// Per-kind backoff tables held by [`run_due_work`] so a failure in one pass doesn't delay the
/// others for the same workspace.
#[derive(Default)]
struct DueBackoffs {
    /// Failing workspaces for personal reminders.
    reminders: WorkspaceBackoff,
    /// Failing workspaces for due saved items.
    saved: WorkspaceBackoff,
    /// Failing workspaces for scheduled messages.
    scheduled: WorkspaceBackoff,
    /// Failing workspaces for scheduled member statuses.
    scheduled_statuses: WorkspaceBackoff,
}

/// Expands at compile time to the column list matching [`ReminderRow`], optionally prefixed with
/// a table alias such as `"r."`.
macro_rules! reminder_columns {
    () => {
        reminder_columns!("")
    };
    ($p:literal) => {
        concat!(
            $p,
            "id, ",
            $p,
            "text, ",
            $p,
            "channel_id, ",
            $p,
            "message_id, ",
            $p,
            "due_at, ",
            $p,
            "fired_at, ",
            $p,
            "completed_at, ",
            $p,
            "created_at, ",
            $p,
            "updated_at"
        )
    };
}

/// The methods of [`rivet_core::reminders`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(list).on(complete).on(delete)
}

/// One row from the `reminders` table.
#[derive(Debug, sqlx::FromRow)]
struct ReminderRow {
    /// Its ID.
    id: ReminderId,
    /// Reminder body text.
    text: String,
    /// Channel of the linked message, if any.
    channel_id: Option<ChannelId>,
    /// Linked message ID, if any.
    message_id: Option<MessageId>,
    /// When this reminder becomes due.
    due_at: jiff_sqlx::Timestamp,
    /// When the due event fired, if it has.
    fired_at: Option<jiff_sqlx::Timestamp>,
    /// When the member completed it, if they have.
    completed_at: Option<jiff_sqlx::Timestamp>,
    /// When it was created.
    created_at: jiff_sqlx::Timestamp,
    /// When it last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<ReminderRow> for Reminder {
    fn from(row: ReminderRow) -> Self {
        Self {
            id: row.id,
            text: row.text,
            channel: row.channel_id,
            message: row.message_id,
            due_at: row.due_at.to_jiff(),
            fired_at: row.fired_at.map(|t| t.to_jiff()),
            completed_at: row.completed_at.map(|t| t.to_jiff()),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Truncates sub-microsecond precision to match Postgres `timestamptz`.
pub(crate) fn pg_timestamp(ts: Timestamp) -> Result<Timestamp> {
    Timestamp::from_microsecond(ts.as_microsecond()).map_err(|_| ApiError::invalid("That timestamp is out of range.").into())
}

/// Creates a personal reminder for the caller, optionally linked to a readable message.
async fn create(app: App, actor: Actor, req: Create) -> Result<Reminder> {
    let text = req.text.trim();
    if text.is_empty() && req.message.is_none() {
        return Err(ApiError::invalid("Write what to be reminded about.").into());
    }
    if text.chars().count() > MAX_TEXT {
        return Err(ApiError::invalid(format!("Reminders can be up to {MAX_TEXT} characters.")).into());
    }
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let due_at = pg_timestamp(req.due_at)?;
    if due_at <= now {
        return Err(ApiError::invalid("Choose a time in the future.").into());
    }
    let linked = match req.message {
        Some(message_id) => {
            let message = messages::find(change.db(), &actor, message_id).await?;
            Some((message.channel, message.id))
        }
        None => None,
    };

    let row: ReminderRow = sqlx::query_as(concat!(
        "insert into reminders (id, workspace_id, member_id, text, channel_id, message_id, due_at, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8) returning ",
        reminder_columns!()
    ))
    .bind(ReminderId::new())
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(text)
    .bind(linked.map(|(ch, _)| ch))
    .bind(linked.map(|(_, msg)| msg))
    .bind(jiff_sqlx::Timestamp::from(due_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    let reminder: Reminder = row.into();
    change.log(Audience::Member(actor.member), &Event::ReminderUpdated { reminder: reminder.clone() }).await?;
    change.commit().await?;
    Ok(reminder)
}

/// Lists the caller's reminders in one repeatable-read snapshot.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let rows: Vec<ReminderRow> = sqlx::query_as(concat!(
        "select ",
        reminder_columns!(),
        " from reminders where workspace_id = $1 and member_id = $2 and ($3 or completed_at is null)
          order by due_at asc, id asc"
    ))
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.include_completed)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ListOutput { reminders: rows.into_iter().map(Into::into).collect(), seq })
}

/// Marks one of the caller's reminders as completed.
async fn complete(app: App, actor: Actor, req: Complete) -> Result<Reminder> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let existing: Option<ReminderRow> = sqlx::query_as(concat!(
        "select ",
        reminder_columns!(),
        " from reminders where id = $1 and workspace_id = $2 and member_id = $3 for update"
    ))
    .bind(req.reminder)
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("That reminder doesn't exist.").into());
    };
    if existing.completed_at.is_some() {
        return Ok(existing.into());
    }

    let updated: ReminderRow =
        sqlx::query_as(concat!("update reminders set completed_at = $2, updated_at = $2 where id = $1 returning ", reminder_columns!()))
            .bind(existing.id)
            .bind(now_sql)
            .fetch_one(change.db())
            .await?;
    let reminder: Reminder = updated.into();
    change.log(Audience::Member(actor.member), &Event::ReminderUpdated { reminder: reminder.clone() }).await?;
    change.commit().await?;
    Ok(reminder)
}

/// Deletes one of the caller's reminders.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let deleted = sqlx::query("delete from reminders where id = $1 and workspace_id = $2 and member_id = $3")
        .bind(req.reminder)
        .bind(actor.workspace)
        .bind(actor.member)
        .execute(change.db())
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("That reminder doesn't exist.").into());
    }
    change.log(Audience::Member(actor.member), &Event::ReminderRemoved { reminder: req.reminder }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Clears dead message/channel links on reminders pointing into `channel` before it is deleted,
/// notifying only each reminder's owner inside the same [`Change`].
///
/// The reminders themselves survive with their text and due time so the owner still gets reminded.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_channel_deleted(change: &mut Change, channel: ChannelId, now: Timestamp) -> Result<()> {
    /// One updated reminder row together with its owner for private notification.
    #[derive(sqlx::FromRow)]
    struct UpdatedReminder {
        /// Reminder columns after clearing the channel/message link.
        #[sqlx(flatten)]
        row: ReminderRow,
        /// Owner of the reminder.
        member_id: MemberId,
    }

    let now_sql = jiff_sqlx::Timestamp::from(now);
    let rows: Vec<UpdatedReminder> = sqlx::query_as(concat!(
        "update reminders
            set channel_id = null, message_id = null, updated_at = $3
          where workspace_id = $1 and channel_id = $2
         returning ",
        reminder_columns!(),
        ", member_id"
    ))
    .bind(change.workspace())
    .bind(channel)
    .bind(now_sql)
    .fetch_all(change.db())
    .await?;
    for updated in rows {
        let reminder: Reminder = updated.row.into();
        change.log(Audience::Member(updated.member_id), &Event::ReminderUpdated { reminder }).await?;
    }
    Ok(())
}

/// Runs due reminders, due saved items and due scheduled messages in batches while the server runs.
///
/// Safe across several servers sharing one database: every pass acquires each workspace with
/// [`Change::try_begin`] (`for no key update skip locked`) and locks due rows with
/// `for update skip locked`, updating rows and logging events in the same transaction.
pub async fn run_due_work(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut tick = time::interval(DUE_INTERVAL);
    // Avoid firing back-to-back ticks if draining a backlog took longer than one interval.
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut backoffs = DueBackoffs::default();
    loop {
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            _ = tick.tick() => {}
        }
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        loop {
            if app.db.is_closed() || app.drain.is_stopping() {
                return;
            }
            match run_due_pass(&app, &mut backoffs).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(Error::Internal(error)) if app.db.is_closed() => {
                    tracing::debug!(error = format!("{error:#}"), "stopping due-work loop");
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "couldn't process due work");
                    break;
                }
            }
        }
    }
}

/// Runs one batched pass across reminders, saved items, scheduled messages, and scheduled
/// statuses, returning `true` when more backlog likely remains to drain immediately.
async fn run_due_pass(app: &App, backoffs: &mut DueBackoffs) -> Result<bool> {
    let reminders_span = tracing::info_span!("worker.run", worker = Worker::RemindersDue.as_str());
    let reminders = match fire_due_reminders_pass(app, &mut backoffs.reminders).instrument(reminders_span).await {
        Ok(outcome) => {
            app.metrics.record_worker_run(Worker::RemindersDue, !outcome.had_failure);
            outcome.more
        }
        Err(error) => {
            if !app.db.is_closed() {
                app.metrics.record_worker_run(Worker::RemindersDue, false);
            }
            return Err(error);
        }
    };
    if app.drain.is_stopping() {
        return Ok(false);
    }

    let saved_span = tracing::info_span!("worker.run", worker = Worker::SavedDue.as_str());
    let saved = match fire_due_saved_pass(app, &mut backoffs.saved).instrument(saved_span).await {
        Ok(outcome) => {
            app.metrics.record_worker_run(Worker::SavedDue, !outcome.had_failure);
            outcome.more
        }
        Err(error) => {
            if !app.db.is_closed() {
                app.metrics.record_worker_run(Worker::SavedDue, false);
            }
            return Err(error);
        }
    };
    if app.drain.is_stopping() {
        return Ok(false);
    }

    let scheduled_span = tracing::info_span!("worker.run", worker = Worker::ScheduledMessages.as_str());
    let scheduled = match scheduled::deliver_due_pass(app, &mut backoffs.scheduled).instrument(scheduled_span).await {
        Ok(outcome) => {
            app.metrics.record_worker_run(Worker::ScheduledMessages, !outcome.had_failure);
            outcome.more
        }
        Err(error) => {
            if !app.db.is_closed() {
                app.metrics.record_worker_run(Worker::ScheduledMessages, false);
            }
            return Err(error);
        }
    };
    if app.drain.is_stopping() {
        return Ok(false);
    }

    let statuses_span = tracing::info_span!("worker.run", worker = Worker::ScheduledStatuses.as_str());
    let statuses = match scheduled_statuses::process_due_pass(app, &mut backoffs.scheduled_statuses).instrument(statuses_span).await {
        Ok(outcome) => {
            app.metrics.record_worker_run(Worker::ScheduledStatuses, !outcome.had_failure);
            outcome.more
        }
        Err(error) => {
            if !app.db.is_closed() {
                app.metrics.record_worker_run(Worker::ScheduledStatuses, false);
            }
            return Err(error);
        }
    };
    Ok(reminders || saved || scheduled || statuses)
}

/// One due reminder row together with its owner and active status.
#[derive(Debug, sqlx::FromRow)]
struct DueReminderRow {
    /// Reminder columns.
    #[sqlx(flatten)]
    row: ReminderRow,
    /// Member who owns the reminder.
    member_id: MemberId,
    /// Whether the member is still active in the workspace.
    active: bool,
}

/// Fires up to one batch of due personal reminders per workspace, isolating per-workspace errors.
async fn fire_due_reminders_pass(app: &App, backoff: &mut WorkspaceBackoff) -> Result<DuePassOutcome> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let skipped = backoff.skipped(now);
    let workspaces: Vec<(WorkspaceId, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select workspace_id, min(due_at) from reminders
          where fired_at is null and completed_at is null and due_at <= $1
            and not (workspace_id = any($3))
          group by workspace_id order by min(due_at) limit $2",
    )
    .bind(now_sql)
    .bind(DUE_WORKSPACES)
    .bind(&skipped)
    .fetch_all(&app.db)
    .await?;
    let oldest_timestamp = if skipped.is_empty() {
        workspaces.first().map(|(_, due)| *due)
    } else {
        // Measure without the retry-backoff filter using `reminders_due` so stuck workspaces never
        // hide overdue reminders behind a zero gauge.
        sqlx::query_scalar(
            "select min(due_at) from reminders
              where fired_at is null and completed_at is null and due_at <= $1",
        )
        .bind(now_sql)
        .fetch_one(&app.db)
        .await?
    };
    app.metrics.set_worker_oldest_due_age(Worker::RemindersDue, due_age(now, oldest_timestamp));
    if workspaces.is_empty() {
        return Ok(DuePassOutcome { more: false, had_failure: false });
    }

    let hit_ws_limit = workspaces.len() >= DUE_WORKSPACES as usize;
    let (mut processed, mut full_batch, mut backed_off) = (0usize, false, 0usize);
    for (workspace, _) in workspaces {
        if app.drain.is_stopping() {
            return Ok(DuePassOutcome { more: false, had_failure: backed_off > 0 });
        }
        match fire_due_reminders_workspace(app, workspace, now, now_sql).await {
            Ok(WorkspaceOutcome::Busy) => {}
            Ok(WorkspaceOutcome::Empty) => backoff.record_success(workspace),
            Ok(WorkspaceOutcome::Processed { count, full_batch: batch_full }) => {
                backoff.record_success(workspace);
                processed += count;
                full_batch |= batch_full;
            }
            Err(error) => {
                if app.db.is_closed() {
                    return Err(error);
                }
                // `%error` uses `Display` and never logs reminder text.
                tracing::warn!(%error, "couldn't fire due reminders for workspace");
                backoff.record_failure(workspace, app.now());
                backed_off += 1;
            }
        }
    }
    Ok(DuePassOutcome {
        more: (processed > 0 && (full_batch || hit_ws_limit)) || (backed_off > 0 && hit_ws_limit),
        had_failure: backed_off > 0,
    })
}

/// Runs one workspace's due-reminder batch in a transaction, rolling back cleanly on error.
async fn fire_due_reminders_workspace(
    app: &App,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let Some(mut change) = Change::try_begin(app, workspace).await? else {
        return Ok(WorkspaceOutcome::Busy);
    };
    match fire_due_reminders_in_change(&mut change, workspace, now, now_sql).await {
        Ok(WorkspaceOutcome::Empty) => {
            change.rollback().await;
            Ok(WorkspaceOutcome::Empty)
        }
        Ok(outcome) => {
            change.commit().await?;
            Ok(outcome)
        }
        Err(error) => {
            change.rollback().await;
            Err(error)
        }
    }
}

/// Marks and logs up to [`DUE_BATCH`] due personal reminders inside `change`.
async fn fire_due_reminders_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let mut qb: QueryBuilder<Postgres> =
        QueryBuilder::new(concat!("select ", reminder_columns!("r."), ", r.member_id, (not m.is_bot and "));
    members::push_active_filter(&mut qb, "m", now);
    qb.push(
        ") as active from reminders r join members m on m.id = r.member_id and m.workspace_id = r.workspace_id \
         where r.workspace_id = ",
    )
    .push_bind(workspace)
    .push(" and r.fired_at is null and r.completed_at is null and r.due_at <= ")
    .push_bind(now_sql)
    .push(" order by r.due_at, r.id limit ")
    .push_bind(DUE_BATCH)
    .push(" for update of r skip locked");
    let rows: Vec<DueReminderRow> = qb.build_query_as().fetch_all(change.db()).await?;
    if rows.is_empty() {
        return Ok(WorkspaceOutcome::Empty);
    }
    let count = rows.len();
    let full_batch = count >= DUE_BATCH as usize;

    let ids: Vec<ReminderId> = rows.iter().map(|r| r.row.id).collect();
    sqlx::query("update reminders set fired_at = $2, updated_at = $2 where id = any($1)")
        .bind(&ids)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    for due in rows {
        if !due.active {
            continue;
        }
        let mut reminder: Reminder = due.row.into();
        reminder.fired_at = Some(now);
        reminder.updated_at = now;
        change.log(Audience::Member(due.member_id), &Event::ReminderDue { reminder }).await?;
    }
    Ok(WorkspaceOutcome::Processed { count, full_batch })
}

/// One due saved-item row together with whether its owner can still read the message's channel.
#[derive(Debug, sqlx::FromRow)]
struct DueSavedRow {
    /// Owner of the saved item.
    member_id: MemberId,
    /// Saved message ID.
    message_id: MessageId,
    /// Channel holding the saved message.
    channel_id: ChannelId,
    /// Saved item state (always `InProgress` here).
    state: SavedState,
    /// Due time that was reached.
    due_at: Option<jiff_sqlx::Timestamp>,
    /// When the message was first saved.
    saved_at: jiff_sqlx::Timestamp,
    /// When the item last changed.
    updated_at: jiff_sqlx::Timestamp,
    /// Whether the member is active and can still read the message's channel.
    can_read: bool,
}

/// Fires up to one batch of due saved-item notifications per workspace, isolating per-workspace
/// errors.
async fn fire_due_saved_pass(app: &App, backoff: &mut WorkspaceBackoff) -> Result<DuePassOutcome> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let skipped = backoff.skipped(now);
    let workspaces: Vec<(WorkspaceId, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select workspace_id, min(due_at) from saved_items
          where state = 'in_progress' and due_at is not null and due_fired_at is null and due_at <= $1
            and not (workspace_id = any($3))
          group by workspace_id order by min(due_at) limit $2",
    )
    .bind(now_sql)
    .bind(DUE_WORKSPACES)
    .bind(&skipped)
    .fetch_all(&app.db)
    .await?;
    let oldest_timestamp = if skipped.is_empty() {
        workspaces.first().map(|(_, due)| *due)
    } else {
        // Measure without the retry-backoff filter using `saved_items_due_unfired` so stuck
        // workspaces never hide overdue saved items.
        sqlx::query_scalar(
            "select min(due_at) from saved_items
              where state = 'in_progress' and due_at is not null and due_fired_at is null and due_at <= $1",
        )
        .bind(now_sql)
        .fetch_one(&app.db)
        .await?
    };
    app.metrics.set_worker_oldest_due_age(Worker::SavedDue, due_age(now, oldest_timestamp));
    if workspaces.is_empty() {
        return Ok(DuePassOutcome { more: false, had_failure: false });
    }

    let hit_ws_limit = workspaces.len() >= DUE_WORKSPACES as usize;
    let (mut processed, mut full_batch, mut backed_off) = (0usize, false, 0usize);
    for (workspace, _) in workspaces {
        if app.drain.is_stopping() {
            return Ok(DuePassOutcome { more: false, had_failure: backed_off > 0 });
        }
        match fire_due_saved_workspace(app, workspace, now, now_sql).await {
            Ok(WorkspaceOutcome::Busy) => {}
            Ok(WorkspaceOutcome::Empty) => backoff.record_success(workspace),
            Ok(WorkspaceOutcome::Processed { count, full_batch: batch_full }) => {
                backoff.record_success(workspace);
                processed += count;
                full_batch |= batch_full;
            }
            Err(error) => {
                if app.db.is_closed() {
                    return Err(error);
                }
                // `%error` uses `Display` and never logs message text.
                tracing::warn!(%error, "couldn't fire due saved items for workspace");
                backoff.record_failure(workspace, app.now());
                backed_off += 1;
            }
        }
    }
    Ok(DuePassOutcome {
        more: (processed > 0 && (full_batch || hit_ws_limit)) || (backed_off > 0 && hit_ws_limit),
        had_failure: backed_off > 0,
    })
}

/// Runs one workspace's due saved-items batch in a transaction, rolling back cleanly on error.
async fn fire_due_saved_workspace(
    app: &App,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let Some(mut change) = Change::try_begin(app, workspace).await? else {
        return Ok(WorkspaceOutcome::Busy);
    };
    match fire_due_saved_in_change(&mut change, workspace, now, now_sql).await {
        Ok(WorkspaceOutcome::Empty) => {
            change.rollback().await;
            Ok(WorkspaceOutcome::Empty)
        }
        Ok(outcome) => {
            change.commit().await?;
            Ok(outcome)
        }
        Err(error) => {
            change.rollback().await;
            Err(error)
        }
    }
}

/// Marks and logs up to [`DUE_BATCH`] due saved items inside `change`.
async fn fire_due_saved_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "select s.member_id, s.message_id, m.channel_id, s.state, s.due_at, s.saved_at, s.updated_at, ((not mem.is_bot and ",
    );
    members::push_active_filter(&mut qb, "mem", now);
    qb.push(
        ") and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = s.member_id) \
                or (c.kind = 'public' and mem.role <> 'guest'))) as can_read \
           from saved_items s \
           join members mem on mem.id = s.member_id and mem.workspace_id = s.workspace_id \
           join messages m on m.id = s.message_id and m.workspace_id = s.workspace_id \
           join channels c on c.id = m.channel_id and c.workspace_id = s.workspace_id \
          where s.workspace_id = ",
    )
    .push_bind(workspace)
    .push(" and s.state = 'in_progress' and s.due_at is not null and s.due_fired_at is null and s.due_at <= ")
    .push_bind(now_sql)
    .push(" order by s.due_at, s.member_id, s.message_id limit ")
    .push_bind(DUE_BATCH)
    .push(" for update of s skip locked");
    let rows: Vec<DueSavedRow> = qb.build_query_as().fetch_all(change.db()).await?;
    if rows.is_empty() {
        return Ok(WorkspaceOutcome::Empty);
    }
    let count = rows.len();
    let full_batch = count >= DUE_BATCH as usize;

    for due in rows {
        sqlx::query("update saved_items set due_fired_at = $3 where member_id = $1 and message_id = $2")
            .bind(due.member_id)
            .bind(due.message_id)
            .bind(now_sql)
            .execute(change.db())
            .await?;
        if !due.can_read {
            continue;
        }
        let item = SavedEntry {
            message: due.message_id,
            channel: due.channel_id,
            state: due.state,
            due_at: due.due_at.map(|t| t.to_jiff()),
            saved_at: due.saved_at.to_jiff(),
            updated_at: due.updated_at.to_jiff(),
        };
        change.log(Audience::Member(due.member_id), &Event::SavedItemDue { item }).await?;
    }
    Ok(WorkspaceOutcome::Processed { count, full_batch })
}
