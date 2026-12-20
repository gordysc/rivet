//! Followed threads, read positions, and thread listing.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rivet_core::channel::{Channel, ChannelKind};
use rivet_core::compliance::RetentionPolicy;
use rivet_core::message::Message;
use rivet_core::thread::{
    DEFAULT_PAGE, Follow, FollowedThread, Get, GetOutput, List, ListOutput, MAX_PAGE, MarkRead, PREVIEW_REPLIES, ThreadEntry, ThreadState,
    Unfollow,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Event, EventSeq, MemberId, MessageId, WorkspaceId};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::access;
use crate::messages::{self, MessageRow};
use crate::rpc::Rpc;
use crate::{App, Result};

/// The methods of [`rivet_core::thread`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(list).on(get).on(follow).on(unfollow).on(mark_read)
}

/// A row of `channel_view`, kept local so `channels` needs no shared changes.
#[derive(Debug, sqlx::FromRow)]
struct ChannelRow {
    /// Channel ID.
    id: ChannelId,
    /// Visibility and membership model of the channel.
    kind: ChannelKind,
    /// Channel name, empty for direct messages.
    name: String,
    /// Current channel topic.
    topic: String,
    /// Channel purpose description.
    purpose: String,
    /// Creator member ID, if recorded.
    created_by: Option<MemberId>,
    /// When the channel was created.
    created_at: jiff_sqlx::Timestamp,
    /// Whether the channel is archived.
    archived: bool,
    /// Whether new workspace members join automatically.
    auto_join: bool,
    /// Current number of members in the channel.
    member_count: i64,
    /// Participant IDs for direct and group messages.
    dm_members: Vec<MemberId>,
    /// Position of the latest top-level or broadcast text message.
    last_seq: EventSeq,
    /// Per-channel retention override (`None` = inherit, `Some(0)` = forever, `Some(n)` = N days).
    retention_days: Option<i32>,
}

impl From<ChannelRow> for Channel {
    fn from(row: ChannelRow) -> Self {
        Self {
            id: row.id,
            kind: row.kind,
            name: row.name,
            topic: row.topic,
            purpose: row.purpose,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            archived: row.archived,
            is_default: row.auto_join,
            member_count: row.member_count,
            dm_members: row.dm_members,
            last_seq: row.last_seq,
            retention: RetentionPolicy::from_channel_db(row.retention_days),
        }
    }
}

/// One row returned for `workspaces.boot`'s lightweight followed-thread snapshot.
#[derive(Debug, sqlx::FromRow)]
struct BootFollowedRow {
    /// Channel holding the thread.
    channel_id: ChannelId,
    /// Root message ID of the thread.
    thread_id: MessageId,
    /// Caller's read position in the thread.
    last_read: EventSeq,
    /// Unread non-deleted replies by others after `last_read`.
    unread: i64,
    /// Whether an unread reply mentions the caller.
    has_mention: bool,
}

/// Loads all readable followed threads with replies for `workspaces.boot`.
///
/// The `case` skips per-thread reply and mention probes for already-read threads so Postgres scans
/// only `thread_follows_active` and `messages_active_threads` for them.
///
/// # Errors
///
/// When the database query fails.
pub async fn boot_followed(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    member: MemberId,
    is_regular: bool,
) -> Result<Vec<FollowedThread>> {
    let rows: Vec<BootFollowedRow> = sqlx::query_as(
        "select tf.channel_id, tf.thread_id, tf.last_read,
                case when m.last_reply_seq > tf.last_read then
                    (select count(*)
                       from messages r
                      where r.thread_id = tf.thread_id
                        and r.seq > tf.last_read
                        and r.deleted_at is null
                        and r.author_id <> $1)
                else 0 end as unread,
                case when m.last_reply_seq > tf.last_read then
                    (exists(
                         select from mentions mn
                          where mn.member_id = $1
                            and mn.thread_id = tf.thread_id
                            and mn.seq > tf.last_read
                     ) or exists(
                         select from messages r
                          where r.thread_id = tf.thread_id
                            and r.seq > tf.last_read
                            and r.deleted_at is null
                            and r.author_id <> $1
                            and r.mentions_everyone
                     ))
                else false end as has_mention
           from thread_follows tf
           join messages m on m.id = tf.thread_id
           join channels c on c.id = tf.channel_id
          where tf.member_id = $1
            and tf.following
            and c.workspace_id = $2
            and m.thread_id is null
            and m.reply_count > 0
            and m.last_reply_seq is not null
            and (
                ($3 and c.kind = 'public')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
            )
          order by m.last_reply_seq desc, m.id desc",
    )
    .bind(member)
    .bind(workspace)
    .bind(is_regular)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| FollowedThread {
            channel: row.channel_id,
            thread: row.thread_id,
            last_read: row.last_read,
            unread: row.unread,
            has_mention: row.has_mention,
        })
        .collect())
}

