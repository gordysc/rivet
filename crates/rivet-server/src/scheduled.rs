//! Scheduled messages: create, list, edit, cancel, send now, and exactly-once due delivery.

use std::collections::HashSet;

use rivet_core::file::MAX_PER_MESSAGE;
use rivet_core::message::Message;
use rivet_core::scheduled::{Cancel, Create, Edit, List, ListOutput, ScheduledMessage, ScheduledStatus, SendNow};
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, FileId, MemberId, MessageId, ScheduledMessageId, WorkspaceId, markup};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::writable;
use crate::metrics::Worker;
use crate::reminders::{DUE_BATCH, DUE_WORKSPACES, DuePassOutcome, WorkspaceBackoff, WorkspaceOutcome, due_age, pg_timestamp};
use crate::rpc::Rpc;
use crate::{App, Error, Result, messages};

/// Expands at compile time to the select clause matching [`ScheduledRow`] from `scheduled_messages s`.
macro_rules! scheduled_select {
    () => {
        "select s.id, s.author_id, s.channel_id, s.thread_id, s.broadcast, s.text,
                array(select file_id from scheduled_message_files where scheduled_message_id = s.id order by position, file_id) as files,
                s.send_at, s.status, s.failure_reason, s.sent_message_id, s.created_at, s.updated_at
           from scheduled_messages s "
    };
}

/// The methods of [`rivet_core::scheduled`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(list).on(edit).on(cancel).on(send_now)
}

