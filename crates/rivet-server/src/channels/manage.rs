//! Changing a channel's settings, visibility or life cycle.

use rivet_core::channel::{Archive, Channel, ChannelKind, Delete, MAX_TOPIC, MakePrivate, Permissions, Unarchive, Update, normalize_name};
use rivet_core::message::MessageKind;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, Empty, Event, GroupId, MemberId, markup};

use crate::auth::Actor;
use crate::bus::Notice;
use crate::change::{Audience, Change};
use crate::channels::{Access, access, announce, announce_tagged, check_purpose, fetch};
use crate::error::is_duplicate;
use crate::{App, Result, compliance, groups, lists, members, messages, reminders, scheduled};

/// Trims and validates a channel topic against [`MAX_TOPIC`].
fn check_topic(input: &str) -> Result<&str> {
    let topic = input.trim();
    if topic.chars().count() > MAX_TOPIC {
        return Err(ApiError::invalid(format!("Channel topics can be up to {MAX_TOPIC} characters.")).into());
    }
    Ok(topic)
}

/// Handles `channels.update`, changing a channel's name, topic, or purpose.
pub(super) async fn update(app: App, actor: Actor, req: Update) -> Result<Channel> {
    let name = req.name.as_deref().map(normalize_name).transpose()?;
    let topic = req.topic.as_deref().map(check_topic).transpose()?;
    let purpose = req.purpose.as_deref().map(check_purpose).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if name.is_some() && !perms.rename {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Direct messages can't be renamed.").into());
        }
        return Err(edit_denied(&actor, &channel).into());
    }
    if !perms.edit_details {
        return Err(edit_denied(&actor, &channel).into());
    }

    let renamed = name.as_deref().filter(|n| *n != channel.name);
    let new_topic = topic.filter(|t| *t != channel.topic);
    let new_purpose = purpose.filter(|p| *p != channel.purpose);
    if renamed.is_none() && new_topic.is_none() && new_purpose.is_none() {
        return Ok(channel);
    }

    let next_name = renamed.unwrap_or(&channel.name);
    let next_topic = new_topic.unwrap_or(&channel.topic);
    let next_purpose = new_purpose.unwrap_or(&channel.purpose);
    let saved = sqlx::query("update channels set name = $2, topic = $3, purpose = $4 where id = $1")
        .bind(channel.id)
        .bind(next_name)
        .bind(next_topic)
        .bind(next_purpose)
        .execute(change.db())
        .await;
    match saved {
        Ok(_) => {}
        Err(error) if is_duplicate(&error, "channels_name") => {
            return Err(ApiError::conflict(format!("There's already a channel called #{next_name}.")).into());
        }
        Err(error) => return Err(error.into()),
    }

    let updated = fetch(change.db(), channel.id).await?;
    announce_tagged(&mut change, updated.clone(), renamed.map(|_| "channel.renamed")).await?;
    if let Some(new_name) = renamed {
        let text = format!("renamed the channel from #{} to #{new_name}.", channel.name);
        messages::record(&mut change, &actor, channel.id, MessageKind::Notice, &text).await?;
    }
    if let Some(new_topic) = new_topic {
        let text = if new_topic.is_empty() {
            "cleared the channel topic.".to_owned()
        } else {
            format!("set the channel topic: {}", markup::escape(new_topic))
        };
        messages::record(&mut change, &actor, channel.id, MessageKind::Notice, &text).await?;
    }
    if let Some(new_purpose) = new_purpose {
        let text = if new_purpose.is_empty() {
            "cleared the channel purpose.".to_owned()
        } else {
            format!("set the channel purpose: {}", markup::escape(new_purpose))
        };
        messages::record(&mut change, &actor, channel.id, MessageKind::Notice, &text).await?;
    }
    change.commit().await?;
    Ok(updated)
}

/// Builds the forbidden error explaining why `actor` cannot edit `channel`'s details.
fn edit_denied(actor: &Actor, channel: &Channel) -> ApiError {
    if actor.role == Role::Guest {
        ApiError::forbidden("Guests can't change channel settings.")
    } else if channel.archived {
        ApiError::forbidden("That channel is archived, so it can't be changed.")
    } else {
        ApiError::forbidden("Join the channel first.")
    }
}

/// Handles `channels.archive`, marking a non-default channel read-only.
pub(super) async fn archive(app: App, actor: Actor, req: Archive) -> Result<Channel> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.archive {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Direct messages can't be archived.").into());
        }
        if channel.is_default {
            return Err(ApiError::forbidden("The default channel can't be archived.").into());
        }
        if channel.archived && perms.unarchive {
            return Err(ApiError::forbidden("That channel is already archived.").into());
        }
        return Err(ApiError::forbidden("Only the channel's creator or an admin can archive it.").into());
    }

    sqlx::query("update channels set archived_at = now() where id = $1").bind(channel.id).execute(change.db()).await?;
    let updated = fetch(change.db(), channel.id).await?;
    announce_tagged(&mut change, updated.clone(), Some("channel.archived")).await?;
    messages::record(&mut change, &actor, channel.id, MessageKind::Notice, "archived the channel.").await?;
    lists::on_channel_archive_changed(&mut change, channel.id).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(updated)
}

