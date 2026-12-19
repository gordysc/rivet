//! Scheduled member statuses: create, list, edit, cancel, and exactly-once due transitions.
//!
//! Each scheduled status is private to its owner until `starts_at` arrives. When the background
//! worker transitions due statuses inside a workspace [`Change`]:
//!
//! - Pending statuses that start replace the member's current status and broadcast
//!   [`Event::MemberUpdated`] to everyone who may see them, while removing the entry privately from
//!   the owner's scheduled list via [`Event::ScheduledStatusRemoved`].
//! - Timed statuses (`ends_at` set) remember the earlier non-scheduled status on `members` and
//!   restore it when they end, provided it has not already expired.
//! - Open-ended statuses (`ends_at` omitted) supersede any currently active timed scheduled
//!   statuses and stay active until changed or cleared by hand.
//! - When timed scheduled statuses overlap, the one that started later is shown; if an earlier
//!   timed status still has time left when the later one ends, the earlier one returns before any
//!   pre-schedule status.
//! - If a pending timed status's entire window elapsed during server downtime (`ends_at <= now`),
//!   it is marked ended and removed from the owner's list without flashing onto the member's
//!   profile.
//! - Inactive members (deactivated or expired guests) never start scheduled statuses and never
//!   broadcast profile updates when old ones finish.

use jiff::{SignedDuration, Timestamp};
use rivet_core::member::{
    CancelScheduledStatus, EditScheduledStatus, ListScheduledStatuses, MAX_SCHEDULED_STATUS_AHEAD_DAYS, MAX_SCHEDULED_STATUSES,
    MAX_STATUS_TEXT, ScheduleStatus, ScheduledStatus, ScheduledStatusesOutput, Update,
};
use rivet_core::{ApiError, Empty, Event, EventSeq, MemberId, ScheduledStatusId, WorkspaceId, markup};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::members::{self, MemberRow, member_columns};
use crate::metrics::Worker;
use crate::reminders::{DUE_BATCH, DUE_WORKSPACES, DuePassOutcome, WorkspaceBackoff, WorkspaceOutcome, due_age, pg_timestamp};
use crate::rpc::Rpc;
use crate::{App, Result};

/// Lifecycle state stored in `scheduled_statuses.state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum State {
    /// Waiting for `starts_at`.
    Pending,
    /// Currently applied to the member and waiting for `ends_at`.
    Active,
    /// Finished, superseded, overridden by a manual status, or skipped for an inactive member.
    Ended,
}

