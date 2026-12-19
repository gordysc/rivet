//! Personal sidebar sections and synced built-in group preferences.
//!
//! Every write runs inside a [`Change`] and logs an event to [`Audience::Member`] for the caller
//! alone so all of that member's devices stay in sync without exposing sidebar layout to anyone
//! else. Foreign keys on `sidebar_section_channels` cascade from `channel_members`, so leaving,
//! being removed from, or deleting a channel automatically detaches it from any custom section.

use std::collections::{HashMap, HashSet};

use rivet_core::sections::{
    BuiltInGroup, BuiltInSection, BuiltInSectionOutput, Create, Delete, MAX_SECTIONS, MoveChannel, MoveChannelOutput, Reorder,
    ReorderOutput, Section, SectionOutput, SectionSort, SidebarSections, Update, UpdateBuiltIn, check_emoji, check_name,
};
use rivet_core::{ApiError, ChannelId, Empty, Event, MemberId, SectionId, WorkspaceId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{Access, access};
use crate::rpc::Rpc;
use crate::{App, Result};

/// The methods of [`rivet_core::sections`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(update).on(delete).on(reorder).on(move_channel).on(update_built_in)
}

/// One row from the `sidebar_sections` table.
#[derive(Debug, sqlx::FromRow)]
struct SectionRow {
    /// Its ID.
    id: SectionId,
    /// Display name.
    name: String,
    /// Optional emoji short name without colons.
    emoji: Option<String>,
    /// Zero-based position among this member's custom sections.
    position: i32,
    /// Whether the section is collapsed.
    collapsed: bool,
    /// Sort mode for conversations inside this section.
    sort: SectionSort,
}

impl SectionRow {
    /// Combines this section row with its ordered channel IDs.
    fn into_section(self, channels: Vec<ChannelId>) -> Section {
        Section {
            id: self.id,
            name: self.name,
            emoji: self.emoji,
            // Database constraint `position >= 0` guarantees a non-negative value.
            position: u32::try_from(self.position).unwrap_or_default(),
            collapsed: self.collapsed,
            sort: self.sort,
            channels,
        }
    }
}

/// One `(section_id, channel_id)` assignment row loaded for boot.
#[derive(Debug, sqlx::FromRow)]
struct SectionChannelRow {
    /// The owning custom section.
    section_id: SectionId,
    /// The assigned conversation.
    channel_id: ChannelId,
}

/// One row from the `sidebar_builtin_sections` table.
#[derive(Debug, sqlx::FromRow)]
struct BuiltInRow {
    /// Which built-in group this row configures.
    group_key: BuiltInGroup,
    /// Whether the group is collapsed.
    collapsed: bool,
    /// Sort mode for this built-in group.
    sort: SectionSort,
}

impl From<BuiltInRow> for BuiltInSection {
    fn from(row: BuiltInRow) -> Self {
        Self { group: row.group_key, collapsed: row.collapsed, sort: row.sort }
    }
}

/// Loads all custom sections (with their joined channels) and built-in group preferences for one
/// member, for inclusion in `workspaces.boot`.
///
/// # Errors
///
/// When the database query fails.
pub async fn load(db: &mut PgConnection, workspace: WorkspaceId, member: MemberId) -> Result<SidebarSections> {
    let section_rows: Vec<SectionRow> = sqlx::query_as(
        "select id, name, emoji, position, collapsed, sort
           from sidebar_sections
          where workspace_id = $1 and member_id = $2
          order by position asc, id asc",
    )
    .bind(workspace)
    .bind(member)
    .fetch_all(&mut *db)
    .await?;

    // Joining `channel_members` guarantees unjoined channels can never leak through a section.
    let assignment_rows: Vec<SectionChannelRow> = sqlx::query_as(
        "select sc.section_id, sc.channel_id
           from sidebar_section_channels sc
           join channel_members cm on cm.channel_id = sc.channel_id and cm.member_id = sc.member_id
          where sc.workspace_id = $1 and sc.member_id = $2
          order by sc.section_id, sc.position asc, sc.channel_id asc",
    )
    .bind(workspace)
    .bind(member)
    .fetch_all(&mut *db)
    .await?;

    let mut channels_by_section: HashMap<SectionId, Vec<ChannelId>> = HashMap::new();
    for row in assignment_rows {
        channels_by_section.entry(row.section_id).or_default().push(row.channel_id);
    }

    let custom = section_rows
        .into_iter()
        .map(|row| {
            let channels = channels_by_section.remove(&row.id).unwrap_or_default();
            row.into_section(channels)
        })
        .collect();

    let builtin_rows: Vec<BuiltInRow> = sqlx::query_as(
        "select group_key, collapsed, sort
           from sidebar_builtin_sections
          where workspace_id = $1 and member_id = $2",
    )
    .bind(workspace)
    .bind(member)
    .fetch_all(db)
    .await?;

    let saved: HashMap<BuiltInGroup, BuiltInSection> = builtin_rows.into_iter().map(|row| (row.group_key, row.into())).collect();
    let built_in = BuiltInGroup::ALL
        .into_iter()
        .map(|group| saved.get(&group).copied().unwrap_or_else(|| BuiltInSection::default_for(group)))
        .collect();

    Ok(SidebarSections { custom, built_in })
}