/// Counts followed threads with at least one unread reply in channels `member` may currently read.
///
/// # Errors
///
/// When the database query fails.
pub async fn unread_count(db: &mut PgConnection, workspace: WorkspaceId, member: MemberId, is_regular: bool) -> Result<i64> {
    // Matching `m.thread_id is null and m.reply_count > 0` lets Postgres use `messages_active_threads`
    // for an index-only join before probing `messages_thread_live` only for unread candidates.
    let count: i64 = sqlx::query_scalar(
        "select count(*)
           from thread_follows tf
           join messages m on m.id = tf.thread_id
           join channels c on c.id = tf.channel_id
          where tf.member_id = $1
            and tf.following
            and c.workspace_id = $2
            and m.thread_id is null
            and m.reply_count > 0
            and m.last_reply_seq > tf.last_read
            and (
                ($3 and c.kind = 'public')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
            )
            and exists(
                select from messages r
                 where r.thread_id = m.id
                   and r.seq > tf.last_read
                   and r.deleted_at is null
                   and r.author_id <> $1
            )",
    )
    .bind(member)
    .bind(workspace)
    .bind(is_regular)
    .fetch_one(db)
    .await?;
    Ok(count)
}

/// Updates thread-follow rows for people whose state changes on a new reply and returns the
/// members whose client store did not yet know they follow this thread (newly auto-followed root
/// authors, root-mentioned members, and first-reply manual followers).
///
/// Joined followers already receive `Event::MessagePosted`, so no extra event is logged for them
/// once the thread has replies. Unjoined followers of a public channel do not receive channel
/// events and get `Event::ThreadUpdated` (without message text) so their badge updates and their
/// client can reload the thread with `threads.get`.
///
/// # Errors
///
/// When the database fails.
pub async fn on_reply(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    root: MessageId,
    reply_seq: EventSeq,
    mentioned: &[MemberId],
    now: Timestamp,
) -> Result<Vec<MemberId>> {
    let (root_author, root_seq, reply_count, is_public): (MemberId, EventSeq, i64, bool) = sqlx::query_as(
        "select m.author_id, m.seq, m.reply_count, c.kind = 'public'
           from messages m
           join channels c on c.id = m.channel_id
          where m.id = $1",
    )
    .bind(root)
    .fetch_one(change.db())
    .await?;

    let mut notified: HashSet<MemberId> = HashSet::new();
    let mut newly_followed: Vec<MemberId> = Vec::new();
    // The replier never needs an extra follower notification below.
    notified.insert(actor.member);

    // 1. Replier always follows the thread and marks it read up to their reply.
    let existing: Option<(bool, EventSeq)> =
        sqlx::query_as("select following, last_read from thread_follows where member_id = $1 and thread_id = $2")
            .bind(actor.member)
            .bind(root)
            .fetch_optional(change.db())
            .await?;
    let was_following = existing.is_some_and(|(following, _)| following);
    let had_unread = match existing {
        Some((true, last_read)) => has_unread_before(change.db(), root, actor.member, last_read, reply_seq).await?,
        _ => false,
    };
    let replier_read: EventSeq = sqlx::query_scalar(
        "insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
         values ($1, $2, $3, true, $4)
         on conflict (member_id, thread_id) do update
            set following = true,
                last_read = greatest(thread_follows.last_read, excluded.last_read)
         returning last_read",
    )
    .bind(root)
    .bind(actor.member)
    .bind(channel)
    .bind(reply_seq)
    .fetch_one(change.db())
    .await?;
    if !was_following || had_unread {
        let state = ThreadState { following: true, last_read: replier_read, unread: 0, has_mention: false };
        let unread_threads = unread_count(change.db(), actor.workspace, actor.member, actor.can_read_public_channels()).await?;
        let event = Event::ThreadUpdated { channel, thread: root, state, unread_threads };
        change.log(Audience::Member(actor.member), &event).await?;
    }

    // Clamp negative imported `root_seq` to zero so reviving an imported thread never marks old
    // Slack replies unread for auto-followed participants.
    let follow_floor = EventSeq(root_seq.0.max(0));

    // 2. Direct member mentions in this reply follow the thread even after an explicit unfollow.
    notified.extend(follow_from_mentions(change, actor.workspace, channel, root, follow_floor, mentioned, now).await?);

    // 3. Root author follows automatically unless they already have a row (such as an explicit unfollow).
    if root_author != actor.member {
        let inserted: Option<MemberId> = sqlx::query_scalar(
            "insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
             values ($1, $2, $3, true, $4)
             on conflict (member_id, thread_id) do nothing
             returning member_id",
        )
        .bind(root)
        .bind(root_author)
        .bind(channel)
        .bind(follow_floor)
        .fetch_optional(change.db())
        .await?;
        if inserted.is_some() {
            // Only notify the root author if they are active (not deactivated or expired guest) and
            // can currently read this channel.
            let readable_role: Option<Role> = sqlx::query_scalar(
                "select m.role
                   from members m
                   join channels c on c.id = $2
                  where m.id = $1
                    and m.deactivated_at is null
                    and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
                    and (
                        (c.kind = 'public' and m.role <> 'guest' and not m.is_bot)
                        or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
                    )",
            )
            .bind(root_author)
            .bind(channel)
            .bind(jiff_sqlx::Timestamp::from(now))
            .fetch_optional(change.db())
            .await?;
            if let Some(role) = readable_role {
                log_state_change(change, actor.workspace, channel, root, root_author, role, follow_floor).await?;
                notified.insert(root_author);
                newly_followed.push(root_author);
            }
        }
    }

    // 4. Direct member mentions in the root message follow once replies start, unless they unfollowed.
    let root_mentioned: Vec<FollowerNotifyRow> = sqlx::query_as(
        "with eligible as (
            select m.id as member_id, m.role
              from mentions mn
              join members m on m.id = mn.member_id
              join channels c on c.id = $2
             where mn.message_id = $1
               and mn.member_id <> $3
               and m.deactivated_at is null
               and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $5)
               and (
                   (c.kind = 'public' and m.role <> 'guest' and not m.is_bot)
                   or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
               )
        ),
        changed as (
            insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
            select $1, e.member_id, $2, true, $4 from eligible e
            on conflict (member_id, thread_id) do nothing
            returning member_id, last_read
        )
        select ch.member_id, ch.last_read, e.role
          from changed ch
          join eligible e on e.member_id = ch.member_id
         order by ch.member_id",
    )
    .bind(root)
    .bind(channel)
    .bind(actor.member)
    .bind(follow_floor)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;
    for row in root_mentioned {
        log_state_change(change, actor.workspace, channel, root, row.member_id, row.role, row.last_read).await?;
        notified.insert(row.member_id);
        newly_followed.push(row.member_id);
    }

    // 5. On the first reply ever, notify any manual pre-reply followers (they were not in boot's
    // active followed list yet). Otherwise notify only unjoined public followers, who do not get
    // `Audience::Channel` events.
    let skip: Vec<MemberId> = notified.into_iter().collect();
    if reply_count == 1 {
        let manual = notify_readable_followers(change, actor.workspace, channel, root, &skip, now).await?;
        newly_followed.extend(manual);
    } else if is_public {
        notify_unjoined_public_followers(change, actor.workspace, channel, root, &skip).await?;
    }

    Ok(newly_followed)
}

