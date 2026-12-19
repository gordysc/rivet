//! Personal saved messages, visible only to the member who saved them.

use jiff::Timestamp;
use rivet_core::message::{Message, MessageKind};
use rivet_core::saved::{DueChange, List, ListOutput, MAX_PAGE, Remove, Save, SavedItem, SavedState, Update};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, MessageId};

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::access;
use crate::rpc::Rpc;
use crate::{App, Result, messages};

/// The methods of [`rivet_core::saved`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(save).on(update).on(remove).on(list)
}

/// One row from the `saved_items` table, before pairing with its [`Message`].
#[derive(Debug, sqlx::FromRow)]
struct SavedRow {
    /// The saved message's ID.
    message_id: MessageId,
    /// Current state: in progress, archived or completed.
    state: SavedState,
    /// Optional due time.
    due_at: Option<jiff_sqlx::Timestamp>,
    /// When the message was first saved.
    saved_at: jiff_sqlx::Timestamp,
    /// When the item last changed.
    updated_at: jiff_sqlx::Timestamp,
    /// Event position of the last change, used for keyset paging.
    updated_seq: EventSeq,
}

impl SavedRow {
    /// Combines this database row with its loaded [`Message`].
    fn into_item(self, message: Message) -> SavedItem {
        SavedItem {
            message,
            state: self.state,
            due_at: self.due_at.map(|t| t.to_jiff()),
            saved_at: self.saved_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
        }
    }
}

/// One saved item together with its message's channel, for access checks during updates.
#[derive(Debug, sqlx::FromRow)]
struct SavedWithChannel {
    /// The saved item columns.
    #[sqlx(flatten)]
    row: SavedRow,
    /// The channel that holds the saved message.
    channel_id: ChannelId,
}

/// Parses a `"{seq}:{message_id}"` paging cursor from [`List::after`].
fn parse_cursor(after: Option<&str>) -> Result<Option<(EventSeq, MessageId)>> {
    let Some(cursor) = after else {
        return Ok(None);
    };
    let (seq, id) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let seq: i64 = seq.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    let id: MessageId = id.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok(Some((EventSeq(seq), id)))
}

/// Truncates sub-microsecond precision to match Postgres `timestamptz`.
fn pg_timestamp(ts: Timestamp) -> Result<Timestamp> {
    Timestamp::from_microsecond(ts.as_microsecond()).map_err(|_| ApiError::invalid("That timestamp is out of range.").into())
}

/// Saves a message for the caller in [`SavedState::InProgress`].
async fn save(app: App, actor: Actor, req: Save) -> Result<SavedItem> {
    let req_due = req.due_at.map(pg_timestamp).transpose()?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = messages::find(change.db(), &actor, req.message).await?;
    if message.kind != MessageKind::Text {
        return Err(ApiError::invalid("Only regular messages can be saved.").into());
    }

    let existing: Option<SavedRow> = sqlx::query_as(
        "select message_id, state, due_at, saved_at, updated_at, updated_seq
           from saved_items
          where workspace_id = $1 and member_id = $2 and message_id = $3",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(message.id)
    .fetch_optional(change.db())
    .await?;
    if let Some(row) = existing
        && row.state == SavedState::InProgress
        && row.due_at.map(|t| t.to_jiff()) == req_due
    {
        return Ok(row.into_item(message));
    }

    let due_at = req_due.map(jiff_sqlx::Timestamp::from);
    let seq = change.reserve();
    let row: SavedRow = sqlx::query_as(
        "insert into saved_items (workspace_id, member_id, message_id, state, due_at, updated_seq)
         values ($1, $2, $3, 'in_progress', $4, $5)
         on conflict (member_id, message_id) do update
            set state = 'in_progress',
                due_at = excluded.due_at,
                due_fired_at = case
                    when saved_items.due_at is distinct from excluded.due_at then null
                    else saved_items.due_fired_at
                end,
                updated_seq = excluded.updated_seq,
                updated_at = now()
         returning message_id, state, due_at, saved_at, updated_at, updated_seq",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(message.id)
    .bind(due_at)
    .bind(seq)
    .fetch_one(change.db())
    .await?;

    let item = row.into_item(message);
    change.log_at(seq, Audience::Member(actor.member), &Event::SavedItemUpdated { item: item.entry() }).await?;
    change.commit().await?;
    Ok(item)
}

/// Changes the state or due time of one of the caller's saved items.
async fn update(app: App, actor: Actor, req: Update) -> Result<SavedItem> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let existing: Option<SavedWithChannel> = sqlx::query_as(
        "select s.message_id, s.state, s.due_at, s.saved_at, s.updated_at, s.updated_seq, m.channel_id
           from saved_items s
           join messages m on m.id = s.message_id and m.workspace_id = s.workspace_id
          where s.workspace_id = $1 and s.member_id = $2 and s.message_id = $3",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.message)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("That saved item doesn't exist.").into());
    };
    // Refuse access when the caller can no longer read the message's channel.
    access(change.db(), &actor, existing.channel_id).await?;

    let current_due = existing.row.due_at.map(|t| t.to_jiff());
    let next_state = req.state.unwrap_or(existing.row.state);
    let next_due = match req.due {
        DueChange::Keep => current_due,
        DueChange::Set(ts) => Some(pg_timestamp(ts)?),
        DueChange::Clear => None,
    };
    if next_state == existing.row.state && next_due == current_due {
        let message = messages::fetch(change.db(), existing.row.message_id).await?;
        return Ok(existing.row.into_item(message));
    }

    let seq = change.reserve();
    let updated: SavedRow = sqlx::query_as(
        "update saved_items
            set state = $3,
                due_at = $4,
                due_fired_at = case when due_at is distinct from $4 then null else due_fired_at end,
                updated_seq = $5,
                updated_at = now()
          where member_id = $1 and message_id = $2
         returning message_id, state, due_at, saved_at, updated_at, updated_seq",
    )
    .bind(actor.member)
    .bind(existing.row.message_id)
    .bind(next_state)
    .bind(next_due.map(jiff_sqlx::Timestamp::from))
    .bind(seq)
    .fetch_one(change.db())
    .await?;

    let message = messages::fetch(change.db(), updated.message_id).await?;
    let item = updated.into_item(message);
    change.log_at(seq, Audience::Member(actor.member), &Event::SavedItemUpdated { item: item.entry() }).await?;
    change.commit().await?;
    Ok(item)
}

/// Removes a message from the caller's saved items.
async fn remove(app: App, actor: Actor, req: Remove) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let deleted = sqlx::query("delete from saved_items where workspace_id = $1 and member_id = $2 and message_id = $3")
        .bind(actor.workspace)
        .bind(actor.member)
        .bind(req.message)
        .execute(change.db())
        .await?;
    if deleted.rows_affected() > 0 {
        change.log(Audience::Member(actor.member), &Event::SavedItemRemoved { message: req.message }).await?;
        change.commit().await?;
    }
    Ok(Empty {})
}

