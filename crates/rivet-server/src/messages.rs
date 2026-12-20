//! Messages, threads and reactions.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rivet_core::apps::BotScope;
use rivet_core::blocks::{Block, fallback_text};
use rivet_core::channel::{ChannelKind, Membership};
use rivet_core::commands::{EphemeralMessage, resolve_response_text};
use rivet_core::event::Mentions;
use rivet_core::file::{File, MAX_PER_MESSAGE};
use rivet_core::links::LinkPreview;
use rivet_core::message::{
    Anchor, Delete, Edit, Forward, Forwarded, History, HistoryOutput, MAX_PAGE, MAX_TEXT, Message, MessageKind, Post, PostEphemeral, React,
    Reaction, ThreadSummary,
};
use rivet_core::notify::{ChannelLevel, ChannelOverride};
use rivet_core::workspace::{EditWindow, Role};
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, Event, EventSeq, FileId, GroupId, MemberId, MessageId, markup};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::apps::blocks::{BlockTarget, ResolvedBlocks, bind_to_message, clear_for_messages, forward_images, resolve_blocks};
use crate::apps::commands::send_ephemeral;
use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{access, writable};
use crate::rpc::Rpc;
use crate::{App, Result, compliance, files, links, workspaces};

/// The most different emoji one message can have.
const MAX_REACTIONS: i64 = 50;

/// The methods of [`rivet_core::message`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(post).on(post_ephemeral).on(forward).on(edit).on(delete).on(react).on(history)
}

/// A row of `message_view`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct MessageRow {
    /// Message ID.
    id: MessageId,
    /// Channel holding the message.
    channel_id: ChannelId,
    /// Workspace event position that posted the message.
    seq: EventSeq,
    /// Member who posted the message.
    author_id: MemberId,
    /// Whether this is user text or a system record.
    kind: MessageKind,
    /// Message body in mrkdwn; empty once deleted.
    text: String,
    /// Root message ID when this is a thread reply.
    thread_id: Option<MessageId>,
    /// Whether a reply also shows in the channel timeline.
    broadcast: bool,
    /// Number of non-deleted replies on this message.
    reply_count: i64,
    /// Position of the latest non-deleted reply, if any.
    last_reply_seq: Option<EventSeq>,
    /// Timestamp of the latest non-deleted reply, if any.
    last_reply_at: Option<jiff_sqlx::Timestamp>,
    /// Most recent repliers, newest first.
    repliers: Vec<MemberId>,
    /// Grouped reactions decoded from the view's JSON aggregate.
    reactions: Json<Vec<Reaction>>,
    /// Files attached to this message, ordered by position.
    files: Json<Vec<File>>,
    /// External link previews attached to this message, ordered by position.
    previews: Json<Vec<LinkPreview>>,
    /// Forwarded message snapshot, if this message forwards another.
    forwarded: Option<Json<Forwarded>>,
    /// Interactive blocks attached to this message.
    blocks: Json<Vec<Block>>,
    /// When the message was posted.
    created_at: jiff_sqlx::Timestamp,
    /// When the message was last edited, if ever.
    edited_at: Option<jiff_sqlx::Timestamp>,
    /// Whether the message has been soft-deleted.
    deleted: bool,
}

impl From<MessageRow> for Message {
    fn from(row: MessageRow) -> Self {
        let replies = match (row.last_reply_seq, row.last_reply_at) {
            (Some(last_seq), Some(last_at)) if row.reply_count > 0 => {
                Some(ThreadSummary { count: row.reply_count, last_seq, last_at: last_at.to_jiff(), members: row.repliers })
            }
            _ => None,
        };
        Self {
            id: row.id,
            channel: row.channel_id,
            seq: row.seq,
            author: row.author_id,
            text: row.text,
            blocks: row.blocks.0,
            kind: row.kind,
            thread: row.thread_id,
            broadcast: row.broadcast,
            replies,
            reactions: row.reactions.0,
            files: row.files.0,
            previews: row.previews.0,
            forwarded: row.forwarded.map(|f| Box::new(f.0)),
            created_at: row.created_at.to_jiff(),
            edited_at: row.edited_at.map(|t| t.to_jiff()),
            deleted: row.deleted,
        }
    }
}

/// Reads one message with its reactions, repliers and attached files from `message_view`.
///
/// # Errors
///
/// When the message doesn't exist or Postgres fails.
pub(crate) async fn fetch(db: &mut PgConnection, id: MessageId) -> Result<Message> {
    let row: MessageRow = sqlx::query_as("select * from message_view where id = $1").bind(id).fetch_one(db).await?;
    Ok(row.into())
}

/// Fetches a batch of messages by ID from `message_view`, keyed by [`MessageId`].
///
/// # Errors
///
/// When the database does.
pub(crate) async fn fetch_many(db: &mut PgConnection, ids: &[MessageId]) -> Result<HashMap<MessageId, Message>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<MessageRow> = sqlx::query_as("select * from message_view where id = any($1)").bind(ids).fetch_all(db).await?;
    Ok(rows.into_iter().map(|row| (row.id, row.into())).collect())
}

/// Finds a message in a channel the caller may read.
///
/// # Errors
///
/// When there's none, or it was deleted.
pub async fn find(db: &mut PgConnection, actor: &Actor, id: MessageId) -> Result<Message> {
    let gone = || ApiError::not_found("That message doesn't exist any more.");
    let row: Option<MessageRow> = sqlx::query_as("select * from message_view where id = $1 and workspace_id = $2 and not deleted")
        .bind(id)
        .bind(actor.workspace)
        .fetch_optional(&mut *db)
        .await?;
    let message: Message = row.ok_or_else(gone)?.into();
    access(db, actor, message.channel).await?;
    Ok(message)
}

/// Trims `text` and rejects overlong bodies. Only a message with files or a forwarded snapshot may be empty.
pub(crate) fn check_text(text: &str, allow_empty: bool) -> Result<&str> {
    let text = text.trim();
    if text.is_empty() && !allow_empty {
        return Err(ApiError::invalid("Write something first.").into());
    }
    if text.chars().count() > MAX_TEXT {
        return Err(ApiError::invalid("That's too long for a message. Send it as a file instead.").into());
    }
    Ok(text)
}

/// Verifies `root` is a valid thread root in `channel` that can still accept replies.
///
/// Matches history's visibility rule: a deleted root with no replies is gone and cannot start a
/// new thread, while one with existing replies keeps its tombstone.
///
/// # Errors
///
/// Returns `NotFound` when no matching thread root exists.
pub(crate) async fn check_thread_root(db: &mut PgConnection, channel: ChannelId, root: MessageId) -> Result<()> {
    let begins: bool = sqlx::query_scalar(
        "select exists(select from messages
          where id = $1 and channel_id = $2 and thread_id is null
            and (deleted_at is null or reply_count > 0))",
    )
    .bind(root)
    .bind(channel)
    .fetch_one(db)
    .await?;
    if !begins {
        return Err(ApiError::not_found("The message you're replying to doesn't exist any more.").into());
    }
    Ok(())
}

