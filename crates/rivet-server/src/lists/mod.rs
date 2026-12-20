//! Work-tracking lists: access control, sharing, templates, duplication and channel lifecycle hooks.
//!
//! # Item comments design
//!
//! Item discussion threads are stored in dedicated `list_item_comments` rows rather than reusing
//! `messages` and `threads`. Standalone lists have no owning channel, whereas `messages` rows are
//! tightly coupled to `channels.last_seq`, `channel_members.last_read`, `unread_mentions`,
//! `search.messages`, `pins`, `saved_items`, `thread_follows` and bot scopes. Dedicated comment
//! rows keep item threads self-contained without adding special cases to every message query.

/// Item comment CRUD and keyset-paged listing.
mod comments;
/// Typed field and choice option CRUD, reordering, safe deletion and value validation.
mod fields;
/// Item and subitem CRUD, partial updates, fractional-index moves, notifications and filtered paging.
mod items;
/// Saved table and board view CRUD, filter/sort validation and cleanup on schema deletion.
mod views;

use std::collections::{HashMap, HashSet};

pub(crate) use items::announce_file_deleted;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use rivet_core::channel::{Channel, ChannelKind, Permissions};
use rivet_core::lists::{
    Archive, Create, Delete, Duplicate, Get, List, ListAccess, ListDetail, ListOutput, ListShare, ListShares, ListSharesOutput,
    ListSummary, ListTemplates, ListTemplatesOutput, MAX_COMMENTS_PER_ITEM, MAX_FIELDS_PER_LIST, MAX_ITEMS_PER_LIST, MAX_LIST_PAGE,
    MAX_LISTS_PER_CHANNEL, MAX_LISTS_PER_WORKSPACE, MAX_OPTIONS_PER_FIELD, MAX_SHARES_PER_LIST, MAX_SUBITEMS_PER_ITEM, MAX_VIEWS_PER_LIST,
    Share, ShareAccess, ShareTarget, Unarchive, Unshare, Update, WorkList, builtin_templates, check_emoji, check_list_description,
    check_list_name, template_spec,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, Event, EventSeq, FileId, ListId, MemberId, WorkspaceId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{Access, access as channel_access, writable as channel_writable};
use crate::rpc::Rpc;
use crate::{App, Error, Result, members};

/// Maximum byte length of an encoded list pagination cursor.
const MAX_CURSOR_BYTES: usize = 128;

/// Configurable per-list and per-workspace limits enforced by the server.
///
/// Production uses [`Default`], which matches the documented constants in [`rivet_core::lists`].
/// Integration tests can tighten individual caps via [`crate::app::AppOptions`] without creating
/// thousands of database rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListLimits {
    /// Maximum lists in one workspace.
    pub lists_per_workspace: usize,
    /// Maximum lists attached to one channel.
    pub lists_per_channel: usize,
    /// Maximum typed fields on one list.
    pub fields_per_list: usize,
    /// Maximum choice options on one choice field.
    pub options_per_field: usize,
    /// Maximum saved views on one list.
    pub views_per_list: usize,
    /// Maximum total items (top-level and subitems) in one list.
    pub items_per_list: usize,
    /// Maximum subitems under one parent item.
    pub subitems_per_item: usize,
    /// Maximum comments on one item.
    pub comments_per_item: usize,
    /// Maximum combined member and channel shares on one standalone list.
    pub shares_per_list: usize,
}

impl Default for ListLimits {
    fn default() -> Self {
        Self {
            lists_per_workspace: MAX_LISTS_PER_WORKSPACE,
            lists_per_channel: MAX_LISTS_PER_CHANNEL,
            fields_per_list: MAX_FIELDS_PER_LIST,
            options_per_field: MAX_OPTIONS_PER_FIELD,
            views_per_list: MAX_VIEWS_PER_LIST,
            items_per_list: MAX_ITEMS_PER_LIST,
            subitems_per_item: MAX_SUBITEMS_PER_ITEM,
            comments_per_item: MAX_COMMENTS_PER_ITEM,
            shares_per_list: MAX_SHARES_PER_LIST,
        }
    }
}

/// The methods of [`rivet_core::lists`]. None declare a bot scope, so all remain closed to bots.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(list_templates)
        .on(create)
        .on(get)
        .on(list)
        .on(update)
        .on(archive)
        .on(unarchive)
        .on(delete)
        .on(duplicate)
        .on(share)
        .on(unshare)
        .on(list_shares)
        .on(fields::add_field)
        .on(fields::update_field)
        .on(fields::reorder_fields)
        .on(fields::delete_field)
        .on(fields::add_option)
        .on(fields::update_option)
        .on(fields::reorder_options)
        .on(fields::delete_option)
        .on(views::create_view)
        .on(views::update_view)
        .on(views::delete_view)
        .on(items::create_item)
        .on(items::get_item)
        .on(items::update_item)
        .on(items::move_item)
        .on(items::delete_item)
        .on(items::list_items)
        .on(comments::add_comment)
        .on(comments::edit_comment)
        .on(comments::delete_comment)
        .on(comments::list_comments)
}

