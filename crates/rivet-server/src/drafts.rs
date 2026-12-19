//! Per-member drafts synced across devices, with server-assigned versions and clear tombstones.

use rivet_core::drafts::{Clear, ClearOutput, Draft, List, ListOutput, Set, SetOutput};
use rivet_core::message::MAX_TEXT;
use rivet_core::{ApiError, ChannelId, Event, EventSeq, MessageId};
use uuid::Uuid;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{access, writable};
use crate::reminders::pg_timestamp;
use crate::rpc::Rpc;
use crate::{App, Result, messages};

/// The methods of [`rivet_core::drafts`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(set).on(clear).on(list)
}

/// One row from the `drafts` table, including cleared tombstones (`text` is `None`).
#[derive(Debug, sqlx::FromRow)]
struct DraftRow {
    /// Channel the draft belongs to.
    channel_id: ChannelId,
    /// Optional thread root in the channel.
    thread_id: Option<MessageId>,
    /// Draft text, or `None` when cleared.
    text: Option<String>,
    /// Server-assigned version (`EventSeq`).
    version: EventSeq,
    /// When the draft or tombstone was last updated.
    updated_at: jiff_sqlx::Timestamp,
}

impl DraftRow {
    /// Converts a non-cleared row into a [`Draft`].
    fn into_draft(self) -> Option<Draft> {
        Some(Draft {
            channel: self.channel_id,
            thread: self.thread_id,
            text: self.text?,
            version: self.version,
            updated_at: self.updated_at.to_jiff(),
        })
    }
}

/// Maps `Option<MessageId>` to the non-null `thread_key` column stored in `drafts`.
fn thread_key(thread: Option<MessageId>) -> Uuid {
    thread.map_or(Uuid::nil(), |id| id.0)
}

/// Saves or replaces the caller's draft for `(channel, thread)`.
///
/// Last write wins by the server's `EventSeq` version, except when a newer clear tombstone exists
/// past `req.base_version`, preventing an older device from resurrecting a cleared draft.
async fn set(app: App, actor: Actor, req: Set) -> Result<SetOutput> {
    if req.text.is_empty() {
        return Err(ApiError::invalid("Draft text can't be empty. Use drafts.clear to remove a draft.").into());
    }
    if req.text.chars().count() > MAX_TEXT {
        return Err(ApiError::invalid("That's too long for a draft.").into());
    }
    let key = thread_key(req.thread);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    writable(change.db(), &actor, req.channel).await?;
    if let Some(root) = req.thread {
        messages::check_thread_root(change.db(), req.channel, root).await?;
    }

    let existing: Option<DraftRow> = sqlx::query_as(
        "select channel_id, thread_id, text, version, updated_at
           from drafts
          where workspace_id = $1 and member_id = $2 and channel_id = $3 and thread_key = $4
            for update",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .bind(key)
    .fetch_optional(change.db())
    .await?;

    if let Some(row) = existing {
        // Treat an unknown or older `base_version` as older than a recorded clear so a delayed save
        // from another device cannot resurrect a cleared draft; returning `row.version` lets a
        // device whose user typed something new save on top of it.
        if row.text.is_none() && req.base_version.is_none_or(|base| row.version > base) {
            return Ok(SetOutput { draft: None, version: row.version });
        }
        if row.text.as_deref() == Some(req.text.as_str()) {
            let version = row.version;
            return Ok(SetOutput { draft: row.into_draft(), version });
        }
    }

    let version = change.reserve();
    let saved: DraftRow = sqlx::query_as(
        "insert into drafts (workspace_id, member_id, channel_id, thread_id, text, version, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (member_id, channel_id, thread_key) do update
            set text = excluded.text,
                version = excluded.version,
                updated_at = excluded.updated_at
         returning channel_id, thread_id, text, version, updated_at",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .bind(req.thread)
    .bind(&req.text)
    .bind(version)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let draft =
        Draft { channel: saved.channel_id, thread: saved.thread_id, text: req.text, version, updated_at: saved.updated_at.to_jiff() };
    change.log_at(version, Audience::Member(actor.member), &Event::DraftUpdated { draft: draft.clone() }).await?;
    change.commit().await?;
    Ok(SetOutput { draft: Some(draft), version })
}

/// Clears the caller's draft for `(channel, thread)`, leaving a tombstone version.
async fn clear(app: App, actor: Actor, req: Clear) -> Result<ClearOutput> {
    let key = thread_key(req.thread);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let existing: Option<DraftRow> = sqlx::query_as(
        "select channel_id, thread_id, text, version, updated_at
           from drafts
          where workspace_id = $1 and member_id = $2 and channel_id = $3 and thread_key = $4
            for update",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .bind(key)
    .fetch_optional(change.db())
    .await?;

    match existing {
        None => {
            // Verify channel (and optional thread) access so callers cannot probe hidden places,
            // then record a tombstone row (one per member and place) so a delayed first `drafts.set`
            // from another device cannot resurrect the cleared draft.
            access(change.db(), &actor, req.channel).await?;
            if let Some(root) = req.thread {
                messages::check_thread_root(change.db(), req.channel, root).await?;
            }
            let version = change.reserve();
            sqlx::query(
                "insert into drafts (workspace_id, member_id, channel_id, thread_id, text, version, updated_at)
                 values ($1, $2, $3, $4, null, $5, $6)",
            )
            .bind(actor.workspace)
            .bind(actor.member)
            .bind(req.channel)
            .bind(req.thread)
            .bind(version)
            .bind(now_sql)
            .execute(change.db())
            .await?;

            change
                .log_at(version, Audience::Member(actor.member), &Event::DraftCleared { channel: req.channel, thread: req.thread, version })
                .await?;
            change.commit().await?;
            Ok(ClearOutput { version })
        }
        Some(row) if row.text.is_none() => Ok(ClearOutput { version: row.version }),
        Some(_) => {
            let version = change.reserve();
            sqlx::query(
                "update drafts
                    set text = null, version = $5, updated_at = $6
                  where workspace_id = $1 and member_id = $2 and channel_id = $3 and thread_key = $4",
            )
            .bind(actor.workspace)
            .bind(actor.member)
            .bind(req.channel)
            .bind(key)
            .bind(version)
            .bind(now_sql)
            .execute(change.db())
            .await?;

            change
                .log_at(version, Audience::Member(actor.member), &Event::DraftCleared { channel: req.channel, thread: req.thread, version })
                .await?;
            change.commit().await?;
            Ok(ClearOutput { version })
        }
    }
}

/// Lists all of the caller's active (non-cleared) drafts in one repeatable-read snapshot.
async fn list(app: App, actor: Actor, _req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let rows: Vec<DraftRow> = sqlx::query_as(
        "select channel_id, thread_id, text, version, updated_at
           from drafts
          where workspace_id = $1 and member_id = $2 and text is not null
          order by updated_at desc, channel_id asc, thread_key asc",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let drafts = rows.into_iter().filter_map(DraftRow::into_draft).collect();
    Ok(ListOutput { drafts, seq })
}