/// Handles `messages.post`, deduplicating retries by `(author, nonce)`.
async fn post(app: App, actor: Actor, req: Post) -> Result<Message> {
    if req.files.len() > MAX_PER_MESSAGE {
        return Err(ApiError::invalid(format!("A message can carry up to {MAX_PER_MESSAGE} files.")).into());
    }
    let unique: HashSet<FileId> = req.files.iter().copied().collect();
    if unique.len() != req.files.len() {
        return Err(ApiError::invalid("A file can only be attached once.").into());
    }
    if !req.blocks.is_empty() && !actor.is_bot() {
        return Err(ApiError::forbidden("Only workspace apps can post messages with blocks.").into());
    }

    let resolved_blocks = if req.blocks.is_empty() {
        ResolvedBlocks::default()
    } else {
        resolve_blocks(
            &app,
            actor.workspace,
            actor.member,
            BlockTarget::ChannelMessage { channel: req.channel, existing_message: None },
            req.blocks,
        )
        .await?
    };

    let text_owned = if req.text.trim().is_empty() && !resolved_blocks.blocks.is_empty() {
        fallback_text(&resolved_blocks.blocks)
    } else {
        check_text(&req.text, !req.files.is_empty() || !resolved_blocks.blocks.is_empty())?.to_owned()
    };
    let text = text_owned.as_str();
    let mut mentions = markup::mentions(text);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = app.now();
    let already: Option<MessageId> = sqlx::query_scalar("select id from messages where author_id = $1 and nonce = $2")
        .bind(actor.member)
        .bind(req.nonce)
        .fetch_optional(change.db())
        .await?;
    if let Some(id) = already {
        let message = fetch(change.db(), id).await?;
        // They may have left since, and the message may have gained replies and reactions.
        access(change.db(), &actor, message.channel).await?;
        return Ok(message);
    }
    writable(change.db(), &actor, req.channel).await?;
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    if mentions.everyone && !settings.mention_everyone.allows(actor.role) {
        return Err(ApiError::forbidden("You aren't allowed to notify everyone in a channel.").into());
    }
    if let Some(root) = req.thread {
        check_thread_root(change.db(), req.channel, root).await?;
    }
    check_files(change.db(), &actor, &req.files).await?;
    let new = New {
        kind: MessageKind::from(req.kind),
        text,
        blocks: &resolved_blocks,
        thread: req.thread,
        broadcast: req.thread.is_some() && req.broadcast,
        nonce: req.nonce,
        client_nonce: Some(req.nonce),
        files: &req.files,
        forwarded: None,
    };
    let message = insert(&mut change, &actor, req.channel, &new, &mut mentions, now).await?;
    let wake_links = links::sync_on_post(&mut change, message.id, text, settings.link_previews, now).await?;
    change.commit().await?;
    if wake_links {
        app.links.wake();
    }
    Ok(message)
}

/// Handles `messages.postEphemeral`: delivers a private ephemeral message solely to `req.recipient`
/// without writing to `messages`, `events`, search, or unread counts. Apps only.
async fn post_ephemeral(app: App, actor: Actor, req: PostEphemeral) -> Result<EphemeralMessage> {
    if !actor.is_bot() {
        return Err(ApiError::forbidden("Only workspace apps can post ephemeral messages.").into());
    }
    let resolved =
        resolve_blocks(&app, actor.workspace, actor.member, BlockTarget::Private { recipient: req.recipient, is_modal: false }, req.blocks)
            .await?;
    let text = resolve_response_text(&req.text, &resolved.blocks)?;

    let now = app.now();
    {
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, now).await?;
        let channel = writable(&mut tx, &actor, req.channel).await?;
        if let Some(root) = req.thread {
            check_thread_root(&mut tx, req.channel, root).await?;
        }
        // Confirm `recipient` is an active non-bot member who can read `channel`.
        let recipient_can_see: bool = sqlx::query_scalar(
            "select exists(
                 select 1
                   from members m
                  where m.id = $1
                    and m.workspace_id = $2
                    and not m.is_bot
                    and m.deactivated_at is null
                    and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $5)
                    and (
                        exists(select from channel_members cm where cm.channel_id = $3 and cm.member_id = m.id)
                        or ($4 and m.role <> 'guest')
                    )
             )",
        )
        .bind(req.recipient)
        .bind(actor.workspace)
        .bind(channel.id)
        .bind(channel.kind == ChannelKind::Public)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if !recipient_can_see {
            return Err(ApiError::not_found("That member doesn't exist or isn't in that channel.").into());
        }
    }

    Ok(send_ephemeral(&app, actor.workspace, req.channel, req.thread, actor.member, req.recipient, text, resolved.blocks, now).await)
}

/// Handles `messages.forward`, copying a snapshot of a readable message (or its innermost original)
/// into another channel, DM or thread, deduplicating retries by `(author, nonce)`.
async fn forward(app: App, mut actor: Actor, req: Forward) -> Result<Message> {
    actor.require_scope_for(BotScope::MessagesRead, "read the message to forward")?;
    let text = check_text(&req.text, true)?;
    // Mentions inside the forwarded text notify nobody; only the caller's own text is scanned.
    let mut mentions = markup::mentions(text);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = app.now();
    let already: Option<MessageId> = sqlx::query_scalar("select id from messages where author_id = $1 and nonce = $2")
        .bind(actor.member)
        .bind(req.nonce)
        .fetch_optional(change.db())
        .await?;
    if let Some(id) = already {
        let message = fetch(change.db(), id).await?;
        access(change.db(), &actor, message.channel).await?;
        return Ok(message);
    }

    let gone = || ApiError::not_found("That message doesn't exist any more.");
    let row: Option<MessageRow> = sqlx::query_as("select * from message_view where id = $1 and workspace_id = $2")
        .bind(req.message)
        .bind(actor.workspace)
        .fetch_optional(change.db())
        .await?;
    let original: Message = row.ok_or_else(gone)?.into();
    // Check read access before revealing whether the message was deleted or is a notice.
    match access(change.db(), &actor, original.channel).await {
        Ok(_) => {}
        Err(crate::Error::Api(api)) if api.code == ErrorCode::NotFound => return Err(gone().into()),
        Err(error) => return Err(error),
    }
    if original.deleted {
        return Err(ApiError::invalid("Deleted messages can't be forwarded.").into());
    }
    if !original.kind.is_user() {
        return Err(ApiError::invalid("Only regular messages can be forwarded.").into());
    }

    writable(change.db(), &actor, req.channel).await?;
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    if mentions.everyone && !settings.mention_everyone.allows(actor.role) {
        return Err(ApiError::forbidden("You aren't allowed to notify everyone in a channel.").into());
    }
    if let Some(root) = req.thread {
        check_thread_root(change.db(), req.channel, root).await?;
    }

    // Forwarding a forwarded message carries the innermost original forward with the new note.
    let source = original.forwarded.map_or(
        Forwarded {
            message: original.id,
            channel: original.channel,
            author: original.author,
            created_at: original.created_at,
            text: original.text,
            blocks: original.blocks,
            files: original.files,
        },
        |inner| *inner,
    );
    let files: Vec<(FileId, &str)> = source.files.iter().map(|file| (file.id, file.name.as_str())).collect();
    let forwarded = ForwardedInsert {
        message: source.message,
        channel: source.channel,
        author: source.author,
        created_at: source.created_at,
        text: &source.text,
        blocks: &source.blocks,
        files: &files,
    };
    let empty_blocks = ResolvedBlocks::default();
    let new = New {
        kind: MessageKind::Text,
        text,
        blocks: &empty_blocks,
        thread: req.thread,
        broadcast: req.thread.is_some() && req.broadcast,
        nonce: req.nonce,
        client_nonce: Some(req.nonce),
        files: &[],
        forwarded: Some(&forwarded),
    };
    let message = insert(&mut change, &actor, req.channel, &new, &mut mentions, now).await?;
    if !source.blocks.is_empty() {
        forward_images(change.db(), req.message, message.id, req.channel, req.message != source.message).await?;
    }
    let wake_links = links::sync_on_post(&mut change, message.id, text, settings.link_previews, now).await?;
    change.commit().await?;
    if wake_links {
        app.links.wake();
    }
    Ok(message)
}