/// One row from `scheduled_messages` together with its ordered attached file IDs.
#[derive(Debug, sqlx::FromRow)]
struct ScheduledRow {
    /// Its ID.
    id: ScheduledMessageId,
    /// Who scheduled the message.
    author_id: MemberId,
    /// Target channel ID.
    channel_id: ChannelId,
    /// Optional thread root ID.
    thread_id: Option<MessageId>,
    /// Whether a thread reply also shows in the channel.
    broadcast: bool,
    /// Message text in mrkdwn.
    text: String,
    /// Ordered attached file IDs.
    files: Vec<FileId>,
    /// When to post the message.
    send_at: jiff_sqlx::Timestamp,
    /// Current delivery status.
    status: ScheduledStatus,
    /// Failure reason when `status` is `Failed`.
    failure_reason: Option<String>,
    /// Posted message ID when `status` is `Sent`.
    sent_message_id: Option<MessageId>,
    /// When the message was scheduled.
    created_at: jiff_sqlx::Timestamp,
    /// When the scheduled message last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<ScheduledRow> for ScheduledMessage {
    fn from(row: ScheduledRow) -> Self {
        Self {
            id: row.id,
            channel: row.channel_id,
            thread: row.thread_id,
            broadcast: row.broadcast,
            text: row.text,
            files: row.files,
            send_at: row.send_at.to_jiff(),
            status: row.status,
            failure_reason: row.failure_reason,
            message: row.sent_message_id,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Validates file list length and uniqueness before opening a transaction.
fn check_file_list(files: &[FileId]) -> Result<()> {
    if files.len() > MAX_PER_MESSAGE {
        return Err(ApiError::invalid(format!("A message can carry up to {MAX_PER_MESSAGE} files.")).into());
    }
    let unique: HashSet<FileId> = files.iter().copied().collect();
    if unique.len() != files.len() {
        return Err(ApiError::invalid("A file can only be attached once.").into());
    }
    Ok(())
}

/// Verifies every file belongs to `actor`, is unshared, is not the workspace icon, is not
/// reserved by another scheduled message, and is not still shown by a forwarded message.
async fn check_files(db: &mut PgConnection, actor: &Actor, files: &[FileId], except: Option<ScheduledMessageId>) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let rows: Vec<(FileId, MemberId, Option<MessageId>, bool, bool, bool)> = sqlx::query_as(
        "select f.id, f.uploaded_by, f.message_id,
                exists(select from workspaces w where w.id = $2 and w.icon_file_id = f.id),
                exists(select from scheduled_message_files smf
                        where smf.file_id = f.id and ($3::uuid is null or smf.scheduled_message_id <> $3)),
                exists(select from forwarded_files ff where ff.file_id = f.id)
           from files f where f.id = any($1) and f.workspace_id = $2 for update of f",
    )
    .bind(files)
    .bind(actor.workspace)
    .bind(except)
    .fetch_all(db)
    .await?;
    if rows.len() != files.len() || rows.iter().any(|(_, uploader, _, _, _, _)| *uploader != actor.member) {
        return Err(ApiError::not_found("One of those files doesn't exist, or isn't yours.").into());
    }
    if rows.iter().any(|(_, _, message, is_icon, scheduled, forwarded)| message.is_some() || *is_icon || *scheduled || *forwarded) {
        return Err(ApiError::conflict("One of those files has already been shared.").into());
    }
    Ok(())
}

/// Replaces the file attachments for `scheduled_id` in order.
async fn set_files(db: &mut PgConnection, scheduled_id: ScheduledMessageId, files: &[FileId]) -> Result<()> {
    sqlx::query("delete from scheduled_message_files where scheduled_message_id = $1").bind(scheduled_id).execute(&mut *db).await?;
    for (position, file_id) in files.iter().enumerate() {
        sqlx::query("insert into scheduled_message_files (scheduled_message_id, file_id, position) values ($1, $2, $3)")
            .bind(scheduled_id)
            .bind(file_id)
            .bind(i16::try_from(position).unwrap_or(i16::MAX))
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

/// Fetches one scheduled message row owned by `author`, locking it for update.
async fn lock_own(db: &mut PgConnection, workspace: WorkspaceId, author: MemberId, id: ScheduledMessageId) -> Result<ScheduledRow> {
    let row: Option<ScheduledRow> =
        sqlx::query_as(concat!(scheduled_select!(), "where s.id = $1 and s.workspace_id = $2 and s.author_id = $3 for update of s"))
            .bind(id)
            .bind(workspace)
            .bind(author)
            .fetch_optional(db)
            .await?;
    row.ok_or_else(|| ApiError::not_found("That scheduled message doesn't exist.").into())
}

/// Schedules a message to post later in a channel, DM or thread.
async fn create(app: App, actor: Actor, req: Create) -> Result<ScheduledMessage> {
    check_file_list(&req.files)?;
    let text = messages::check_text(&req.text, !req.files.is_empty())?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let send_at = pg_timestamp(req.send_at)?;
    if send_at <= now {
        return Err(ApiError::invalid("Choose a time in the future.").into());
    }
    writable(change.db(), &actor, req.channel).await?;
    messages::check_mention_everyone(change.db(), &actor, &markup::mentions(text)).await?;
    if let Some(root) = req.thread {
        messages::check_thread_root(change.db(), req.channel, root).await?;
    }
    check_files(change.db(), &actor, &req.files, None).await?;

    let id = ScheduledMessageId::new();
    let broadcast = req.thread.is_some() && req.broadcast;
    sqlx::query(
        "insert into scheduled_messages
            (id, workspace_id, author_id, channel_id, thread_id, broadcast, text, send_at, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .bind(req.thread)
    .bind(broadcast)
    .bind(text)
    .bind(jiff_sqlx::Timestamp::from(send_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;
    set_files(change.db(), id, &req.files).await?;

    let message = ScheduledMessage {
        id,
        channel: req.channel,
        thread: req.thread,
        broadcast,
        text: text.to_owned(),
        files: req.files,
        send_at,
        status: ScheduledStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: now,
        updated_at: now,
    };
    change.log(Audience::Member(actor.member), &Event::ScheduledMessageUpdated { message: message.clone() }).await?;
    change.commit().await?;
    Ok(message)
}

/// Lists the caller's pending and failed scheduled messages in one repeatable-read snapshot.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let rows: Vec<ScheduledRow> = sqlx::query_as(concat!(
        scheduled_select!(),
        "where s.workspace_id = $1 and s.author_id = $2
           and s.status in ('pending', 'failed') and ($3::uuid is null or s.channel_id = $3)
          order by s.send_at asc, s.id asc"
    ))
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ListOutput { messages: rows.into_iter().map(Into::into).collect(), seq })
}

/// Edits one of the caller's pending scheduled messages.
async fn edit(app: App, actor: Actor, req: Edit) -> Result<ScheduledMessage> {
    if let Some(files) = &req.files {
        check_file_list(files)?;
    }
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let req_send_at = req.send_at.map(pg_timestamp).transpose()?;
    if req_send_at.is_some_and(|send_at| send_at <= now) {
        return Err(ApiError::invalid("Choose a time in the future.").into());
    }
    let existing = lock_own(change.db(), actor.workspace, actor.member, req.scheduled).await?;
    match existing.status {
        ScheduledStatus::Pending => {}
        ScheduledStatus::Sent => return Err(ApiError::conflict("That scheduled message has already been sent.").into()),
        ScheduledStatus::Failed => {
            return Err(ApiError::conflict("Failed scheduled messages can't be edited. Cancel it and schedule a new one.").into());
        }
    }
    writable(change.db(), &actor, existing.channel_id).await?;

    let next_files = req.files.as_deref().unwrap_or(&existing.files);
    let next_text = messages::check_text(req.text.as_deref().unwrap_or(&existing.text), !next_files.is_empty())?;
    messages::check_mention_everyone(change.db(), &actor, &markup::mentions(next_text)).await?;
    let next_send_at = req_send_at.unwrap_or_else(|| existing.send_at.to_jiff());
    let next_broadcast = existing.thread_id.is_some() && req.broadcast.unwrap_or(existing.broadcast);
    if let Some(files) = &req.files {
        check_files(change.db(), &actor, files, Some(existing.id)).await?;
    }

    if next_text == existing.text
        && next_send_at == existing.send_at.to_jiff()
        && next_broadcast == existing.broadcast
        && next_files == existing.files.as_slice()
    {
        return Ok(existing.into());
    }

    sqlx::query("update scheduled_messages set text = $2, send_at = $3, broadcast = $4, updated_at = $5 where id = $1")
        .bind(existing.id)
        .bind(next_text)
        .bind(jiff_sqlx::Timestamp::from(next_send_at))
        .bind(next_broadcast)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    if let Some(files) = &req.files {
        set_files(change.db(), existing.id, files).await?;
    }

    let message = ScheduledMessage {
        id: existing.id,
        channel: existing.channel_id,
        thread: existing.thread_id,
        broadcast: next_broadcast,
        text: next_text.to_owned(),
        files: next_files.to_vec(),
        send_at: next_send_at,
        status: ScheduledStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: existing.created_at.to_jiff(),
        updated_at: now,
    };
    change.log(Audience::Member(actor.member), &Event::ScheduledMessageUpdated { message: message.clone() }).await?;
    change.commit().await?;
    Ok(message)
}

/// Cancels a pending scheduled message or dismisses a failed one.
async fn cancel(app: App, actor: Actor, req: Cancel) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let status: Option<ScheduledStatus> =
        sqlx::query_scalar("select status from scheduled_messages where id = $1 and workspace_id = $2 and author_id = $3 for update")
            .bind(req.scheduled)
            .bind(actor.workspace)
            .bind(actor.member)
            .fetch_optional(change.db())
            .await?;
    match status {
        None => return Err(ApiError::not_found("That scheduled message doesn't exist.").into()),
        Some(ScheduledStatus::Sent) => return Err(ApiError::conflict("That scheduled message has already been sent.").into()),
        Some(ScheduledStatus::Pending | ScheduledStatus::Failed) => {}
    }

    sqlx::query("delete from scheduled_messages where id = $1").bind(req.scheduled).execute(change.db()).await?;
    change.log(Audience::Member(actor.member), &Event::ScheduledMessageRemoved { scheduled: req.scheduled }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Posts one of the caller's pending scheduled messages immediately in one transaction.
async fn send_now(app: App, actor: Actor, req: SendNow) -> Result<Message> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let existing = lock_own(change.db(), actor.workspace, actor.member, req.scheduled).await?;
    match existing.status {
        ScheduledStatus::Pending => {}
        ScheduledStatus::Sent => return Err(ApiError::conflict("That scheduled message has already been sent.").into()),
        ScheduledStatus::Failed => return Err(ApiError::conflict("That scheduled message already failed to send.").into()),
    }

    let files = load_sendable_files(change.db(), actor.workspace, actor.member, existing.id).await?;
    let text = messages::check_text(&existing.text, !files.is_empty())?;
    let (posted, wake_links) = messages::post_scheduled(
        &mut change,
        &actor,
        existing.channel_id,
        text,
        existing.thread_id,
        existing.broadcast,
        existing.id.0,
        &files,
        now,
    )
    .await?;
    mark_sent(&mut change, existing.id, actor.member, posted.id, now_sql).await?;
    change.commit().await?;
    if wake_links {
        app.links.wake();
    }
    Ok(posted)
}

/// Loads still-unshared, non-icon files attached to `scheduled_id` in order, locking their rows.
async fn load_sendable_files(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    author: MemberId,
    scheduled_id: ScheduledMessageId,
) -> Result<Vec<FileId>> {
    Ok(sqlx::query_scalar(
        "select smf.file_id from scheduled_message_files smf join files f on f.id = smf.file_id
          where smf.scheduled_message_id = $1 and f.workspace_id = $2 and f.uploaded_by = $3
            and f.message_id is null
            and not exists (select from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id)
          order by smf.position, smf.file_id for update of f",
    )
    .bind(scheduled_id)
    .bind(workspace)
    .bind(author)
    .fetch_all(db)
    .await?)
}

/// Marks every pending scheduled message targeting `channel` as failed before the channel is
/// deleted, releasing any reserved files back to their authors as unshared uploads and notifying
/// only each author inside the same [`Change`].
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_channel_deleted(change: &mut Change, channel: ChannelId, now: jiff::Timestamp) -> Result<()> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let rows: Vec<ScheduledRow> = sqlx::query_as(concat!(
        scheduled_select!(),
        "where s.workspace_id = $1 and s.channel_id = $2 and s.status = 'pending'
          order by s.send_at, s.id for update of s"
    ))
    .bind(change.workspace())
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    for row in rows {
        mark_failed(change, row, "That channel was deleted.", now, now_sql).await?;
    }
    Ok(())
}

/// Returns pending scheduled messages in `workspace` that reserve `file`, before `file` is deleted.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn ids_using_file(db: &mut PgConnection, workspace: WorkspaceId, file: FileId) -> Result<Vec<ScheduledMessageId>> {
    Ok(sqlx::query_scalar(
        "select smf.scheduled_message_id
           from scheduled_message_files smf
           join scheduled_messages s on s.id = smf.scheduled_message_id
          where s.workspace_id = $1 and s.status = 'pending' and smf.file_id = $2
          order by s.send_at, s.id",
    )
    .bind(workspace)
    .bind(file)
    .fetch_all(db)
    .await?)
}

/// Updates pending scheduled messages after one of their reserved files was deleted.
///
/// Sends `ScheduledMessageUpdated` to each author with the remaining files; if a scheduled message
/// has neither text nor files left, marks it failed immediately with a reason.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_file_deleted(change: &mut Change, ids: &[ScheduledMessageId], now: jiff::Timestamp) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let rows: Vec<ScheduledRow> = sqlx::query_as(concat!(
        scheduled_select!(),
        "where s.workspace_id = $1 and s.id = any($2) and s.status = 'pending'
          order by s.send_at, s.id for update of s"
    ))
    .bind(change.workspace())
    .bind(ids)
    .fetch_all(change.db())
    .await?;
    for row in rows {
        if row.text.trim().is_empty() && row.files.is_empty() {
            mark_failed(change, row, "The attached file was deleted.", now, now_sql).await?;
            continue;
        }
        let author = row.author_id;
        sqlx::query("update scheduled_messages set updated_at = $2 where id = $1").bind(row.id).bind(now_sql).execute(change.db()).await?;
        let mut message: ScheduledMessage = row.into();
        message.updated_at = now;
        change.log(Audience::Member(author), &Event::ScheduledMessageUpdated { message }).await?;
    }
    Ok(())
}