/// One row from the `lists` table.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct ListRow {
    /// The list's ID.
    id: ListId,
    /// Owning channel, or `None` when standalone.
    channel_id: Option<ChannelId>,
    /// Member who owns the list.
    owner_id: MemberId,
    /// Display name.
    name: String,
    /// Optional emoji short name.
    emoji: Option<String>,
    /// Description text.
    description: String,
    /// When the list was archived, if it is archived.
    archived_at: Option<jiff_sqlx::Timestamp>,
    /// When the list was created.
    created_at: jiff_sqlx::Timestamp,
    /// When the list metadata last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<ListRow> for WorkList {
    fn from(row: ListRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            emoji: row.emoji,
            description: row.description,
            owner: row.owner_id,
            channel: row.channel_id,
            archived: row.archived_at.is_some(),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Resolved access state for one caller on one [`WorkList`].
#[derive(Clone, Debug)]
pub(super) struct ResolvedList {
    /// The list metadata.
    pub list: WorkList,
    /// Effective permission level for the caller.
    pub access: ListAccess,
    /// Whether the list's owning channel is archived (always `false` for standalone lists).
    pub channel_archived: bool,
    /// Whether the caller has read access to a channel-owned list via public visibility without
    /// having joined the channel.
    pub unjoined_channel_edit: bool,
}

/// Standard "not found" error returned whenever a list does not exist or the caller may not see it.
pub(super) fn list_not_found() -> ApiError {
    ApiError::not_found("That list doesn't exist.")
}

/// Fetches a list row in `workspace`, returning `NotFound` if absent.
async fn fetch_list_row(db: &mut PgConnection, workspace: WorkspaceId, id: ListId) -> Result<WorkList> {
    let row: Option<ListRow> = sqlx::query_as(
        "select id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at
           from lists
          where id = $1 and workspace_id = $2",
    )
    .bind(id)
    .bind(workspace)
    .fetch_optional(db)
    .await?;
    Ok(row.ok_or_else(list_not_found)?.into())
}

/// Resolves whether `actor` can read, edit or manage `list_id`, answering `NotFound` for anything
/// the caller may not know exists.
pub(super) async fn require_view(db: &mut PgConnection, actor: &Actor, list_id: ListId) -> Result<ResolvedList> {
    let list = fetch_list_row(db, actor.workspace, list_id).await?;
    if let Some(channel_id) = list.channel {
        let Access { channel, joined } = match channel_access(db, actor, channel_id).await {
            Ok(found) => found,
            Err(Error::Api(api)) if api.code == ErrorCode::NotFound => return Err(list_not_found().into()),
            Err(error) => return Err(error),
        };
        let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
        let is_manager = actor.role >= Role::Admin || (list.owner == actor.member && actor.role > Role::Guest && joined);
        let access = if is_manager {
            ListAccess::Manage
        } else if perms.post || (joined && !channel.archived) {
            ListAccess::Edit
        } else {
            ListAccess::View
        };
        let unjoined_channel_edit = !joined && !channel.archived && access == ListAccess::View;
        return Ok(ResolvedList { list, access, channel_archived: channel.archived, unjoined_channel_edit });
    }

    let grant = standalone_grants(db, actor.workspace, list.id, &[actor.member]).await?.pop().ok_or_else(list_not_found)?;
    let access = grant.access(list.owner).ok_or_else(list_not_found)?;
    Ok(ResolvedList { list, access, channel_archived: false, unjoined_channel_edit: access == ListAccess::View && grant.can_join })
}

/// All routes by which one person can read or edit a standalone list.
#[derive(sqlx::FromRow)]
struct StandaloneGrant {
    /// Recipient of a personal permission update.
    member: MemberId,
    /// Admins can manage lists only when they can already read them.
    role: Role,
    /// Access granted directly to the member.
    direct: Option<ShareAccess>,
    /// At least one readable channel shares the list.
    via_channel: bool,
    /// A joined channel allows editing and is active.
    channel_edit: bool,
    /// Joining an active public channel would grant edit access.
    can_join: bool,
}

impl StandaloneGrant {
    /// Combines all grants, keeping owner access even without any shares.
    fn access(&self, owner: MemberId) -> Option<ListAccess> {
        if self.member == owner {
            Some(ListAccess::Manage)
        } else if self.direct.is_none() && !self.via_channel {
            None
        } else if self.role >= Role::Admin {
            Some(ListAccess::Manage)
        } else if self.direct == Some(ShareAccess::Edit) || self.channel_edit {
            Some(ListAccess::Edit)
        } else {
            Some(ListAccess::View)
        }
    }
}

/// Resolves standalone access for each recipient in one query.
/// Bots cannot use lists. Only regular members can see unjoined public channels.
async fn standalone_grants(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list: ListId,
    members: &[MemberId],
) -> Result<Vec<StandaloneGrant>> {
    Ok(sqlx::query_as(
        "select m.id as member, m.role, d.access as direct, g.via_channel, g.channel_edit, g.can_join
           from members m
           left join list_member_shares d on d.workspace_id = m.workspace_id and d.list_id = $2 and d.member_id = m.id
           cross join lateral (
               select count(*) > 0 as via_channel,
                      count(*) filter (where s.access = 'edit' and c.archived_at is null and cm.member_id is not null) > 0 as channel_edit,
                      count(*) filter (where s.access = 'edit' and c.archived_at is null and cm.member_id is null) > 0 as can_join
                 from list_channel_shares s
                 join channels c on c.id = s.channel_id and c.workspace_id = s.workspace_id
                 left join channel_members cm on cm.channel_id = c.id and cm.member_id = m.id
                where s.workspace_id = m.workspace_id and s.list_id = $2
                  and (cm.member_id is not null or (c.kind = 'public' and m.role <> 'guest'))
           ) g
          where m.workspace_id = $1 and not m.is_bot
            and m.id = any($3)
          order by m.id",
    )
    .bind(workspace)
    .bind(list)
    .bind(members)
    .fetch_all(db)
    .await?)
}

/// Finds joined recipients before a channel or its share disappears.
async fn share_members(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<Vec<MemberId>> {
    Ok(sqlx::query_scalar(
        "select cm.member_id from channel_members cm join channels c on c.id = cm.channel_id
          where c.workspace_id = $1 and c.id = $2 order by cm.member_id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(db)
    .await?)
}

/// Reports effective permissions even when another route keeps the list visible.
async fn announce_share(change: &mut Change, list: &WorkList, members: &[MemberId], revoke_public: bool) -> Result<()> {
    let workspace = change.workspace();
    if revoke_public {
        // Include readers who joined or left after the revocation. The gateway skips those
        // who retain access, and joined readers get their new permissions below.
        change.log(Audience::Regulars, &Event::ListRemoved { list: list.id }).await?;
    }
    let grants = standalone_grants(change.db(), workspace, list.id, members).await?;
    // Bound the number of copies of the list description in each insert.
    for batch in grants.chunks(100) {
        let mut events = Vec::new();
        for grant in batch {
            let event = match grant.access(list.owner) {
                Some(access) => Event::ListUpdated { list: list.clone(), access: Some(access) },
                None if revoke_public && grant.role > Role::Guest => continue,
                None => Event::ListRemoved { list: list.id },
            };
            events.push((Audience::Member(grant.member), event));
        }
        change.log_many(&events).await?;
    }
    Ok(())
}

/// Ensures `actor` may edit items and comments on `list_id` (requires `Edit` or `Manage`, and
/// neither the list nor its owning channel may be archived).
pub(super) async fn require_edit_content(db: &mut PgConnection, actor: &Actor, list_id: ListId) -> Result<ResolvedList> {
    let resolved = require_view(db, actor, list_id).await?;
    if resolved.list.archived {
        return Err(ApiError::forbidden("That list is archived, so it can't be changed.").into());
    }
    if resolved.channel_archived {
        return Err(ApiError::forbidden("That channel is archived, so its lists can't be changed.").into());
    }
    if resolved.access < ListAccess::Edit {
        if resolved.unjoined_channel_edit {
            return Err(ApiError::forbidden("Join the channel first.").into());
        }
        return Err(ApiError::forbidden("You have view-only access to this list.").into());
    }
    Ok(resolved)
}

/// Ensures `actor` may edit the list's metadata, fields, options or saved views.
///
/// Requires non-guest `Edit` or `Manage` access on a non-archived list (and non-archived owning
/// channel).
pub(super) async fn require_edit_structure(db: &mut PgConnection, actor: &Actor, list_id: ListId) -> Result<ResolvedList> {
    let resolved = require_edit_content(db, actor, list_id).await?;
    if actor.role == Role::Guest {
        return Err(ApiError::forbidden("Guests can't change list settings or structure.").into());
    }
    Ok(resolved)
}

/// Ensures `actor` may manage shares, archive, unarchive or delete `list_id`.
pub(super) async fn require_manage(db: &mut PgConnection, actor: &Actor, list_id: ListId) -> Result<ResolvedList> {
    let resolved = require_view(db, actor, list_id).await?;
    if resolved.access < ListAccess::Manage {
        return Err(ApiError::forbidden("Only the list's owner or an admin can do that.").into());
    }
    Ok(resolved)
}

/// Returns every [`ListId`] in `workspace` that `member` (with `is_regular = role > Guest`) may
/// currently read. Used by the gateway to filter live [`Audience::List`] events.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn visible_list_ids(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    member: MemberId,
    is_regular: bool,
) -> Result<HashSet<ListId>> {
    let ids: Vec<ListId> = sqlx::query_scalar(
        "select l.id
           from lists l
          where l.workspace_id = $1
            and (
                (l.channel_id is not null and exists (
                    select from channels c
                     where c.id = l.channel_id
                       and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                            or (c.kind = 'public' and $3))
                ))
                or (l.channel_id is null and (
                    l.owner_id = $2
                    or exists(select from list_member_shares lms where lms.list_id = l.id and lms.member_id = $2)
                    or exists(
                        select from list_channel_shares lcs
                        join channels c on c.id = lcs.channel_id
                        where lcs.list_id = l.id
                          and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                               or (c.kind = 'public' and $3))
                    )
                ))
            )",
    )
    .bind(workspace)
    .bind(member)
    .bind(is_regular)
    .fetch_all(db)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Returns whether `member` (with `is_regular = role > Guest`) currently has read access to `list`.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn member_can_read(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    member: MemberId,
    is_regular: bool,
    list: ListId,
) -> Result<bool> {
    let readable: bool = sqlx::query_scalar(
        "select exists (
             select from lists l
              where l.id = $4
                and l.workspace_id = $1
                and (
                    (l.channel_id is not null and exists (
                        select from channels c
                         where c.id = l.channel_id
                           and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                                or (c.kind = 'public' and $3))
                    ))
                    or (l.channel_id is null and (
                        l.owner_id = $2
                        or exists(select from list_member_shares lms where lms.list_id = l.id and lms.member_id = $2)
                        or exists(
                            select from list_channel_shares lcs
                            join channels c on c.id = lcs.channel_id
                            where lcs.list_id = l.id
                              and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                                   or (c.kind = 'public' and $3))
                        )
                    ))
                )
         )",
    )
    .bind(workspace)
    .bind(member)
    .bind(is_regular)
    .bind(list)
    .fetch_one(db)
    .await?;
    Ok(readable)
}