/// Enforces the workspace's `mention_everyone` setting whenever `mentions.everyone` is set.
///
/// # Errors
///
/// Returns `Forbidden` when `actor.role` is not permitted to notify everyone in a channel.
pub(crate) async fn check_mention_everyone(db: &mut PgConnection, actor: &Actor, mentions: &Mentions) -> Result<()> {
    if !mentions.everyone {
        return Ok(());
    }
    let settings = workspaces::fetch_settings(db, actor.workspace).await?;
    if !settings.mention_everyone.allows(actor.role) {
        return Err(ApiError::forbidden("You aren't allowed to notify everyone in a channel.").into());
    }
    Ok(())
}

/// Verifies every file is in this workspace, uploaded by `actor`, and neither shared, used as the
/// workspace icon, reserved by a pending scheduled message, nor still shown by a forwarded message.
async fn check_files(db: &mut PgConnection, actor: &Actor, files: &[FileId]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let rows: Vec<(FileId, MemberId, Option<MessageId>, bool, bool, bool, bool, bool)> = sqlx::query_as(
        "select f.id, f.uploaded_by, f.message_id,
                exists(select from workspaces w where w.id = $2 and w.icon_file_id = f.id),
                exists(select from scheduled_message_files smf where smf.file_id = f.id),
                exists(select from forwarded_files ff where ff.file_id = f.id),
                exists(select from message_block_files mbf where mbf.file_id = f.id),
                exists(select from list_item_values liv where liv.file_id = f.id)
                    or exists(select from canvas_files cf where cf.file_id = f.id)
           from files f
          where f.id = any($1) and f.workspace_id = $2
            for update of f",
    )
    .bind(files)
    .bind(actor.workspace)
    .fetch_all(db)
    .await?;
    if rows.len() != files.len() || rows.iter().any(|(_, uploader, _, _, _, _, _, _)| *uploader != actor.member) {
        return Err(ApiError::not_found("One of those files doesn't exist, or isn't yours.").into());
    }
    if rows.iter().any(|(_, _, message, is_icon, scheduled, forwarded, block_file, in_document)| {
        message.is_some() || *is_icon || *scheduled || *forwarded || *block_file || *in_document
    }) {
        return Err(ApiError::conflict("One of those files has already been shared.").into());
    }
    Ok(())
}

/// Snapshot fields and file snapshots `(id, name)` to store when inserting a forwarded message.
struct ForwardedInsert<'a> {
    /// Original message's ID.
    message: MessageId,
    /// Original message's channel ID.
    channel: ChannelId,
    /// Original message's author ID.
    author: MemberId,
    /// Original message's creation timestamp.
    created_at: Timestamp,
    /// Snapshot of the original message's text.
    text: &'a str,
    /// Snapshot of the original message's interactive blocks.
    blocks: &'a [Block],
    /// Ordered `(file_id, name)` pairs captured at forward time to store in `forwarded_files`.
    files: &'a [(FileId, &'a str)],
}

/// A message to insert.
struct New<'a> {
    /// Whether this is user text or a system record.
    kind: MessageKind,
    /// Validated message body.
    text: &'a str,
    /// Resolved interactive blocks and image/file bindings to attach to this message.
    blocks: &'a ResolvedBlocks,
    /// Root message ID for a thread reply, or `None` for a top-level message.
    thread: Option<MessageId>,
    /// Whether a reply also appears in the channel timeline.
    broadcast: bool,
    /// Database deduplication key stored on the `messages` row.
    nonce: Uuid,
    /// Present only when a client supplied `nonce`, so the author's devices can match the event.
    client_nonce: Option<Uuid>,
    /// Files to attach to the new message, already checked with `check_files`.
    files: &'a [FileId],
    /// Forwarded message snapshot, when created by `messages.forward`.
    forwarded: Option<&'a ForwardedInsert<'a>>,
}

/// Posts a scheduled message inside an existing workspace [`Change`] using the same access,
/// workspace-setting, thread-root, mention, unread, thread-follow, link-preview and event checks
/// as `messages.post`.
///
/// Returns the posted [`Message`] and whether link-preview jobs were queued so the caller can wake
/// [`App::links`](crate::App::links) after committing.
///
/// # Errors
///
/// When the channel is not writable, `mention_everyone` forbids the caller, the thread root is
/// gone, or the database fails.
#[expect(clippy::too_many_arguments, reason = "mirrors every field of a scheduled post")]
pub(crate) async fn post_scheduled(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    text: &str,
    thread: Option<MessageId>,
    broadcast: bool,
    nonce: Uuid,
    files: &[FileId],
    now: Timestamp,
) -> Result<(Message, bool)> {
    writable(change.db(), actor, channel).await?;
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    let mut mentions = markup::mentions(text);
    if mentions.everyone && !settings.mention_everyone.allows(actor.role) {
        return Err(ApiError::forbidden("You aren't allowed to notify everyone in a channel.").into());
    }
    if let Some(root) = thread {
        check_thread_root(change.db(), channel, root).await?;
    }
    let empty_blocks = ResolvedBlocks::default();
    let new = New {
        kind: MessageKind::Text,
        text,
        blocks: &empty_blocks,
        thread,
        broadcast: thread.is_some() && broadcast,
        nonce,
        client_nonce: None,
        files,
        forwarded: None,
    };
    let message = insert(change, actor, channel, &new, &mut mentions, now).await?;
    let wake_links = links::sync_on_post(change, message.id, text, settings.link_previews, now).await?;
    Ok((message, wake_links))
}

/// Records something that happened in a channel, as a message from whoever did it.
///
/// # Errors
///
/// When the database does.
pub async fn record(change: &mut Change, actor: &Actor, channel: ChannelId, kind: MessageKind, text: &str) -> Result<Message> {
    let now = change.now();
    let empty_blocks = ResolvedBlocks::default();
    let new = New {
        kind,
        text,
        blocks: &empty_blocks,
        thread: None,
        broadcast: false,
        nonce: Uuid::now_v7(),
        client_nonce: None,
        files: &[],
        forwarded: None,
    };
    insert(change, actor, channel, &new, &mut Mentions::default(), now).await
}

/// Posts a text message inside an existing [`Change`] on behalf of an incoming webhook's bot.
///
/// The caller must already have verified the webhook, app, bot membership, channel state, and
/// mention permissions under the workspace lock.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn post_from_webhook(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    text: &str,
    mentions: &mut Mentions,
    now: Timestamp,
) -> Result<Message> {
    let empty_blocks = ResolvedBlocks::default();
    let new = New {
        kind: MessageKind::Text,
        text,
        blocks: &empty_blocks,
        thread: None,
        broadcast: false,
        nonce: Uuid::now_v7(),
        client_nonce: None,
        files: &[],
        forwarded: None,
    };
    insert(change, actor, channel, &new, mentions, now).await
}