/// Parameters describing an edit to a reply or an active thread's root message.
pub struct EditedMessage<'a> {
    /// Workspace owning the thread.
    pub workspace: WorkspaceId,
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Whether the channel is public (determines whether unjoined followers can exist).
    pub is_public: bool,
    /// Root message ID of the thread.
    pub root: MessageId,
    /// Event position of the edited message.
    pub msg_seq: EventSeq,
    /// Member who authored the edited message.
    pub author: MemberId,
    /// `true` when editing a reply, `false` when editing a root with replies.
    pub is_reply: bool,
    /// Whether the message had `@channel`/`@here`/`@everyone` before the edit.
    pub old_everyone: bool,
    /// Whether the message has `@channel`/`@here`/`@everyone` after the edit.
    pub new_everyone: bool,
    /// Direct member mentions present before the edit.
    pub old_mentions: &'a [MemberId],
    /// Direct member mentions present after the edit.
    pub new_mentions: &'a [MemberId],
    /// Current server timestamp for skipping expired guests.
    pub now: Timestamp,
}

/// Updates thread followers when a reply or active thread root is edited.
///
/// Newly mentioned non-followers auto-follow; existing unread followers whose mention state on
/// this reply changed get a refreshed `ThreadUpdated`; unjoined public followers get
/// `ThreadUpdated` so their client reloads the edited preview text. Joined followers whose mention
/// state did not change receive nothing extra beyond `Event::MessageUpdated`.
///
/// # Errors
///
/// When the database fails.
pub async fn on_message_edited(change: &mut Change, edited: &EditedMessage<'_>) -> Result<()> {
    let old_set: HashSet<MemberId> = edited.old_mentions.iter().copied().collect();
    let new_set: HashSet<MemberId> = edited.new_mentions.iter().copied().collect();
    let added: Vec<MemberId> = edited.new_mentions.iter().copied().filter(|m| !old_set.contains(m)).collect();

    let mut notified: HashSet<MemberId> = HashSet::new();
    if !added.is_empty() {
        let root_seq: EventSeq =
            sqlx::query_scalar("select seq from messages where id = $1").bind(edited.root).fetch_one(change.db()).await?;
        let follow_floor = EventSeq(root_seq.0.max(0));
        notified
            .extend(follow_from_mentions(change, edited.workspace, edited.channel, edited.root, follow_floor, &added, edited.now).await?);
    }

    if edited.is_reply {
        let skip: Vec<MemberId> = notified.iter().copied().collect();
        match (edited.old_everyone, edited.new_everyone) {
            (false, true) => {
                notified.extend(
                    notify_mention_changed_followers(
                        change,
                        edited.workspace,
                        edited.channel,
                        edited.root,
                        edited.msg_seq,
                        edited.author,
                        true,
                        edited.old_mentions,
                        &skip,
                        edited.now,
                    )
                    .await?,
                );
            }
            (true, false) => {
                notified.extend(
                    notify_mention_changed_followers(
                        change,
                        edited.workspace,
                        edited.channel,
                        edited.root,
                        edited.msg_seq,
                        edited.author,
                        true,
                        edited.new_mentions,
                        &skip,
                        edited.now,
                    )
                    .await?,
                );
            }
            (false, false) => {
                let changed: Vec<MemberId> = old_set.symmetric_difference(&new_set).copied().collect();
                if !changed.is_empty() {
                    notified.extend(
                        notify_mention_changed_followers(
                            change,
                            edited.workspace,
                            edited.channel,
                            edited.root,
                            edited.msg_seq,
                            edited.author,
                            false,
                            &changed,
                            &skip,
                            edited.now,
                        )
                        .await?,
                    );
                }
            }
            (true, true) => {}
        }
    }

    if edited.is_public {
        let skip: Vec<MemberId> = notified.into_iter().collect();
        notify_unjoined_public_followers(change, edited.workspace, edited.channel, edited.root, &skip).await?;
    }
    Ok(())
}

