//! Personal activity feed, read positions, and live event hooks.
//!
//! Activity items cover four sources:
//! - mentions of the member (direct `<@member>`, enabled user groups `<!subteam^group>`, and
//!   `@here`/`@channel`/`@everyone`),
//! - replies in threads the member currently follows,
//! - reactions by other members to messages the member authored (grouped into one item per
//!   message), and
//! - invitations to channels.
//!
//! `activity_items` stores only IDs and workspace [`EventSeq`] positions — never message text —
//! and joins `messages` and `channels` live at read time so deleted messages, retention sweeps,
//! legal holds, and lost private-channel access never leave text behind. Broadcast
//! `@channel`/`@here`/`@everyone` mentions are read through the partial covering index
//! `messages_channel_everyone_live` rather than fanned out on write.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rivet_core::activity::{
    ActivityFilter, ActivityItem, ActivityItemRef, ActivityKind, DEFAULT_PAGE, List, ListOutput, MAX_EXCERPT_CHARS, MAX_PAGE,
    MAX_UNREAD_COUNT, MarkRead, MarkReadOutput, MentionKind,
};
use rivet_core::channel::Channel;
use rivet_core::event::Mentions;
use rivet_core::markup::{self, Block, Inline, Reach};
use rivet_core::message::Reaction;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Event, EventSeq, GroupId, MemberId, MessageId, WorkspaceId};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::ChannelRow;
use crate::rpc::Rpc;
use crate::{App, Result};

/// The methods of [`rivet_core::activity`]. All are closed to bot tokens.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(list).on(mark_read)
}

/// Loads `(activity_last_read, unread_activity)` for `workspaces.boot` inside an open snapshot.
///
/// # Errors
///
/// When the member row is missing or Postgres fails.
pub async fn boot_state(db: &mut PgConnection, workspace: WorkspaceId, member: MemberId, is_regular: bool) -> Result<(EventSeq, i64)> {
    let last_read: EventSeq = sqlx::query_scalar("select activity_last_read from members where id = $1 and workspace_id = $2")
        .bind(member)
        .bind(workspace)
        .fetch_one(&mut *db)
        .await?;
    let unread = unread_count(db, workspace, member, is_regular, last_read).await?;
    Ok((last_read, unread))
}

/// Counts unread activity items for `member` across channels they may currently read, stopping at
/// [`MAX_UNREAD_COUNT`].
///
/// Uses `activity_items_member_seq` for personal items with `seq > last_read` and
/// `messages_channel_everyone_live` per joined channel for `@channel`/`@here`/`@everyone`
/// mentions after `greatest(last_read, joined_seq)`.
///
/// # Errors
///
/// When the database query fails.
pub async fn unread_count(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    member: MemberId,
    is_regular: bool,
    last_read: EventSeq,
) -> Result<i64> {
    let personal: i64 = sqlx::query_scalar(
        "select count(*)
           from (
               select 1
                 from activity_items a
                 join channels c on c.id = a.channel_id
                 join messages m on m.id = a.message_id
                where a.member_id = $1
                  and a.workspace_id = $2
                  and a.seq > $3
                  and c.workspace_id = $2
                  and m.deleted_at is null
                  and (
                      ($4 and c.kind = 'public')
                      or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
                  )
                  and (
                      a.kind <> 'thread_reply'
                      or exists(
                          select from thread_follows tf
                           where tf.member_id = $1
                             and tf.thread_id = a.thread_id
                             and tf.following
                      )
                  )
                  and not exists(
                      select from activity_reads ar
                       where ar.member_id = $1
                         and ar.kind = a.kind
                         and ar.message_id = a.message_id
                  )
                limit $5
           ) capped",
    )
    .bind(member)
    .bind(workspace)
    .bind(last_read)
    .bind(is_regular)
    .bind(MAX_UNREAD_COUNT)
    .fetch_one(&mut *db)
    .await?;

    if personal >= MAX_UNREAD_COUNT {
        return Ok(MAX_UNREAD_COUNT);
    }

    let remaining = MAX_UNREAD_COUNT - personal;
    let everyone: i64 = sqlx::query_scalar(
        "select count(*)
           from (
               select 1
                 from channel_members cm
                 join channels c on c.id = cm.channel_id
                 join messages m
                   on m.channel_id = cm.channel_id
                  and m.mentions_everyone
                  and m.deleted_at is null
                  and m.seq > greatest($3, cm.joined_seq)
                  and m.author_id <> $1
                where cm.member_id = $1
                  and c.workspace_id = $2
                  and not exists(
                      select from mentions mn
                       where mn.member_id = $1
                         and mn.message_id = m.id
                  )
                  and not exists(
                      select from activity_reads ar
                       where ar.member_id = $1
                         and ar.kind = 'mention'
                         and ar.message_id = m.id
                  )
                limit $4
           ) capped",
    )
    .bind(member)
    .bind(workspace)
    .bind(last_read)
    .bind(remaining)
    .fetch_one(&mut *db)
    .await?;

    Ok(personal.saturating_add(everyone).min(MAX_UNREAD_COUNT))
}

/// One active human member's read cursor and capped unread count computed in bulk.
#[derive(Debug, sqlx::FromRow)]
struct MemberUnreadRow {
    /// Target member ID.
    member_id: MemberId,
    /// Member's current global activity read position.
    activity_last_read: EventSeq,
    /// Capped unread activity total across readable channels.
    unread_activity: i64,
}

/// Logs [`Event::ActivityUpdated`] for one active non-bot member inside an open [`Change`].
async fn log_updated(
    change: &mut Change,
    workspace: WorkspaceId,
    member: MemberId,
    is_regular: bool,
    last_read: EventSeq,
    read_item: Option<ActivityItemRef>,
) -> Result<()> {
    let unread_activity = unread_count(change.db(), workspace, member, is_regular, last_read).await?;
    let event = Event::ActivityUpdated { last_read, unread_activity, read_item };
    change.log(Audience::Member(member), &event).await
}