/// One row read from `scheduled_statuses`.
#[derive(Debug, sqlx::FromRow)]
struct ScheduledStatusRow {
    /// Its ID.
    id: ScheduledStatusId,
    /// Emoji short name, empty when unset.
    emoji: String,
    /// Status note, empty when unset.
    text: String,
    /// When the status starts.
    starts_at: jiff_sqlx::Timestamp,
    /// When the status ends, or `None` if open-ended.
    ends_at: Option<jiff_sqlx::Timestamp>,
    /// Whether notifications are paused while this status lasts.
    pause_notifications: bool,
    /// Current lifecycle state.
    state: State,
    /// When the scheduled status was created.
    created_at: jiff_sqlx::Timestamp,
    /// When the scheduled status last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<ScheduledStatusRow> for ScheduledStatus {
    fn from(row: ScheduledStatusRow) -> Self {
        Self {
            id: row.id,
            emoji: row.emoji,
            text: row.text,
            starts_at: row.starts_at.to_jiff(),
            ends_at: row.ends_at.map(|t| t.to_jiff()),
            pause_notifications: row.pause_notifications,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Raw status fields as stored on `members` (either current or saved earlier status).
#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredStatus {
    /// Emoji short name, empty when no status is set.
    emoji: String,
    /// Status note, empty when unset.
    text: String,
    /// Optional expiry timestamp.
    until: Option<Timestamp>,
    /// Whether this status pauses notifications while active.
    pause_notifications: bool,
}

impl StoredStatus {
    /// An empty (cleared) status.
    fn empty() -> Self {
        Self { emoji: String::new(), text: String::new(), until: None, pause_notifications: false }
    }

    /// Whether no status is set.
    fn is_empty(&self) -> bool {
        self.emoji.is_empty() && self.text.is_empty()
    }

    /// Returns this status if non-empty and not yet expired at `now`, or an empty status otherwise.
    fn active_at(self, now: Timestamp) -> Self {
        if self.is_empty() || self.until.is_some_and(|until| now >= until) { Self::empty() } else { self }
    }
}

/// One `members` row together with its saved earlier status columns, used only by the due worker.
#[derive(Debug, sqlx::FromRow)]
struct MemberWithPrev {
    /// Standard member columns.
    #[sqlx(flatten)]
    member: MemberRow,
    /// Saved earlier status emoji, empty when none was active before scheduling started.
    prev_status_emoji: String,
    /// Saved earlier status text, empty when unset.
    prev_status_text: String,
    /// Saved earlier status expiry, if any.
    prev_status_until: Option<jiff_sqlx::Timestamp>,
    /// Whether the saved earlier status paused notifications.
    prev_status_pause_notifications: bool,
}

/// The scheduled-status methods of [`rivet_core::member`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(list).on(edit).on(cancel)
}

/// Validates an emoji short name and single-line status text, returning the trimmed text.
fn check_emoji_and_text(emoji: &str, text: &str) -> Result<(String, String)> {
    if !emoji.is_empty() && !markup::is_emoji_name(emoji) {
        return Err(ApiError::invalid("That isn't an emoji's name.").into());
    }
    let text = members::check_line(text, MAX_STATUS_TEXT, "Status text", false)?;
    if emoji.is_empty() && text.is_empty() {
        return Err(ApiError::invalid("Pick an emoji or write a status.").into());
    }
    Ok((emoji.to_owned(), text))
}

/// Computes the latest allowed timestamp [`MAX_SCHEDULED_STATUS_AHEAD_DAYS`] days after `from`.
fn max_ahead(from: Timestamp) -> Result<Timestamp> {
    let span = SignedDuration::from_hours(MAX_SCHEDULED_STATUS_AHEAD_DAYS * 24);
    from.checked_add(span).map_err(|_| ApiError::invalid("That timestamp is out of range.").into())
}

/// Validates that `starts_at` is in the future within the ahead limit, and that any `ends_at` is
/// after `starts_at` and within the maximum duration.
fn check_window(starts_at: Timestamp, ends_at: Option<Timestamp>, now: Timestamp) -> Result<()> {
    if starts_at <= now {
        return Err(ApiError::invalid("Choose a start time in the future.").into());
    }
    if starts_at > max_ahead(now)? {
        return Err(ApiError::invalid(format!("Schedule a status no more than {MAX_SCHEDULED_STATUS_AHEAD_DAYS} days ahead.")).into());
    }
    if let Some(ends_at) = ends_at {
        if ends_at <= starts_at {
            return Err(ApiError::invalid("Choose an end time after the start time.").into());
        }
        if ends_at > max_ahead(starts_at)? {
            return Err(ApiError::invalid(format!("A scheduled status can last up to {MAX_SCHEDULED_STATUS_AHEAD_DAYS} days.")).into());
        }
    }
    Ok(())
}

/// Handles `members.scheduleStatus`.
async fn create(app: App, actor: Actor, req: ScheduleStatus) -> Result<ScheduledStatus> {
    let (emoji, text) = check_emoji_and_text(&req.emoji, &req.text)?;
    let starts_at = pg_timestamp(req.starts_at)?;
    let ends_at = req.ends_at.map(pg_timestamp).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    check_window(starts_at, ends_at, now)?;

    let pending_count: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_statuses
          where workspace_id = $1 and member_id = $2 and state = 'pending'",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(change.db())
    .await?;
    let limit = i64::try_from(MAX_SCHEDULED_STATUSES).unwrap_or(50);
    if pending_count >= limit {
        return Err(ApiError::invalid(format!("You can have up to {MAX_SCHEDULED_STATUSES} scheduled statuses.")).into());
    }

    let id = ScheduledStatusId::new();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query(
        "insert into scheduled_statuses
            (id, workspace_id, member_id, emoji, text, starts_at, ends_at, pause_notifications, state, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', $9, $9)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(&emoji)
    .bind(&text)
    .bind(jiff_sqlx::Timestamp::from(starts_at))
    .bind(ends_at.map(jiff_sqlx::Timestamp::from))
    .bind(req.pause_notifications)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    let status = ScheduledStatus {
        id,
        emoji,
        text,
        starts_at,
        ends_at,
        pause_notifications: req.pause_notifications,
        created_at: now,
        updated_at: now,
    };
    // Private to the owner so their other devices stay in step without leaking before `starts_at`.
    change.log(Audience::Member(actor.member), &Event::ScheduledStatusUpdated { status: status.clone() }).await?;
    change.commit().await?;
    Ok(status)
}

/// Handles `members.listScheduledStatuses` in one repeatable-read snapshot.
async fn list(app: App, actor: Actor, _: ListScheduledStatuses) -> Result<ScheduledStatusesOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let rows: Vec<ScheduledStatusRow> = sqlx::query_as(
        "select id, emoji, text, starts_at, ends_at, pause_notifications, state, created_at, updated_at
           from scheduled_statuses
          where workspace_id = $1 and member_id = $2 and state = 'pending'
          order by starts_at asc, id asc",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ScheduledStatusesOutput { statuses: rows.into_iter().map(Into::into).collect(), seq })
}

/// Handles `members.editScheduledStatus`.
async fn edit(app: App, actor: Actor, req: EditScheduledStatus) -> Result<ScheduledStatus> {
    if let Some(emoji) = &req.emoji
        && !emoji.is_empty()
        && !markup::is_emoji_name(emoji)
    {
        return Err(ApiError::invalid("That isn't an emoji's name.").into());
    }
    // `Option::transpose` maps `Option<Result<String>>` to `Result<Option<String>>` so `?` returns
    // early before acquiring the workspace lock.
    let req_text = req.text.as_deref().map(|v| members::check_line(v, MAX_STATUS_TEXT, "Status text", false)).transpose()?;
    let req_starts_at = req.starts_at.map(pg_timestamp).transpose()?;
    let req_ends_at = match req.ends_at {
        Update::Keep => Update::Keep,
        Update::Clear => Update::Clear,
        Update::Set(ts) => Update::Set(pg_timestamp(ts)?),
    };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let existing: Option<ScheduledStatusRow> = sqlx::query_as(
        "select id, emoji, text, starts_at, ends_at, pause_notifications, state, created_at, updated_at
           from scheduled_statuses
          where id = $1 and workspace_id = $2 and member_id = $3
            for update",
    )
    .bind(req.scheduled)
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("That scheduled status doesn't exist.").into());
    };
    match existing.state {
        State::Pending => {}
        State::Active => {
            return Err(ApiError::conflict("That scheduled status has already started. Change your current status instead.").into());
        }
        State::Ended => return Err(ApiError::conflict("That scheduled status has already ended.").into()),
    }

    let existing_starts_at = existing.starts_at.to_jiff();
    let existing_ends_at = existing.ends_at.map(|t| t.to_jiff());
    if req_starts_at.is_none() && existing_starts_at <= now {
        return Err(ApiError::conflict("That scheduled status has already started. Change your current status instead.").into());
    }

    let next_emoji = req.emoji.unwrap_or_else(|| existing.emoji.clone());
    let next_text = req_text.unwrap_or_else(|| existing.text.clone());
    if next_emoji.is_empty() && next_text.is_empty() {
        return Err(ApiError::invalid("Pick an emoji or write a status.").into());
    }
    let next_starts_at = req_starts_at.unwrap_or(existing_starts_at);
    let next_ends_at = match req_ends_at {
        Update::Keep => existing_ends_at,
        Update::Clear => None,
        Update::Set(ts) => Some(ts),
    };
    let next_pause = req.pause_notifications.unwrap_or(existing.pause_notifications);
    check_window(next_starts_at, next_ends_at, now)?;

    if next_emoji == existing.emoji
        && next_text == existing.text
        && next_starts_at == existing_starts_at
        && next_ends_at == existing_ends_at
        && next_pause == existing.pause_notifications
    {
        // Drop `change` without committing so repeating the same values emits no event.
        return Ok(existing.into());
    }

    sqlx::query(
        "update scheduled_statuses
            set emoji = $2, text = $3, starts_at = $4, ends_at = $5, pause_notifications = $6, updated_at = $7
          where id = $1",
    )
    .bind(existing.id)
    .bind(&next_emoji)
    .bind(&next_text)
    .bind(jiff_sqlx::Timestamp::from(next_starts_at))
    .bind(next_ends_at.map(jiff_sqlx::Timestamp::from))
    .bind(next_pause)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;

    let status = ScheduledStatus {
        id: existing.id,
        emoji: next_emoji,
        text: next_text,
        starts_at: next_starts_at,
        ends_at: next_ends_at,
        pause_notifications: next_pause,
        created_at: existing.created_at.to_jiff(),
        updated_at: now,
    };
    change.log(Audience::Member(actor.member), &Event::ScheduledStatusUpdated { status: status.clone() }).await?;
    change.commit().await?;
    Ok(status)
}

/// Handles `members.cancelScheduledStatus`.
async fn cancel(app: App, actor: Actor, req: CancelScheduledStatus) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let state: Option<State> =
        sqlx::query_scalar("select state from scheduled_statuses where id = $1 and workspace_id = $2 and member_id = $3 for update")
            .bind(req.scheduled)
            .bind(actor.workspace)
            .bind(actor.member)
            .fetch_optional(change.db())
            .await?;
    match state {
        None => return Err(ApiError::not_found("That scheduled status doesn't exist.").into()),
        Some(State::Active) => {
            return Err(ApiError::conflict("That scheduled status has already started. Clear your status instead.").into());
        }
        Some(State::Ended) => return Err(ApiError::conflict("That scheduled status has already ended.").into()),
        Some(State::Pending) => {}
    }