/// Parameters describing a deleted reply or deleted root that still holds replies.
pub struct DeletedMessage<'a> {
    /// Workspace owning the thread.
    pub workspace: WorkspaceId,
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Whether the channel is public (determines whether unjoined followers can exist).
    pub is_public: bool,
    /// Root message ID of the thread.
    pub root: MessageId,
    /// Event position of the deleted message.
    pub msg_seq: EventSeq,
    /// Member who authored the deleted message.
    pub author: MemberId,
    /// `true` when deleting a reply, `false` when deleting a root with replies.
    pub is_reply: bool,
    /// Whether the deleted message had `@channel`/`@here`/`@everyone`.
    pub old_everyone: bool,
    /// Direct member mentions that were on the deleted message.
    pub old_mentions: &'a [MemberId],
    /// Current server timestamp for skipping expired guests.
    pub now: Timestamp,
}

/// Refreshes affected followers when a thread reply or active root is deleted.
///
/// Unread followers who were mentioned by a deleted reply receive `ThreadUpdated` so `has_mention`
/// clears even if other unread replies remain. Unjoined public followers receive `ThreadUpdated`
/// so their badge updates and their client reloads the thread.
///
/// # Errors
///
/// When the database fails.
pub async fn on_message_deleted(change: &mut Change, deleted: &DeletedMessage<'_>) -> Result<()> {
    let mut notified: HashSet<MemberId> = HashSet::new();
    if deleted.is_reply && (deleted.old_everyone || !deleted.old_mentions.is_empty()) {
        let members = if deleted.old_everyone { &[] } else { deleted.old_mentions };
        notified.extend(
            notify_mention_changed_followers(
                change,
                deleted.workspace,
                deleted.channel,
                deleted.root,
                deleted.msg_seq,
                deleted.author,
                deleted.old_everyone,
                members,
                &[],
                deleted.now,
            )
            .await?,
        );
    }
    if deleted.is_public {
        let skip: Vec<MemberId> = notified.into_iter().collect();
        notify_unjoined_public_followers(change, deleted.workspace, deleted.channel, deleted.root, &skip).await?;
    }
    Ok(())
}

/// Logs `ThreadUpdated` for previously followed threads that became visible again after `added`
/// joined `channel` (rejoining a private channel, or a guest joining any channel).
///
/// # Errors
///
/// When the database fails.
pub async fn on_channel_access_restored(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    kind: ChannelKind,
    added: &[MemberId],
    now: Timestamp,
) -> Result<()> {
    if added.is_empty() {
        return Ok(());
    }
    #[derive(Debug, sqlx::FromRow)]
    struct RestoredRow {
        /// Member who regained access to the channel.
        member_id: MemberId,
        /// Followed thread root ID that is now readable again.
        thread_id: MessageId,
        /// Member's preserved read cursor in this thread.
        last_read: EventSeq,
        /// Member's workspace role.
        role: Role,
    }
    let rows: Vec<RestoredRow> = sqlx::query_as(
        "select tf.member_id, tf.thread_id, tf.last_read, m.role
           from thread_follows tf
           join members m on m.id = tf.member_id
           join messages msg on msg.id = tf.thread_id
          where tf.channel_id = $1
            and tf.member_id = any($2)
            and tf.following
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)
            and msg.thread_id is null
            and msg.reply_count > 0
            and ($3 or m.role = 'guest')
          order by tf.member_id, tf.thread_id",
    )
    .bind(channel)
    .bind(added)
    .bind(kind != ChannelKind::Public)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;

    for row in rows {
        log_state_change(change, workspace, channel, row.thread_id, row.member_id, row.role, row.last_read).await?;
    }
    Ok(())
}

/// One follower row needed to compute and emit `Event::ThreadUpdated`.
#[derive(Debug, sqlx::FromRow)]
struct FollowerNotifyRow {
    /// Follower to notify.
    member_id: MemberId,
    /// Stored read cursor for that follower.
    last_read: EventSeq,
    /// Follower's workspace role, used to compute `unread_threads`.
    role: Role,
}

/// Subscribes directly mentioned members who can read `channel`, overriding any prior unfollow.
/// Returns the members whose follow state changed and who were logged `Event::ThreadUpdated`.
async fn follow_from_mentions(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    root: MessageId,
    root_seq: EventSeq,
    mentioned: &[MemberId],
    now: Timestamp,
) -> Result<Vec<MemberId>> {
    if mentioned.is_empty() {
        return Ok(Vec::new());
    }
    let changed: Vec<FollowerNotifyRow> = sqlx::query_as(
        "with eligible as (
            select m.id as member_id, m.role
              from members m
              join channels c on c.id = $3
             where m.workspace_id = $1
               and m.id = any($2)
               and m.deactivated_at is null
               and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $6)
               and (
                   (c.kind = 'public' and m.role <> 'guest' and not m.is_bot)
                   or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
               )
        ),
        changed as (
            insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
            select $4, e.member_id, $3, true, $5 from eligible e
            on conflict (member_id, thread_id) do update
               set following = true
             where not thread_follows.following
            returning member_id, last_read
        )
        select ch.member_id, ch.last_read, e.role
          from changed ch
          join eligible e on e.member_id = ch.member_id
         order by ch.member_id",
    )
    .bind(workspace)
    .bind(mentioned)
    .bind(channel)
    .bind(root)
    .bind(root_seq)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;

    let mut notified = Vec::with_capacity(changed.len());
    for row in changed {
        log_state_change(change, workspace, channel, root, row.member_id, row.role, row.last_read).await?;
        notified.push(row.member_id);
    }
    Ok(notified)
}