/// Fetches one custom section owned by `actor`, returning `NotFound` when absent or owned by
/// someone else.
async fn find_section(db: &mut PgConnection, actor: &Actor, id: SectionId) -> Result<SectionRow> {
    let row: Option<SectionRow> = sqlx::query_as(
        "select id, name, emoji, position, collapsed, sort
           from sidebar_sections
          where id = $1 and workspace_id = $2 and member_id = $3",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_optional(db)
    .await?;
    Ok(row.ok_or_else(|| ApiError::not_found("That section doesn't exist."))?)
}

/// Fetches all joined channel IDs currently assigned to `section` in manual display order.
async fn fetch_section_channels(db: &mut PgConnection, actor: &Actor, section: SectionId) -> Result<Vec<ChannelId>> {
    let channels: Vec<ChannelId> = sqlx::query_scalar(
        "select sc.channel_id
           from sidebar_section_channels sc
           join channel_members cm on cm.channel_id = sc.channel_id and cm.member_id = sc.member_id
          where sc.workspace_id = $1 and sc.member_id = $2 and sc.section_id = $3
          order by sc.position asc, sc.channel_id asc",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(section)
    .fetch_all(db)
    .await?;
    Ok(channels)
}

/// Rewrites dense zero-based positions `0..channels.len()` for every channel in `section`.
async fn compact_section_channels(db: &mut PgConnection, actor: &Actor, section: SectionId, channels: &[ChannelId]) -> Result<()> {
    if channels.is_empty() {
        return Ok(());
    }
    let positions: Vec<i32> = (0..channels.len()).map(|i| i32::try_from(i).unwrap_or(i32::MAX)).collect();
    sqlx::query(
        "update sidebar_section_channels as sc
            set position = ord.pos
           from unnest($3::uuid[], $4::int4[]) as ord(channel_id, pos)
          where sc.member_id = $1 and sc.section_id = $2 and sc.channel_id = ord.channel_id",
    )
    .bind(actor.member)
    .bind(section)
    .bind(channels)
    .bind(&positions)
    .execute(db)
    .await?;
    Ok(())
}

/// Creates a custom sidebar section at the end of the caller's custom sections.
async fn create(app: App, actor: Actor, req: Create) -> Result<SectionOutput> {
    let name = check_name(&req.name)?;
    let emoji = req.emoji.as_deref().map(check_emoji).transpose()?.flatten();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let (count, next_pos): (i64, i32) = sqlx::query_as(
        "select count(*), coalesce(max(position) + 1, 0)
           from sidebar_sections
          where workspace_id = $1 and member_id = $2",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(change.db())
    .await?;
    let limit = i64::try_from(MAX_SECTIONS).unwrap_or(50);
    if count >= limit {
        return Err(ApiError::invalid(format!("You can have up to {MAX_SECTIONS} sidebar sections.")).into());
    }

    let id = SectionId::new();
    let row: SectionRow = sqlx::query_as(
        "insert into sidebar_sections (id, workspace_id, member_id, name, emoji, position, collapsed, sort)
         values ($1, $2, $3, $4, $5, $6, false, $7)
         returning id, name, emoji, position, collapsed, sort",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(name)
    .bind(emoji)
    .bind(next_pos)
    .bind(req.sort)
    .fetch_one(change.db())
    .await?;

    let section = row.into_section(Vec::new());
    change.log(Audience::Member(actor.member), &Event::SectionUpdated { section: section.meta() }).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(SectionOutput { section, seq })
}

/// Changes a custom section's name, emoji, collapsed state, or sort order.
async fn update(app: App, actor: Actor, req: Update) -> Result<SectionOutput> {
    let name = req.name.as_deref().map(check_name).transpose()?;
    // `None` keeps the existing emoji; `Some(None)` clears it; `Some(Some(e))` sets it.
    let emoji = req.emoji.as_deref().map(check_emoji).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = find_section(change.db(), &actor, req.section).await?;

    let next_name = name.unwrap_or(&before.name);
    let next_emoji = match emoji {
        Some(value) => value,
        None => before.emoji.as_deref(),
    };
    let next_collapsed = req.collapsed.unwrap_or(before.collapsed);
    let next_sort = req.sort.unwrap_or(before.sort);

    if next_name == before.name && next_emoji == before.emoji.as_deref() && next_collapsed == before.collapsed && next_sort == before.sort {
        let channels = fetch_section_channels(change.db(), &actor, before.id).await?;
        let seq = change.position();
        return Ok(SectionOutput { section: before.into_section(channels), seq });
    }

    let row: SectionRow = sqlx::query_as(
        "update sidebar_sections
            set name = $2, emoji = $3, collapsed = $4, sort = $5, updated_at = now()
          where id = $1
         returning id, name, emoji, position, collapsed, sort",
    )
    .bind(before.id)
    .bind(next_name)
    .bind(next_emoji)
    .bind(next_collapsed)
    .bind(next_sort)
    .fetch_one(change.db())
    .await?;

    let channels = fetch_section_channels(change.db(), &actor, before.id).await?;
    let section = row.into_section(channels);
    change.log(Audience::Member(actor.member), &Event::SectionUpdated { section: section.meta() }).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(SectionOutput { section, seq })
}

/// Deletes a custom section, returning its conversations to the built-in groups, and compacts
/// positions of later sections.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = find_section(change.db(), &actor, req.section).await?;

    sqlx::query("delete from sidebar_sections where id = $1").bind(before.id).execute(change.db()).await?;
    // Deferred uniqueness on `(member_id, position)` lets all later rows shift in one statement.
    sqlx::query("update sidebar_sections set position = position - 1 where member_id = $1 and position > $2")
        .bind(actor.member)
        .bind(before.position)
        .execute(change.db())
        .await?;

    change.log(Audience::Member(actor.member), &Event::SectionDeleted { section: before.id }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Sets the display order of the caller's custom sections.
///
/// Safe under concurrent edits from two devices: runs inside the workspace [`Change`] lock,
/// updates every row's position atomically with deferred uniqueness, and keeps any newly created
/// section omitted from `req.order` at the end in its existing order.
async fn reorder(app: App, actor: Actor, req: Reorder) -> Result<ReorderOutput> {
    let mut seen = HashSet::with_capacity(req.order.len());
    for &id in &req.order {
        if !seen.insert(id) {
            return Err(ApiError::invalid("List each section once.").into());
        }
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let existing: Vec<SectionId> = sqlx::query_scalar(
        "select id
           from sidebar_sections
          where workspace_id = $1 and member_id = $2
          order by position asc, id asc",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_all(change.db())
    .await?;

    let owned: HashSet<SectionId> = existing.iter().copied().collect();
    if req.order.iter().any(|id| !owned.contains(id)) {
        return Err(ApiError::not_found("That section doesn't exist.").into());
    }

    let mut final_order = Vec::with_capacity(existing.len());
    final_order.extend_from_slice(&req.order);
    for id in &existing {
        if !seen.contains(id) {
            final_order.push(*id);
        }
    }

    if final_order == existing {
        let seq = change.position();
        return Ok(ReorderOutput { order: final_order, seq });
    }

    let positions: Vec<i32> = (0..final_order.len()).map(|i| i32::try_from(i).unwrap_or(i32::MAX)).collect();
    sqlx::query(
        "update sidebar_sections as s
            set position = ord.pos, updated_at = now()
           from unnest($2::uuid[], $3::int4[]) as ord(id, pos)
          where s.member_id = $1 and s.id = ord.id",
    )
    .bind(actor.member)
    .bind(&final_order)
    .bind(&positions)
    .execute(change.db())
    .await?;

    change.log(Audience::Member(actor.member), &Event::SectionsReordered { order: final_order.clone() }).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(ReorderOutput { order: final_order, seq })
}

/// Moves a joined conversation into a custom section (optionally at a manual position) or back to
/// its built-in group.
async fn move_channel(app: App, actor: Actor, req: MoveChannel) -> Result<MoveChannelOutput> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let Access { joined, .. } = access(change.db(), &actor, req.channel).await?;
    if !joined {
        return Err(ApiError::forbidden("Join the channel first.").into());
    }
    if let Some(section_id) = req.section {
        find_section(change.db(), &actor, section_id).await?;
    }

    let current_section: Option<SectionId> = sqlx::query_scalar(
        "select section_id
           from sidebar_section_channels
          where workspace_id = $1 and member_id = $2 and channel_id = $3",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .fetch_optional(change.db())
    .await?;

    let Some(target_section) = req.section else {
        let Some(old_section) = current_section else {
            let seq = change.position();
            return Ok(MoveChannelOutput { section: None, order: Vec::new(), seq });
        };
        sqlx::query("delete from sidebar_section_channels where member_id = $1 and channel_id = $2")
            .bind(actor.member)
            .bind(req.channel)
            .execute(change.db())
            .await?;
        let remaining = fetch_section_channels(change.db(), &actor, old_section).await?;
        compact_section_channels(change.db(), &actor, old_section, &remaining).await?;
        change
            .log(Audience::Member(actor.member), &Event::SectionChannelMoved { channel: req.channel, section: None, order: Vec::new() })
            .await?;
        let seq = change.position();
        change.commit().await?;
        return Ok(MoveChannelOutput { section: None, order: Vec::new(), seq });
    };

    let current_order = fetch_section_channels(change.db(), &actor, target_section).await?;
    if current_section == Some(target_section) && req.position.is_none() {
        let seq = change.position();
        return Ok(MoveChannelOutput { section: Some(target_section), order: current_order, seq });
    }

    let mut next_order: Vec<ChannelId> = current_order.iter().copied().filter(|&id| id != req.channel).collect();
    let insert_at = req.position.map_or(next_order.len(), |pos| usize::try_from(pos).unwrap_or(next_order.len()).min(next_order.len()));
    next_order.insert(insert_at, req.channel);

    if current_section == Some(target_section) && next_order == current_order {
        let seq = change.position();
        return Ok(MoveChannelOutput { section: Some(target_section), order: current_order, seq });
    }

    if let Some(old_section) = current_section
        && old_section != target_section
    {
        sqlx::query("delete from sidebar_section_channels where member_id = $1 and channel_id = $2")
            .bind(actor.member)
            .bind(req.channel)
            .execute(change.db())
            .await?;
        let remaining = fetch_section_channels(change.db(), &actor, old_section).await?;
        compact_section_channels(change.db(), &actor, old_section, &remaining).await?;
    }

    let pos_i32 = i32::try_from(insert_at).unwrap_or(i32::MAX);
    sqlx::query(
        "insert into sidebar_section_channels (workspace_id, member_id, channel_id, section_id, position)
         values ($1, $2, $3, $4, $5)
         on conflict (member_id, channel_id) do update
            set section_id = excluded.section_id,
                position = excluded.position",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.channel)
    .bind(target_section)
    .bind(pos_i32)
    .execute(change.db())
    .await?;

    compact_section_channels(change.db(), &actor, target_section, &next_order).await?;
    change
        .log(
            Audience::Member(actor.member),
            &Event::SectionChannelMoved { channel: req.channel, section: Some(target_section), order: next_order.clone() },
        )
        .await?;
    let seq = change.position();
    change.commit().await?;
    Ok(MoveChannelOutput { section: Some(target_section), order: next_order, seq })
}

/// Updates a built-in sidebar group's collapsed state or sort order.
async fn update_built_in(app: App, actor: Actor, req: UpdateBuiltIn) -> Result<BuiltInSectionOutput> {
    if req.sort == Some(SectionSort::Manual) {
        return Err(ApiError::invalid("Built-in groups can be sorted A to Z or by most recent.").into());
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let existing: Option<BuiltInRow> = sqlx::query_as(
        "select group_key, collapsed, sort
           from sidebar_builtin_sections
          where workspace_id = $1 and member_id = $2 and group_key = $3",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.group)
    .fetch_optional(change.db())
    .await?;

    let before = existing.map_or_else(|| BuiltInSection::default_for(req.group), Into::into);
    let next =
        BuiltInSection { group: req.group, collapsed: req.collapsed.unwrap_or(before.collapsed), sort: req.sort.unwrap_or(before.sort) };
    if next == before {
        let seq = change.position();
        return Ok(BuiltInSectionOutput { section: before, seq });
    }

    sqlx::query(
        "insert into sidebar_builtin_sections (workspace_id, member_id, group_key, collapsed, sort)
         values ($1, $2, $3, $4, $5)
         on conflict (member_id, group_key) do update
            set collapsed = excluded.collapsed,
                sort = excluded.sort,
                updated_at = now()",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(next.group)
    .bind(next.collapsed)
    .bind(next.sort)
    .execute(change.db())
    .await?;

    change.log(Audience::Member(actor.member), &Event::BuiltInSectionUpdated { section: next }).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(BuiltInSectionOutput { section: next, seq })
}