/// Posts a direct-message notification inside an existing [`Change`] when a member is assigned to
/// an item in a work-tracking list.
///
/// Reuses [`insert`] with [`MessageKind::Text`] so the notification flows through the existing
/// unread counter, gateway event log, and [`rivet_core::notify::decide`] pipeline.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn post_assignment_dm(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    text: &str,
    now: Timestamp,
) -> Result<Message> {
    let mut mentions = markup::mentions(text);
    let empty_blocks = ResolvedBlocks::default();
    let new = New {
        kind: MessageKind::Text,
        text,
        blocks: &empty_blocks,
        thread: None,
        broadcast: false,
        nonce: Uuid::now_v7(),
        client_nonce: None,
        files: &[],
        forwarded: None,
    };
    insert(change, actor, channel, &new, &mut mentions, now).await
}

/// Posts a channel or thread message with optional resolved blocks inside an existing [`Change`]
/// on behalf of a workspace app answering a slash command or delayed response URL.
///
/// # Errors
///
/// When the database fails.
#[expect(clippy::too_many_arguments, reason = "explicit arguments match post_from_webhook and insert")]
pub(crate) async fn post_from_app(
    change: &mut Change,
    bot_actor: &Actor,
    channel: ChannelId,
    thread: Option<MessageId>,
    text: &str,
    blocks: &ResolvedBlocks,
    mentions: &mut Mentions,
    now: Timestamp,
) -> Result<Message> {
    let new = New {
        kind: MessageKind::Text,
        text,
        blocks,
        thread,
        broadcast: false,
        nonce: Uuid::now_v7(),
        client_nonce: None,
        files: &[],
        forwarded: None,
    };
    insert(change, bot_actor, channel, &new, mentions, now).await
}

/// Adds a message, and updates everything that counts messages. `mentions` is cut down to people in
/// the workspace.
async fn insert(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    new: &New<'_>,
    mentions: &mut Mentions,
    now: Timestamp,
) -> Result<Message> {
    let (id, seq) = (MessageId::new(), change.reserve());
    // A broadcast reply only advances its author's `last_read` when nothing in the channel was
    // already unread; run this before inserting the message or moving `channels.last_seq` so only
    // pre-existing unreads and mentions count.
    if new.kind.is_user() && new.thread.is_some() && new.broadcast {
        sqlx::query(
            "update channel_members cm
                set last_read = $3
               from channels c
              where cm.channel_id = $1
                and cm.member_id = $2
                and c.id = cm.channel_id
                and cm.last_read >= c.last_seq
                and unread_mentions(c.id, cm.member_id, cm.last_read) = 0",
        )
        .bind(channel)
        .bind(actor.member)
        .bind(seq)
        .execute(change.db())
        .await?;
    }
    let has_link = new.kind.is_user() && (markup::has_link(new.text) || new.forwarded.is_some_and(|fwd| markup::has_link(fwd.text)));
    sqlx::query(
        "insert into messages (
             id, workspace_id, channel_id, seq, author_id, kind, text, blocks, thread_id, broadcast, mentions_everyone, has_link, nonce, created_at,
             forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(channel)
    .bind(seq)
    .bind(actor.member)
    .bind(new.kind)
    .bind(new.text)
    .bind(Json(&new.blocks.blocks))
    .bind(new.thread)
    .bind(new.broadcast)
    .bind(mentions.everyone)
    .bind(has_link)
    .bind(new.nonce)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(new.forwarded.map(|f| f.message))
    .bind(new.forwarded.map(|f| f.channel))
    .bind(new.forwarded.map(|f| f.author))
    .bind(new.forwarded.map(|f| jiff_sqlx::Timestamp::from(f.created_at)))
    .bind(new.forwarded.map(|f| f.text))
    .bind(new.forwarded.map(|f| Json(f.blocks)))
    .execute(change.db())
    .await?;
    if !new.blocks.new_image_ids.is_empty() || !new.blocks.file_ids.is_empty() {
        bind_to_message(change.db(), actor.workspace, channel, id, new.blocks).await?;
    }
    for (position, file_id) in new.files.iter().enumerate() {
        let position = i16::try_from(position).unwrap_or(i16::MAX);
        sqlx::query("update files set message_id = $2, channel_id = $3, position = $4 where id = $1")
            .bind(file_id)
            .bind(id)
            .bind(channel)
            .bind(position)
            .execute(change.db())
            .await?;
    }
    if let Some(fwd) = new.forwarded {
        for (position, &(file_id, file_name)) in fwd.files.iter().enumerate() {
            let position = i16::try_from(position).unwrap_or(i16::MAX);
            sqlx::query(
                "insert into forwarded_files (workspace_id, message_id, channel_id, file_id, position, name)
                 values ($1, $2, $3, $4, $5, $6)",
            )
            .bind(actor.workspace)
            .bind(id)
            .bind(channel)
            .bind(file_id)
            .bind(position)
            .bind(file_name)
            .execute(change.db())
            .await?;
        }
    }
    if !mentions.members.is_empty() || !mentions.groups.is_empty() {
        let resolved = insert_mentions(change.db(), actor, channel, seq, id, new.thread, &mentions.members, &mentions.groups, now).await?;
        mentions.members = resolved.members;
        mentions.groups = resolved.groups;
    }
    // Notices stay in history without marking the channel unread.
    if new.kind.is_user() && (new.thread.is_none() || new.broadcast) {
        sqlx::query("update channels set last_seq = $2 where id = $1").bind(channel).bind(seq).execute(change.db()).await?;
    }
    // Writing in a channel means having read it. Their devices work this out for themselves.
    if new.thread.is_none() && new.kind.is_user() {
        sqlx::query("update channel_members set last_read = $3 where channel_id = $1 and member_id = $2")
            .bind(channel)
            .bind(actor.member)
            .bind(seq)
            .execute(change.db())
            .await?;
    }

    let message = fetch(change.db(), id).await?;
    let event = Event::MessagePosted { message: message.clone(), mentions: mentions.clone(), nonce: new.client_nonce };
    change.log_at(seq, Audience::Channel(channel), &event).await?;
    let mut newly_followed = Vec::new();
    if let Some(root) = new.thread {
        update_thread(change, root).await?;
        if new.kind.is_user() {
            newly_followed = crate::threads::on_reply(change, actor, channel, root, seq, &mentions.members, now).await?;
        }
    }
    if new.kind.is_user() {
        crate::activity::on_message_posted(change, actor, channel, id, new.thread, seq, mentions, &newly_followed, now).await?;
    }
    Ok(message)
}

/// Active workspace members and enabled groups resolved for one message's mentions.
struct ResolvedMentions {
    /// Deduplicated active members mentioned directly or via an enabled group in the channel.
    members: Vec<MemberId>,
    /// Enabled groups in the workspace mentioned by the message.
    groups: Vec<GroupId>,
}

/// Notes whom a message mentions (directly or through enabled user groups for members in
/// `channel`), skipping the author, deactivated members and expired guests.
#[expect(clippy::too_many_arguments, reason = "keeps SQL mention insertion explicit without allocating a wrapper")]
async fn insert_mentions(
    db: &mut PgConnection,
    actor: &Actor,
    channel: ChannelId,
    seq: EventSeq,
    message: MessageId,
    thread: Option<MessageId>,
    members: &[MemberId],
    groups: &[GroupId],
    now: Timestamp,
) -> Result<ResolvedMentions> {
    // Guests may only see people they share a channel with, so mentioning a stranger can't probe them.
    let visible = if actor.role == Role::Guest && !members.is_empty() {
        Some(crate::members::visible_ids(&mut *db, actor, members).await?)
    } else {
        None
    };
    let candidates = visible.as_deref().unwrap_or(members);
    let active_groups: Vec<GroupId> = if groups.is_empty() {
        Vec::new()
    } else {
        let found: HashSet<GroupId> =
            sqlx::query_scalar("select id from user_groups where workspace_id = $1 and id = any($2) and disabled_at is null")
                .bind(actor.workspace)
                .bind(groups)
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .collect();
        groups.iter().copied().filter(|g| found.contains(g)).collect()
    };
    if candidates.is_empty() && active_groups.is_empty() {
        return Ok(ResolvedMentions { members: Vec::new(), groups: active_groups });
    }
    // Mentioning yourself isn't news to you. Group mentions notify only active group members who
    // are also in `channel`, unioned with direct mentions so each person is recorded once.
    let added: HashSet<MemberId> = sqlx::query_scalar(
        "with direct as (
            select m.id
              from members m
             where m.workspace_id = $1
               and m.id = any($2)
               and m.id <> $7
               and m.deactivated_at is null
               and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $9)
        ),
        from_groups as (
            select distinct gm.member_id as id
              from group_members gm
              join channel_members cm on cm.channel_id = $3 and cm.member_id = gm.member_id
              join members m on m.id = gm.member_id
             where gm.group_id = any($8)
               and m.workspace_id = $1
               and m.id <> $7
               and m.deactivated_at is null
               and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $9)
        ),
        all_targets as (
            select id from direct
            union
            select id from from_groups
        )
        insert into mentions (member_id, channel_id, seq, message_id, thread_id)
        select id, $3, $4, $5, $6 from all_targets
        returning member_id",
    )
    .bind(actor.workspace)
    .bind(candidates)
    .bind(channel)
    .bind(seq)
    .bind(message)
    .bind(thread)
    .bind(actor.member)
    .bind(&active_groups)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();

    // Preserve direct-mention order first, then append group-expanded members in deterministic ID order.
    let mut resolved = Vec::with_capacity(added.len());
    let mut seen = HashSet::with_capacity(added.len());
    for &id in members {
        if added.contains(&id) && seen.insert(id) {
            resolved.push(id);
        }
    }
    let mut extra: Vec<MemberId> = added.into_iter().filter(|id| !seen.contains(id)).collect();
    extra.sort_unstable();
    resolved.extend(extra);
    Ok(ResolvedMentions { members: resolved, groups: active_groups })
}