    sqlx::query("delete from scheduled_statuses where id = $1").bind(req.scheduled).execute(change.db()).await?;
    change.log(Audience::Member(actor.member), &Event::ScheduledStatusRemoved { scheduled: req.scheduled }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Processes up to one batch of due scheduled-status starts and ends per workspace, isolating
/// per-workspace errors and reporting whether more backlog likely remains or any workspace failed.
///
/// # Errors
///
/// When the database pool is closed or the workspace discovery query fails.
pub(crate) async fn process_due_pass(app: &App, backoff: &mut WorkspaceBackoff) -> Result<DuePassOutcome> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let skipped = backoff.skipped(now);
    let workspaces: Vec<(WorkspaceId, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select workspace_id, min(due_at)
           from (
               select workspace_id, min(starts_at) as due_at
                 from scheduled_statuses
                where state = 'pending' and starts_at <= $1 and not (workspace_id = any($3))
                group by workspace_id
               union all
               select workspace_id, min(ends_at) as due_at
                 from scheduled_statuses
                where state = 'active' and ends_at <= $1 and not (workspace_id = any($3))
                group by workspace_id
           ) due
          group by workspace_id
          order by min(due_at)
          limit $2",
    )
    .bind(now_sql)
    .bind(DUE_WORKSPACES)
    .bind(&skipped)
    .fetch_all(&app.db)
    .await?;
    let oldest_timestamp = if skipped.is_empty() {
        workspaces.first().map(|(_, due)| *due)
    } else {
        // Measure without the retry-backoff filter using `scheduled_statuses_due_start` and
        // `scheduled_statuses_due_end` so stuck workspaces never hide overdue status transitions.
        sqlx::query_scalar(
            "select least(
                 (select min(starts_at) from scheduled_statuses where state = 'pending' and starts_at <= $1),
                 (select min(ends_at) from scheduled_statuses where state = 'active' and ends_at <= $1)
             )",
        )
        .bind(now_sql)
        .fetch_one(&app.db)
        .await?
    };
    app.metrics.set_worker_oldest_due_age(Worker::ScheduledStatuses, due_age(now, oldest_timestamp));
    if workspaces.is_empty() {
        return Ok(DuePassOutcome { more: false, had_failure: false });
    }

