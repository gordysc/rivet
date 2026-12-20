//! Joining, leaving, inviting, removing, listing members, and personal settings.

use std::collections::HashSet;

use rivet_core::channel::{
    ChannelEntry, Invite, Join, Leave, MarkRead, MarkUnread, Members, MembersOutput, Membership, Permissions, Remove, SetPreferences,
};
use rivet_core::message::MessageKind;
use rivet_core::notify::ChannelOverride;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, Empty, Event, EventSeq, MemberId};
use uuid::Uuid;

use crate::auth::Actor;
use crate::bus::Notice;
use crate::change::{Audience, Change};
use crate::channels::{Access, PAGE, access, add, announce, entry, escape_like, fetch, remove};
use crate::{App, Error, Result, groups, lists, members, messages, threads};

/// Handles `channels.join`, adding the caller to a readable public channel.
pub(super) async fn join(app: App, actor: Actor, req: Join) -> Result<ChannelEntry> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    if joined {
        return entry(change.db(), channel.id, actor.member).await;
    }
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so nobody can join it.").into());
    }
    let entry = add(&mut change, channel.id, actor.member, app.now()).await?;
    messages::record(&mut change, &actor, channel.id, MessageKind::Joined, "").await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(entry)
}

/// Handles `channels.leave`, removing the caller from a non-default, non-archived channel.
pub(super) async fn leave(app: App, actor: Actor, req: Leave) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    if channel.kind.is_direct() {
        return Err(ApiError::invalid("Direct messages can't be left.").into());
    }
    if !joined {
        return Ok(Empty {});
    }
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.leave {
        if channel.is_default {
            return Err(ApiError::forbidden("The default channel can't be left.").into());
        }
        return Err(ApiError::forbidden("That channel is archived, so it can't be left.").into());
    }
    messages::record(&mut change, &actor, channel.id, MessageKind::Left, "").await?;
    remove(&mut change, channel.id, actor.member).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(Empty {})
}

/// Handles `channels.invite`, adding one or more active members to a channel in one notice.
pub(super) async fn invite(app: App, actor: Actor, req: Invite) -> Result<Empty> {
    let mut seen = HashSet::with_capacity(req.members.len());
    let members: Vec<MemberId> = req.members.into_iter().filter(|m| seen.insert(*m)).collect();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.invite {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("People can't be added to a direct message.").into());
        }
        if actor.role == Role::Guest {
            return Err(ApiError::forbidden("Guests can't add people to channels.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("That channel is archived, so nobody can be added to it.").into());
        }
        return Err(ApiError::forbidden("Join the channel first.").into());
    }
    if members.is_empty() {
        return Ok(Empty {});
    }

    if !members::all_visible(change.db(), &actor, &members).await? {
        return Err(ApiError::not_found("Someone you chose isn't an active member of this workspace.").into());
    }

    let already: HashSet<MemberId> =
        sqlx::query_scalar("select member_id from channel_members where channel_id = $1 and member_id = any($2)")
            .bind(channel.id)
            .bind(&members)
            .fetch_all(change.db())
            .await?
            .into_iter()
            .collect();
    let to_add: Vec<MemberId> = members.into_iter().filter(|m| !already.contains(m)).collect();
    if to_add.is_empty() {
        return Ok(Empty {});
    }

    sqlx::query(
        "insert into channel_members (channel_id, member_id, last_read, joined_seq)
         select c.id, m, c.last_seq, $3 from channels c, unnest($2::uuid[]) as m where c.id = $1",
    )
    .bind(channel.id)
    .bind(&to_add)
    .bind(change.position())
    .execute(change.db())
    .await?;
    let added_count = i64::try_from(to_add.len()).map_err(|_| ApiError::invalid("Too many people at once."))?;
    sqlx::query("update channels set member_count = member_count + $2 where id = $1")
        .bind(channel.id)
        .bind(added_count)
        .execute(change.db())
        .await?;

    // Introduce unseen channel peers to newly added and existing guests before `ChannelJoined`.
    members::introduce_on_join(&mut change, channel.id, &to_add).await?;

    let updated = fetch(change.db(), channel.id).await?;
    let membership =
        Membership { last_read: updated.last_seq, mentions: 0, muted: false, starred: false, notifications: ChannelOverride::default() };
    for &member in &to_add {
        let entry = ChannelEntry { channel: updated.clone(), membership: membership.clone() };
        change.log(Audience::Member(member), &Event::ChannelJoined { entry }).await?;
    }
    let now = app.now();
    groups::refresh_for_guests(&mut change, channel.id, &to_add).await?;
    threads::on_channel_access_restored(&mut change, actor.workspace, channel.id, updated.kind, &to_add, now).await?;
    lists::on_channel_members_added(&mut change, channel.id, &to_add).await?;
    announce(&mut change, updated).await?;
    let notice = messages::record(&mut change, &actor, channel.id, MessageKind::Notice, &invite_notice(&to_add)).await?;
    crate::activity::on_channel_invite(&mut change, actor.workspace, channel.id, actor.member, notice.id, notice.seq, &to_add, now).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(Empty {})
}