/// Returns whether `file` is attached to any `file` field cell in a list that `actor` may read.
///
/// Called by [`crate::files`] so people with access to a list can download files attached to its
/// items without leaking files from unreadable lists.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn file_readable_via_list(db: &mut PgConnection, actor: &Actor, file: FileId) -> Result<bool> {
    let sees_public = actor.can_read_public_channels();
    let readable: bool = sqlx::query_scalar(
        "select exists (
             select from list_item_values v
             join lists l on l.id = v.list_id and l.workspace_id = v.workspace_id
            where v.workspace_id = $1
              and v.file_id = $2
              and (
                  (l.channel_id is not null and exists (
                      select from channels c
                       where c.id = l.channel_id
                         and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                              or (c.kind = 'public' and $4))
                  ))
                  or (l.channel_id is null and (
                      l.owner_id = $3
                      or exists(select from list_member_shares lms where lms.list_id = l.id and lms.member_id = $3)
                      or exists(
                          select from list_channel_shares lcs
                          join channels c on c.id = lcs.channel_id
                          where lcs.list_id = l.id
                            and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                                 or (c.kind = 'public' and $4))
                      )
                  ))
              )
         )",
    )
    .bind(actor.workspace)
    .bind(file)
    .bind(actor.member)
    .bind(sees_public)
    .fetch_one(db)
    .await?;
    Ok(readable)
}

// ---------------------------------------------------------------------------
// Channel lifecycle hooks (keep gateway `lists` sets and clients in sync)
// ---------------------------------------------------------------------------