/// Counts a thread's replies again and tells the channel.
async fn update_thread(change: &mut Change, root: MessageId) -> Result<()> {
    sqlx::query(
        "update messages set (reply_count, last_reply_seq, last_reply_at) =
            (select count(*), max(seq), max(created_at) from messages where thread_id = $1 and deleted_at is null)
          where id = $1",
    )
    .bind(root)
    .execute(change.db())
    .await?;
    let message = fetch(change.db(), root).await?;
    change.log(Audience::Channel(message.channel), &Event::MessageUpdated { message }).await
}

/// One affected member's refreshed channel membership, read inside the write transaction.
#[derive(Debug, sqlx::FromRow)]
struct MemberMembershipRow {
    /// Member whose unread mention count may have changed.
    member_id: MemberId,
    /// Member's read cursor in the channel.
    last_read: EventSeq,
    /// Fresh unread mention count from `unread_mentions`.
    mentions: i64,
    /// Whether the member muted the channel.
    muted: bool,
    /// Whether the member starred the channel.
    starred: bool,
    /// Per-channel notification level override for this member.
    notify_level: ChannelLevel,
    /// Whether `@channel`, `@here`, and `@everyone` notify this member here.
    notify_everyone: bool,
}

/// Logs `MembershipUpdated` to each affected member whose `last_read` is behind `msg_seq`.
///
/// When `all_unread` is true, every unread member other than `author` is notified except those in
/// `members` (whose mention count didn't change). When false, only members in `members` (other
/// than `author`) who haven't read past `msg_seq` are notified.
async fn notify_mention_changes(
    change: &mut Change,
    channel: ChannelId,
    msg_seq: EventSeq,
    author: MemberId,
    all_unread: bool,
    members: &[MemberId],
) -> Result<()> {
    if !all_unread && members.is_empty() {
        return Ok(());
    }
    let rows: Vec<MemberMembershipRow> = if all_unread {
        sqlx::query_as(
            "select cm.member_id, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                    unread_mentions(cm.channel_id, cm.member_id, cm.last_read) as mentions
               from channel_members cm
              where cm.channel_id = $1 and cm.last_read < $2 and cm.member_id <> $3
                and not (cm.member_id = any($4))
              order by cm.member_id",
        )
        .bind(channel)
        .bind(msg_seq)
        .bind(author)
        .bind(members)
        .fetch_all(change.db())
        .await?
    } else {
        sqlx::query_as(
            "select cm.member_id, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                    unread_mentions(cm.channel_id, cm.member_id, cm.last_read) as mentions
               from channel_members cm
              where cm.channel_id = $1 and cm.last_read < $2 and cm.member_id <> $3
                and cm.member_id = any($4)
              order by cm.member_id",
        )
        .bind(channel)
        .bind(msg_seq)
        .bind(author)
        .bind(members)
        .fetch_all(change.db())
        .await?
    };
    for row in rows {
        let membership = Membership {
            last_read: row.last_read,
            mentions: row.mentions,
            muted: row.muted,
            starred: row.starred,
            notifications: ChannelOverride { level: row.notify_level, mention_everyone: row.notify_everyone },
        };
        change.log(Audience::Member(row.member_id), &Event::MembershipUpdated { channel, membership }).await?;
    }
    Ok(())
}

/// Handles `messages.edit`, refreshing mention counts for affected unread members.
async fn edit(app: App, actor: Actor, req: Edit) -> Result<Message> {
    let resolved_blocks = if let Some(new_blocks) = req.blocks {
        if !actor.is_bot() {
            return Err(ApiError::forbidden("Only workspace apps can edit message blocks.").into());
        }
        // Look up the message's channel in a short snapshot before fetching any external block images.
        let channel = {
            let mut tx = app.snapshot().await?;
            let actor = actor.refresh(&mut tx, app.now()).await?;
            let before = find(&mut tx, &actor, req.message).await?;
            if before.author != actor.member || !before.kind.is_user() {
                return Err(ApiError::forbidden("You can only edit your own messages.").into());
            }
            tx.commit().await?;
            before.channel
        };
        Some(
            resolve_blocks(
                &app,
                actor.workspace,
                actor.member,
                BlockTarget::ChannelMessage { channel, existing_message: Some(req.message) },
                new_blocks,
            )
            .await?,
        )
    } else {
        None
    };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = app.now();
    let before = find(change.db(), &actor, req.message).await?;
    if before.author != actor.member || !before.kind.is_user() {
        return Err(ApiError::forbidden("You can only edit your own messages.").into());
    }
    let next_blocks = resolved_blocks.as_ref().map_or(&before.blocks, |r| &r.blocks);
    let text_owned = if req.text.trim().is_empty() && !next_blocks.is_empty() {
        fallback_text(next_blocks)
    } else {
        check_text(&req.text, !before.files.is_empty() || before.forwarded.is_some() || !next_blocks.is_empty())?.to_owned()
    };
    let text = text_owned.as_str();
    let channel = writable(change.db(), &actor, before.channel).await?;
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    if !settings.message_edit_window.allows(before.created_at, now) {
        let msg = match settings.message_edit_window {
            EditWindow::Never => "Messages can't be edited in this workspace.",
            EditWindow::Seconds(_) | EditWindow::Always => "The time limit for editing this message has passed.",
        };
        return Err(ApiError::forbidden(msg).into());
    }
    let (message, wake_links) = apply_edit(&mut change, &actor, &before, &channel, text, resolved_blocks.as_ref(), &settings, now).await?;
    change.commit().await?;
    if wake_links {
        app.links.wake();
    }
    Ok(message)
}

