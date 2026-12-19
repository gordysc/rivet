//! Pinned messages in channels.

use rivet_core::channel::Permissions;
use rivet_core::message::{Message, MessageKind};
use rivet_core::pins::{Add, List, ListOutput, MAX_PINS, Pin, Remove};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, MemberId, MessageId};

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{Access, access, writable};
use crate::rpc::Rpc;
use crate::{App, Result, messages};

/// The methods of [`rivet_core::pins`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(add).on(remove).on(list)
}

/// One row from the `pins` table, paired with its [`Message`] separately.
#[derive(Debug, sqlx::FromRow)]
struct PinRow {
    /// The channel the message is pinned in.
    channel_id: ChannelId,
    /// The pinned message's ID.
    message_id: MessageId,
    /// Who pinned the message.
    pinned_by: MemberId,
    /// When the message was pinned.
    pinned_at: jiff_sqlx::Timestamp,
}

impl PinRow {
    /// Combines this database row with its loaded [`Message`].
    fn into_pin(self, message: Message) -> Pin {
        Pin { channel: self.channel_id, message, pinned_by: self.pinned_by, pinned_at: self.pinned_at.to_jiff() }
    }
}

/// Removes any pin for `message` inside an existing workspace change, logging [`Event::PinRemoved`]
/// when a pin existed.
///
/// Called when a message is deleted so deleted messages never stay pinned.
///
/// # Errors
///
/// When the database does.
pub(crate) async fn drop_for_message(change: &mut Change, channel: ChannelId, message: MessageId) -> Result<()> {
    let removed = sqlx::query("delete from pins where message_id = $1").bind(message).execute(change.db()).await?;
    if removed.rows_affected() > 0 {
        change.log(Audience::Channel(channel), &Event::PinRemoved { channel, message }).await?;
    }
    Ok(())
}

/// Pins a message to its channel, posting a quiet notice in the conversation.
///
/// Pinning an already-pinned message returns the existing pin without changing anything or posting
/// a second notice.
async fn add(app: App, actor: Actor, req: Add) -> Result<Pin> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = messages::find(change.db(), &actor, req.message).await?;
    writable(change.db(), &actor, message.channel).await?;
    if message.kind != MessageKind::Text {
        return Err(ApiError::invalid("Only regular messages can be pinned.").into());
    }

    // Check before the channel limit so re-pinning an existing pin always stays a no-op.
    let existing: Option<PinRow> =
        sqlx::query_as("select channel_id, message_id, pinned_by, pinned_at from pins where message_id = $1 and workspace_id = $2")
            .bind(message.id)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    if let Some(row) = existing {
        return Ok(row.into_pin(message));
    }

    let count: i64 =
        sqlx::query_scalar("select count(*) from pins where channel_id = $1").bind(message.channel).fetch_one(change.db()).await?;
    let limit = i64::try_from(MAX_PINS).unwrap_or(100);
    if count >= limit {
        return Err(ApiError::invalid(format!("A channel can have up to {MAX_PINS} pinned messages.")).into());
    }

    // Reserve the event position first so the `pins` row and `Event::PinAdded` share it.
    let seq = change.reserve();
    let row: PinRow = sqlx::query_as(
        "insert into pins (workspace_id, channel_id, message_id, pinned_by, seq)
         values ($1, $2, $3, $4, $5)
         returning channel_id, message_id, pinned_by, pinned_at",
    )
    .bind(actor.workspace)
    .bind(message.channel)
    .bind(message.id)
    .bind(actor.member)
    .bind(seq)
    .fetch_one(change.db())
    .await?;

    let pin = row.into_pin(message);
    change.log_at(seq, Audience::Channel(pin.channel), &Event::PinAdded { pin: pin.clone() }).await?;
    messages::record(&mut change, &actor, pin.channel, MessageKind::Notice, "pinned a message.").await?;
    change.commit().await?;
    Ok(pin)
}

/// Unpins a message from its channel.
///
/// Any full member in the channel (or admin in a public channel) can unpin any pin; a guest in the
/// channel can unpin only what they pinned themselves.
async fn remove(app: App, actor: Actor, req: Remove) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = messages::find(change.db(), &actor, req.message).await?;
    let Access { channel, joined } = access(change.db(), &actor, message.channel).await?;
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so its pins can't be changed.").into());
    }
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);

    let pinned_by: Option<MemberId> = sqlx::query_scalar("select pinned_by from pins where message_id = $1 and workspace_id = $2")
        .bind(message.id)
        .bind(actor.workspace)
        .fetch_optional(change.db())
        .await?;

    let Some(pinner) = pinned_by else {
        if !perms.edit_details && !perms.post {
            return Err(ApiError::forbidden("Join the channel first.").into());
        }
        return Ok(Empty {});
    };

    let can_unpin = perms.edit_details || (joined && pinner == actor.member);
    if !can_unpin {
        if actor.role == Role::Guest {
            return Err(ApiError::forbidden("Guests can only unpin messages they pinned.").into());
        }
        return Err(ApiError::forbidden("Join the channel first.").into());
    }

    sqlx::query("delete from pins where message_id = $1 and workspace_id = $2")
        .bind(message.id)
        .bind(actor.workspace)
        .execute(change.db())
        .await?;
    change.log(Audience::Channel(channel.id), &Event::PinRemoved { channel: channel.id, message: message.id }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Lists every pinned message in a channel, newest pin first.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    access(&mut tx, &actor, req.channel).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let rows: Vec<PinRow> = sqlx::query_as(
        "select channel_id, message_id, pinned_by, pinned_at
           from pins
          where channel_id = $1 and workspace_id = $2
          order by seq desc",
    )
    .bind(req.channel)
    .bind(actor.workspace)
    .fetch_all(&mut *tx)
    .await?;

    let ids: Vec<MessageId> = rows.iter().map(|row| row.message_id).collect();
    let mut loaded = messages::fetch_many(&mut tx, &ids).await?;
    tx.commit().await?;

    // Preserve the `seq desc` order from `rows` while moving each `Message` out of the map once.
    let pins = rows.into_iter().filter_map(|row| loaded.remove(&row.message_id).map(|msg| row.into_pin(msg))).collect();
    Ok(ListOutput { pins, seq })
}