/// Loads the lists that follow this channel or have a share through it.
async fn channel_lists(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<Vec<WorkList>> {
    let rows: Vec<ListRow> = sqlx::query_as(
        "select l.id, l.channel_id, l.owner_id, l.name, l.emoji, l.description, l.archived_at, l.created_at, l.updated_at
           from lists l
          where l.workspace_id = $1
            and (l.channel_id = $2
                 or exists(select from list_channel_shares lcs where lcs.list_id = l.id and lcs.channel_id = $2))
          order by l.id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Refreshes standalone grants when archiving or reopening a channel changes edit access.
///
/// # Errors
///
/// Returns an error if the database cannot read permissions or save events.
pub(crate) async fn on_channel_archive_changed(change: &mut Change, channel: ChannelId) -> Result<()> {
    let workspace = change.workspace();
    let shared: Vec<ListRow> = sqlx::query_as(
        "select l.id, l.channel_id, l.owner_id, l.name, l.emoji, l.description, l.archived_at, l.created_at, l.updated_at
           from lists l join list_channel_shares s on l.id = s.list_id
          where l.workspace_id = $1 and s.channel_id = $2 and s.access = 'edit'
          order by l.id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    if !shared.is_empty() {
        let members = share_members(change.db(), workspace, channel).await?;
        for row in shared {
            announce_share(change, &row.into(), &members, false).await?;
        }
    }
    Ok(())
}

/// Announces new lists and permission changes to members who joined the channel.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_channel_members_added(change: &mut Change, channel: ChannelId, added: &[MemberId]) -> Result<()> {
    if added.is_empty() {
        return Ok(());
    }
    let workspace = change.workspace();
    let is_public: bool =
        sqlx::query_scalar("select kind = 'public' from channels where id = $1").bind(channel).fetch_one(change.db()).await?;
    let mut lists = Vec::new();
    for list in channel_lists(change.db(), workspace, channel).await? {
        if list.channel.is_none() {
            // Joining a public channel can upgrade an existing view grant to edit.
            announce_share(change, &list, added, false).await?;
        } else {
            lists.push(list);
        }
    }
    if lists.is_empty() {
        return Ok(());
    }
    let member_roles: Vec<(MemberId, Role)> =
        sqlx::query_as("select id, role from members where workspace_id = $1 and id = any($2) order by id")
            .bind(workspace)
            .bind(added)
            .fetch_all(change.db())
            .await?;

    for (member, role) in member_roles {
        // Non-guests already had read access to lists on a public channel before joining.
        if is_public && role > Role::Guest {
            continue;
        }
        for list in &lists {
            change.log(Audience::Member(member), &Event::ListUpdated { list: list.clone(), access: None }).await?;
        }
    }
    Ok(())
}

/// Announces lost or reduced list access after a member leaves the channel.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_channel_member_removed(change: &mut Change, channel: ChannelId, member: MemberId) -> Result<()> {
    let workspace = change.workspace();
    let role: Option<Role> = sqlx::query_scalar("select role from members where workspace_id = $1 and id = $2")
        .bind(workspace)
        .bind(member)
        .fetch_optional(change.db())
        .await?;
    let Some(role) = role else {
        return Ok(());
    };
    let is_regular = role > Role::Guest;
    for list in channel_lists(change.db(), workspace, channel).await? {
        if list.channel.is_none() {
            announce_share(change, &list, &[member], false).await?;
        } else if !member_can_read(change.db(), workspace, member, is_regular, list.id).await? {
            change.log(Audience::Member(member), &Event::ListRemoved { list: list.id }).await?;
        }
    }
    Ok(())
}

/// Announces [`Event::ListRemoved`] to outsiders of `channel` when `channel` becomes private.
///
/// The gateway suppresses broad `Audience::Outsiders` `ListRemoved` frames for any member who
/// still has access to a standalone list through ownership or another share.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn on_channel_made_private(change: &mut Change, channel: ChannelId) -> Result<()> {
    let workspace = change.workspace();
    let affected: Vec<ListId> = sqlx::query_scalar(
        "select distinct l.id
           from lists l
          where l.workspace_id = $1
            and (l.channel_id = $2
                 or exists(select from list_channel_shares lcs where lcs.list_id = l.id and lcs.channel_id = $2))
          order by l.id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    for list_id in affected {
        change.log(Audience::Outsiders(channel), &Event::ListRemoved { list: list_id }).await?;
    }
    Ok(())
}

/// Lists and recipients that the channel deletion will remove from the database.
pub(crate) struct ChannelDeleteRemovals {
    /// Lists deleted with the channel.
    owned: Vec<ListId>,
    /// Standalone lists that will lose one share.
    shared: Vec<ListId>,
    /// Joined members before deletion, including guests.
    members: Vec<MemberId>,
    /// Public lists also reach regular members outside the channel.
    public: bool,
    /// Guests need individual notices for deleted public lists.
    guests: Vec<MemberId>,
}

/// Collects list audiences before the channel deletion cascades.
///
/// # Errors
///
/// Returns an error if the database cannot read the lists or members.
pub(crate) async fn plan_channel_deleted(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    channel: &Channel,
) -> Result<ChannelDeleteRemovals> {
    let owned: Vec<ListId> = sqlx::query_scalar("select id from lists where workspace_id = $1 and channel_id = $2 order by id")
        .bind(workspace)
        .bind(channel.id)
        .fetch_all(&mut *db)
        .await?;
    let shared: Vec<ListId> =
        sqlx::query_scalar("select list_id from list_channel_shares where workspace_id = $1 and channel_id = $2 order by list_id")
            .bind(workspace)
            .bind(channel.id)
            .fetch_all(&mut *db)
            .await?;
    let public = channel.kind == ChannelKind::Public;
    let members =
        if !shared.is_empty() || (!owned.is_empty() && !public) { share_members(db, workspace, channel.id).await? } else { Vec::new() };
    let guests = if public && !owned.is_empty() {
        sqlx::query_scalar(
            "select cm.member_id from channel_members cm join members m on m.id = cm.member_id
              where cm.channel_id = $1 and m.role = 'guest' order by cm.member_id",
        )
        .bind(channel.id)
        .fetch_all(db)
        .await?
    } else {
        Vec::new()
    };
    Ok(ChannelDeleteRemovals { owned, shared, members, public, guests })
}

/// Reports deleted lists and recalculates shared list access after the cascade.
///
/// # Errors
///
/// Returns an error if the database cannot read permissions or save events.
pub(crate) async fn announce_channel_deleted(change: &mut Change, removals: ChannelDeleteRemovals) -> Result<()> {
    let workspace = change.workspace();
    for list in removals.owned {
        let recipients = if removals.public {
            change.log(Audience::Regulars, &Event::ListRemoved { list }).await?;
            &removals.guests
        } else {
            &removals.members
        };
        for &member in recipients {
            change.log(Audience::Member(member), &Event::ListRemoved { list }).await?;
        }
    }
    for id in removals.shared {
        let list = fetch_list_row(change.db(), workspace, id).await?;
        announce_share(change, &list, &removals.members, removals.public).await?;
    }
    Ok(())
}

/// Logs [`Event::ListUpdated`] to everyone who gained initial visibility of a newly created list.
async fn announce_new_list(change: &mut Change, list: &WorkList, channel_kind: Option<ChannelKind>) -> Result<()> {
    let event = Event::ListUpdated { list: list.clone(), access: None };
    match (list.channel, channel_kind) {
        (Some(ch), Some(ChannelKind::Public)) => {
            // `Channel(ch)` and `Outsiders(ch)` are disjoint and together cover every member who
            // can read a public channel without duplicating frames.
            change.log(Audience::Channel(ch), &event).await?;
            change.log(Audience::Outsiders(ch), &event).await?;
        }
        (Some(ch), _) => {
            change.log(Audience::Channel(ch), &event).await?;
        }
        (None, _) => {
            change.log(Audience::Member(list.owner), &event).await?;
        }
    }
    Ok(())
}

/// Builds a [`ListDetail`] for `resolved` on an existing connection or snapshot transaction.
async fn build_detail(db: &mut PgConnection, workspace: WorkspaceId, resolved: ResolvedList, seq: EventSeq) -> Result<ListDetail> {
    let fields = fields::fetch_fields(db, workspace, resolved.list.id).await?;
    let views = views::fetch_views(db, workspace, resolved.list.id).await?;
    Ok(ListDetail { list: resolved.list, access: resolved.access, fields, views, seq })
}

/// Enforces workspace and per-channel list caps before inserting a new list.
async fn check_list_caps(db: &mut PgConnection, workspace: WorkspaceId, channel: Option<ChannelId>, limits: ListLimits) -> Result<()> {
    let ws_count: i64 =
        sqlx::query_scalar("select count(*) from lists where workspace_id = $1").bind(workspace).fetch_one(&mut *db).await?;
    if ws_count >= i64::try_from(limits.lists_per_workspace).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A workspace can have up to {} lists.", limits.lists_per_workspace)).into());
    }
    if let Some(ch) = channel {
        let ch_count: i64 = sqlx::query_scalar("select count(*) from lists where workspace_id = $1 and channel_id = $2")
            .bind(workspace)
            .bind(ch)
            .fetch_one(&mut *db)
            .await?;
        if ch_count >= i64::try_from(limits.lists_per_channel).unwrap_or(i64::MAX) {
            return Err(ApiError::invalid(format!("A channel can have up to {} lists.", limits.lists_per_channel)).into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// List lifecycle and sharing RPC handlers
// ---------------------------------------------------------------------------

/// Handles `lists.listTemplates`, returning the built-in starter templates.
async fn list_templates(_app: App, _actor: Actor, _: ListTemplates) -> Result<ListTemplatesOutput> {
    Ok(ListTemplatesOutput { templates: builtin_templates() })
}

/// Handles `lists.create`, creating a standalone or channel-owned list optionally from a template.
async fn create(app: App, actor: Actor, req: Create) -> Result<ListDetail> {
    let tpl = req.template.map(template_spec);
    let raw_name = if req.name.trim().is_empty() { tpl.as_ref().map_or("", |t| t.name.as_str()) } else { req.name.as_str() };
    let name = check_list_name(raw_name)?.to_owned();
    let raw_desc =
        if req.description.trim().is_empty() { tpl.as_ref().map_or("", |t| t.description.as_str()) } else { req.description.as_str() };
    let description = check_list_description(raw_desc)?.to_owned();
    let emoji = match req.emoji.as_deref() {
        Some(raw) => check_emoji(raw)?.map(str::to_owned),
        None => tpl.as_ref().map(|t| t.emoji.clone()),
    };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Member, "create lists")?;
    let channel_kind = match req.channel {
        Some(ch) => Some(channel_writable(change.db(), &actor, ch).await?.kind),
        None => None,
    };
    check_list_caps(change.db(), actor.workspace, req.channel, app.list_limits).await?;

    let now = crate::reminders::pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let id = ListId::new();
    let row: ListRow = sqlx::query_as(
        "insert into lists (id, workspace_id, channel_id, owner_id, name, emoji, description, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         returning id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(req.channel)
    .bind(actor.member)
    .bind(&name)
    .bind(emoji.as_deref())
    .bind(&description)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let list: WorkList = row.into();
    let (fields_list, views_list) = if let Some(tpl) = tpl {
        fields::insert_template_schema(change.db(), actor.workspace, list.id, actor.member, &tpl, now_sql).await?
    } else {
        (Vec::new(), Vec::new())
    };

    announce_new_list(&mut change, &list, channel_kind).await?;
    if !fields_list.is_empty() {
        change.log(Audience::List(list.id), &Event::ListFieldsUpdated { list: list.id, fields: fields_list.clone() }).await?;
    }
    if !views_list.is_empty() {
        change.log(Audience::List(list.id), &Event::ListViewsUpdated { list: list.id, views: views_list.clone() }).await?;
    }
    let seq = change.position();
    change.commit().await?;

    Ok(ListDetail { list, access: ListAccess::Manage, fields: fields_list, views: views_list, seq })
}

/// Handles `lists.get`, returning one readable list's metadata, fields and saved views.
async fn get(app: App, actor: Actor, req: Get) -> Result<ListDetail> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let resolved = require_view(&mut tx, &actor, req.list).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let detail = build_detail(&mut tx, actor.workspace, resolved, seq).await?;
    tx.commit().await?;
    Ok(detail)
}

/// Encodes a `(created_at, list_id)` cursor for `lists.list`.
fn encode_list_cursor(created_at: Timestamp, id: ListId) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}:{id}", created_at.as_microsecond()).as_bytes())
}

/// Decodes a `(created_at, list_id)` cursor from `lists.list`.
fn decode_list_cursor(after: Option<&str>) -> Result<Option<(Timestamp, ListId)>> {
    let Some(raw) = after else {
        return Ok(None);
    };
    let bad = || Error::from(ApiError::invalid("That cursor isn't valid."));
    if raw.len() > MAX_CURSOR_BYTES {
        return Err(bad());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad())?;
    let text = String::from_utf8(bytes).map_err(|_| bad())?;
    let (micros, id) = text.split_once(':').ok_or_else(bad)?;
    let micros: i64 = micros.parse().map_err(|_| bad())?;
    let ts = Timestamp::from_microsecond(micros).map_err(|_| bad())?;
    let id: ListId = id.parse().map_err(|_| bad())?;
    Ok(Some((ts, id)))
}

/// Handles `lists.list`, returning one keyset-paged slice of lists visible to the caller.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let cursor = decode_list_cursor(req.after.as_deref())?;
    let limit = i64::from(req.limit.clamp(1, MAX_LIST_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    if let Some(ch) = req.channel {
        channel_access(&mut tx, &actor, ch).await?;
    }
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let sees_public = actor.can_read_public_channels();

    let (after_ts, after_id) = match cursor {
        Some((ts, id)) => (Some(jiff_sqlx::Timestamp::from(ts)), Some(id)),
        None => (None, None),
    };

    let mut rows: Vec<ListRow> = sqlx::query_as(
        "select l.id, l.channel_id, l.owner_id, l.name, l.emoji, l.description, l.archived_at, l.created_at, l.updated_at
           from lists l
          where l.workspace_id = $1
            and ($2 or l.archived_at is null)
            and ($3::uuid is null
                 or l.channel_id = $3
                 or exists(select from list_channel_shares lcs where lcs.list_id = l.id and lcs.channel_id = $3))
            and (
                (l.channel_id is not null and exists (
                    select from channels c
                     where c.id = l.channel_id
                       and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $4)
                            or (c.kind = 'public' and $5))
                ))
                or (l.channel_id is null and (
                    l.owner_id = $4
                    or exists(select from list_member_shares lms where lms.list_id = l.id and lms.member_id = $4)
                    or exists(
                        select from list_channel_shares lcs
                        join channels c on c.id = lcs.channel_id
                        where lcs.list_id = l.id
                          and (exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $4)
                               or (c.kind = 'public' and $5))
                    )
                ))
            )
            and ($6::timestamptz is null or (l.created_at, l.id) < ($6, $7))
          order by l.created_at desc, l.id desc
          limit $8",
    )
    .bind(actor.workspace)
    .bind(req.include_archived)
    .bind(req.channel)
    .bind(actor.member)
    .bind(sees_public)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await?;

    let wanted = usize::try_from(limit).unwrap_or_default();
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    let next = rows.last().filter(|_| more).map(|row| encode_list_cursor(row.created_at.to_jiff(), row.id));

    let mut lists = Vec::with_capacity(rows.len());
    for row in rows {
        let resolved = require_view(&mut tx, &actor, row.id).await?;
        lists.push(ListSummary { list: resolved.list, access: resolved.access });
    }
    tx.commit().await?;
    Ok(ListOutput { lists, next, seq })
}