/// Computes capped unread activity counts for all active human members in `targets` in one
/// set-based query and logs their [`Event::ActivityUpdated`] events in a single batch insert.
///
/// # Errors
///
/// When the database query or batch event insert fails.
pub(crate) async fn notify_members(change: &mut Change, workspace: WorkspaceId, targets: &[MemberId], now: Timestamp) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let rows: Vec<MemberUnreadRow> = sqlx::query_as(
        "with eligible as (
            select m.id as member_id,
                   (m.role <> 'guest') as is_regular,
                   m.activity_last_read
              from members m
             where m.workspace_id = $1
               and m.id = any($2)
               and not m.is_bot
               and m.deactivated_at is null
               and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
        )
        select e.member_id,
               e.activity_last_read,
               least(personal.cnt + everyone.cnt, $4) as unread_activity
          from eligible e
          cross join lateral (
              select count(*) as cnt
                from (
                    select 1
                      from activity_items a
                      join channels c on c.id = a.channel_id
                      join messages msg on msg.id = a.message_id
                     where a.member_id = e.member_id
                       and a.workspace_id = $1
                       and a.seq > e.activity_last_read
                       and c.workspace_id = $1
                       and msg.deleted_at is null
                       and (
                           (e.is_regular and c.kind = 'public')
                           or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = e.member_id)
                       )
                       and (
                           a.kind <> 'thread_reply'
                           or exists(
                               select from thread_follows tf
                                where tf.member_id = e.member_id
                                  and tf.thread_id = a.thread_id
                                  and tf.following
                           )
                       )
                       and not exists(
                           select from activity_reads ar
                            where ar.member_id = e.member_id
                              and ar.kind = a.kind
                              and ar.message_id = a.message_id
                       )
                     limit $4
                ) p
          ) personal
          cross join lateral (
              select count(*) as cnt
                from (
                    select 1
                      from channel_members cm
                      join channels c on c.id = cm.channel_id
                      join messages msg
                        on msg.channel_id = cm.channel_id
                       and msg.mentions_everyone
                       and msg.deleted_at is null
                       and msg.seq > greatest(e.activity_last_read, cm.joined_seq)
                       and msg.author_id <> e.member_id
                     where cm.member_id = e.member_id
                       and c.workspace_id = $1
                       and personal.cnt < $4
                       and not exists(
                           select from mentions mn
                            where mn.member_id = e.member_id
                              and mn.message_id = msg.id
                       )
                       and not exists(
                           select from activity_reads ar
                            where ar.member_id = e.member_id
                              and ar.kind = 'mention'
                              and ar.message_id = msg.id
                       )
                     limit greatest($4 - personal.cnt, 0)
                ) ev
          ) everyone
         order by e.member_id",
    )
    .bind(workspace)
    .bind(targets)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(MAX_UNREAD_COUNT)
    .fetch_all(change.db())
    .await?;

    let entries: Vec<(Audience, Event)> = rows
        .into_iter()
        .map(|row| {
            (
                Audience::Member(row.member_id),
                Event::ActivityUpdated { last_read: row.activity_last_read, unread_activity: row.unread_activity, read_item: None },
            )
        })
        .collect();
    change.log_many(&entries).await
}

/// Records activity items for a newly posted text message (direct/group mentions and followed
/// thread replies) and notifies any recipients who will not derive the unread increment from
/// `Event::MessagePosted`.
///
/// # Errors
///
/// When the database fails.
#[expect(clippy::too_many_arguments, reason = "keeps message-post hook explicit without allocating a one-off wrapper")]
pub async fn on_message_posted(
    change: &mut Change,
    actor: &Actor,
    channel: ChannelId,
    message_id: MessageId,
    thread: Option<MessageId>,
    seq: EventSeq,
    mentions: &Mentions,
    newly_followed: &[MemberId],
    now: Timestamp,
) -> Result<()> {
    let mut to_notify: HashSet<MemberId> = HashSet::new();

    // 1. Direct and user-group mentions for active human members who can currently read `channel`.
    if !mentions.members.is_empty() {
        let inserted: Vec<(MemberId, bool)> = sqlx::query_as(
            "with eligible as (
                select m.id as member_id,
                       exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id) as joined
                  from members m
                  join channels c on c.id = $3
                 where m.workspace_id = $1
                   and m.id = any($2)
                   and m.id <> $4
                   and not m.is_bot
                   and m.deactivated_at is null
                   and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $8)
                   and (
                       (c.kind = 'public' and m.role <> 'guest')
                       or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
                   )
            ),
            added as (
                insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
                select $1, e.member_id, $3, 'mention', $5, $6, $4, $7, $8 from eligible e
                on conflict (member_id, kind, message_id) do nothing
                returning member_id
            )
            select a.member_id, e.joined
              from added a
              join eligible e on e.member_id = a.member_id",
        )
        .bind(actor.workspace)
        .bind(&mentions.members)
        .bind(channel)
        .bind(actor.member)
        .bind(message_id)
        .bind(thread)
        .bind(seq)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_all(change.db())
        .await?;

        // Joined members already receive `Event::MessagePosted` with `mentions`; unjoined public
        // channel members do not and need `Event::ActivityUpdated`.
        for (member_id, joined) in inserted {
            if !joined {
                to_notify.insert(member_id);
            }
        }
    }

    // 2. Replies in threads currently followed by active human members who did not already receive
    // a `mention` item (or an `@channel`/`@here` broadcast in a channel they are joined to).
    if let Some(root) = thread {
        let inserted: Vec<(MemberId, bool)> = sqlx::query_as(
            "with eligible as (
                select tf.member_id,
                       exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id) as joined
                  from thread_follows tf
                  join members m on m.id = tf.member_id
                  join channels c on c.id = tf.channel_id
                 where tf.thread_id = $1
                   and tf.channel_id = $2
                   and tf.following
                   and tf.member_id <> $3
                   and not m.is_bot
                   and m.deactivated_at is null
                   and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $8)
                   and not (tf.member_id = any($4))
                   and (
                       (c.kind = 'public' and m.role <> 'guest')
                       or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                   )
                   and (
                       not $5
                       or not exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                   )
            ),
            added as (
                insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
                select $9, e.member_id, $2, 'thread_reply', $6, $1, $3, $7, $8 from eligible e
                on conflict (member_id, kind, message_id) do nothing
                returning member_id
            )
            select a.member_id, e.joined
              from added a
              join eligible e on e.member_id = a.member_id",
        )
        .bind(root)
        .bind(channel)
        .bind(actor.member)
        .bind(&mentions.members)
        .bind(mentions.everyone)
        .bind(message_id)
        .bind(seq)
        .bind(jiff_sqlx::Timestamp::from(now))
        .bind(actor.workspace)
        .fetch_all(change.db())
        .await?;

        let newly_set: HashSet<MemberId> = newly_followed.iter().copied().collect();
        for (member_id, joined) in inserted {
            if !joined || newly_set.contains(&member_id) {
                to_notify.insert(member_id);
            }
        }
    }

    if !to_notify.is_empty() {
        let mut sorted: Vec<MemberId> = to_notify.into_iter().collect();
        sorted.sort_unstable();
        notify_members(change, actor.workspace, &sorted, now).await?;
    }
    Ok(())
}

/// Parameters describing an edit to a message for syncing its activity items.
pub struct EditedActivity<'a> {
    /// Workspace owning the message.
    pub workspace: WorkspaceId,
    /// Channel holding the message.
    pub channel: ChannelId,
    /// Edited message ID.
    pub message_id: MessageId,
    /// Thread root if the edited message is a reply.
    pub thread: Option<MessageId>,
    /// Original workspace event position of the message.
    pub msg_seq: EventSeq,
    /// Original creation timestamp of the message.
    pub msg_created_at: Timestamp,
    /// Author of the message.
    pub author: MemberId,
    /// Whether the message had `@channel`/`@here`/`@everyone` before the edit.
    pub old_everyone: bool,
    /// Whether the message has `@channel`/`@here`/`@everyone` after the edit.
    pub new_everyone: bool,
    /// Direct/group mentions present before the edit.
    pub old_mentions: &'a [MemberId],
    /// Direct/group mentions present after the edit.
    pub new_mentions: &'a [MemberId],
    /// Current server timestamp for active-member checks.
    pub now: Timestamp,
}