/// Logs `ThreadUpdated` to regular members who follow `root` in a public channel they are not in.
async fn notify_unjoined_public_followers(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    root: MessageId,
    skip: &[MemberId],
) -> Result<()> {
    let rows: Vec<FollowerNotifyRow> = sqlx::query_as(
        "select tf.member_id, tf.last_read, m.role
           from thread_follows tf
           join channels c on c.id = tf.channel_id
           join members m on m.id = tf.member_id
          where tf.thread_id = $1
            and tf.channel_id = $2
            and tf.following
            and c.kind = 'public'
            and m.deactivated_at is null
            and m.role <> 'guest'
            and not m.is_bot
            and not (tf.member_id = any($3))
            and not exists(
                select from channel_members cm
                 where cm.channel_id = c.id and cm.member_id = tf.member_id
            )
          order by tf.member_id",
    )
    .bind(root)
    .bind(channel)
    .bind(skip)
    .fetch_all(change.db())
    .await?;

    for row in rows {
        log_state_change(change, workspace, channel, root, row.member_id, row.role, row.last_read).await?;
    }
    Ok(())
}

/// Logs `ThreadUpdated` to every readable follower of `root` not in `skip` (used on the first
/// reply) and returns the notified member IDs.
async fn notify_readable_followers(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    root: MessageId,
    skip: &[MemberId],
    now: Timestamp,
) -> Result<Vec<MemberId>> {
    let rows: Vec<FollowerNotifyRow> = sqlx::query_as(
        "select tf.member_id, tf.last_read, m.role
           from thread_follows tf
           join channels c on c.id = tf.channel_id
           join members m on m.id = tf.member_id
          where tf.thread_id = $1
            and tf.channel_id = $2
            and tf.following
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)
            and not (tf.member_id = any($3))
            and (
                (c.kind = 'public' and m.role <> 'guest')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
            )
          order by tf.member_id",
    )
    .bind(root)
    .bind(channel)
    .bind(skip)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;

    let mut notified = Vec::with_capacity(rows.len());
    for row in rows {
        log_state_change(change, workspace, channel, root, row.member_id, row.role, row.last_read).await?;
        notified.push(row.member_id);
    }
    Ok(notified)
}

/// Logs `ThreadUpdated` to existing readable followers whose `last_read < msg_seq` and whose
/// mention state on that reply changed.
///
/// When `all_unread` is `true`, notifies unread followers except those in `members` (whose direct
/// mention was already present in both states). When `false`, notifies only unread followers in
/// `members`. Returns the member IDs notified.
#[expect(clippy::too_many_arguments, reason = "keeps SQL query dispatch localized without a one-off wrapper struct")]
async fn notify_mention_changed_followers(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    root: MessageId,
    msg_seq: EventSeq,
    author: MemberId,
    all_unread: bool,
    members: &[MemberId],
    skip: &[MemberId],
    now: Timestamp,
) -> Result<Vec<MemberId>> {
    if !all_unread && members.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<FollowerNotifyRow> = if all_unread {
        sqlx::query_as(
            "select tf.member_id, tf.last_read, m.role
               from thread_follows tf
               join channels c on c.id = tf.channel_id
               join members m on m.id = tf.member_id
              where tf.thread_id = $1
                and tf.channel_id = $2
                and tf.following
                and tf.last_read < $3
                and tf.member_id <> $4
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $7)
                and not (tf.member_id = any($5))
                and not (tf.member_id = any($6))
                and (
                    (c.kind = 'public' and m.role <> 'guest')
                    or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                )
              order by tf.member_id",
        )
        .bind(root)
        .bind(channel)
        .bind(msg_seq)
        .bind(author)
        .bind(members)
        .bind(skip)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_all(change.db())
        .await?
    } else {
        sqlx::query_as(
            "select tf.member_id, tf.last_read, m.role
               from thread_follows tf
               join channels c on c.id = tf.channel_id
               join members m on m.id = tf.member_id
              where tf.thread_id = $1
                and tf.channel_id = $2
                and tf.following
                and tf.last_read < $3
                and tf.member_id <> $4
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $7)
                and tf.member_id = any($5)
                and not (tf.member_id = any($6))
                and (
                    (c.kind = 'public' and m.role <> 'guest')
                    or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                )
              order by tf.member_id",
        )
        .bind(root)
        .bind(channel)
        .bind(msg_seq)
        .bind(author)
        .bind(members)
        .bind(skip)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_all(change.db())
        .await?
    };

    let mut notified = Vec::with_capacity(rows.len());
    for row in rows {
        log_state_change(change, workspace, channel, root, row.member_id, row.role, row.last_read).await?;
        notified.push(row.member_id);
    }
    Ok(notified)
}

/// Computes `member`'s thread state and workspace unread-threads count, then logs `ThreadUpdated`.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn log_state_change(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    root: MessageId,
    member: MemberId,
    role: Role,
    last_read: EventSeq,
) -> Result<()> {
    let state = state_for(change.db(), root, member, true, last_read).await?;
    let unread_threads = unread_count(change.db(), workspace, member, role > Role::Guest).await?;
    let event = Event::ThreadUpdated { channel, thread: root, state, unread_threads };
    change.log(Audience::Member(member), &event).await
}

