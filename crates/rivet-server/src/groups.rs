//! User groups: mentionable teams of members such as `@design`, with default channels.

use std::collections::HashSet;

use jiff::Timestamp;
use rivet_core::channel::ChannelKind;
use rivet_core::group::{
    Create, Disable, Enable, Group, List, ListOutput, MAX_DEFAULT_CHANNELS, MAX_DESCRIPTION, MAX_NAME, Members, MembersOutput, SetMembers,
    Update, normalize_handle,
};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, ChannelId, Event, GroupId, MemberId, WorkspaceId};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::admin::record_audit;
use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::access;
use crate::error::is_duplicate;
use crate::rpc::Rpc;
use crate::{App, Result, channels, members, workspaces};

/// Members returned on one page of `groups.members`.
const PAGE: usize = 50;

/// The methods of [`rivet_core::group`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(update).on(set_members).on(disable).on(enable).on(list).on(group_members)
}

/// One user group row paired with its visible default channels and member count.
#[derive(Debug, sqlx::FromRow)]
struct GroupRow {
    /// Group ID.
    id: GroupId,
    /// Display name.
    name: String,
    /// Lowercase mention handle without `@`.
    handle: String,
    /// Optional description.
    description: String,
    /// Visible default public channels for this group.
    default_channels: Vec<ChannelId>,
    /// Number of members in the group.
    member_count: i64,
    /// Member who created the group, if still present. Never set for a guest.
    created_by: Option<MemberId>,
    /// When the group was created.
    created_at: jiff_sqlx::Timestamp,
    /// When the group was last changed.
    updated_at: jiff_sqlx::Timestamp,
    /// Whether the group is disabled.
    disabled: bool,
}

impl From<GroupRow> for Group {
    fn from(row: GroupRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            handle: row.handle,
            description: row.description,
            default_channels: row.default_channels,
            member_count: row.member_count,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            disabled: row.disabled,
        }
    }
}

/// Loads all user groups (including disabled ones) visible to `actor`, for `workspaces.boot`.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn boot_groups(db: &mut PgConnection, actor: &Actor) -> Result<Vec<Group>> {
    fetch_all(db, actor, true).await
}

/// Announces an updated group after a channel change (such as deletion or privatization) removed
/// one of its default channels.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn announce_by_id(change: &mut Change, workspace: WorkspaceId, group_id: GroupId, now: Timestamp) -> Result<()> {
    if let Some(group) = fetch_regular(change.db(), workspace, group_id).await? {
        announce(change, workspace, group, now).await?;
    }
    Ok(())
}

/// Verifies `actor` may manage user groups under the workspace's `manage_groups` setting.
async fn require_can_manage(db: &mut PgConnection, actor: &Actor) -> Result<()> {
    let settings = workspaces::fetch_settings(db, actor.workspace).await?;
    if !settings.manage_groups.allows(actor.role) {
        let msg = if actor.role == Role::Guest {
            "Guests can't manage user groups."
        } else {
            match settings.manage_groups {
                WhoCan::Members => "You need to be a full member to manage user groups.",
                WhoCan::Admins => "Only admins can manage user groups in this workspace.",
                WhoCan::Owners => "Only owners can manage user groups in this workspace.",
            }
        };
        return Err(ApiError::forbidden(msg).into());
    }
    Ok(())
}

/// Trims and validates a group's display name.
pub(crate) fn check_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return Err(ApiError::invalid(format!("Give the group a name, in up to {MAX_NAME} characters.")).into());
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("Group name must be one line.").into());
    }
    Ok(name.to_owned())
}

/// Trims and validates a group's description.
fn check_description(raw: &str) -> Result<String> {
    let description = raw.trim();
    if description.chars().count() > MAX_DESCRIPTION {
        return Err(ApiError::invalid(format!("Group descriptions can be up to {MAX_DESCRIPTION} characters.")).into());
    }
    if description.chars().any(char::is_control) {
        return Err(ApiError::invalid("Group description must be one line.").into());
    }
    Ok(description.to_owned())
}