/// Updates an app's own message text and/or resolved blocks inside an existing [`Change`] when
/// handling an interaction response or `replace_original` response URL.
///
/// # Errors
///
/// When the message is gone, not authored by `bot_actor`, in an archived channel, or Postgres fails.
pub(crate) async fn update_from_app(
    change: &mut Change,
    bot_actor: &Actor,
    message_id: MessageId,
    text: &str,
    resolved_blocks: Option<&ResolvedBlocks>,
    now: Timestamp,
) -> Result<(Message, bool)> {
    let gone = || ApiError::not_found("That message doesn't exist any more.");
    let row: Option<MessageRow> = sqlx::query_as("select * from message_view where id = $1 and workspace_id = $2 and not deleted")
        .bind(message_id)
        .bind(bot_actor.workspace)
        .fetch_optional(change.db())
        .await?;
    let before: Message = row.ok_or_else(gone)?.into();
    if before.author != bot_actor.member || !before.kind.is_user() {
        return Err(ApiError::forbidden("An app can only update its own messages.").into());
    }
    let channel = crate::channels::fetch(change.db(), before.channel).await?;
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so its messages can't be changed.").into());
    }
    let settings = workspaces::fetch_settings(change.db(), bot_actor.workspace).await?;
    apply_edit(change, bot_actor, &before, &channel, text, resolved_blocks, &settings, now).await
}

/// Shared edit body applying legal-hold preservation, text/blocks update, mention recomputation,
/// link previews, thread updates, and `MessageUpdated` event logging.
#[expect(clippy::too_many_arguments, reason = "keeps shared edit logic explicit inside one Change")]
async fn apply_edit(
    change: &mut Change,
    actor: &Actor,
    before: &Message,
    channel: &rivet_core::channel::Channel,
    text: &str,
    resolved_blocks: Option<&ResolvedBlocks>,
    settings: &rivet_core::workspace::WorkspaceSettings,
    now: Timestamp,
) -> Result<(Message, bool)> {
    let mentions = markup::mentions(text);
    if mentions.everyone && !settings.mention_everyone.allows(actor.role) {
        return Err(ApiError::forbidden("You aren't allowed to notify everyone in a channel.").into());
    }
    let blocks_changed = resolved_blocks.is_some_and(|r| r.blocks != before.blocks);
    if before.text == text && !blocks_changed {
        return Ok((before.clone(), false));
    }
    let old_everyone: bool =
        sqlx::query_scalar("select mentions_everyone from messages where id = $1").bind(before.id).fetch_one(change.db()).await?;
    let old_mentions: Vec<MemberId> =
        sqlx::query_scalar("select member_id from mentions where message_id = $1").bind(before.id).fetch_all(change.db()).await?;

    // Preserve the pre-edit text and blocks in the legal hold vault when an active hold covers this message.
    compliance::preserve_message_on_edit(change, before, now).await?;

    let has_link = markup::has_link(text) || before.forwarded.as_deref().is_some_and(|fwd| markup::has_link(&fwd.text));
    if let Some(resolved) = resolved_blocks {
        sqlx::query("update messages set text = $2, blocks = $6, edited_at = $4, mentions_everyone = $3, has_link = $5 where id = $1")
            .bind(before.id)
            .bind(text)
            .bind(mentions.everyone)
            .bind(jiff_sqlx::Timestamp::from(now))
            .bind(has_link)
            .bind(Json(&resolved.blocks))
            .execute(change.db())
            .await?;
        bind_to_message(change.db(), actor.workspace, before.channel, before.id, resolved).await?;
    } else {
        sqlx::query("update messages set text = $2, edited_at = $4, mentions_everyone = $3, has_link = $5 where id = $1")
            .bind(before.id)
            .bind(text)
            .bind(mentions.everyone)
            .bind(jiff_sqlx::Timestamp::from(now))
            .bind(has_link)
            .execute(change.db())
            .await?;
    }
    sqlx::query("delete from mentions where message_id = $1").bind(before.id).execute(change.db()).await?;
    let new_mentions = if mentions.members.is_empty() && mentions.groups.is_empty() {
        Vec::new()
    } else {
        insert_mentions(change.db(), actor, before.channel, before.seq, before.id, before.thread, &mentions.members, &mentions.groups, now)
            .await?
            .members
    };
    let wake_links = links::sync_on_edit(change, before.id, text, settings.link_previews, now).await?;
    let message = fetch(change.db(), before.id).await?;
    change
        .log_tagged(Audience::Channel(message.channel), &Event::MessageUpdated { message: message.clone() }, Some("message.edited"))
        .await?;
    if let Some(root) = before.thread.or_else(|| before.replies.is_some().then_some(before.id)) {
        crate::threads::on_message_edited(
            change,
            &crate::threads::EditedMessage {
                workspace: actor.workspace,
                channel: before.channel,
                is_public: channel.kind == ChannelKind::Public,
                root,
                msg_seq: before.seq,
                author: before.author,
                is_reply: before.thread.is_some(),
                old_everyone,
                new_everyone: mentions.everyone,
                old_mentions: &old_mentions,
                new_mentions: &new_mentions,
                now,
            },
        )
        .await?;
    }
    crate::activity::on_message_edited(
        change,
        &crate::activity::EditedActivity {
            workspace: actor.workspace,
            channel: before.channel,
            message_id: before.id,
            thread: before.thread,
            msg_seq: before.seq,
            msg_created_at: before.created_at,
            author: before.author,
            old_everyone,
            new_everyone: mentions.everyone,
            old_mentions: &old_mentions,
            new_mentions: &new_mentions,
            now,
        },
    )
    .await?;
    // Direct messages count unread messages regardless of `@mentions`, so edits never change their counts.
    if !channel.kind.is_direct() {
        match (old_everyone, mentions.everyone) {
            (false, true) => {
                notify_mention_changes(change, before.channel, before.seq, before.author, true, &old_mentions).await?;
            }
            (true, false) => {
                notify_mention_changes(change, before.channel, before.seq, before.author, true, &new_mentions).await?;
            }
            (false, false) => {
                // `into_iter().collect()` moves the vectors into `HashSet`s so `symmetric_difference`
                // yields members added or removed from mentions without scanning per element.
                let old_set: HashSet<MemberId> = old_mentions.into_iter().collect();
                let new_set: HashSet<MemberId> = new_mentions.into_iter().collect();
                let changed: Vec<MemberId> = old_set.symmetric_difference(&new_set).copied().collect();
                notify_mention_changes(change, before.channel, before.seq, before.author, false, &changed).await?;
            }
            (true, true) => {}
        }
    }
    Ok((message, wake_links))
}