/// Reports whether `root` had any non-deleted reply by another member between `last_read` and `before`.
async fn has_unread_before(
    db: &mut PgConnection,
    root: MessageId,
    member: MemberId,
    last_read: EventSeq,
    before: EventSeq,
) -> Result<bool> {
    let found: bool = sqlx::query_scalar(
        "select exists(
            select from messages r
             where r.thread_id = $1
               and r.seq > $2
               and r.seq < $3
               and r.deleted_at is null
               and r.author_id <> $4
        )",
    )
    .bind(root)
    .bind(last_read)
    .bind(before)
    .bind(member)
    .fetch_one(db)
    .await?;
    Ok(found)
}

/// Computes [`ThreadState`] for one member and thread given their stored follow flag and cursor.
async fn state_for(db: &mut PgConnection, root: MessageId, member: MemberId, following: bool, last_read: EventSeq) -> Result<ThreadState> {
    if !following {
        return Ok(ThreadState { following: false, last_read, unread: 0, has_mention: false });
    }
    let (unread, has_mention): (i64, bool) = sqlx::query_as(
        "select
            (select count(*)
               from messages r
              where r.thread_id = $1
                and r.seq > $2
                and r.deleted_at is null
                and r.author_id <> $3),
            (exists(
                 select from mentions mn
                  where mn.member_id = $3
                    and mn.thread_id = $1
                    and mn.seq > $2
             ) or exists(
                 select from messages r
                  where r.thread_id = $1
                    and r.seq > $2
                    and r.deleted_at is null
                    and r.author_id <> $3
                    and r.mentions_everyone
             ))",
    )
    .bind(root)
    .bind(last_read)
    .bind(member)
    .fetch_one(db)
    .await?;
    Ok(ThreadState { following: true, last_read, unread, has_mention })
}

/// Checks that `thread` is a valid root message in `channel` and returns `(root_seq, last_reply_seq)`.
async fn find_root(db: &mut PgConnection, channel: ChannelId, thread: MessageId) -> Result<(EventSeq, Option<EventSeq>)> {
    let found: Option<(EventSeq, Option<EventSeq>)> = sqlx::query_as(
        "select seq, last_reply_seq
           from messages
          where id = $1
            and channel_id = $2
            and thread_id is null
            and (deleted_at is null or reply_count > 0)",
    )
    .bind(thread)
    .bind(channel)
    .fetch_optional(db)
    .await?;
    found.ok_or_else(|| ApiError::not_found("That thread doesn't exist any more.").into())
}

/// Handles `threads.get`, returning one followed thread's preview inside an access-checked snapshot.
async fn get(app: App, actor: Actor, req: Get) -> Result<GetOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let channel = access(&mut tx, &actor, req.channel).await?.channel;
    let _ = find_root(&mut tx, req.channel, req.thread).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let unread_threads = unread_count(&mut tx, actor.workspace, actor.member, actor.can_read_public_channels()).await?;

    let last_read: Option<EventSeq> =
        sqlx::query_scalar("select last_read from thread_follows where member_id = $1 and thread_id = $2 and following")
            .bind(actor.member)
            .bind(req.thread)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(last_read) = last_read else {
        tx.commit().await?;
        return Ok(GetOutput { thread: None, unread_threads, seq });
    };

    let root = messages::fetch(&mut tx, req.thread).await?;
    if root.replies.is_none() {
        tx.commit().await?;
        return Ok(GetOutput { thread: None, unread_threads, seq });
    }

    let preview_limit = i64::try_from(PREVIEW_REPLIES).unwrap_or(3);
    let reply_rows: Vec<MessageRow> = sqlx::query_as(
        "select mv.*
           from (
               select id
                 from messages
                where thread_id = $1 and deleted_at is null
                order by seq desc
                limit $2
           ) latest
           join message_view mv on mv.id = latest.id
          order by mv.seq asc",
    )
    .bind(req.thread)
    .bind(preview_limit)
    .fetch_all(&mut *tx)
    .await?;
    let replies: Vec<Message> = reply_rows.into_iter().map(Into::into).collect();
    let state = state_for(&mut tx, req.thread, actor.member, true, last_read).await?;
    tx.commit().await?;

    let entry = ThreadEntry { channel, root, replies, last_read, unread: state.unread, has_mention: state.has_mention };
    Ok(GetOutput { thread: Some(entry), unread_threads, seq })
}

/// Handles `threads.follow`, subscribing the caller to `req.thread` with existing replies marked read.
async fn follow(app: App, actor: Actor, req: Follow) -> Result<ThreadState> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    access(change.db(), &actor, req.channel).await?;
    let (root_seq, last_reply_seq) = find_root(change.db(), req.channel, req.thread).await?;

    let existing: Option<(bool, EventSeq)> =
        sqlx::query_as("select following, last_read from thread_follows where member_id = $1 and thread_id = $2")
            .bind(actor.member)
            .bind(req.thread)
            .fetch_optional(change.db())
            .await?;
    if let Some((true, last_read)) = existing {
        return state_for(change.db(), req.thread, actor.member, true, last_read).await;
    }

    // What is already in the thread counts as read, matching `channels.join`.
    let initial_read = last_reply_seq.unwrap_or(root_seq);
    let last_read: EventSeq = sqlx::query_scalar(
        "insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
         values ($1, $2, $3, true, $4)
         on conflict (member_id, thread_id) do update
            set following = true,
                last_read = greatest(thread_follows.last_read, excluded.last_read)
         returning last_read",
    )
    .bind(req.thread)
    .bind(actor.member)
    .bind(req.channel)
    .bind(initial_read)
    .fetch_one(change.db())
    .await?;
    let state = state_for(change.db(), req.thread, actor.member, true, last_read).await?;
    let unread_threads = unread_count(change.db(), actor.workspace, actor.member, actor.role > Role::Guest).await?;
    let event = Event::ThreadUpdated { channel: req.channel, thread: req.thread, state, unread_threads };
    change.log(Audience::Member(actor.member), &event).await?;
    crate::activity::on_access_changed(&mut change, actor.workspace, actor.member, app.now()).await?;
    change.commit().await?;
    Ok(state)
}