/// Syncs mention and thread-reply activity items when a message is edited and notifies affected
/// members.
///
/// # Errors
///
/// When the database fails.
pub async fn on_message_edited(change: &mut Change, edited: &EditedActivity<'_>) -> Result<()> {
    let old_set: HashSet<MemberId> = edited.old_mentions.iter().copied().collect();
    let new_set: HashSet<MemberId> = edited.new_mentions.iter().copied().collect();
    let added: Vec<MemberId> = edited.new_mentions.iter().copied().filter(|m| !old_set.contains(m)).collect();
    let removed: Vec<MemberId> = edited.old_mentions.iter().copied().filter(|m| !new_set.contains(m)).collect();

    let mut affected: HashSet<MemberId> = HashSet::new();

    if !removed.is_empty() {
        let dropped: Vec<MemberId> = sqlx::query_scalar(
            "delete from activity_items
              where message_id = $1
                and kind = 'mention'
                and member_id = any($2)
             returning member_id",
        )
        .bind(edited.message_id)
        .bind(&removed)
        .fetch_all(change.db())
        .await?;
        affected.extend(dropped);
    }

    if !added.is_empty() {
        // Removing any existing `thread_reply` row for a newly-mentioned follower prevents
        // duplicate rows for the same reply.
        if edited.thread.is_some() {
            sqlx::query(
                "delete from activity_items
                  where message_id = $1
                    and kind = 'thread_reply'
                    and member_id = any($2)",
            )
            .bind(edited.message_id)
            .bind(&added)
            .execute(change.db())
            .await?;
        }
        let inserted: Vec<MemberId> = sqlx::query_scalar(
            "insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
             select $1, m.id, $3, 'mention', $5, $6, $4, $7, $8
               from members m
               join channels c on c.id = $3
              where m.workspace_id = $1
                and m.id = any($2)
                and m.id <> $4
                and not m.is_bot
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $9)
                and (
                    (c.kind = 'public' and m.role <> 'guest')
                    or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
                )
             on conflict (member_id, kind, message_id) do nothing
             returning member_id",
        )
        .bind(edited.workspace)
        .bind(&added)
        .bind(edited.channel)
        .bind(edited.author)
        .bind(edited.message_id)
        .bind(edited.thread)
        .bind(edited.msg_seq)
        .bind(jiff_sqlx::Timestamp::from(edited.msg_created_at))
        .bind(jiff_sqlx::Timestamp::from(edited.now))
        .fetch_all(change.db())
        .await?;
        affected.extend(inserted);
    }

    // If a thread reply lost direct mentions (or lost `@channel`), restore `thread_reply` for any
    // active followers who no longer have a `mention` item for it. If it gained `@channel`, drop
    // redundant `thread_reply` rows for channel members.
    if let Some(root) = edited.thread {
        if !edited.old_everyone && edited.new_everyone {
            let dropped: Vec<MemberId> = sqlx::query_scalar(
                "delete from activity_items a
                  where a.message_id = $1
                    and a.kind = 'thread_reply'
                    and exists(select from channel_members cm where cm.channel_id = a.channel_id and cm.member_id = a.member_id)
                 returning a.member_id",
            )
            .bind(edited.message_id)
            .fetch_all(change.db())
            .await?;
            affected.extend(dropped);
        } else if !removed.is_empty() || (edited.old_everyone && !edited.new_everyone) {
            let restored: Vec<MemberId> = sqlx::query_scalar(
                "insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
                 select $1, tf.member_id, $3, 'thread_reply', $4, $2, $5, $6, $7
                   from thread_follows tf
                   join members m on m.id = tf.member_id
                   join channels c on c.id = tf.channel_id
                  where tf.thread_id = $2
                    and tf.channel_id = $3
                    and tf.following
                    and tf.member_id <> $5
                    and not m.is_bot
                    and m.deactivated_at is null
                    and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $9)
                    and not (tf.member_id = any($8))
                    and (
                        (c.kind = 'public' and m.role <> 'guest')
                        or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                    )
                    and (
                        not $10
                        or not exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                    )
                 on conflict (member_id, kind, message_id) do nothing
                 returning member_id",
            )
            .bind(edited.workspace)
            .bind(root)
            .bind(edited.channel)
            .bind(edited.message_id)
            .bind(edited.author)
            .bind(edited.msg_seq)
            .bind(jiff_sqlx::Timestamp::from(edited.msg_created_at))
            .bind(edited.new_mentions)
            .bind(jiff_sqlx::Timestamp::from(edited.now))
            .bind(edited.new_everyone)
            .fetch_all(change.db())
            .await?;
            affected.extend(restored);
        }
    }

    // If `@channel`/`@here`/`@everyone` toggled on or off, notify unread channel members whose
    // activity count changed.
    if edited.old_everyone != edited.new_everyone {
        let broadcast_affected: Vec<MemberId> = sqlx::query_scalar(
            "select cm.member_id
               from channel_members cm
               join members m on m.id = cm.member_id
              where cm.channel_id = $1
                and cm.member_id <> $2
                and not m.is_bot
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)
                and $3 > greatest(m.activity_last_read, cm.joined_seq)",
        )
        .bind(edited.channel)
        .bind(edited.author)
        .bind(edited.msg_seq)
        .bind(jiff_sqlx::Timestamp::from(edited.now))
        .fetch_all(change.db())
        .await?;
        affected.extend(broadcast_affected);
    }

    if !affected.is_empty() {
        let mut sorted: Vec<MemberId> = affected.into_iter().collect();
        sorted.sort_unstable();
        notify_members(change, edited.workspace, &sorted, edited.now).await?;
    }
    Ok(())
}

/// Parameters describing a deleted message for cleaning up and refreshing activity counts.
pub struct DeletedActivity {
    /// Workspace owning the message.
    pub workspace: WorkspaceId,
    /// Channel holding the message.
    pub channel: ChannelId,
    /// Deleted message ID.
    pub message_id: MessageId,
    /// Original workspace event position of the message.
    pub msg_seq: EventSeq,
    /// Author of the message.
    pub author: MemberId,
    /// Whether the message carried `@channel`, `@here`, or `@everyone` before deletion.
    pub old_everyone: bool,
    /// Current server timestamp for active-member checks.
    pub now: Timestamp,
}