/// Handles `lists.update`, changing a list's name, emoji or description.
async fn update(app: App, actor: Actor, req: Update) -> Result<WorkList> {
    let name = req.name.as_deref().map(check_list_name).transpose()?;
    let emoji = req.emoji.as_deref().map(check_emoji).transpose()?;
    let description = req.description.as_deref().map(check_list_description).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_edit_structure(change.db(), &actor, req.list).await?;
    let before = resolved.list;

    let next_name = name.unwrap_or(&before.name);
    let next_emoji = match emoji {
        Some(value) => value,
        None => before.emoji.as_deref(),
    };
    let next_desc = description.unwrap_or(&before.description);
    if next_name == before.name && next_emoji == before.emoji.as_deref() && next_desc == before.description {
        return Ok(before);
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let row: ListRow = sqlx::query_as(
        "update lists
            set name = $2, emoji = $3, description = $4, updated_at = $5
          where id = $1
         returning id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at",
    )
    .bind(before.id)
    .bind(next_name)
    .bind(next_emoji)
    .bind(next_desc)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let updated: WorkList = row.into();
    change.log(Audience::List(updated.id), &Event::ListUpdated { list: updated.clone(), access: None }).await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `lists.archive`, making a list read-only until unarchived.
async fn archive(app: App, actor: Actor, req: Archive) -> Result<WorkList> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_manage(change.db(), &actor, req.list).await?;
    if resolved.list.archived {
        return Ok(resolved.list);
    }
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let row: ListRow = sqlx::query_as(
        "update lists set archived_at = $2, updated_at = $2 where id = $1
         returning id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at",
    )
    .bind(resolved.list.id)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;
    let updated: WorkList = row.into();
    change.log(Audience::List(updated.id), &Event::ListUpdated { list: updated.clone(), access: None }).await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `lists.unarchive`, reopening an archived list for editing.
async fn unarchive(app: App, actor: Actor, req: Unarchive) -> Result<WorkList> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_manage(change.db(), &actor, req.list).await?;
    if resolved.channel_archived {
        return Err(ApiError::forbidden("That channel is archived, so its lists can't be unarchived.").into());
    }
    if !resolved.list.archived {
        return Ok(resolved.list);
    }
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let row: ListRow = sqlx::query_as(
        "update lists set archived_at = null, updated_at = $2 where id = $1
         returning id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at",
    )
    .bind(resolved.list.id)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;
    let updated: WorkList = row.into();
    change.log(Audience::List(updated.id), &Event::ListUpdated { list: updated.clone(), access: None }).await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `lists.delete`, permanently removing a list and telling everyone who had access.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_manage(change.db(), &actor, req.list).await?;
    let list = resolved.list;

    // Collect every audience that currently sees this list before deleting it cascades shares.
    let audiences = removal_audiences_for_deleted_list(change.db(), actor.workspace, &list).await?;
    sqlx::query("delete from lists where id = $1 and workspace_id = $2").bind(list.id).bind(actor.workspace).execute(change.db()).await?;

    let event = Event::ListRemoved { list: list.id };
    for audience in audiences {
        change.log(audience, &event).await?;
    }
    change.commit().await?;
    Ok(Empty {})
}

/// Computes the minimal, non-leaking audiences to notify when `list` is permanently deleted.
async fn removal_audiences_for_deleted_list(db: &mut PgConnection, workspace: WorkspaceId, list: &WorkList) -> Result<Vec<Audience>> {
    if let Some(ch) = list.channel {
        let kind: ChannelKind = sqlx::query_scalar("select kind from channels where id = $1").bind(ch).fetch_one(&mut *db).await?;
        return if kind == ChannelKind::Public {
            Ok(vec![Audience::Channel(ch), Audience::Outsiders(ch)])
        } else {
            Ok(vec![Audience::Channel(ch)])
        };
    }

    let has_public_share: bool = sqlx::query_scalar(
        "select exists (
             select from list_channel_shares lcs
             join channels c on c.id = lcs.channel_id
            where lcs.workspace_id = $1 and lcs.list_id = $2 and c.kind = 'public'
         )",
    )
    .bind(workspace)
    .bind(list.id)
    .fetch_one(&mut *db)
    .await?;

    let mut audiences = Vec::new();
    if has_public_share {
        // Every regular member could see the list via the public channel share; add guests who had
        // direct or channel access explicitly.
        audiences.push(Audience::Regulars);
        let guests: Vec<MemberId> = sqlx::query_scalar(
            "select distinct m.id
               from members m
              where m.workspace_id = $1
                and m.role = 'guest'
                and (
                    m.id = $3
                    or exists(select from list_member_shares lms where lms.list_id = $2 and lms.member_id = m.id)
                    or exists(
                        select from list_channel_shares lcs
                        join channel_members cm on cm.channel_id = lcs.channel_id
                        where lcs.list_id = $2 and cm.member_id = m.id
                    )
                )
              order by m.id",
        )
        .bind(workspace)
        .bind(list.id)
        .bind(list.owner)
        .fetch_all(&mut *db)
        .await?;
        for guest in guests {
            audiences.push(Audience::Member(guest));
        }
        return Ok(audiences);
    }

    // No public channel share: notify only the exact set of members who had access.
    let recipients: Vec<MemberId> = sqlx::query_scalar(
        "select distinct id from (
             select $3::uuid as id
             union
             select member_id from list_member_shares where workspace_id = $1 and list_id = $2
             union
             select cm.member_id
               from list_channel_shares lcs
               join channel_members cm on cm.channel_id = lcs.channel_id
              where lcs.workspace_id = $1 and lcs.list_id = $2
         ) recipients
         order by id",
    )
    .bind(workspace)
    .bind(list.id)
    .bind(list.owner)
    .fetch_all(&mut *db)
    .await?;
    Ok(recipients.into_iter().map(Audience::Member).collect())
}