/// Handles `threads.unfollow`, recording an explicit unfollow so later replies by others do not re-follow.
async fn unfollow(app: App, actor: Actor, req: Unfollow) -> Result<ThreadState> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    access(change.db(), &actor, req.channel).await?;
    let (root_seq, last_reply_seq) = find_root(change.db(), req.channel, req.thread).await?;

    let existing: Option<(bool, EventSeq)> =
        sqlx::query_as("select following, last_read from thread_follows where member_id = $1 and thread_id = $2")
            .bind(actor.member)
            .bind(req.thread)
            .fetch_optional(change.db())
            .await?;
    if let Some((false, last_read)) = existing {
        return Ok(ThreadState { following: false, last_read, unread: 0, has_mention: false });
    }

    let initial_read = last_reply_seq.unwrap_or(root_seq);
    let last_read: EventSeq = sqlx::query_scalar(
        "insert into thread_follows (thread_id, member_id, channel_id, following, last_read)
         values ($1, $2, $3, false, $4)
         on conflict (member_id, thread_id) do update
            set following = false
         returning last_read",
    )
    .bind(req.thread)
    .bind(actor.member)
    .bind(req.channel)
    .bind(initial_read)
    .fetch_one(change.db())
    .await?;
    let state = ThreadState { following: false, last_read, unread: 0, has_mention: false };
    let unread_threads = unread_count(change.db(), actor.workspace, actor.member, actor.role > Role::Guest).await?;
    let event = Event::ThreadUpdated { channel: req.channel, thread: req.thread, state, unread_threads };
    change.log(Audience::Member(actor.member), &event).await?;
    crate::activity::on_access_changed(&mut change, actor.workspace, actor.member, app.now()).await?;
    change.commit().await?;
    Ok(state)
}

/// Handles `threads.markRead`, moving the caller's read position forward without ever moving it back.
async fn mark_read(app: App, actor: Actor, req: MarkRead) -> Result<ThreadState> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    access(change.db(), &actor, req.channel).await?;
    let (root_seq, _) = find_root(change.db(), req.channel, req.thread).await?;
    // Allow negative read positions in threads containing imported history, while still clamping
    // non-imported threads at 0 and never reading ahead of the workspace log.
    let min_reply: Option<EventSeq> =
        sqlx::query_scalar("select min(seq) from messages where thread_id = $1").bind(req.thread).fetch_one(change.db()).await?;
    let earliest = min_reply.map_or(root_seq, |reply_seq| root_seq.min(reply_seq));
    let floor = if earliest.0 < 0 { EventSeq(earliest.0.saturating_sub(1)) } else { EventSeq::ZERO };
    let read = req.seq.clamp(floor, change.position());

    let existing: Option<(bool, EventSeq)> =
        sqlx::query_as("select following, last_read from thread_follows where member_id = $1 and thread_id = $2")
            .bind(actor.member)
            .bind(req.thread)
            .fetch_optional(change.db())
            .await?;
    let Some((following, current_read)) = existing else {
        // Do not insert a `following = false` row for a non-follower, because that would look like
        // an explicit unfollow and block auto-following if someone replies to their root later.
        return Ok(ThreadState { following: false, last_read: EventSeq::ZERO, unread: 0, has_mention: false });
    };
    if read <= current_read {
        return state_for(change.db(), req.thread, actor.member, following, current_read).await;
    }

    sqlx::query("update thread_follows set last_read = $3 where member_id = $1 and thread_id = $2")
        .bind(actor.member)
        .bind(req.thread)
        .bind(read)
        .execute(change.db())
        .await?;
    let state = state_for(change.db(), req.thread, actor.member, following, read).await?;
    let unread_threads = unread_count(change.db(), actor.workspace, actor.member, actor.role > Role::Guest).await?;
    let event = Event::ThreadUpdated { channel: req.channel, thread: req.thread, state, unread_threads };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(state)
}

/// Parses a `threads.list` cursor formatted as `<last_reply_seq>:<thread_id>`.
fn parse_cursor(cursor: Option<&str>) -> Result<(EventSeq, MessageId)> {
    let Some(cursor) = cursor else {
        // Every real row's `(last_reply_seq, id)` is strictly smaller than `(i64::MAX, Uuid::max())`.
        return Ok((EventSeq(i64::MAX), MessageId(Uuid::max())));
    };
    let (seq, id) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let seq: i64 = seq.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    let id: MessageId = id.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok((EventSeq(seq), id))
}

/// One page candidate returned by the index-only thread ordering query.
#[derive(Debug, sqlx::FromRow)]
struct ListedRow {
    /// Root message ID of the thread.
    thread_id: MessageId,
    /// Channel containing the thread.
    channel_id: ChannelId,
    /// Caller's read position in this thread.
    last_read: EventSeq,
    /// Position of the newest non-deleted reply, used for cursor encoding.
    last_reply_seq: EventSeq,
}