/// Removes all activity rows for a deleted message and notifies every member whose unread count
/// may have dropped (both `activity_items` holders and unread `@channel`/`@here` recipients).
///
/// # Errors
///
/// When the database fails.
pub async fn on_message_deleted(change: &mut Change, deleted: &DeletedActivity) -> Result<()> {
    let mut affected: HashSet<MemberId> = sqlx::query_scalar(
        "delete from activity_items a
          where a.message_id = $1
         returning a.member_id",
    )
    .bind(deleted.message_id)
    .fetch_all(change.db())
    .await?
    .into_iter()
    .collect();

    // Collect unread `@channel`/`@here`/`@everyone` recipients before removing `activity_reads` so
    // members who already individually read this broadcast are skipped.
    if deleted.old_everyone {
        let broadcast_affected: Vec<MemberId> = sqlx::query_scalar(
            "select cm.member_id
               from channel_members cm
               join members m on m.id = cm.member_id
              where cm.channel_id = $1
                and cm.member_id <> $2
                and not m.is_bot
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)
                and $3 > greatest(m.activity_last_read, cm.joined_seq)
                and not exists(
                    select from activity_reads ar
                     where ar.member_id = cm.member_id
                       and ar.kind = 'mention'
                       and ar.message_id = $5
                )",
        )
        .bind(deleted.channel)
        .bind(deleted.author)
        .bind(deleted.msg_seq)
        .bind(jiff_sqlx::Timestamp::from(deleted.now))
        .bind(deleted.message_id)
        .fetch_all(change.db())
        .await?;
        affected.extend(broadcast_affected);
    }

    sqlx::query("delete from activity_reads where message_id = $1").bind(deleted.message_id).execute(change.db()).await?;

    if !affected.is_empty() {
        let mut unique: Vec<MemberId> = affected.into_iter().collect();
        unique.sort_unstable();
        notify_members(change, deleted.workspace, &unique, deleted.now).await?;
    }
    Ok(())
}

/// Removes the activity of messages that a retention policy is about to purge, and returns
/// everyone whose feed or unread count changes.
///
/// Call this before the messages are deleted or emptied, then pass the list to
/// [`notify_members`] afterwards. A purged thread root can stay as an empty placeholder, so its
/// activity doesn't disappear with a cascade and must be removed here.
///
/// People who already read an item are included, because their app may still show its excerpt.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn take_purged(db: &mut PgConnection, channel: ChannelId, messages: &[MessageId]) -> Result<Vec<MemberId>> {
    let mut affected: HashSet<MemberId> = sqlx::query_scalar("delete from activity_items where message_id = any($1) returning member_id")
        .bind(messages)
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();
    // `@channel` messages have no rows in `activity_items`, so look for members who count them.
    let broadcast: Vec<MemberId> = sqlx::query_scalar(
        "select cm.member_id
           from channel_members cm
           join members m on m.id = cm.member_id
          where cm.channel_id = $1
            and not m.is_bot
            and m.deactivated_at is null
            and exists(
                select from messages msg
                 where msg.id = any($2)
                   and msg.mentions_everyone
                   and msg.deleted_at is null
                   and msg.author_id <> cm.member_id
                   and msg.seq > greatest(m.activity_last_read, cm.joined_seq)
            )",
    )
    .bind(channel)
    .bind(messages)
    .fetch_all(&mut *db)
    .await?;
    affected.extend(broadcast);
    sqlx::query("delete from activity_reads where message_id = any($1)").bind(messages).execute(&mut *db).await?;

    let mut affected: Vec<MemberId> = affected.into_iter().collect();
    affected.sort_unstable();
    Ok(affected)
}

/// Collects every active human member who currently holds at least one unread activity item
/// (personal or `@channel`/`@here`/`@everyone`) inside `channel`.
///
/// Call this inside a [`Change`] before `delete from channels`, then pass the returned list to
/// [`notify_members`] after the delete so affected unread badges refresh in bulk.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn affected_by_channel_delete(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    channel: ChannelId,
    now: Timestamp,
) -> Result<Vec<MemberId>> {
    let affected: Vec<MemberId> = sqlx::query_scalar(
        "select a.member_id
           from activity_items a
           join channels c on c.id = a.channel_id
           join members m on m.id = a.member_id
           join messages msg on msg.id = a.message_id
          where a.channel_id = $2
            and a.workspace_id = $1
            and a.seq > m.activity_last_read
            and msg.deleted_at is null
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
            and (
                (m.role <> 'guest' and c.kind = 'public')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = a.member_id)
            )
            and (
                a.kind <> 'thread_reply'
                or exists(
                    select from thread_follows tf
                     where tf.member_id = a.member_id
                       and tf.thread_id = a.thread_id
                       and tf.following
                )
            )
            and not exists(
                select from activity_reads ar
                 where ar.member_id = a.member_id
                   and ar.kind = a.kind
                   and ar.message_id = a.message_id
            )
         union
         select cm.member_id
           from channel_members cm
           join members m on m.id = cm.member_id
          where cm.channel_id = $2
            and m.workspace_id = $1
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
            and exists(
                select from messages msg
                 where msg.channel_id = cm.channel_id
                   and msg.mentions_everyone
                   and msg.deleted_at is null
                   and msg.author_id <> cm.member_id
                   and msg.seq > greatest(m.activity_last_read, cm.joined_seq)
                   and not exists(
                       select from activity_reads ar
                        where ar.member_id = cm.member_id
                          and ar.kind = 'mention'
                          and ar.message_id = msg.id
                   )
            )
          order by member_id",
    )
    .bind(workspace)
    .bind(channel)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(db)
    .await?;
    Ok(affected)
}

/// Collects active regular members outside `channel` who held unread activity items in it before
/// it became private.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn affected_by_make_private(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<Vec<MemberId>> {
    let affected: Vec<MemberId> = sqlx::query_scalar(
        "select distinct a.member_id
           from activity_items a
           join members m on m.id = a.member_id
           join messages msg on msg.id = a.message_id
          where a.channel_id = $2
            and a.workspace_id = $1
            and a.seq > m.activity_last_read
            and msg.deleted_at is null
            and not m.is_bot
            and m.deactivated_at is null
            and m.role <> 'guest'
            and not exists(select from channel_members cm where cm.channel_id = $2 and cm.member_id = a.member_id)
            and (
                a.kind <> 'thread_reply'
                or exists(
                    select from thread_follows tf
                     where tf.member_id = a.member_id
                       and tf.thread_id = a.thread_id
                       and tf.following
                )
            )
            and not exists(
                select from activity_reads ar
                 where ar.member_id = a.member_id
                   and ar.kind = a.kind
                   and ar.message_id = a.message_id
            )
          order by a.member_id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(db)
    .await?;
    Ok(affected)
}