/// Handles `lists.duplicate`, copying a readable list's schema, views and optionally its items.
async fn duplicate(app: App, actor: Actor, req: Duplicate) -> Result<ListDetail> {
    let custom_name = req.name.as_deref().map(check_list_name).transpose()?.map(str::to_owned);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Member, "duplicate lists")?;
    let source = require_view(change.db(), &actor, req.list).await?.list;
    let channel_kind = match req.channel {
        Some(ch) => Some(channel_writable(change.db(), &actor, ch).await?.kind),
        None => None,
    };
    check_list_caps(change.db(), actor.workspace, req.channel, app.list_limits).await?;

    let copy_name = match custom_name {
        Some(name) => name,
        None => {
            let prefix = "Copy of ";
            let budget = rivet_core::lists::MAX_LIST_NAME.saturating_sub(prefix.len());
            let stem: String = source.name.chars().take(budget).collect();
            format!("{prefix}{stem}")
        }
    };

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let new_id = ListId::new();
    let row: ListRow = sqlx::query_as(
        "insert into lists (id, workspace_id, channel_id, owner_id, name, emoji, description, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         returning id, channel_id, owner_id, name, emoji, description, archived_at, created_at, updated_at",
    )
    .bind(new_id)
    .bind(actor.workspace)
    .bind(req.channel)
    .bind(actor.member)
    .bind(&copy_name)
    .bind(source.emoji.as_deref())
    .bind(&source.description)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;
    let new_list: WorkList = row.into();

    let (field_map, option_map, new_fields) =
        fields::duplicate_fields(change.db(), actor.workspace, source.id, new_list.id, now_sql).await?;
    let new_views =
        views::duplicate_views(change.db(), actor.workspace, source.id, new_list.id, actor.member, &field_map, &option_map, now_sql)
            .await?;

    if req.include_items {
        items::duplicate_items(change.db(), actor.workspace, source.id, new_list.id, actor.member, &field_map, &option_map, now_sql)
            .await?;
    }

    announce_new_list(&mut change, &new_list, channel_kind).await?;
    if !new_fields.is_empty() {
        change.log(Audience::List(new_list.id), &Event::ListFieldsUpdated { list: new_list.id, fields: new_fields.clone() }).await?;
    }
    if !new_views.is_empty() {
        change.log(Audience::List(new_list.id), &Event::ListViewsUpdated { list: new_list.id, views: new_views.clone() }).await?;
    }
    let seq = change.position();
    change.commit().await?;

    Ok(ListDetail { list: new_list, access: ListAccess::Manage, fields: new_fields, views: new_views, seq })
}