/// Ensures `handle` does not collide with another group or any member's handle in `workspace`.
async fn check_handle_available(db: &mut PgConnection, workspace: WorkspaceId, handle: &str, exclude: Option<GroupId>) -> Result<()> {
    let group_taken: bool = sqlx::query_scalar(
        "select exists(
            select from user_groups
             where workspace_id = $1 and handle = $2 and ($3::uuid is null or id <> $3)
        )",
    )
    .bind(workspace)
    .bind(handle)
    .bind(exclude)
    .fetch_one(&mut *db)
    .await?;
    if group_taken {
        return Err(ApiError::conflict(format!("There's already a group called @{handle}.")).into());
    }
    let member_taken: bool = sqlx::query_scalar("select exists(select from members where workspace_id = $1 and lower(display_name) = $2)")
        .bind(workspace)
        .bind(handle)
        .fetch_one(db)
        .await?;
    if member_taken {
        return Err(ApiError::conflict(format!("A member already uses @{handle}. Choose another handle.")).into());
    }
    Ok(())
}

/// Deduplicates and validates `raw` default channels: each must be a non-archived public channel
/// in `actor.workspace` that `actor` may read.
async fn check_default_channels(db: &mut PgConnection, actor: &Actor, raw: &[ChannelId]) -> Result<Vec<ChannelId>> {
    let mut seen = HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for &id in raw {
        if !seen.insert(id) {
            continue;
        }
        let channel = access(db, actor, id).await?.channel;
        if channel.kind != ChannelKind::Public {
            return Err(ApiError::invalid("Default channels for a group must be public channels.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("Archived channels can't be default channels for a group.").into());
        }
        out.push(id);
    }
    if out.len() > MAX_DEFAULT_CHANNELS {
        return Err(ApiError::invalid(format!("A group can have up to {MAX_DEFAULT_CHANNELS} default channels.")).into());
    }
    Ok(out)
}

/// Deduplicates `raw` member IDs and ensures every one is an active member of `workspace`.
async fn check_active_members(db: &mut PgConnection, workspace: WorkspaceId, raw: &[MemberId], now: Timestamp) -> Result<Vec<MemberId>> {
    let mut seen = HashSet::with_capacity(raw.len());
    let unique: Vec<MemberId> = raw.iter().copied().filter(|id| seen.insert(*id)).collect();
    if unique.is_empty() {
        return Ok(unique);
    }
    let found: i64 = sqlx::query_scalar(
        "select count(*) from members
          where workspace_id = $1 and id = any($2)
            and deactivated_at is null
            and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
    )
    .bind(workspace)
    .bind(&unique)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(db)
    .await?;
    if usize::try_from(found) != Ok(unique.len()) {
        return Err(ApiError::not_found("Someone you chose isn't an active member of this workspace.").into());
    }
    Ok(unique)
}

/// Loads one group in `workspace` with full regular-member visibility.
pub(crate) async fn fetch_regular(db: &mut PgConnection, workspace: WorkspaceId, id: GroupId) -> Result<Option<Group>> {
    let row: Option<GroupRow> = sqlx::query_as(
        "select g.id, g.name, g.handle, g.description, g.member_count, g.created_by, g.created_at, g.updated_at,
                g.disabled_at is not null as disabled,
                coalesce(
                    array(
                        select gc.channel_id
                          from group_channels gc
                          join channels c on c.id = gc.channel_id
                         where gc.group_id = g.id and c.kind = 'public'
                         order by c.name, c.id
                    ),
                    '{}'
                ) as default_channels
           from user_groups g
          where g.workspace_id = $1 and g.id = $2",
    )
    .bind(workspace)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(Into::into))
}

/// Loads the groups of `workspace` as `guest` may see them, ordered by handle.
///
/// A guest sees how many people are in a group, but not who created it, because that person may
/// be hidden from them. Of the default channels they see those they are in. `only` limits the
/// answer to one group, and `defaulting_to` to groups with that default channel.
async fn fetch_for_guest(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    guest: MemberId,
    only: Option<GroupId>,
    defaulting_to: Option<ChannelId>,
) -> Result<Vec<Group>> {
    let rows: Vec<GroupRow> = sqlx::query_as(
        "select g.id, g.name, g.handle, g.description, g.member_count, null::uuid as created_by, g.created_at, g.updated_at,
                g.disabled_at is not null as disabled,
                array(
                    select gc.channel_id
                      from group_channels gc
                      join channels c on c.id = gc.channel_id
                      join channel_members cm on cm.channel_id = c.id and cm.member_id = $2
                     where gc.group_id = g.id
                     order by c.name, c.id
                ) as default_channels
           from user_groups g
          where g.workspace_id = $1
            and ($3::uuid is null or g.id = $3)
            and ($4::uuid is null or exists (select from group_channels d where d.group_id = g.id and d.channel_id = $4))
          order by g.handle, g.id",
    )
    .bind(workspace)
    .bind(guest)
    .bind(only)
    .bind(defaulting_to)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Sends [`Event::GroupUpdated`] to each guest among `members` who joined or left `channel`, for
/// every group with that default channel. Which default channels a guest sees depends on the
/// channels they are in. Call it after the membership rows change.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn refresh_for_guests(change: &mut Change, channel: ChannelId, members: &[MemberId]) -> Result<()> {
    let guests: Vec<MemberId> =
        sqlx::query_scalar("select id from members where id = any($1) and role = 'guest' and deactivated_at is null order by id")
            .bind(members)
            .fetch_all(change.db())
            .await?;
    let workspace = change.workspace();
    for guest in guests {
        for group in fetch_for_guest(change.db(), workspace, guest, None, Some(channel)).await? {
            change.log(Audience::Member(guest), &Event::GroupUpdated { group }).await?;
        }
    }
    Ok(())
}

/// Loads all groups in `actor.workspace`, ordered by handle, applying guest visibility rules when
/// `actor.role == Role::Guest`.
async fn fetch_all(db: &mut PgConnection, actor: &Actor, include_disabled: bool) -> Result<Vec<Group>> {
    if actor.role == Role::Guest {
        let mut groups = fetch_for_guest(db, actor.workspace, actor.member, None, None).await?;
        groups.retain(|group| include_disabled || !group.disabled);
        return Ok(groups);
    }
    let rows: Vec<GroupRow> = sqlx::query_as(
        "select g.id, g.name, g.handle, g.description, g.member_count, g.created_by, g.created_at, g.updated_at,
                g.disabled_at is not null as disabled,
                array(
                    select gc.channel_id
                      from group_channels gc
                      join channels c on c.id = gc.channel_id
                     where gc.group_id = g.id and c.kind = 'public'
                     order by c.name, c.id
                ) as default_channels
           from user_groups g
          where g.workspace_id = $1 and ($2 or g.disabled_at is null)
          order by g.handle, g.id",
    )
    .bind(actor.workspace)
    .bind(include_disabled)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Logs [`Event::GroupUpdated`] once for regular members and once for each active guest, as that
/// guest may see the group.
pub(crate) async fn announce(change: &mut Change, workspace: WorkspaceId, group: Group, now: Timestamp) -> Result<()> {
    let group_id = group.id;
    change.log(Audience::Regulars, &Event::GroupUpdated { group }).await?;

    let guests: Vec<MemberId> = sqlx::query_scalar(
        "select id from members
          where workspace_id = $1 and role = 'guest'
            and deactivated_at is null
            and (guest_expires_at is null or guest_expires_at > $2)
          order by id",
    )
    .bind(workspace)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(change.db())
    .await?;
    for guest_id in guests {
        for view in fetch_for_guest(change.db(), workspace, guest_id, Some(group_id), None).await? {
            change.log(Audience::Member(guest_id), &Event::GroupUpdated { group: view }).await?;
        }
    }
    Ok(())
}

/// Adds newly added full members of `group` to its active public default channels they aren't
/// already in. Guests are never added to channels automatically.
pub(crate) async fn join_group_channels(
    change: &mut Change,
    workspace: WorkspaceId,
    group: GroupId,
    added: &[MemberId],
    now: Timestamp,
) -> Result<()> {
    if added.is_empty() {
        return Ok(());
    }
    // Never add a guest to a channel that an admin didn't explicitly grant them.
    let eligible: Vec<MemberId> = sqlx::query_scalar(
        "select id from members
          where workspace_id = $1 and id = any($2)
            and role <> 'guest'
            and deactivated_at is null
          order by id",
    )
    .bind(workspace)
    .bind(added)
    .fetch_all(change.db())
    .await?;
    if eligible.is_empty() {
        return Ok(());
    }
    let default_channels: Vec<ChannelId> = sqlx::query_scalar(
        "select c.id
           from group_channels gc
           join channels c on c.id = gc.channel_id
          where gc.group_id = $1 and c.workspace_id = $2 and c.kind = 'public' and c.archived_at is null
          order by c.name, c.id",
    )
    .bind(group)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    for channel in default_channels {
        channels::add_many(change, channel, &eligible, now).await?;
    }
    Ok(())
}

/// Handles `groups.create`.
async fn create(app: App, actor: Actor, req: Create) -> Result<Group> {
    let name = check_name(&req.name)?;
    let handle = normalize_handle(&req.handle)?;
    let description = check_description(&req.description)?;

    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_manage(change.db(), &actor).await?;

    check_handle_available(change.db(), actor.workspace, &handle, None).await?;
    let default_channels = check_default_channels(change.db(), &actor, &req.default_channels).await?;
    let initial_members = check_active_members(change.db(), actor.workspace, &req.members, now).await?;
    let member_count = i64::try_from(initial_members.len()).map_err(|_| ApiError::invalid("Too many members in one group."))?;

    let id = GroupId::new();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let inserted = sqlx::query(
        "insert into user_groups (id, workspace_id, name, handle, description, member_count, created_by, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(&name)
    .bind(&handle)
    .bind(&description)
    .bind(member_count)
    .bind(actor.member)
    .bind(now_sql)
    .execute(change.db())
    .await;
    match inserted {
        Ok(_) => {}
        Err(error) if is_duplicate(&error, "user_groups_handle") => {
            return Err(ApiError::conflict(format!("There's already a group called @{handle}.")).into());
        }
        Err(error) => return Err(error.into()),
    }

    if !default_channels.is_empty() {
        sqlx::query("insert into group_channels (group_id, channel_id) select $1, c from unnest($2::uuid[]) as c")
            .bind(id)
            .bind(&default_channels)
            .execute(change.db())
            .await?;
    }
    if !initial_members.is_empty() {
        sqlx::query("insert into group_members (group_id, member_id, added_at) select $1, m, $3 from unnest($2::uuid[]) as m")
            .bind(id)
            .bind(&initial_members)
            .bind(now_sql)
            .execute(change.db())
            .await?;
        join_group_channels(&mut change, actor.workspace, id, &initial_members, now).await?;
    }

    let group = fetch_regular(change.db(), actor.workspace, id).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    announce(&mut change, actor.workspace, group.clone(), now).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "group.created",
        "group",
        Some(id.0),
        json!({
            "name": group.name,
            "handle": group.handle,
            "default_channels": group.default_channels,
            "member_count": group.member_count,
        }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(group)
}

/// Handles `groups.update`.
async fn update(app: App, actor: Actor, req: Update) -> Result<Group> {
    let name = req.name.as_deref().map(check_name).transpose()?;
    let handle = req.handle.as_deref().map(normalize_handle).transpose()?;
    let description = req.description.as_deref().map(check_description).transpose()?;

    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_manage(change.db(), &actor).await?;

    let before =
        fetch_regular(change.db(), actor.workspace, req.group).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    if before.disabled {
        return Err(ApiError::conflict("Enable that group before changing it.").into());
    }

    if let Some(next_handle) = &handle
        && next_handle != &before.handle
    {
        check_handle_available(change.db(), actor.workspace, next_handle, Some(before.id)).await?;
    }
    let next_channels = match req.default_channels.as_deref() {
        Some(list) => Some(check_default_channels(change.db(), &actor, list).await?),
        None => None,
    };

    let next_name = name.unwrap_or_else(|| before.name.clone());
    let next_handle = handle.unwrap_or_else(|| before.handle.clone());
    let next_description = description.unwrap_or_else(|| before.description.clone());

    let mut details = Map::new();
    if next_name != before.name {
        details.insert("name".into(), json!({ "from": before.name, "to": next_name }));
    }
    if next_handle != before.handle {
        details.insert("handle".into(), json!({ "from": before.handle, "to": next_handle }));
    }
    if next_description != before.description {
        details.insert("description".into(), json!({ "from": before.description, "to": next_description }));
    }
    let channels_changed = if let Some(channels) = &next_channels {
        let before_set: HashSet<ChannelId> = before.default_channels.iter().copied().collect();
        let after_set: HashSet<ChannelId> = channels.iter().copied().collect();
        before_set != after_set
    } else {
        false
    };
    if !channels_changed && details.is_empty() {
        return Ok(before);
    }

    let saved = sqlx::query(
        "update user_groups set name = $2, handle = $3, description = $4, updated_at = $5
          where id = $1",
    )
    .bind(before.id)
    .bind(&next_name)
    .bind(&next_handle)
    .bind(&next_description)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await;
    match saved {
        Ok(_) => {}
        Err(error) if is_duplicate(&error, "user_groups_handle") => {
            return Err(ApiError::conflict(format!("There's already a group called @{next_handle}.")).into());
        }
        Err(error) => return Err(error.into()),
    }

    if let Some(channels) = &next_channels
        && channels_changed
    {
        sqlx::query("delete from group_channels where group_id = $1").bind(before.id).execute(change.db()).await?;
        if !channels.is_empty() {
            sqlx::query("insert into group_channels (group_id, channel_id) select $1, c from unnest($2::uuid[]) as c")
                .bind(before.id)
                .bind(channels)
                .execute(change.db())
                .await?;
        }
    }

    let updated =
        fetch_regular(change.db(), actor.workspace, before.id).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    if channels_changed {
        details.insert("default_channels".into(), json!({ "from": before.default_channels, "to": updated.default_channels }));
    }
    announce(&mut change, actor.workspace, updated.clone(), now).await?;
    record_audit(&mut change, actor.workspace, actor.member, "group.updated", "group", Some(updated.id.0), Value::Object(details), now)
        .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `groups.setMembers`.
async fn set_members(app: App, actor: Actor, req: SetMembers) -> Result<Group> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_manage(change.db(), &actor).await?;

    let before =
        fetch_regular(change.db(), actor.workspace, req.group).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    if before.disabled {
        return Err(ApiError::conflict("Enable that group before changing its members.").into());
    }

    let desired = check_active_members(change.db(), actor.workspace, &req.members, now).await?;
    let current: Vec<MemberId> =
        sqlx::query_scalar("select member_id from group_members where group_id = $1").bind(before.id).fetch_all(change.db()).await?;

    let current_set: HashSet<MemberId> = current.iter().copied().collect();
    let desired_set: HashSet<MemberId> = desired.iter().copied().collect();
    let added: Vec<MemberId> = desired.iter().copied().filter(|id| !current_set.contains(id)).collect();
    let removed: Vec<MemberId> = current.into_iter().filter(|id| !desired_set.contains(id)).collect();

    if added.is_empty() && removed.is_empty() {
        return Ok(before);
    }

    let now_sql = jiff_sqlx::Timestamp::from(now);
    if !removed.is_empty() {
        sqlx::query("delete from group_members where group_id = $1 and member_id = any($2)")
            .bind(before.id)
            .bind(&removed)
            .execute(change.db())
            .await?;
    }
    if !added.is_empty() {
        sqlx::query(
            "insert into group_members (group_id, member_id, added_at)
             select $1, m, $3 from unnest($2::uuid[]) as m
             on conflict do nothing",
        )
        .bind(before.id)
        .bind(&added)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    let member_count = i64::try_from(desired.len()).map_err(|_| ApiError::invalid("Too many members in one group."))?;
    sqlx::query("update user_groups set member_count = $2, updated_at = $3 where id = $1")
        .bind(before.id)
        .bind(member_count)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    // Newly added full members join active public default channels; removed members keep channels.
    join_group_channels(&mut change, actor.workspace, before.id, &added, now).await?;

    let updated =
        fetch_regular(change.db(), actor.workspace, before.id).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    announce(&mut change, actor.workspace, updated.clone(), now).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "group.members_updated",
        "group",
        Some(updated.id.0),
        json!({
            "added": added.len(),
            "removed": removed.len(),
            "member_count": updated.member_count,
        }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `groups.disable`.
async fn disable(app: App, actor: Actor, req: Disable) -> Result<Group> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_manage(change.db(), &actor).await?;

    let before =
        fetch_regular(change.db(), actor.workspace, req.group).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    if before.disabled {
        return Ok(before);
    }

    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query("update user_groups set disabled_at = $2, updated_at = $2 where id = $1")
        .bind(before.id)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    let updated =
        fetch_regular(change.db(), actor.workspace, before.id).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    announce(&mut change, actor.workspace, updated.clone(), now).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "group.disabled",
        "group",
        Some(updated.id.0),
        json!({ "handle": updated.handle }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `groups.enable`.
async fn enable(app: App, actor: Actor, req: Enable) -> Result<Group> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_manage(change.db(), &actor).await?;

    let before =
        fetch_regular(change.db(), actor.workspace, req.group).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    if !before.disabled {
        return Ok(before);
    }

    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query("update user_groups set disabled_at = null, updated_at = $2 where id = $1")
        .bind(before.id)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    let updated =
        fetch_regular(change.db(), actor.workspace, before.id).await?.ok_or_else(|| ApiError::not_found("That group doesn't exist."))?;
    announce(&mut change, actor.workspace, updated.clone(), now).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "group.enabled",
        "group",
        Some(updated.id.0),
        json!({ "handle": updated.handle }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `groups.list`.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let groups = fetch_all(&mut tx, &actor, req.include_disabled).await?;
    tx.commit().await?;
    Ok(ListOutput { groups })
}

/// Escapes SQL `ilike` wildcards so member filters search literally.
fn escape_like(input: &str) -> String {
    input.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Parses a `groups.members` cursor formatted as `<member_id>:<lowercase_display_name>`.
fn parse_cursor(after: Option<&str>) -> Result<(String, MemberId)> {
    let Some(cursor) = after else {
        return Ok((String::new(), MemberId(Uuid::nil())));
    };
    let (id, name) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let id = id.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok((name.to_owned(), id))
}

/// Handles `groups.members`, returning a name-sorted page of visible members in a group.
async fn group_members(app: App, actor: Actor, req: Members) -> Result<MembersOutput> {
    let (after_name, after_id) = parse_cursor(req.after.as_deref())?;
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;

    let exists: bool = sqlx::query_scalar("select exists(select from user_groups where workspace_id = $1 and id = $2)")
        .bind(actor.workspace)
        .bind(req.group)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(ApiError::not_found("That group doesn't exist.").into());
    }

    /// One member row returned by the group-members paging query.
    #[derive(sqlx::FromRow)]
    struct Row {
        /// Member ID.
        id: MemberId,
        /// Lowercased display name used for keyset pagination.
        sort_name: String,
    }

    let query = req.query.trim();
    let limit = PAGE as i64 + 1;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "select m.id, lower(m.display_name) as sort_name from group_members gm join members m on m.id = gm.member_id where gm.group_id = ",
    );
    qb.push_bind(req.group).push(" and ");
    members::push_visible_filter(&mut qb, &actor, "m");
    qb.push(" and (lower(m.display_name), m.id) > (").push_bind(&after_name).push(", ").push_bind(after_id).push(")");
    if !query.is_empty() {
        let pattern = format!("%{}%", escape_like(query));
        qb.push(" and (m.display_name ilike ").push_bind(pattern.clone()).push(" or m.full_name ilike ").push_bind(pattern).push(")");
    }
    qb.push(" order by lower(m.display_name), m.id limit ").push_bind(limit);

    let mut rows: Vec<Row> = qb.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|r| format!("{}:{}", r.id, r.sort_name));
    let members = rows.into_iter().map(|r| r.id).collect();
    Ok(MembersOutput { members, next })
}