/// Updates the single grouped reaction activity item for `message_author` when `reactor` adds or
/// removes a reaction on `message_id`.
///
/// # Errors
///
/// When the database fails.
#[expect(clippy::too_many_arguments, reason = "keeps reaction activity hook explicit without allocating a wrapper")]
pub async fn on_reaction_changed(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    message_id: MessageId,
    thread: Option<MessageId>,
    message_author: MemberId,
    reactor: MemberId,
    seq: EventSeq,
    on: bool,
    now: Timestamp,
) -> Result<()> {
    if reactor == message_author {
        return Ok(());
    }
    let author_info: Option<(Role, EventSeq)> = sqlx::query_as(
        "select m.role, m.activity_last_read
           from members m
           join channels c on c.id = $3
          where m.id = $1
            and m.workspace_id = $2
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $4)
            and (
                (c.kind = 'public' and m.role <> 'guest')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = m.id)
            )",
    )
    .bind(message_author)
    .bind(workspace)
    .bind(channel)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(change.db())
    .await?;
    let Some((role, last_read)) = author_info else {
        return Ok(());
    };

    if on {
        sqlx::query(
            "insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
             values ($1, $2, $3, 'reaction', $4, $5, $6, $7, $8)
             on conflict (member_id, kind, message_id) do update
                set actor_id = excluded.actor_id,
                    seq = excluded.seq,
                    created_at = excluded.created_at",
        )
        .bind(workspace)
        .bind(message_author)
        .bind(channel)
        .bind(message_id)
        .bind(thread)
        .bind(reactor)
        .bind(seq)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
        // A fresh reaction on a previously-read reaction group makes the grouped item unread again.
        sqlx::query("delete from activity_reads where member_id = $1 and kind = 'reaction' and message_id = $2")
            .bind(message_author)
            .bind(message_id)
            .execute(change.db())
            .await?;
    } else {
        let latest: Option<(MemberId, EventSeq, jiff_sqlx::Timestamp)> = sqlx::query_as(
            "select member_id, seq, created_at
               from reactions
              where message_id = $1 and member_id <> $2
              order by seq desc, created_at desc
              limit 1",
        )
        .bind(message_id)
        .bind(message_author)
        .fetch_optional(change.db())
        .await?;
        match latest {
            Some((latest_actor, latest_seq, latest_at)) => {
                sqlx::query(
                    "update activity_items
                        set actor_id = $3, seq = $4, created_at = $5
                      where member_id = $1 and kind = 'reaction' and message_id = $2",
                )
                .bind(message_author)
                .bind(message_id)
                .bind(latest_actor)
                .bind(latest_seq)
                .bind(latest_at)
                .execute(change.db())
                .await?;
            }
            None => {
                sqlx::query("delete from activity_items where member_id = $1 and kind = 'reaction' and message_id = $2")
                    .bind(message_author)
                    .bind(message_id)
                    .execute(change.db())
                    .await?;
                sqlx::query("delete from activity_reads where member_id = $1 and kind = 'reaction' and message_id = $2")
                    .bind(message_author)
                    .bind(message_id)
                    .execute(change.db())
                    .await?;
            }
        }
    }

    log_updated(change, workspace, message_author, role > Role::Guest, last_read, None).await
}

/// Records channel-invitation activity items for each newly invited active human member and
/// notifies them.
///
/// # Errors
///
/// When the database fails.
#[expect(clippy::too_many_arguments, reason = "keeps channel-invite hook explicit without allocating a wrapper")]
pub async fn on_channel_invite(
    change: &mut Change,
    workspace: WorkspaceId,
    channel: ChannelId,
    inviter: MemberId,
    notice_id: MessageId,
    notice_seq: EventSeq,
    invited: &[MemberId],
    now: Timestamp,
) -> Result<()> {
    if invited.is_empty() {
        return Ok(());
    }
    let added: Vec<MemberId> = sqlx::query_scalar(
        "insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, thread_id, actor_id, seq, created_at)
         select $1, m.id, $3, 'channel_invite', $5, null, $4, $6, $7
           from members m
          where m.workspace_id = $1
            and m.id = any($2)
            and m.id <> $4
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $7)
         on conflict (member_id, kind, message_id) do nothing
         returning member_id",
    )
    .bind(workspace)
    .bind(invited)
    .bind(channel)
    .bind(inviter)
    .bind(notice_id)
    .bind(notice_seq)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;

    if !added.is_empty() {
        notify_members(change, workspace, &added, now).await?;
    }
    Ok(())
}

/// Recomputes and emits [`Event::ActivityUpdated`] for `member` after they lose access to a
/// channel, follow or unfollow a thread, or are downgraded to guest.
///
/// # Errors
///
/// When the database fails.
pub async fn on_access_changed(change: &mut Change, workspace: WorkspaceId, member: MemberId, now: Timestamp) -> Result<()> {
    notify_members(change, workspace, &[member], now).await
}

/// Parses an `activity.list` cursor formatted as `<seq>:<kind>:<message_id>`.
fn parse_cursor(cursor: Option<&str>) -> Result<(EventSeq, String, MessageId)> {
    let Some(cursor) = cursor else {
        // `"zzzz"` sorts after every activity kind name (`"thread_reply"`, etc.) in every collation.
        return Ok((EventSeq(i64::MAX), "zzzz".to_owned(), MessageId(Uuid::max())));
    };
    let bad = || ApiError::invalid("That activity cursor isn't valid.");
    let mut parts = cursor.splitn(3, ':');
    let seq: i64 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let kind: ActivityKind = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let message: MessageId = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    Ok((EventSeq(seq), kind.as_str().to_owned(), message))
}

/// One candidate activity row returned by the indexed page queries before bulk hydration.
#[derive(Debug, sqlx::FromRow)]
struct CandidateRow {
    /// Category of activity.
    kind: ActivityKind,
    /// Target message ID.
    message_id: MessageId,
    /// Channel holding the message.
    channel_id: ChannelId,
    /// Thread root if this message is in a thread.
    thread_id: Option<MessageId>,
    /// Member who triggered this item.
    actor_id: MemberId,
    /// Ordering workspace event sequence.
    seq: EventSeq,
    /// Timestamp when the activity happened.
    created_at: jiff_sqlx::Timestamp,
}

/// Minimal message fields hydrated in bulk for one page of activity items.
#[derive(Debug, sqlx::FromRow)]
struct MessageSummaryRow {
    /// Position of the original post in channel or thread history.
    seq: EventSeq,
    /// Message ID.
    id: MessageId,
    /// Message text in mrkdwn.
    text: String,
    /// Number of attached files.
    file_count: i64,
}