/// Formats the notice text listing newly invited members, capping explicit names at five.
fn invite_notice(added: &[MemberId]) -> String {
    let tag = |id: &MemberId| format!("<@{id}>");
    match added {
        [] => String::new(),
        [a] => format!("added {}.", tag(a)),
        [a, b] => format!("added {} and {}.", tag(a), tag(b)),
        [rest @ .., last] if added.len() <= 5 => {
            let names = rest.iter().map(tag).collect::<Vec<_>>().join(", ");
            format!("added {names} and {}.", tag(last))
        }
        many => {
            let names = many[..4].iter().map(tag).collect::<Vec<_>>().join(", ");
            format!("added {names} and {} others.", many.len() - 4)
        }
    }
}

/// Handles `channels.remove`, removing another member from a channel.
pub(super) async fn remove_member(app: App, actor: Actor, req: Remove) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.remove {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Nobody can be removed from a direct message.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("That channel is archived, so nobody can be removed from it.").into());
        }
        return Err(ApiError::forbidden("Only the channel's creator or an admin can remove people.").into());
    }
    if req.member == actor.member {
        return Err(ApiError::invalid("Leave the channel instead of removing yourself.").into());
    }

    remove(&mut change, channel.id, req.member).await?;
    let text = format!("removed <@{}>.", req.member);
    messages::record(&mut change, &actor, channel.id, MessageKind::Notice, &text).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(Empty {})
}

/// Parses a `channels.members` cursor formatted as `<member_id>:<lowercase_display_name>`.
fn parse_cursor(after: Option<&str>) -> Result<(String, MemberId)> {
    let Some(cursor) = after else {
        // Every real row's `(lower(display_name), id)` is strictly greater than `("", nil)`.
        return Ok((String::new(), MemberId(Uuid::nil())));
    };
    let (id, name) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let id = id.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok((name.to_owned(), id))
}

/// Handles `channels.members`, returning a name-sorted page of members in a channel.
pub(super) async fn members(app: App, actor: Actor, req: Members) -> Result<MembersOutput> {
    let (after_name, after_id) = parse_cursor(req.after.as_deref())?;
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    access(&mut tx, &actor, req.channel).await?;

    /// One member row returned by the channel-members paging query.
    #[derive(sqlx::FromRow)]
    struct Row {
        /// Member ID.
        id: MemberId,
        /// Lowercased display name used for keyset pagination.
        sort_name: String,
    }
    let query = req.query.trim();
    let limit = PAGE as i64 + 1;
    let mut rows: Vec<Row> = if query.is_empty() {
        sqlx::query_as(
            "select m.id, lower(m.display_name) as sort_name
               from channel_members cm join members m on m.id = cm.member_id
              where cm.channel_id = $1 and m.workspace_id = $2 and (lower(m.display_name), m.id) > ($3, $4)
              order by lower(m.display_name), m.id limit $5",
        )
        .bind(req.channel)
        .bind(actor.workspace)
        .bind(&after_name)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
    } else {
        let escaped = escape_like(query);
        sqlx::query_as(
            "select m.id, lower(m.display_name) as sort_name
               from channel_members cm join members m on m.id = cm.member_id
              where cm.channel_id = $1 and m.workspace_id = $2 and (lower(m.display_name), m.id) > ($3, $4)
                and (m.display_name ilike '%' || $5 || '%' or m.full_name ilike '%' || $5 || '%')
              order by lower(m.display_name), m.id limit $6",
        )
        .bind(req.channel)
        .bind(actor.workspace)
        .bind(&after_name)
        .bind(after_id)
        .bind(escaped)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
    };
    tx.commit().await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|r| format!("{}:{}", r.id, r.sort_name));
    let members = rows.into_iter().map(|r| r.id).collect();
    Ok(MembersOutput { members, next })
}

/// Handles `channels.markRead`, setting the caller's channel read cursor.
pub(super) async fn mark_read(app: App, actor: Actor, req: MarkRead) -> Result<Membership> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    // Allow negative read positions in channels that contain imported history, while still clamping
    // non-imported channels at 0 and never reading ahead of the workspace log.
    let min_seq: Option<EventSeq> =
        sqlx::query_scalar("select min(seq) from messages where channel_id = $1").bind(req.channel).fetch_one(change.db()).await?;
    let floor = min_seq.filter(|s| s.0 < 0).map_or(EventSeq::ZERO, |s| EventSeq(s.0.saturating_sub(1)));
    let read = req.seq.clamp(floor, change.position());
    let updated = sqlx::query("update channel_members set last_read = $3 where channel_id = $1 and member_id = $2")
        .bind(req.channel)
        .bind(actor.member)
        .bind(read)
        .execute(change.db())
        .await?;
    if updated.rows_affected() == 0 {
        return Err(Error::from(ApiError::not_found("You aren't in that channel.")));
    }
    let membership = entry(change.db(), req.channel, actor.member).await?.membership;
    let event = Event::MembershipUpdated { channel: req.channel, membership: membership.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(membership)
}