/// Handles `messages.delete`, soft-deleting the row and refreshing affected members' mention counts.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = app.now();
    let before = find(change.db(), &actor, req.message).await?;
    let channel = access(change.db(), &actor, before.channel).await?.channel;
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so its messages can't be deleted.").into());
    }
    if before.author != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only delete your own messages.").into());
    }
    let keys = apply_delete(&mut change, &actor, &before, &channel, now).await?;
    change.commit().await?;
    files::purge_keys(&app, keys).await;
    Ok(Empty {})
}

/// Soft-deletes an app's own message inside an existing [`Change`] when handling a `delete_original`
/// response URL, returning object storage keys to purge after commit.
///
/// # Errors
///
/// When the message does not exist, is not authored by `bot_actor`, is in an archived channel, or
/// Postgres fails.
pub(crate) async fn delete_from_app(change: &mut Change, bot_actor: &Actor, message_id: MessageId, now: Timestamp) -> Result<Vec<String>> {
    let gone = || ApiError::not_found("That message doesn't exist any more.");
    let row: Option<MessageRow> = sqlx::query_as("select * from message_view where id = $1 and workspace_id = $2 and not deleted")
        .bind(message_id)
        .bind(bot_actor.workspace)
        .fetch_optional(change.db())
        .await?;
    let before: Message = row.ok_or_else(gone)?.into();
    if before.author != bot_actor.member {
        return Err(ApiError::forbidden("An app can only delete its own messages.").into());
    }
    let channel = crate::channels::fetch(change.db(), before.channel).await?;
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so its messages can't be deleted.").into());
    }
    apply_delete(change, bot_actor, &before, &channel, now).await
}

/// Shared soft-deletion body preserving legal holds, scrubbing events, clearing text/blocks/forwards,
/// detaching files, deleting block images, and updating threads and mention counts.
async fn apply_delete(
    change: &mut Change,
    actor: &Actor,
    before: &Message,
    channel: &rivet_core::channel::Channel,
    now: Timestamp,
) -> Result<Vec<String>> {
    let old_everyone: bool =
        sqlx::query_scalar("select mentions_everyone from messages where id = $1").bind(before.id).fetch_one(change.db()).await?;
    let old_mentions: Vec<MemberId> =
        sqlx::query_scalar("select member_id from mentions where message_id = $1").bind(before.id).fetch_all(change.db()).await?;

    // Live edits can grant file access outside the workspace lock. Lock the files first,
    // then check grants with a fresh statement snapshot before removing any bytes.
    sqlx::query(
        "select id from files
          where message_id = $1
             or id in (select file_id from forwarded_files where message_id = $1)
             or id in (select file_id from message_block_files where message_id = $1)
          order by id for update",
    )
    .bind(before.id)
    .execute(change.db())
    .await?;
    // Preserve content, blocks, and attached files in the hold vault BEFORE modifying or deleting
    // any rows, so `files_queue_deletions` sees the preserved keys and keeps the stored bytes intact.
    compliance::preserve_message_on_delete(change, before, now).await?;

    // Detach files still visible in forwards, canvases, lists or other message blocks.
    let mut removed_files: Vec<(String, Option<String>)> = sqlx::query_as(
        "delete from files f
          where f.message_id = $1
            and not exists (select from forwarded_files ff where ff.file_id = f.id)
            and not exists (select from canvas_files cf where cf.file_id = f.id)
            and not exists (select from list_item_values v where v.file_id = f.id)
            and not exists (select from message_block_files mbf where mbf.file_id = f.id and mbf.message_id <> $1)
         returning storage_key, thumbnail_key",
    )
    .bind(before.id)
    .fetch_all(change.db())
    .await?;
    sqlx::query("update files set message_id = null, channel_id = null, position = null where message_id = $1")
        .bind(before.id)
        .execute(change.db())
        .await?;
    let mut released_files: Vec<FileId> = sqlx::query_scalar("delete from forwarded_files where message_id = $1 returning file_id")
        .bind(before.id)
        .fetch_all(change.db())
        .await?;
    // Remove fetched block images (trigger queues storage cleanup) and release workspace block file links.
    released_files.extend(clear_for_messages(change.db(), &[before.id]).await?);
    if !released_files.is_empty() {
        let orphaned: Vec<(String, Option<String>)> = sqlx::query_as(
            "delete from files f
              where f.id = any($1)
                and f.message_id is null
                and not exists (select from forwarded_files ff where ff.file_id = f.id)
                and not exists (select from canvas_files cf where cf.file_id = f.id)
                and not exists (select from list_item_values v where v.file_id = f.id)
                and not exists (select from message_block_files mbf where mbf.file_id = f.id)
                and not exists (select from scheduled_message_files smf where smf.file_id = f.id)
                and not exists (select from workspaces w where w.icon_file_id = f.id)
             returning storage_key, thumbnail_key",
        )
        .bind(&released_files)
        .fetch_all(change.db())
        .await?;
        removed_files.extend(orphaned);
    }
    let mut keys = Vec::with_capacity(removed_files.len() * 2);
    for (storage_key, thumb_key) in removed_files {
        keys.push(storage_key);
        if let Some(thumb) = thumb_key {
            keys.push(thumb);
        }
    }
    // Keep bytes in object storage whenever a legal hold preserved them.
    let keys = compliance::unheld_storage_keys(change.db(), keys).await?;
    // Scrub prior events carrying this message's text and blocks before logging the empty deletion update.
    compliance::scrub_message_events(change.db(), actor.workspace, &[before.id]).await?;
    compliance::purge_sent_scheduled(change.db(), actor.workspace, &[before.id]).await?;
    // The row stays, emptied, because a thread may hang from it.
    sqlx::query(
        "update messages
            set text = '',
                blocks = '[]'::jsonb,
                forwarded_message_id = null,
                forwarded_channel_id = null,
                forwarded_author_id = null,
                forwarded_created_at = null,
                forwarded_text = null,
                forwarded_blocks = null,
                mentions_everyone = false,
                has_link = false,
                deleted_at = $2
          where id = $1",
    )
    .bind(before.id)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;
    sqlx::query("delete from mentions where message_id = $1").bind(before.id).execute(change.db()).await?;
    sqlx::query("delete from reactions where message_id = $1").bind(before.id).execute(change.db()).await?;
    crate::activity::on_message_deleted(
        change,
        &crate::activity::DeletedActivity {
            workspace: actor.workspace,
            channel: before.channel,
            message_id: before.id,
            msg_seq: before.seq,
            author: before.author,
            old_everyone,
            now,
        },
    )
    .await?;
    links::clear_on_delete(change, before.id).await?;
    crate::pins::drop_for_message(change, before.channel, before.id).await?;
    let message = fetch(change.db(), before.id).await?;
    change.log_tagged(Audience::Channel(message.channel), &Event::MessageUpdated { message }, Some("message.deleted")).await?;
    if let Some(root) = before.thread {
        update_thread(change, root).await?;
        crate::threads::on_message_deleted(
            change,
            &crate::threads::DeletedMessage {
                workspace: actor.workspace,
                channel: before.channel,
                is_public: channel.kind == ChannelKind::Public,
                root,
                msg_seq: before.seq,
                author: before.author,
                is_reply: true,
                old_everyone,
                old_mentions: &old_mentions,
                now,
            },
        )
        .await?;
    } else if before.replies.is_some() {
        crate::threads::on_message_deleted(
            change,
            &crate::threads::DeletedMessage {
                workspace: actor.workspace,
                channel: before.channel,
                is_public: channel.kind == ChannelKind::Public,
                root: before.id,
                msg_seq: before.seq,
                author: before.author,
                is_reply: false,
                old_everyone,
                old_mentions: &old_mentions,
                now,
            },
        )
        .await?;
    }
    if channel.kind.is_direct() {
        if before.kind.is_user() && (before.thread.is_none() || before.broadcast) {
            notify_mention_changes(change, before.channel, before.seq, before.author, true, &[]).await?;
        }
    } else if old_everyone {
        notify_mention_changes(change, before.channel, before.seq, before.author, true, &[]).await?;
    } else if !old_mentions.is_empty() {
        notify_mention_changes(change, before.channel, before.seq, before.author, false, &old_mentions).await?;
    }
    Ok(keys)
}