/// Reaction row hydrated in bulk for [`ActivityKind::Reaction`] items on a page.
#[derive(Debug, sqlx::FromRow)]
struct ReactionRow {
    /// Target message ID.
    message_id: MessageId,
    /// Emoji short name.
    emoji: String,
    /// Member who reacted.
    member_id: MemberId,
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `"…"` when trimmed.
fn truncate_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        let Some(c) = chars.next() else {
            return trimmed.to_owned();
        };
        out.push(c);
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Determines which [`MentionKind`] matched `member` in `text`, prioritizing direct mentions over
/// user-group mentions over `@here`/`@channel`/`@everyone`.
fn detect_mention_kind(text: &str, member: MemberId, member_groups: &HashSet<GroupId>) -> MentionKind {
    let mut first_group: Option<GroupId> = None;
    let mut first_reach: Option<Reach> = None;

    fn visit_inlines(
        inlines: &[Inline],
        member: MemberId,
        member_groups: &HashSet<GroupId>,
        first_group: &mut Option<GroupId>,
        first_reach: &mut Option<Reach>,
    ) -> bool {
        for inline in inlines {
            match inline {
                Inline::Member(id) if *id == member => return true,
                Inline::Group(gid) if first_group.is_none() && member_groups.contains(gid) => {
                    *first_group = Some(*gid);
                }
                Inline::Everyone(reach) if first_reach.is_none() => {
                    *first_reach = Some(*reach);
                }
                _ => {}
            }
        }
        false
    }

    for block in markup::parse(text) {
        let direct = match &block {
            Block::Paragraph(inlines) | Block::Quote(inlines) => {
                visit_inlines(inlines, member, member_groups, &mut first_group, &mut first_reach)
            }
            Block::List(items) => {
                items.iter().any(|item| visit_inlines(&item.content, member, member_groups, &mut first_group, &mut first_reach))
            }
            Block::Code { .. } => false,
        };
        if direct {
            return MentionKind::Direct;
        }
    }

    if let Some(group) = first_group {
        return MentionKind::Group { group: Some(group) };
    }
    match first_reach {
        Some(Reach::Here) => MentionKind::Here,
        Some(Reach::Channel) => MentionKind::Channel,
        Some(Reach::Everyone) => MentionKind::Everyone,
        None => MentionKind::Direct,
    }
}

/// Handles `activity.list`, returning one page of readable activity items inside a repeatable-read
/// snapshot.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let (before_seq, before_kind, before_msg) = parse_cursor(req.cursor.as_deref())?;
    let limit = i64::from(req.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE));
    let wanted = usize::try_from(limit).unwrap_or(usize::from(DEFAULT_PAGE));
    let fetch_limit = limit + 1;

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let is_regular = actor.can_read_public_channels();
    let (seq, last_read): (EventSeq, EventSeq) = sqlx::query_as(
        "select w.event_seq, m.activity_last_read
           from workspaces w
           join members m on m.workspace_id = w.id
          where w.id = $1 and m.id = $2",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(&mut *tx)
    .await?;

    let unread_activity = unread_count(&mut tx, actor.workspace, actor.member, is_regular, last_read).await?;
    let min_seq = if req.unread_only { last_read } else { EventSeq(-1) };

    let mut candidates: Vec<CandidateRow> = Vec::new();

    match req.filter {
        ActivityFilter::All => {
            // Index scan on `activity_items_member_seq`.
            let personal: Vec<CandidateRow> = sqlx::query_as(
                "select a.kind, a.message_id, a.channel_id, a.thread_id, a.actor_id, a.seq, a.created_at
                   from activity_items a
                   join channels c on c.id = a.channel_id
                   join messages m on m.id = a.message_id
                  where a.member_id = $1
                    and a.workspace_id = $2
                    and a.seq > $3
                    and (a.seq, a.kind, a.message_id) < ($4, $5, $6)
                    and c.workspace_id = $2
                    and m.deleted_at is null
                    and (
                        ($7 and c.kind = 'public')
                        or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
                    )
                    and (
                        a.kind <> 'thread_reply'
                        or exists(
                            select from thread_follows tf
                             where tf.member_id = $1
                               and tf.thread_id = a.thread_id
                               and tf.following
                        )
                    )
                    and (
                        not $8
                        or not exists(
                            select from activity_reads ar
                             where ar.member_id = $1
                               and ar.kind = a.kind
                               and ar.message_id = a.message_id
                        )
                    )
                  order by a.seq desc, a.kind desc, a.message_id desc
                  limit $9",
            )
            .bind(actor.member)
            .bind(actor.workspace)
            .bind(min_seq)
            .bind(before_seq)
            .bind(&before_kind)
            .bind(before_msg)
            .bind(is_regular)
            .bind(req.unread_only)
            .bind(fetch_limit)
            .fetch_all(&mut *tx)
            .await?;
            candidates.extend(personal);
        }
        ActivityFilter::Mentions | ActivityFilter::Reactions => {
            let kind_str = if req.filter == ActivityFilter::Mentions { "mention" } else { "reaction" };
            // Index scan on `activity_items_member_kind_seq`.
            let personal: Vec<CandidateRow> = sqlx::query_as(
                "select a.kind, a.message_id, a.channel_id, a.thread_id, a.actor_id, a.seq, a.created_at
                   from activity_items a
                   join channels c on c.id = a.channel_id
                   join messages m on m.id = a.message_id
                  where a.member_id = $1
                    and a.workspace_id = $2
                    and a.kind = $10
                    and a.seq > $3
                    and (a.seq, a.kind, a.message_id) < ($4, $5, $6)
                    and c.workspace_id = $2
                    and m.deleted_at is null
                    and (
                        ($7 and c.kind = 'public')
                        or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
                    )
                    and (
                        not $8
                        or not exists(
                            select from activity_reads ar
                             where ar.member_id = $1
                               and ar.kind = a.kind
                               and ar.message_id = a.message_id
                        )
                    )
                  order by a.seq desc, a.kind desc, a.message_id desc
                  limit $9",
            )
            .bind(actor.member)
            .bind(actor.workspace)
            .bind(min_seq)
            .bind(before_seq)
            .bind(&before_kind)
            .bind(before_msg)
            .bind(is_regular)
            .bind(req.unread_only)
            .bind(fetch_limit)
            .bind(kind_str)
            .fetch_all(&mut *tx)
            .await?;
            candidates.extend(personal);
        }
        ActivityFilter::Threads => {
            // Two bounded scans on `activity_items_member_kind_seq`: plain thread replies plus
            // mentions inside followed threads.
            for kind_str in ["thread_reply", "mention"] {
                let rows: Vec<CandidateRow> = sqlx::query_as(
                    "select a.kind, a.message_id, a.channel_id, a.thread_id, a.actor_id, a.seq, a.created_at
                       from activity_items a
                       join channels c on c.id = a.channel_id
                       join messages m on m.id = a.message_id
                      where a.member_id = $1
                        and a.workspace_id = $2
                        and a.kind = $10
                        and a.thread_id is not null
                        and a.seq > $3
                        and (a.seq, a.kind, a.message_id) < ($4, $5, $6)
                        and c.workspace_id = $2
                        and m.deleted_at is null
                        and (
                            ($7 and c.kind = 'public')
                            or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
                        )
                        and exists(
                            select from thread_follows tf
                             where tf.member_id = $1
                               and tf.thread_id = a.thread_id
                               and tf.following
                        )
                        and (
                            not $8
                            or not exists(
                                select from activity_reads ar
                                 where ar.member_id = $1
                                   and ar.kind = a.kind
                                   and ar.message_id = a.message_id
                            )
                        )
                      order by a.seq desc, a.kind desc, a.message_id desc
                      limit $9",
                )
                .bind(actor.member)
                .bind(actor.workspace)
                .bind(min_seq)
                .bind(before_seq)
                .bind(&before_kind)
                .bind(before_msg)
                .bind(is_regular)
                .bind(req.unread_only)
                .bind(fetch_limit)
                .bind(kind_str)
                .fetch_all(&mut *tx)
                .await?;
                candidates.extend(rows);
            }
        }
    }

    // Add broadcast `@channel`/`@here`/`@everyone` mentions from joined channels via index-only
    // lateral scans on `messages_channel_everyone_live` when the filter can include them.
    if matches!(req.filter, ActivityFilter::All | ActivityFilter::Mentions | ActivityFilter::Threads) {
        let threads_only = req.filter == ActivityFilter::Threads;
        let everyone: Vec<CandidateRow> = sqlx::query_as(
            "select 'mention'::text as kind,
                    m.id as message_id,
                    m.channel_id,
                    m.thread_id,
                    m.author_id as actor_id,
                    m.seq,
                    m.created_at
               from channel_members cm
               join channels c on c.id = cm.channel_id
               cross join lateral (
                   select m.id, m.channel_id, m.thread_id, m.author_id, m.seq, m.created_at
                     from messages m
                    where m.channel_id = cm.channel_id
                      and m.mentions_everyone
                      and m.deleted_at is null
                      and m.author_id <> $1
                      and m.seq > greatest($3, cm.joined_seq)
                      and m.seq <= $4
                      and (m.seq < $4 or ('mention'::text, m.id) < ($5, $6))
                      and (
                          not $9
                          or (
                              m.thread_id is not null
                              and exists(
                                  select from thread_follows tf
                                   where tf.member_id = $1
                                     and tf.thread_id = m.thread_id
                                     and tf.following
                              )
                          )
                      )
                      and not exists(
                          select from mentions mn
                           where mn.member_id = $1
                             and mn.message_id = m.id
                      )
                      and (
                          not $7
                          or not exists(
                              select from activity_reads ar
                               where ar.member_id = $1
                                 and ar.kind = 'mention'
                                 and ar.message_id = m.id
                          )
                      )
                    order by m.seq desc, m.id desc
                    limit $8
               ) m
              where cm.member_id = $1
                and c.workspace_id = $2
              order by m.seq desc, m.id desc
              limit $8",
        )
        .bind(actor.member)
        .bind(actor.workspace)
        .bind(min_seq)
        .bind(before_seq)
        .bind(&before_kind)
        .bind(before_msg)
        .bind(req.unread_only)
        .bind(fetch_limit)
        .bind(threads_only)
        .fetch_all(&mut *tx)
        .await?;
        candidates.extend(everyone);
    }

    // Merge candidates in strict descending keyset order `(seq, kind, message_id)` matching SQL.
    candidates
        .sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| b.kind.as_str().cmp(a.kind.as_str())).then_with(|| b.message_id.cmp(&a.message_id)));
    candidates.dedup_by(|a, b| a.kind == b.kind && a.message_id == b.message_id);

    let more = candidates.len() > wanted;
    candidates.truncate(wanted);
    let next = candidates.last().filter(|_| more).map(|row| format!("{}:{}:{}", row.seq, row.kind, row.message_id));

    if candidates.is_empty() {
        tx.commit().await?;
        return Ok(ListOutput { items: Vec::new(), next: None, last_read, unread_activity, seq });
    }

    // Hydrate channels, message texts/file counts, reactions, user groups, and individual read
    // markers in bulk (zero N+1 queries).
    let unique_channels: Vec<ChannelId> = {
        let mut seen = HashSet::with_capacity(candidates.len());
        candidates.iter().map(|r| r.channel_id).filter(|id| seen.insert(*id)).collect()
    };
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

    let message_ids: Vec<MessageId> = {
        let mut seen = HashSet::with_capacity(candidates.len());
        candidates.iter().map(|r| r.message_id).filter(|id| seen.insert(*id)).collect()
    };
    let messages: HashMap<MessageId, MessageSummaryRow> = sqlx::query_as(
        "select m.id,
                m.seq,
                m.text,
                (select count(*) from files f where f.message_id = m.id) as file_count
           from messages m
          where m.id = any($1) and m.deleted_at is null",
    )
    .bind(&message_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|row: MessageSummaryRow| (row.id, row))
    .collect();

    let reaction_msg_ids: Vec<MessageId> = candidates.iter().filter(|r| r.kind == ActivityKind::Reaction).map(|r| r.message_id).collect();
    let mut reactions_by_msg: HashMap<MessageId, Vec<Reaction>> = HashMap::new();
    if !reaction_msg_ids.is_empty() {
        let rows: Vec<ReactionRow> = sqlx::query_as(
            "select message_id, emoji, member_id
               from reactions
              where message_id = any($1)
                and member_id <> $2
              order by message_id, created_at asc, member_id asc",
        )
        .bind(&reaction_msg_ids)
        .bind(actor.member)
        .fetch_all(&mut *tx)
        .await?;
        for row in rows {
            let list = reactions_by_msg.entry(row.message_id).or_default();
            if let Some(existing) = list.iter_mut().find(|r| r.emoji == row.emoji) {
                existing.members.push(row.member_id);
            } else {
                list.push(Reaction { emoji: row.emoji, members: vec![row.member_id] });
            }
        }
    }

    let has_mentions = candidates.iter().any(|r| r.kind == ActivityKind::Mention);
    let member_groups: HashSet<GroupId> = if has_mentions {
        sqlx::query_scalar(
            "select gm.group_id
               from group_members gm
               join user_groups g on g.id = gm.group_id
              where gm.member_id = $1 and g.workspace_id = $2 and g.disabled_at is null",
        )
        .bind(actor.member)
        .bind(actor.workspace)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect()
    } else {
        HashSet::new()
    };

    let unread_candidates: Vec<MessageId> = candidates.iter().filter(|r| r.seq > last_read).map(|r| r.message_id).collect();
    let read_items: HashSet<ActivityItemRef> = if unread_candidates.is_empty() || req.unread_only {
        HashSet::new()
    } else {
        sqlx::query_as::<_, (ActivityKind, MessageId)>(
            "select kind, message_id
               from activity_reads
              where member_id = $1 and message_id = any($2)",
        )
        .bind(actor.member)
        .bind(&unread_candidates)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(kind, message)| ActivityItemRef { kind, message })
        .collect()
    };

    tx.commit().await?;

    let mut items = Vec::with_capacity(candidates.len());
    for row in candidates {
        let Some(channel) = channels.get(&row.channel_id).cloned() else { continue };
        let Some(msg) = messages.get(&row.message_id) else { continue };
        let item_ref = ActivityItemRef { kind: row.kind, message: row.message_id };
        let unread = row.seq > last_read && !read_items.contains(&item_ref);
        let excerpt = if row.kind == ActivityKind::ChannelInvite { String::new() } else { truncate_excerpt(&msg.text, MAX_EXCERPT_CHARS) };
        let mention = (row.kind == ActivityKind::Mention).then(|| detect_mention_kind(&msg.text, actor.member, &member_groups));
        let reactions =
            if row.kind == ActivityKind::Reaction { reactions_by_msg.remove(&row.message_id).unwrap_or_default() } else { Vec::new() };
        let file_count = u16::try_from(msg.file_count).unwrap_or(u16::MAX);
        items.push(ActivityItem {
            kind: row.kind,
            seq: row.seq,
            message_seq: Some(msg.seq),
            channel,
            message: row.message_id,
            thread: row.thread_id,
            actor: row.actor_id,
            created_at: row.created_at.to_jiff(),
            excerpt,
            unread,
            mention,
            reactions,
            file_count,
        });
    }

    Ok(ListOutput { items, next, last_read, unread_activity, seq })
}