/// Marks a scheduled message as sent and removes it from the author's scheduled list inside the
/// same [`Change`] transaction that inserted the posted message.
async fn mark_sent(
    change: &mut Change,
    id: ScheduledMessageId,
    author: MemberId,
    message_id: MessageId,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<()> {
    sqlx::query("delete from scheduled_message_files where scheduled_message_id = $1").bind(id).execute(change.db()).await?;
    sqlx::query("update scheduled_messages set status = 'sent', sent_message_id = $2, sent_at = $3, updated_at = $3 where id = $1")
        .bind(id)
        .bind(message_id)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    change.log(Audience::Member(author), &Event::ScheduledMessageRemoved { scheduled: id }).await
}

/// Marks a scheduled message as failed with a human-readable reason and notifies only its author.
async fn mark_failed(
    change: &mut Change,
    row: ScheduledRow,
    reason: &str,
    now: jiff::Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<()> {
    let author = row.author_id;
    sqlx::query("delete from scheduled_message_files where scheduled_message_id = $1").bind(row.id).execute(change.db()).await?;
    sqlx::query("update scheduled_messages set status = 'failed', failure_reason = $2, updated_at = $3 where id = $1")
        .bind(row.id)
        .bind(reason)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    let mut message: ScheduledMessage = row.into();
    message.files.clear();
    message.status = ScheduledStatus::Failed;
    message.failure_reason = Some(reason.to_owned());
    message.updated_at = now;
    change.log(Audience::Member(author), &Event::ScheduledMessageUpdated { message }).await
}

/// Delivers up to one batch of due scheduled messages per workspace, isolating per-workspace
/// errors and reporting whether more backlog likely remains or any workspace failed.
pub(crate) async fn deliver_due_pass(app: &App, backoff: &mut WorkspaceBackoff) -> Result<DuePassOutcome> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let skipped = backoff.skipped(now);
    let workspaces: Vec<(WorkspaceId, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select workspace_id, min(send_at) from scheduled_messages
          where status = 'pending' and send_at <= $1
            and not (workspace_id = any($3))
          group by workspace_id order by min(send_at) limit $2",
    )
    .bind(now_sql)
    .bind(DUE_WORKSPACES)
    .bind(&skipped)
    .fetch_all(&app.db)
    .await?;
    let oldest_timestamp = if skipped.is_empty() {
        workspaces.first().map(|(_, due)| *due)
    } else {
        // Measure without the retry-backoff filter using `scheduled_messages_due` so stuck
        // workspaces never hide overdue scheduled messages.
        sqlx::query_scalar(
            "select min(send_at) from scheduled_messages
              where status = 'pending' and send_at <= $1",
        )
        .bind(now_sql)
        .fetch_one(&app.db)
        .await?
    };
    app.metrics.set_worker_oldest_due_age(Worker::ScheduledMessages, due_age(now, oldest_timestamp));
    if workspaces.is_empty() {
        return Ok(DuePassOutcome { more: false, had_failure: false });
    }

    let hit_ws_limit = workspaces.len() >= DUE_WORKSPACES as usize;
    let (mut processed, mut full_batch, mut backed_off) = (0usize, false, 0usize);
    for (workspace, _) in workspaces {
        if app.drain.is_stopping() {
            return Ok(DuePassOutcome { more: false, had_failure: backed_off > 0 });
        }
        match deliver_due_workspace(app, workspace, now, now_sql).await {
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
                // `%error` uses `Display` and never logs scheduled message text.
                tracing::warn!(%error, "couldn't deliver scheduled messages for workspace");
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

/// Runs one workspace's scheduled-message delivery batch in a transaction, rolling back cleanly
/// before returning any error so locks and pool connections are released immediately.
async fn deliver_due_workspace(
    app: &App,
    workspace: WorkspaceId,
    now: jiff::Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<WorkspaceOutcome> {
    let Some(mut change) = Change::try_begin(app, workspace).await? else {
        return Ok(WorkspaceOutcome::Busy);
    };
    match deliver_due_in_change(&mut change, workspace, now, now_sql).await {
        Ok((WorkspaceOutcome::Empty, _)) => {
            change.rollback().await;
            Ok(WorkspaceOutcome::Empty)
        }
        Ok((outcome, wake_links)) => {
            change.commit().await?;
            if wake_links {
                app.links.wake();
            }
            Ok(outcome)
        }
        Err(error) => {
            change.rollback().await;
            Err(error)
        }
    }
}

/// Delivers up to [`DUE_BATCH`] due scheduled messages inside `change`, returning the batch
/// outcome and whether any delivered message queued link-preview jobs.
async fn deliver_due_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    now: jiff::Timestamp,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<(WorkspaceOutcome, bool)> {
    let rows: Vec<ScheduledRow> = sqlx::query_as(concat!(
        scheduled_select!(),
        "where s.workspace_id = $1 and s.status = 'pending' and s.send_at <= $2
          order by s.send_at, s.id limit $3 for update of s skip locked"
    ))
    .bind(workspace)
    .bind(now_sql)
    .bind(DUE_BATCH)
    .fetch_all(change.db())
    .await?;
    if rows.is_empty() {
        return Ok((WorkspaceOutcome::Empty, false));
    }
    let count = rows.len();
    let full_batch = count >= DUE_BATCH as usize;
    let mut wake_links = false;

    for row in rows {
        let Some(actor) = Actor::find_active_member(change.db(), workspace, row.author_id, now).await? else {
            mark_failed(change, row, "Your access to this workspace has ended.", now, now_sql).await?;
            continue;
        };
        let files = load_sendable_files(change.db(), workspace, row.author_id, row.id).await?;
        let Ok(text) = messages::check_text(&row.text, !files.is_empty()) else {
            mark_failed(change, row, "There is no text or file left to send.", now, now_sql).await?;
            continue;
        };
        match messages::post_scheduled(change, &actor, row.channel_id, text, row.thread_id, row.broadcast, row.id.0, &files, now).await {
            Ok((posted, woke)) => {
                wake_links |= woke;
                mark_sent(change, row.id, row.author_id, posted.id, now_sql).await?;
            }
            Err(Error::Api(api)) => mark_failed(change, row, &api.message, now, now_sql).await?,
            Err(error) => return Err(error),
        }
    }
    Ok((WorkspaceOutcome::Processed { count, full_batch }, wake_links))
}