/// Handles `channels.unarchive`, reopening an archived channel.
pub(super) async fn unarchive(app: App, actor: Actor, req: Unarchive) -> Result<Channel> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.unarchive {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Direct messages can't be unarchived.").into());
        }
        if !channel.archived && (perms.archive || (channel.is_default && actor.role >= Role::Admin)) {
            return Err(ApiError::invalid("That channel isn't archived.").into());
        }
        return Err(ApiError::forbidden("Only the channel's creator or an admin can unarchive it.").into());
    }

    sqlx::query("update channels set archived_at = null where id = $1").bind(channel.id).execute(change.db()).await?;
    let updated = fetch(change.db(), channel.id).await?;
    announce(&mut change, updated.clone()).await?;
    messages::record(&mut change, &actor, channel.id, MessageKind::Notice, "unarchived the channel.").await?;
    lists::on_channel_archive_changed(&mut change, channel.id).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(updated)
}

/// Handles `channels.makePrivate`, converting a public non-default channel to private and dropping
/// it from any user group's default channels.
pub(super) async fn make_private(app: App, actor: Actor, req: MakePrivate) -> Result<Channel> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.make_private {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Direct messages are already private.").into());
        }
        if channel.is_default {
            return Err(ApiError::forbidden("The default channel can't be made private.").into());
        }
        if !perms.archive && !perms.unarchive {
            return Err(ApiError::forbidden("Only the channel's creator or an admin can make it private.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("That channel is archived, so it can't be changed.").into());
        }
        return Err(ApiError::invalid("That channel is already private.").into());
    }

    let activity_affected = crate::activity::affected_by_make_private(change.db(), actor.workspace, channel.id).await?;
    sqlx::query("update channels set kind = 'private' where id = $1").bind(channel.id).execute(change.db()).await?;
    let affected_groups: Vec<GroupId> = sqlx::query_scalar("delete from group_channels where channel_id = $1 returning group_id")
        .bind(channel.id)
        .fetch_all(change.db())
        .await?;
    let updated = fetch(change.db(), channel.id).await?;
    // Regulars outside the channel previously knew it existed; tell their copies to drop it.
    change.log(Audience::Outsiders(channel.id), &Event::ChannelDeleted { channel: channel.id }).await?;
    lists::on_channel_made_private(&mut change, channel.id).await?;
    crate::activity::notify_members(&mut change, actor.workspace, &activity_affected, now).await?;
    announce(&mut change, updated.clone()).await?;
    for group_id in affected_groups {
        groups::announce_by_id(&mut change, actor.workspace, group_id, now).await?;
    }
    messages::record(&mut change, &actor, channel.id, MessageKind::Notice, "made the channel private.").await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(updated)
}

/// Handles `channels.delete`, permanently removing a non-default channel and announcing updated
/// user groups whose default channels included it.
pub(super) async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.delete {
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Direct messages can't be deleted.").into());
        }
        if channel.is_default {
            return Err(ApiError::forbidden("The default channel can't be deleted.").into());
        }
        return Err(ApiError::forbidden("Only an admin can delete a channel.").into());
    }

    // Collect per-member recipients before deleting, since `on delete cascade` clears `channel_members`.
    let individual: Vec<MemberId> = match channel.kind {
        ChannelKind::Public => {
            sqlx::query_scalar(
                "select cm.member_id from channel_members cm join members m on m.id = cm.member_id
                  where cm.channel_id = $1 and m.role = 'guest' order by cm.member_id",
            )
            .bind(channel.id)
            .fetch_all(change.db())
            .await?
        }
        ChannelKind::Private => {
            sqlx::query_scalar("select member_id from channel_members where channel_id = $1 order by member_id")
                .bind(channel.id)
                .fetch_all(change.db())
                .await?
        }
        ChannelKind::Dm | ChannelKind::Group => Vec::new(),
    };

    // Collect guests whose last shared channel with a colleague is this one before cascade deletes it.
    let lost_peers = members::lost_peers_on_delete(change.db(), channel.id).await?;
    let affected_groups: Vec<GroupId> = sqlx::query_scalar("select group_id from group_channels where channel_id = $1 order by group_id")
        .bind(channel.id)
        .fetch_all(change.db())
        .await?;

    // Keep pending scheduled messages as failed (with their text and reason for each author) and
    // clear dead message links on reminders, notifying only their owners in this same change.
    let now = reminders::pg_timestamp(now)?;
    let activity_affected = crate::activity::affected_by_channel_delete(change.db(), actor.workspace, channel.id, now).await?;
    scheduled::on_channel_deleted(&mut change, channel.id, now).await?;
    reminders::on_channel_deleted(&mut change, channel.id, now).await?;
    let list_removals = lists::plan_channel_deleted(change.db(), actor.workspace, &channel).await?;

    // Preserve any messages and files in this channel covered by an active legal hold, then scrub
    // message-bearing events and sent scheduled messages before cascading the channel delete.
    compliance::preserve_channel_on_delete(&mut change, channel.id, now).await?;
    compliance::scrub_channel_events(change.db(), actor.workspace, channel.id).await?;
    compliance::purge_sent_scheduled_for_channel(change.db(), actor.workspace, channel.id).await?;

    // Rows that hang off a channel go by cascade, so anything stored outside the database (such as
    // files) must be queued for deletion here before removing the row.
    sqlx::query("delete from channels where id = $1").bind(channel.id).execute(change.db()).await?;
    lists::announce_channel_deleted(&mut change, list_removals).await?;
    let event = Event::ChannelDeleted { channel: channel.id };
    if channel.kind == ChannelKind::Public {
        change.log(Audience::Regulars, &event).await?;
    }
    for member in individual {
        change.log(Audience::Member(member), &event).await?;
    }
    crate::activity::notify_members(&mut change, actor.workspace, &activity_affected, now).await?;
    for group_id in affected_groups {
        groups::announce_by_id(&mut change, actor.workspace, group_id, now).await?;
    }
    members::announce_removed(&mut change, lost_peers).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasChannelChanged { workspace: actor.workspace, channel: channel.id }).await;
    Ok(Empty {})
}