/// Resolves the workspace event sequence of one readable activity item belonging to `actor`.
async fn find_readable_item_seq(db: &mut PgConnection, actor: &Actor, item: ActivityItemRef) -> Result<Option<EventSeq>> {
    let is_regular = actor.can_read_public_channels();
    let personal: Option<EventSeq> = sqlx::query_scalar(
        "select a.seq
           from activity_items a
           join channels c on c.id = a.channel_id
           join messages m on m.id = a.message_id
          where a.member_id = $1
            and a.workspace_id = $2
            and a.kind = $3
            and a.message_id = $4
            and c.workspace_id = $2
            and m.deleted_at is null
            and (
                ($5 and c.kind = 'public')
                or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $1)
            )
            and (
                a.kind <> 'thread_reply'
                or exists(
                    select from thread_follows tf
                     where tf.member_id = $1
                       and tf.thread_id = a.thread_id
                       and tf.following
                )
            )",
    )
    .bind(actor.member)
    .bind(actor.workspace)
    .bind(item.kind)
    .bind(item.message)
    .bind(is_regular)
    .fetch_optional(&mut *db)
    .await?;
    if personal.is_some() {
        return Ok(personal);
    }
    if item.kind != ActivityKind::Mention {
        return Ok(None);
    }
    let everyone: Option<EventSeq> = sqlx::query_scalar(
        "select m.seq
           from messages m
           join channels c on c.id = m.channel_id
           join channel_members cm on cm.channel_id = c.id and cm.member_id = $1
          where m.id = $3
            and m.workspace_id = $2
            and c.workspace_id = $2
            and m.mentions_everyone
            and m.deleted_at is null
            and m.author_id <> $1
            and m.seq > cm.joined_seq",
    )
    .bind(actor.member)
    .bind(actor.workspace)
    .bind(item.message)
    .fetch_optional(db)
    .await?;
    Ok(everyone)
}