/// Handles `messages.react`, adding or removing one emoji reaction by the caller.
async fn react(app: App, actor: Actor, req: React) -> Result<Empty> {
    if !markup::is_emoji_name(&req.emoji) {
        return Err(ApiError::invalid("That isn't an emoji's name.").into());
    }
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = find(change.db(), &actor, req.message).await?;
    writable(change.db(), &actor, message.channel).await?;
    let now = app.now();
    let (changed, seq) = if req.on {
        let others: i64 = sqlx::query_scalar("select count(distinct emoji) from reactions where message_id = $1 and emoji <> $2")
            .bind(message.id)
            .bind(&req.emoji)
            .fetch_one(change.db())
            .await?;
        if others >= MAX_REACTIONS {
            return Err(ApiError::invalid(format!("A message can have up to {MAX_REACTIONS} different reactions.")).into());
        }
        // Reserve the event sequence so the stored reaction row and the logged event share one position.
        // If the insert is a no-op, `change` drops uncommitted without advancing `workspaces.event_seq`.
        let seq = change.reserve();
        let res = sqlx::query(
            "insert into reactions (message_id, member_id, emoji, seq, created_at)
             values ($1, $2, $3, $4, $5)
             on conflict do nothing",
        )
        .bind(message.id)
        .bind(actor.member)
        .bind(&req.emoji)
        .bind(seq)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
        (res, Some(seq))
    } else {
        let res = sqlx::query("delete from reactions where message_id = $1 and member_id = $2 and emoji = $3")
            .bind(message.id)
            .bind(actor.member)
            .bind(&req.emoji)
            .execute(change.db())
            .await?;
        (res, None)
    };
    if changed.rows_affected() > 0 {
        let event =
            Event::ReactionUpdated { channel: message.channel, message: message.id, emoji: req.emoji, member: actor.member, on: req.on };
        let event_seq = match seq {
            Some(seq) => {
                change.log_at(seq, Audience::Channel(message.channel), &event).await?;
                seq
            }
            None => {
                let seq = change.reserve();
                change.log_at(seq, Audience::Channel(message.channel), &event).await?;
                seq
            }
        };
        crate::activity::on_reaction_changed(
            &mut change,
            actor.workspace,
            message.channel,
            message.id,
            message.thread,
            message.author,
            actor.member,
            event_seq,
            req.on,
            now,
        )
        .await?;
        change.commit().await?;
    }
    Ok(Empty {})
}

/// Handles `messages.history`, reading the log position, messages, and per-reader message link
/// expansions in one repeatable-read snapshot.
async fn history(app: App, actor: Actor, req: History) -> Result<HistoryOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let channel = access(&mut tx, &actor, req.channel).await?.channel.id;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let source = Source { channel, thread: req.thread };
    let limit = i64::from(req.limit.clamp(1, MAX_PAGE));
    let (older, newer) = match req.from {
        Anchor::Latest => (source.older(&mut tx, EventSeq(i64::MAX), limit).await?, Page::default()),
        Anchor::Before(seq) => (source.older(&mut tx, seq, limit).await?, Page { messages: Vec::new(), more: true }),
        Anchor::After(seq) => (Page { messages: Vec::new(), more: true }, source.newer(&mut tx, seq, limit).await?),
        Anchor::Around(seq) => {
            // The message itself is the first of the newer half, which is never empty.
            let before = limit / 2;
            let from = EventSeq(seq.0.saturating_sub(1));
            (source.older(&mut tx, seq, before).await?, source.newer(&mut tx, from, limit - before).await?)
        }
    };
    let mut messages = older.messages;
    messages.reverse();
    messages.extend(newer.messages);
    let expansions = links::expand_for_messages(&mut tx, &actor, &messages).await?;
    tx.commit().await?;
    Ok(HistoryOutput { messages, more_before: older.more, more_after: newer.more, seq, expansions })
}

/// What a page of history is read from: a channel, or one thread in it.
struct Source {
    /// Channel being read.
    channel: ChannelId,
    /// Root message when paging a thread, or `None` for the channel timeline.
    thread: Option<MessageId>,
}

/// Messages in one direction, and whether there are more that way.
#[derive(Default)]
struct Page {
    /// Rows fetched for this direction.
    messages: Vec<Message>,
    /// `true` when at least one more row exists past `limit`.
    more: bool,
}

impl Source {
    /// Messages before `seq`, the newest first.
    async fn older(&self, db: &mut PgConnection, seq: EventSeq, limit: i64) -> Result<Page> {
        let query = match self.thread {
            None => sqlx::query_as(
                "select * from message_view
                  where channel_id = $1 and seq < $2 and (thread_id is null or broadcast) and (not deleted or reply_count > 0)
                  order by seq desc limit $3",
            ),
            Some(_) => sqlx::query_as(
                "select * from message_view where channel_id = $1 and seq < $2 and (id = $4 or (thread_id = $4 and not deleted))
                  order by seq desc limit $3",
            ),
        };
        self.page(db, query, seq, limit).await
    }

    /// Messages after `seq`, the oldest first.
    async fn newer(&self, db: &mut PgConnection, seq: EventSeq, limit: i64) -> Result<Page> {
        let query = match self.thread {
            None => sqlx::query_as(
                "select * from message_view
                  where channel_id = $1 and seq > $2 and (thread_id is null or broadcast) and (not deleted or reply_count > 0)
                  order by seq limit $3",
            ),
            Some(_) => sqlx::query_as(
                "select * from message_view where channel_id = $1 and seq > $2 and (id = $4 or (thread_id = $4 and not deleted))
                  order by seq limit $3",
            ),
        };
        self.page(db, query, seq, limit).await
    }

    /// Executes a direction query with `limit + 1` to detect whether more rows remain.
    async fn page(
        &self,
        db: &mut PgConnection,
        query: sqlx::query::QueryAs<'static, sqlx::Postgres, MessageRow, sqlx::postgres::PgArguments>,
        seq: EventSeq,
        limit: i64,
    ) -> Result<Page> {
        // One more than asked for says whether there are more.
        let mut query = query.bind(self.channel).bind(seq).bind(limit + 1);
        if let Some(thread) = self.thread {
            query = query.bind(thread);
        }
        let mut rows = query.fetch_all(db).await?;
        let wanted = usize::try_from(limit).unwrap_or_default();
        let more = rows.len() > wanted;
        rows.truncate(wanted);
        Ok(Page { messages: rows.into_iter().map(Into::into).collect(), more })
    }
}