    let hit_ws_limit = workspaces.len() >= DUE_WORKSPACES as usize;
    let (mut processed, mut full_batch, mut backed_off) = (0usize, false, 0usize);
    for (workspace, _) in workspaces {
        if app.drain.is_stopping() {
            return Ok(DuePassOutcome { more: false, had_failure: backed_off > 0 });
        }
        match process_due_workspace(app, workspace, now, now_sql).await {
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
                // `%error` uses `Display` and never logs status text.
                tracing::warn!(%error, "couldn't process due scheduled statuses for workspace");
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

/// Runs one workspace's due scheduled-status batch in a transaction, rolling back cleanly before
/// returning any error so locks and pool connections are released immediately.
async fn process_due_workspace(
    app: &App,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let Some(mut change) = Change::try_begin(app, workspace).await? else {
        return Ok(WorkspaceOutcome::Busy);
    };
    match process_due_in_change(&mut change, workspace, now, now_sql).await {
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

/// Reconciles up to [`DUE_BATCH`] members with due scheduled status starts or ends inside `change`.
async fn process_due_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let member_ids: Vec<MemberId> = sqlx::query_scalar(
        "select member_id
           from (
               select member_id, min(starts_at) as due_at
                 from scheduled_statuses
                where workspace_id = $1 and state = 'pending' and starts_at <= $2
                group by member_id
               union all
               select member_id, min(ends_at) as due_at
                 from scheduled_statuses
                where workspace_id = $1 and state = 'active' and ends_at <= $2
                group by member_id
           ) due
          group by member_id
          order by min(due_at), member_id
          limit $3",
    )
    .bind(workspace)
    .bind(now_sql)
    .bind(DUE_BATCH)
    .fetch_all(change.db())
    .await?;
    if member_ids.is_empty() {
        return Ok(WorkspaceOutcome::Empty);
    }
    let count = member_ids.len();
    let full_batch = count >= DUE_BATCH as usize;

    for member_id in member_ids {
        reconcile_member(change, workspace, member_id, now, now_sql).await?;
    }
    Ok(WorkspaceOutcome::Processed { count, full_batch })
}

/// Reconciles every due pending start and active end for one member in a single step, updating
/// `scheduled_statuses`, `members`, private owner events, and public `MemberUpdated` events once.
async fn reconcile_member(
    change: &mut Change,
    workspace: WorkspaceId,
    member_id: MemberId,
    now: Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<()> {
    let member_row: Option<MemberWithPrev> = sqlx::query_as(concat!(
        "select ",
        member_columns!(),
        ", prev_status_emoji, prev_status_text, prev_status_until, prev_status_pause_notifications
           from members
          where workspace_id = $1 and id = $2
            for update"
    ))
    .bind(workspace)
    .bind(member_id)
    .fetch_optional(change.db())
    .await?;
    let Some(member_row) = member_row else {
        return Ok(());
    };

    let rows: Vec<ScheduledStatusRow> = sqlx::query_as(
        "select id, emoji, text, starts_at, ends_at, pause_notifications, state, created_at, updated_at
           from scheduled_statuses
          where workspace_id = $1 and member_id = $2
            and (state = 'active' or (state = 'pending' and starts_at <= $3))
          order by starts_at asc, id asc
            for update",
    )
    .bind(workspace)
    .bind(member_id)
    .bind(now_sql)
    .fetch_all(change.db())
    .await?;
    if rows.is_empty() {
        return Ok(());
    }

    let mut active_rows = Vec::new();
    let mut due_pending_rows = Vec::new();
    for row in rows {
        match row.state {
            State::Active => active_rows.push(row),
            State::Pending => due_pending_rows.push(row),
            State::Ended => {}
        }
    }
    let had_active_before = !active_rows.is_empty();

    // Inactive members (deactivated or expired guests) never start scheduled statuses and never
    // broadcast profile updates when an earlier active schedule finishes.
    if member_row.member.is_inactive(now) {
        let all_ids: Vec<ScheduledStatusId> = active_rows.iter().chain(&due_pending_rows).map(|r| r.id).collect();
        sqlx::query("update scheduled_statuses set state = 'ended', updated_at = $2 where id = any($1)")
            .bind(&all_ids)
            .bind(now_sql)
            .execute(change.db())
            .await?;
        if had_active_before {
            // Clear the expired active schedule columns silently so `members::expire_statuses` will
            // not broadcast a profile update for an inactive member on its next tick.
            sqlx::query(
                "update members
                    set status_emoji = '',
                        status_text = '',
                        status_until = null,
                        status_pause_notifications = false,
                        prev_status_emoji = '',
                        prev_status_text = '',
                        prev_status_until = null,
                        prev_status_pause_notifications = false
                  where id = $1",
            )
            .bind(member_id)
            .execute(change.db())
            .await?;
        }
        return Ok(());
    }

    let (cur_emoji, cur_text, cur_until, cur_pause) = member_row.member.raw_status();
    let current_status =
        StoredStatus { emoji: cur_emoji.to_owned(), text: cur_text.to_owned(), until: cur_until, pause_notifications: cur_pause };
    let prev_status = StoredStatus {
        emoji: member_row.prev_status_emoji,
        text: member_row.prev_status_text,
        until: member_row.prev_status_until.map(|t| t.to_jiff()),
        pause_notifications: member_row.prev_status_pause_notifications,
    };

    // Preserve the saved pre-schedule status whenever a scheduled status was already active;
    // otherwise snapshot the member's current manual status if it has not already expired.
    let mut base = if had_active_before { prev_status.clone().active_at(now) } else { current_status.clone().active_at(now) };

    let mut still_active = Vec::new();
    let mut ended_ids = Vec::new();
    for row in active_rows {
        if row.ends_at.is_some_and(|end| end.to_jiff() <= now) {
            ended_ids.push(row.id);
        } else {
            still_active.push(row);
        }
    }

    let removed_for_owner: Vec<ScheduledStatusId> = due_pending_rows.iter().map(|r| r.id).collect();
    let mut newly_active_ids = Vec::new();
    for row in due_pending_rows {
        match row.ends_at.map(|t| t.to_jiff()) {
            // Window completely elapsed while the server was down: drop without flashing it.
            Some(end) if end <= now => ended_ids.push(row.id),
            // Open-ended status: supersedes any active timed statuses and becomes the new base.
            None => {
                for superseded in still_active.drain(..) {
                    ended_ids.push(superseded.id);
                }
                newly_active_ids.clear();
                ended_ids.push(row.id);
                base = StoredStatus { emoji: row.emoji, text: row.text, until: None, pause_notifications: row.pause_notifications };
            }
            // Timed status currently inside its window.
            Some(_) => {
                newly_active_ids.push(row.id);
                still_active.push(row);
            }
        }
    }

    if !ended_ids.is_empty() {
        sqlx::query("update scheduled_statuses set state = 'ended', updated_at = $2 where id = any($1)")
            .bind(&ended_ids)
            .bind(now_sql)
            .execute(change.db())
            .await?;
    }
    if !newly_active_ids.is_empty() {
        sqlx::query("update scheduled_statuses set state = 'active', updated_at = $2 where id = any($1)")
            .bind(&newly_active_ids)
            .bind(now_sql)
            .execute(change.db())
            .await?;
    }

    // Among overlapping active timed statuses, the latest-started one wins (breaking ties by ID).
    let winner = still_active.iter().max_by_key(|row| (row.starts_at.to_jiff(), row.id));
    let (next_status, next_prev) = match winner {
        Some(active) => (
            StoredStatus {
                emoji: active.emoji.clone(),
                text: active.text.clone(),
                until: active.ends_at.map(|t| t.to_jiff()),
                pause_notifications: active.pause_notifications,
            },
            base,
        ),
        None => (base.active_at(now), StoredStatus::empty()),
    };

    let status_changed = next_status != current_status;
    let prev_changed = next_prev != prev_status;
    if status_changed || prev_changed {
        let updated = update_member_status(change.db(), member_id, &next_status, &next_prev).await?;
        if status_changed {
            members::announce(change, updated.into_member(now)).await?;
        }
    }

    for id in removed_for_owner {
        change.log(Audience::Member(member_id), &Event::ScheduledStatusRemoved { scheduled: id }).await?;
    }
    Ok(())
}

/// Persists `next_status` and `next_prev` on `members` and returns the updated [`MemberRow`].
async fn update_member_status(
    db: &mut PgConnection,
    member_id: MemberId,
    next_status: &StoredStatus,
    next_prev: &StoredStatus,
) -> Result<MemberRow> {
    Ok(sqlx::query_as(concat!(
        "update members
            set status_emoji = $2,
                status_text = $3,
                status_until = $4,
                status_pause_notifications = $5,
                prev_status_emoji = $6,
                prev_status_text = $7,
                prev_status_until = $8,
                prev_status_pause_notifications = $9
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(member_id)
    .bind(&next_status.emoji)
    .bind(&next_status.text)
    .bind(next_status.until.map(jiff_sqlx::Timestamp::from))
    .bind(next_status.pause_notifications)
    .bind(&next_prev.emoji)
    .bind(&next_prev.text)
    .bind(next_prev.until.map(jiff_sqlx::Timestamp::from))
    .bind(next_prev.pause_notifications)
    .fetch_one(db)
    .await?)
}