/// Handles `activity.markRead`, marking either one activity item or every item up to `seq` as
/// read, and syncing the updated read state across all of the caller's devices.
async fn mark_read(app: App, actor: Actor, req: MarkRead) -> Result<MarkReadOutput> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let is_regular = actor.can_read_public_channels();
    let current_read: EventSeq =
        sqlx::query_scalar("select activity_last_read from members where id = $1").bind(actor.member).fetch_one(change.db()).await?;

    if let Some(item) = req.item {
        let Some(item_seq) = find_readable_item_seq(change.db(), &actor, item).await? else {
            return Err(ApiError::not_found("That activity item doesn't exist any more.").into());
        };
        if item_seq <= current_read {
            let unread_activity = unread_count(change.db(), actor.workspace, actor.member, is_regular, current_read).await?;
            let seq = change.position();
            return Ok(MarkReadOutput { last_read: current_read, unread_activity, seq });
        }
        let inserted = sqlx::query(
            "insert into activity_reads (member_id, kind, message_id, seq, read_at)
             values ($1, $2, $3, $4, $5)
             on conflict (member_id, kind, message_id) do nothing",
        )
        .bind(actor.member)
        .bind(item.kind)
        .bind(item.message)
        .bind(item_seq)
        .bind(jiff_sqlx::Timestamp::from(app.now()))
        .execute(change.db())
        .await?;
        let unread_activity = unread_count(change.db(), actor.workspace, actor.member, is_regular, current_read).await?;
        let seq = if inserted.rows_affected() > 0 {
            let event = Event::ActivityUpdated { last_read: current_read, unread_activity, read_item: Some(item) };
            change.log(Audience::Member(actor.member), &event).await?;
            let seq = change.position();
            change.commit().await?;
            seq
        } else {
            change.position()
        };
        return Ok(MarkReadOutput { last_read: current_read, unread_activity, seq });
    }

    // Reading ahead of the log would hide activity nobody has created yet.
    let target = req.seq.unwrap_or_else(|| change.position()).clamp(EventSeq::ZERO, change.position());
    if target <= current_read {
        let unread_activity = unread_count(change.db(), actor.workspace, actor.member, is_regular, current_read).await?;
        let seq = change.position();
        return Ok(MarkReadOutput { last_read: current_read, unread_activity, seq });
    }

    sqlx::query("update members set activity_last_read = $2 where id = $1").bind(actor.member).bind(target).execute(change.db()).await?;
    // Prune per-item read rows now covered by the global cursor so `activity_reads` stays small.
    sqlx::query("delete from activity_reads where member_id = $1 and seq <= $2")
        .bind(actor.member)
        .bind(target)
        .execute(change.db())
        .await?;
    let unread_activity = unread_count(change.db(), actor.workspace, actor.member, is_regular, target).await?;
    let event = Event::ActivityUpdated { last_read: target, unread_activity, read_item: None };
    change.log(Audience::Member(actor.member), &event).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(MarkReadOutput { last_read: target, unread_activity, seq })
}

#[cfg(test)]
mod tests {
    //! Unit tests for activity mention-kind detection and excerpt truncation.

    use super::*;

    /// Verifies direct, group, `@here`, `@channel`, and `@everyone` mention precedence.
    #[test]
    fn detect_mention_kind_follows_priority_order() {
        let me = MemberId::new();
        let group = GroupId::new();
        let my_groups: HashSet<GroupId> = [group].into_iter().collect();

        assert_eq!(detect_mention_kind(&format!("hi <@{me}> <!channel>"), me, &my_groups), MentionKind::Direct);
        assert_eq!(
            detect_mention_kind(&format!("hi <!subteam^{group}> <!here>"), me, &my_groups),
            MentionKind::Group { group: Some(group) }
        );
        assert_eq!(detect_mention_kind("heads up <!here>", me, &my_groups), MentionKind::Here);
        assert_eq!(detect_mention_kind("heads up <!channel>", me, &my_groups), MentionKind::Channel);
        assert_eq!(detect_mention_kind("heads up <!everyone>", me, &my_groups), MentionKind::Everyone);
    }

    /// Verifies excerpt truncation counts Unicode scalar values and never splits UTF-8 code points.
    #[test]
    fn truncate_excerpt_respects_unicode_boundaries() {
        assert_eq!(truncate_excerpt("  hello world  ", 20), "hello world");
        assert_eq!(truncate_excerpt("héllo wörld", 5), "héllo…");
    }
}