/// Handles `lists.share`, granting or updating view/edit access on a standalone list.
async fn share(app: App, actor: Actor, req: Share) -> Result<ListShare> {
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(now)?);
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_manage(change.db(), &actor, req.list).await?;
    if resolved.list.archived {
        return Err(ApiError::forbidden("That list is archived, so its shares can't be changed.").into());
    }
    if resolved.list.channel.is_some() {
        return Err(ApiError::invalid("Channel lists follow their channel's access and can't be shared separately.").into());
    }

    match req.target {
        ShareTarget::Member(target_member) => {
            if target_member == resolved.list.owner {
                return Err(ApiError::invalid("The list's owner already has full access.").into());
            }
            // Verify the target is an active, non-bot workspace member visible to the sharer.
            if !members::all_visible(change.db(), &actor, &[target_member]).await? {
                return Err(ApiError::not_found("That person isn't an active member of this workspace.").into());
            }
            let target_role: Option<Role> = sqlx::query_scalar(
                "select role from members
                  where workspace_id = $1 and id = $2
                    and not is_bot
                    and deactivated_at is null
                    and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
            )
            .bind(actor.workspace)
            .bind(target_member)
            .bind(now_sql)
            .fetch_optional(change.db())
            .await?;
            if target_role.is_none() {
                return Err(ApiError::not_found("That person isn't an active member of this workspace.").into());
            }

            let existing_share: bool =
                sqlx::query_scalar("select exists(select from list_member_shares where list_id = $1 and member_id = $2)")
                    .bind(resolved.list.id)
                    .bind(target_member)
                    .fetch_one(change.db())
                    .await?;
            if !existing_share {
                check_share_cap(change.db(), actor.workspace, resolved.list.id, app.list_limits).await?;
            }

            let (created_at, updated_at): (jiff_sqlx::Timestamp, jiff_sqlx::Timestamp) = sqlx::query_as(
                "insert into list_member_shares (workspace_id, list_id, member_id, access, shared_by, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $6, $6)
                 on conflict (list_id, member_id) do update
                    set access = excluded.access, shared_by = excluded.shared_by, updated_at = excluded.updated_at
                 returning created_at, updated_at",
            )
            .bind(actor.workspace)
            .bind(resolved.list.id)
            .bind(target_member)
            .bind(req.access)
            .bind(actor.member)
            .bind(now_sql)
            .fetch_one(change.db())
            .await?;

            announce_share(&mut change, &resolved.list, &[target_member], false).await?;
            change.commit().await?;
            Ok(ListShare {
                list: resolved.list.id,
                target: ShareTarget::Member(target_member),
                access: req.access,
                shared_by: actor.member,
                created_at: created_at.to_jiff(),
                updated_at: updated_at.to_jiff(),
            })
        }
        ShareTarget::Channel(target_channel) => {
            let Access { channel, .. } = channel_access(change.db(), &actor, target_channel).await?;
            let existing_share: bool =
                sqlx::query_scalar("select exists(select from list_channel_shares where list_id = $1 and channel_id = $2)")
                    .bind(resolved.list.id)
                    .bind(channel.id)
                    .fetch_one(change.db())
                    .await?;
            if !existing_share {
                check_share_cap(change.db(), actor.workspace, resolved.list.id, app.list_limits).await?;
            }

            let (created_at, updated_at): (jiff_sqlx::Timestamp, jiff_sqlx::Timestamp) = sqlx::query_as(
                "insert into list_channel_shares (workspace_id, list_id, channel_id, access, shared_by, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $6, $6)
                 on conflict (list_id, channel_id) do update
                    set access = excluded.access, shared_by = excluded.shared_by, updated_at = excluded.updated_at
                 returning created_at, updated_at",
            )
            .bind(actor.workspace)
            .bind(resolved.list.id)
            .bind(channel.id)
            .bind(req.access)
            .bind(actor.member)
            .bind(now_sql)
            .fetch_one(change.db())
            .await?;

            let recipients = share_members(change.db(), actor.workspace, channel.id).await?;
            announce_share(&mut change, &resolved.list, &recipients, false).await?;
            if !existing_share && channel.kind == ChannelKind::Public {
                let event = Event::ListUpdated { list: resolved.list.clone(), access: None };
                change.log(Audience::Outsiders(channel.id), &event).await?;
            }
            change.commit().await?;
            Ok(ListShare {
                list: resolved.list.id,
                target: ShareTarget::Channel(channel.id),
                access: req.access,
                shared_by: actor.member,
                created_at: created_at.to_jiff(),
                updated_at: updated_at.to_jiff(),
            })
        }
    }
}