/// Moves the caller's read position to just before `req.message`, on all their devices.
pub(super) async fn mark_unread(app: App, actor: Actor, req: MarkUnread) -> Result<Membership> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = messages::find(change.db(), &actor, req.message).await?;
    if !message.kind.is_user() {
        return Err(ApiError::invalid("Only regular messages can be marked unread.").into());
    }
    if message.thread.is_some() && !message.broadcast {
        return Err(ApiError::invalid("Only messages in the channel can be marked unread.").into());
    }
    let current: Option<EventSeq> = sqlx::query_scalar("select last_read from channel_members where channel_id = $1 and member_id = $2")
        .bind(message.channel)
        .bind(actor.member)
        .fetch_optional(change.db())
        .await?;
    let Some(current) = current else {
        return Err(Error::from(ApiError::not_found("You aren't in that channel.")));
    };
    let target = EventSeq(message.seq.0.saturating_sub(1));
    if current == target {
        return Ok(entry(change.db(), message.channel, actor.member).await?.membership);
    }
    sqlx::query("update channel_members set last_read = $3 where channel_id = $1 and member_id = $2")
        .bind(message.channel)
        .bind(actor.member)
        .bind(target)
        .execute(change.db())
        .await?;
    let membership = entry(change.db(), message.channel, actor.member).await?.membership;
    let event = Event::MembershipUpdated { channel: message.channel, membership: membership.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(membership)
}

/// Handles `channels.setPreferences`, updating mute and star flags for the caller.
pub(super) async fn set_preferences(app: App, actor: Actor, req: SetPreferences) -> Result<Membership> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let current: Option<(bool, bool)> =
        sqlx::query_as("select muted, starred from channel_members where channel_id = $1 and member_id = $2")
            .bind(req.channel)
            .bind(actor.member)
            .fetch_optional(change.db())
            .await?;
    let Some((muted, starred)) = current else {
        return Err(ApiError::not_found("You aren't in that channel.").into());
    };
    let next_muted = req.muted.unwrap_or(muted);
    let next_starred = req.starred.unwrap_or(starred);
    if (next_muted, next_starred) == (muted, starred) {
        return Ok(entry(change.db(), req.channel, actor.member).await?.membership);
    }
    sqlx::query("update channel_members set muted = $3, starred = $4 where channel_id = $1 and member_id = $2")
        .bind(req.channel)
        .bind(actor.member)
        .bind(next_muted)
        .bind(next_starred)
        .execute(change.db())
        .await?;
    let membership = entry(change.db(), req.channel, actor.member).await?.membership;
    let event = Event::MembershipUpdated { channel: req.channel, membership: membership.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(membership)
}

/// Reads only the caller's memberships. An absent ID never reveals whether the channel exists.
pub(super) async fn unread_counts(
    app: App,
    actor: Actor,
    req: rivet_core::channel::UnreadCounts,
) -> Result<Vec<rivet_core::channel::UnreadCount>> {
    if req.channels.len() > 25 {
        return Err(ApiError::invalid("Request up to 25 conversations at a time.").into());
    }
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    // Event positions include unrelated workspace changes. Subtracting them cannot count messages.
    let rows = sqlx::query_as(
        "select c.id as channel, cm.last_read, unread_mentions(c.id,cm.member_id,cm.last_read) as mentions,
                (select count(*) from messages m
                  where m.channel_id = c.id and m.seq > cm.last_read and m.author_id <> cm.member_id
                    and m.kind = 'text' and m.deleted_at is null and (m.thread_id is null or m.broadcast)) as unread
           from channel_members cm join channels c on cm.channel_id = c.id
          where c.workspace_id = $1 and cm.member_id = $2 and c.id = any($3)",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channels)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_notice_lists_up_to_five_and_never_says_one_others() {
        let ids: Vec<MemberId> = (0..7).map(|_| MemberId::new()).collect();
        let tag = |i: usize| format!("<@{}>", ids[i]);
        assert_eq!(invite_notice(&ids[..1]), format!("added {}.", tag(0)));
        assert_eq!(invite_notice(&ids[..2]), format!("added {} and {}.", tag(0), tag(1)));
        assert_eq!(invite_notice(&ids[..5]), format!("added {}, {}, {}, {} and {}.", tag(0), tag(1), tag(2), tag(3), tag(4)));
        assert_eq!(invite_notice(&ids[..6]), format!("added {}, {}, {}, {} and 2 others.", tag(0), tag(1), tag(2), tag(3)));
        assert_eq!(invite_notice(&ids[..7]), format!("added {}, {}, {}, {} and 3 others.", tag(0), tag(1), tag(2), tag(3)));
        for n in 0..=7 {
            assert!(!invite_notice(&ids[..n]).contains("1 others"));
        }
    }
}