/// Unread count and mention flag computed in bulk for one thread on a page.
#[derive(Debug, sqlx::FromRow)]
struct ThreadStatsRow {
    /// Root message ID of the thread.
    thread_id: MessageId,
    /// Number of unread non-deleted replies by others.
    unread: i64,
    /// Whether any unread reply mentions the caller.
    has_mention: bool,
}

/// Handles `threads.list`, returning one page of followed threads inside a repeatable-read snapshot.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let (before_seq, before_id) = parse_cursor(req.cursor.as_deref())?;
    let limit = i64::from(req.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE));
    let wanted = usize::try_from(limit).unwrap_or(usize::from(DEFAULT_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let unread_threads = unread_count(&mut tx, actor.workspace, actor.member, actor.can_read_public_channels()).await?;
    let mut page: Vec<ListedRow> = sqlx::query_as(
        "select tf.thread_id, tf.channel_id, tf.last_read, m.last_reply_seq
           from thread_follows tf
           join messages m on m.id = tf.thread_id
           join channels c on c.id = tf.channel_id
          where tf.member_id = $1
            and tf.following
            and c.workspace_id = $2
            and m.thread_id is null
            and m.reply_count > 0
            and m.last_reply_seq is not null
            and (m.last_reply_seq, m.id) < ($4, $5)
            and (
                ($3 and c.kind = 'public')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
            )
          order by m.last_reply_seq desc, m.id desc
          limit $6",
    )
    .bind(actor.member)
    .bind(actor.workspace)
    .bind(actor.can_read_public_channels())
    .bind(before_seq)
    .bind(before_id)
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await?;

    let more = page.len() > wanted;
    page.truncate(wanted);
    let next = page.last().filter(|_| more).map(|row| format!("{}:{}", row.last_reply_seq, row.thread_id));
    if page.is_empty() {
        tx.commit().await?;
        return Ok(ListOutput { threads: Vec::new(), next: None, unread_threads, seq });
    }

    let thread_ids: Vec<MessageId> = page.iter().map(|r| r.thread_id).collect();
    let last_reads: Vec<EventSeq> = page.iter().map(|r| r.last_read).collect();
    let unique_channels: Vec<ChannelId> = {
        let mut seen = HashSet::with_capacity(page.len());
        page.iter().map(|r| r.channel_id).filter(|id| seen.insert(*id)).collect()
    };

    // Fetch roots, channels, latest replies, and unread stats in four bulk queries (no N+1).
    let roots = messages::fetch_many(&mut tx, &thread_ids).await?;

    let channels: HashMap<ChannelId, Channel> = sqlx::query_as::<_, ChannelRow>("select * from channel_view where id = any($1)")
        .bind(&unique_channels)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|row| {
            let ch: Channel = row.into();
            (ch.id, ch)
        })
        .collect();

    let preview_limit = i64::try_from(PREVIEW_REPLIES).unwrap_or(3);
    let reply_rows: Vec<MessageRow> = sqlx::query_as(
        "select mv.*
           from unnest($1::uuid[]) as tid
           cross join lateral (
               select id
                 from messages
                where thread_id = tid and deleted_at is null
                order by seq desc
                limit $2
           ) latest
           join message_view mv on mv.id = latest.id
          order by mv.thread_id, mv.seq asc",
    )
    .bind(&thread_ids)
    .bind(preview_limit)
    .fetch_all(&mut *tx)
    .await?;
    let mut replies_by_thread: HashMap<MessageId, Vec<Message>> = HashMap::with_capacity(page.len());
    for row in reply_rows {
        let msg: Message = row.into();
        if let Some(root_id) = msg.thread {
            replies_by_thread.entry(root_id).or_default().push(msg);
        }
    }

    let stats: HashMap<MessageId, (i64, bool)> = sqlx::query_as::<_, ThreadStatsRow>(
        "select t.thread_id,
                (select count(*)
                   from messages r
                  where r.thread_id = t.thread_id
                    and r.seq > t.last_read
                    and r.deleted_at is null
                    and r.author_id <> $3) as unread,
                (exists(
                     select from mentions mn
                      where mn.member_id = $3
                        and mn.thread_id = t.thread_id
                        and mn.seq > t.last_read
                 ) or exists(
                     select from messages r
                      where r.thread_id = t.thread_id
                        and r.seq > t.last_read
                        and r.deleted_at is null
                        and r.author_id <> $3
                        and r.mentions_everyone
                 )) as has_mention
           from unnest($1::uuid[], $2::bigint[]) as t(thread_id, last_read)",
    )
    .bind(&thread_ids)
    .bind(&last_reads)
    .bind(actor.member)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|row| (row.thread_id, (row.unread, row.has_mention)))
    .collect();

    tx.commit().await?;

    let mut threads = Vec::with_capacity(page.len());
    for row in page {
        let Some(root) = roots.get(&row.thread_id).cloned() else { continue };
        let Some(channel) = channels.get(&row.channel_id).cloned() else { continue };
        let replies = replies_by_thread.remove(&row.thread_id).unwrap_or_default();
        let (unread, has_mention) = stats.get(&row.thread_id).copied().unwrap_or((0, false));
        threads.push(ThreadEntry { channel, root, replies, last_read: row.last_read, unread, has_mention });
    }
    Ok(ListOutput { threads, next, unread_threads, seq })
}