/// Checks the combined member + channel share limit on one standalone list.
async fn check_share_cap(db: &mut PgConnection, workspace: WorkspaceId, list: ListId, limits: ListLimits) -> Result<()> {
    let total: i64 = sqlx::query_scalar(
        "select (select count(*) from list_member_shares where workspace_id = $1 and list_id = $2)
              + (select count(*) from list_channel_shares where workspace_id = $1 and list_id = $2)",
    )
    .bind(workspace)
    .bind(list)
    .fetch_one(db)
    .await?;
    if total >= i64::try_from(limits.shares_per_list).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A list can have up to {} shares.", limits.shares_per_list)).into());
    }
    Ok(())
}

/// Handles `lists.unshare`, removing a member or channel share from a standalone list.
async fn unshare(app: App, actor: Actor, req: Unshare) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_manage(change.db(), &actor, req.list).await?;
    if resolved.list.archived {
        return Err(ApiError::forbidden("That list is archived, so its shares can't be changed.").into());
    }
    if resolved.list.channel.is_some() {
        return Err(ApiError::invalid("Channel lists follow their channel's access and can't be unshared separately.").into());
    }

    match req.target {
        ShareTarget::Member(target_member) => {
            let deleted = sqlx::query("delete from list_member_shares where workspace_id = $1 and list_id = $2 and member_id = $3")
                .bind(actor.workspace)
                .bind(resolved.list.id)
                .bind(target_member)
                .execute(change.db())
                .await?;
            if deleted.rows_affected() > 0 {
                announce_share(&mut change, &resolved.list, &[target_member], false).await?;
                change.commit().await?;
            }
        }
        ShareTarget::Channel(target_channel) => {
            let channel_kind: Option<ChannelKind> = sqlx::query_scalar(
                "select c.kind
                   from list_channel_shares lcs
                   join channels c on c.id = lcs.channel_id
                  where lcs.workspace_id = $1 and lcs.list_id = $2 and lcs.channel_id = $3",
            )
            .bind(actor.workspace)
            .bind(resolved.list.id)
            .bind(target_channel)
            .fetch_optional(change.db())
            .await?;
            let Some(channel_kind) = channel_kind else {
                return Ok(Empty {});
            };
            sqlx::query("delete from list_channel_shares where workspace_id = $1 and list_id = $2 and channel_id = $3")
                .bind(actor.workspace)
                .bind(resolved.list.id)
                .bind(target_channel)
                .execute(change.db())
                .await?;

            let recipients = share_members(change.db(), actor.workspace, target_channel).await?;
            announce_share(&mut change, &resolved.list, &recipients, channel_kind == ChannelKind::Public).await?;
            change.commit().await?;
        }
    }
    Ok(Empty {})
}

/// Handles `lists.listShares`, returning every member and channel share on a standalone list.
async fn list_shares(app: App, actor: Actor, req: ListShares) -> Result<ListSharesOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let resolved = require_manage(&mut tx, &actor, req.list).await?;
    if resolved.list.channel.is_some() {
        tx.commit().await?;
        return Ok(ListSharesOutput { shares: Vec::new() });
    }

    /// One row from `list_member_shares`.
    #[derive(sqlx::FromRow)]
    struct MemberShareRow {
        /// Shared member's ID.
        member_id: MemberId,
        /// Access level granted.
        access: ShareAccess,
        /// Who created or updated the share.
        shared_by: MemberId,
        /// Creation time.
        created_at: jiff_sqlx::Timestamp,
        /// Last update time.
        updated_at: jiff_sqlx::Timestamp,
    }
    /// One row from `list_channel_shares`.
    #[derive(sqlx::FromRow)]
    struct ChannelShareRow {
        /// Shared channel's ID.
        channel_id: ChannelId,
        /// Access level granted.
        access: ShareAccess,
        /// Who created or updated the share.
        shared_by: MemberId,
        /// Creation time.
        created_at: jiff_sqlx::Timestamp,
        /// Last update time.
        updated_at: jiff_sqlx::Timestamp,
    }

    let member_rows: Vec<MemberShareRow> = sqlx::query_as(
        "select member_id, access, shared_by, created_at, updated_at
           from list_member_shares
          where workspace_id = $1 and list_id = $2
          order by created_at asc, member_id asc",
    )
    .bind(actor.workspace)
    .bind(resolved.list.id)
    .fetch_all(&mut *tx)
    .await?;

    let channel_rows: Vec<ChannelShareRow> = sqlx::query_as(
        "select channel_id, access, shared_by, created_at, updated_at
           from list_channel_shares
          where workspace_id = $1 and list_id = $2
          order by created_at asc, channel_id asc",
    )
    .bind(actor.workspace)
    .bind(resolved.list.id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut shares = Vec::with_capacity(member_rows.len() + channel_rows.len());
    for row in member_rows {
        shares.push(ListShare {
            list: resolved.list.id,
            target: ShareTarget::Member(row.member_id),
            access: row.access,
            shared_by: row.shared_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        });
    }
    for row in channel_rows {
        shares.push(ListShare {
            list: resolved.list.id,
            target: ShareTarget::Channel(row.channel_id),
            access: row.access,
            shared_by: row.shared_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        });
    }
    shares.sort_by_key(|s| s.created_at);
    Ok(ListSharesOutput { shares })
}

/// Convenience type alias mapping source field IDs to duplicated field IDs.
pub(super) type FieldIdMap = HashMap<rivet_core::FieldId, rivet_core::FieldId>;
/// Convenience type alias mapping source option IDs to duplicated option IDs.
pub(super) type OptionIdMap = HashMap<rivet_core::OptionId, rivet_core::OptionId>;