/// Lists one page of the caller's saved items in a given state, omitting any from channels the
/// caller can no longer read.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let cursor = parse_cursor(req.after.as_deref())?;
    let limit = i64::from(req.limit.clamp(1, MAX_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let can_read_public = actor.role > Role::Guest;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    // Fetch one extra row to tell whether another page follows.
    let mut rows: Vec<SavedRow> = match cursor {
        None => {
            sqlx::query_as(
                "select s.message_id, s.state, s.due_at, s.saved_at, s.updated_at, s.updated_seq
                   from saved_items s
                   join messages m on m.id = s.message_id and m.workspace_id = s.workspace_id
                   join channels c on c.id = m.channel_id and c.workspace_id = s.workspace_id
                  where s.workspace_id = $1
                    and s.member_id = $2
                    and s.state = $3
                    and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                         or (c.kind = 'public' and $4))
                  order by s.updated_seq desc, s.message_id desc
                  limit $5",
            )
            .bind(actor.workspace)
            .bind(actor.member)
            .bind(req.state)
            .bind(can_read_public)
            .bind(limit + 1)
            .fetch_all(&mut *tx)
            .await?
        }
        Some((after_seq, after_id)) => {
            sqlx::query_as(
                "select s.message_id, s.state, s.due_at, s.saved_at, s.updated_at, s.updated_seq
                   from saved_items s
                   join messages m on m.id = s.message_id and m.workspace_id = s.workspace_id
                   join channels c on c.id = m.channel_id and c.workspace_id = s.workspace_id
                  where s.workspace_id = $1
                    and s.member_id = $2
                    and s.state = $3
                    and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                         or (c.kind = 'public' and $4))
                    and (s.updated_seq, s.message_id) < ($5, $6)
                  order by s.updated_seq desc, s.message_id desc
                  limit $7",
            )
            .bind(actor.workspace)
            .bind(actor.member)
            .bind(req.state)
            .bind(can_read_public)
            .bind(after_seq)
            .bind(after_id)
            .bind(limit + 1)
            .fetch_all(&mut *tx)
            .await?
        }
    };

    let wanted = usize::try_from(limit).unwrap_or_default();
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    let next = rows.last().filter(|_| more).map(|row| format!("{}:{}", row.updated_seq, row.message_id));

    let ids: Vec<MessageId> = rows.iter().map(|row| row.message_id).collect();
    let mut loaded = messages::fetch_many(&mut tx, &ids).await?;
    tx.commit().await?;

    let items = rows.into_iter().filter_map(|row| loaded.remove(&row.message_id).map(|msg| row.into_item(msg))).collect();
    Ok(ListOutput { items, next, seq })
}
