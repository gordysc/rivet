//! Items, subitems (one level deep), partial field updates, fractional-index moves, assignment
//! notifications, and server-side filtered/sorted keyset pagination using static SQL.

use std::collections::{BTreeMap, HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use jiff::civil::Date;
use rivet_core::lists::{
    CreateItem, DeleteItem, Field, FieldKind, FieldValue, GetItem, GroupFilter, ItemFilter, ItemSort, LinkValue, ListItem, ListItems,
    ListItemsOutput, MAX_ITEM_PAGE, MAX_RANK_LEN, MoveItem, ParentChange, SortDirection, SortTarget, UpdateItem, ViewKind, WorkList,
    check_item_title, even_ranks, rank_between,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, Empty, Event, EventSeq, FieldId, FileId, ListId, ListItemId, MemberId, OptionId, WorkspaceId, markup};
use serde::Serialize;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::lists::{FieldIdMap, OptionIdMap, fields, member_can_read, require_edit_content, require_view, views};
use crate::{App, Error, Result, channels, messages};

/// Long text can use four UTF-8 bytes per character. Two base64 passes grow it by less
/// than a factor of two, with extra space for the sort tag, item ID and separators.
const MAX_CURSOR_BYTES: usize = 8 * rivet_core::lists::MAX_LONG_TEXT_VALUE + 256;

/// Limits each rank update to 100 IDs and keys, regardless of sibling count.
const RANK_BATCH: usize = 100;

/// Static SQL predicate evaluating a bound JSONB array (`$4::jsonb`) of [`SqlFilter`] clauses
/// against item alias `i`. Uses only bound parameters and never interpolates text into SQL.
macro_rules! item_filter_clause {
    () => {
        "and not exists (
             select 1
               from jsonb_array_elements($4::jsonb) as flt
              where not (
                  case flt->>'kind'
                      when 'completed' then
                          (i.completed_at is not null) = (flt->>'bool_val')::boolean
                      when 'is_empty' then
                          (not exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id and v.field_id = (flt->>'field_id')::uuid
                          )) = (flt->>'bool_val')::boolean
                      when 'checkbox' then
                          coalesce((
                              select v.bool_value from list_item_values v
                               where v.item_id = i.id and v.field_id = (flt->>'field_id')::uuid
                          ), false) = (flt->>'bool_val')::boolean
                      when 'text_contains' then
                          exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id
                                 and v.field_id = (flt->>'field_id')::uuid
                                 and (
                                     v.text_value ilike '%' || (flt->>'text_val') || '%' escape '\\'
                                     or v.url_value ilike '%' || (flt->>'text_val') || '%' escape '\\'
                                     or v.link_label ilike '%' || (flt->>'text_val') || '%' escape '\\'
                                 )
                          )
                      when 'number_range' then
                          exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id
                                 and v.field_id = (flt->>'field_id')::uuid
                                 and v.number_value is not null
                                 and ((flt->>'num_min') is null or v.number_value >= (flt->>'num_min')::double precision)
                                 and ((flt->>'num_max') is null or v.number_value <= (flt->>'num_max')::double precision)
                          )
                      when 'date_range' then
                          exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id
                                 and v.field_id = (flt->>'field_id')::uuid
                                 and v.date_value is not null
                                 and ((flt->>'date_min') is null or v.date_value >= (flt->>'date_min')::date)
                                 and ((flt->>'date_max') is null or v.date_value <= (flt->>'date_max')::date)
                          )
                      when 'has_person' then
                          exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id
                                 and v.field_id = (flt->>'field_id')::uuid
                                 and (flt->>'member_id')::uuid = any(v.member_ids)
                          )
                      when 'has_option' then
                          exists (
                              select 1 from list_item_values v
                               where v.item_id = i.id
                                 and v.field_id = (flt->>'field_id')::uuid
                                 and (
                                     v.option_id = any(array(select jsonb_array_elements_text(flt->'option_ids')::uuid))
                                     or v.option_ids && array(select jsonb_array_elements_text(flt->'option_ids')::uuid)
                                 )
                          )
                      else false
                  end
              )
         )"
    };
}

/// One row from `list_items`.
#[derive(Debug, sqlx::FromRow)]
struct ItemRow {
    /// Item ID.
    id: ListItemId,
    /// Owning list ID.
    list_id: ListId,
    /// Parent item ID for subitems, or `None` for top-level items.
    parent_id: Option<ListItemId>,
    /// Item title.
    title: String,
    /// Fractional-index rank key.
    position: String,
    /// When completed, if completed.
    completed_at: Option<jiff_sqlx::Timestamp>,
    /// Who completed it, if known.
    completed_by: Option<MemberId>,
    /// Number of direct subitems.
    subitem_count: i32,
    /// Number of comments.
    comment_count: i32,
    /// Who created the item.
    created_by: MemberId,
    /// When created.
    created_at: jiff_sqlx::Timestamp,
    /// When last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl ItemRow {
    /// Combines this database row with its loaded typed field values.
    fn into_item(self, values: BTreeMap<FieldId, FieldValue>) -> ListItem {
        ListItem {
            id: self.id,
            list: self.list_id,
            parent: self.parent_id,
            title: self.title,
            position: self.position,
            completed: self.completed_at.is_some(),
            completed_at: self.completed_at.map(|t| t.to_jiff()),
            completed_by: self.completed_by,
            values,
            subitem_count: u32::try_from(self.subitem_count).unwrap_or_default(),
            comment_count: u32::try_from(self.comment_count).unwrap_or_default(),
            created_by: self.created_by,
            created_at: self.created_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
        }
    }
}

/// One typed value row from `list_item_values`.
#[derive(Debug, sqlx::FromRow)]
struct ValueRow {
    /// Item owning the value.
    item_id: ListItemId,
    /// Field the value belongs to.
    field_id: FieldId,
    /// Text or long-text payload.
    text_value: Option<String>,
    /// Numeric payload.
    number_value: Option<f64>,
    /// Checkbox payload.
    bool_value: Option<bool>,
    /// Calendar date payload.
    date_value: Option<jiff_sqlx::Date>,
    /// Assigned member IDs for `person`.
    member_ids: Option<Vec<MemberId>>,
    /// Selected option ID for `single_choice`.
    option_id: Option<OptionId>,
    /// Selected option IDs for `multi_choice`.
    option_ids: Option<Vec<OptionId>>,
    /// URL payload for `link`.
    url_value: Option<String>,
    /// Optional display label for `link`.
    link_label: Option<String>,
    /// Attached file ID for `file`.
    file_id: Option<FileId>,
}

impl ValueRow {
    /// Decodes this database row into a [`FieldValue`] matching `kind`.
    fn into_value(self, kind: FieldKind) -> Option<FieldValue> {
        match kind {
            FieldKind::Text => self.text_value.map(FieldValue::Text),
            FieldKind::LongText => self.text_value.map(FieldValue::LongText),
            FieldKind::Number => self.number_value.map(FieldValue::Number),
            FieldKind::Checkbox => self.bool_value.map(FieldValue::Checkbox),
            FieldKind::Date => self.date_value.map(|d| FieldValue::Date(d.to_jiff())),
            FieldKind::Person => self.member_ids.filter(|ids| !ids.is_empty()).map(FieldValue::Person),
            FieldKind::SingleChoice => self.option_id.map(FieldValue::SingleChoice),
            FieldKind::MultiChoice => self.option_ids.filter(|ids| !ids.is_empty()).map(FieldValue::MultiChoice),
            FieldKind::Link => self.url_value.map(|url| FieldValue::Link(LinkValue { url, label: self.link_label })),
            FieldKind::File => self.file_id.map(FieldValue::File),
        }
    }
}

/// Fetches all typed values for `item_ids` in `list_id`, grouped by [`ListItemId`].
async fn fetch_values_map(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    fields: &[Field],
    item_ids: &[ListItemId],
) -> Result<HashMap<ListItemId, BTreeMap<FieldId, FieldValue>>> {
    if item_ids.is_empty() || fields.is_empty() {
        return Ok(HashMap::new());
    }
    let kinds: HashMap<FieldId, FieldKind> = fields.iter().map(|f| (f.id, f.kind)).collect();
    let rows: Vec<ValueRow> = sqlx::query_as(
        "select item_id, field_id, text_value, number_value, bool_value, date_value,
                member_ids, option_id, option_ids, url_value, link_label, file_id
           from list_item_values
          where workspace_id = $1 and list_id = $2 and item_id = any($3)",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(item_ids)
    .fetch_all(db)
    .await?;

    let mut grouped: HashMap<ListItemId, BTreeMap<FieldId, FieldValue>> = HashMap::new();
    for row in rows {
        let item_id = row.item_id;
        let field_id = row.field_id;
        if let Some(&kind) = kinds.get(&field_id)
            && let Some(val) = row.into_value(kind)
        {
            grouped.entry(item_id).or_default().insert(field_id, val);
        }
    }
    Ok(grouped)
}

/// Fetches one [`ListItem`] with its typed values, returning `NotFound` if absent.
async fn fetch_item(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    item_id: ListItemId,
    fields: &[Field],
) -> Result<ListItem> {
    let row: Option<ItemRow> = sqlx::query_as(
        "select id, list_id, parent_id, title, position, completed_at, completed_by,
                subitem_count, comment_count, created_by, created_at, updated_at
           from list_items
          where workspace_id = $1 and list_id = $2 and id = $3",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(item_id)
    .fetch_optional(&mut *db)
    .await?;
    let row = row.ok_or_else(|| ApiError::not_found("That item doesn't exist."))?;
    let id = row.id;
    let mut values = fetch_values_map(db, workspace, list_id, fields, &[id]).await?;
    Ok(row.into_item(values.remove(&id).unwrap_or_default()))
}

/// Publishes each affected item once after the file deletion cascades to its cells.
///
/// # Errors
///
/// Returns an error if the database cannot load the items or save their events.
pub(crate) async fn announce_file_deleted(change: &mut Change, affected: &[(ListId, ListItemId)]) -> Result<()> {
    let workspace = change.workspace();
    // The caller orders rows by list so each group shares one schema lookup.
    for group in affected.chunk_by(|a, b| a.0 == b.0) {
        let list = group[0].0;
        let schema = fields::fetch_fields(change.db(), workspace, list).await?;
        for batch in group.chunks(MAX_ITEM_PAGE as usize) {
            let ids: Vec<_> = batch.iter().map(|&(_, item)| item).collect();
            let rows: Vec<ItemRow> = sqlx::query_as(
                "select id, list_id, parent_id, title, position, completed_at, completed_by,
                        subitem_count, comment_count, created_by, created_at, updated_at
                   from list_items
                  where workspace_id = $1 and list_id = $2 and id = any($3) order by id",
            )
            .bind(workspace)
            .bind(list)
            .bind(&ids)
            .fetch_all(change.db())
            .await?;
            let mut values = fetch_values_map(change.db(), workspace, list, &schema, &ids).await?;
            let events: Vec<_> = rows
                .into_iter()
                .map(|row| {
                    let cells = values.remove(&row.id).unwrap_or_default();
                    (Audience::List(list), Event::ListItemUpdated { item: row.into_item(cells) })
                })
                .collect();
            change.log_many(&events).await?;
        }
    }
    Ok(())
}

/// Applies a partial map of validated field changes to `item_id` without touching omitted fields.
async fn apply_value_changes(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    item_id: ListItemId,
    changes: &BTreeMap<FieldId, Option<FieldValue>>,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<()> {
    for (&field_id, opt_val) in changes {
        let Some(val) = opt_val else {
            sqlx::query("delete from list_item_values where workspace_id = $1 and list_id = $2 and item_id = $3 and field_id = $4")
                .bind(workspace)
                .bind(list_id)
                .bind(item_id)
                .bind(field_id)
                .execute(&mut *db)
                .await?;
            continue;
        };
        let (text_val, num_val, bool_val, date_val, member_ids, option_id, option_ids, url_val, link_label, file_id) = match val {
            FieldValue::Text(s) | FieldValue::LongText(s) => (Some(s.as_str()), None, None, None, None, None, None, None, None, None),
            FieldValue::Number(n) => (None, Some(*n), None, None, None, None, None, None, None, None),
            FieldValue::Checkbox(b) => (None, None, Some(*b), None, None, None, None, None, None, None),
            FieldValue::Date(d) => (None, None, None, Some(jiff_sqlx::Date::from(*d)), None, None, None, None, None, None),
            FieldValue::Person(ids) => (None, None, None, None, Some(ids.as_slice()), None, None, None, None, None),
            FieldValue::SingleChoice(id) => (None, None, None, None, None, Some(*id), None, None, None, None),
            FieldValue::MultiChoice(ids) => (None, None, None, None, None, None, Some(ids.as_slice()), None, None, None),
            FieldValue::Link(link) => (None, None, None, None, None, None, None, Some(link.url.as_str()), link.label.as_deref(), None),
            FieldValue::File(id) => (None, None, None, None, None, None, None, None, None, Some(*id)),
        };

        sqlx::query(
            "insert into list_item_values (
                 workspace_id, list_id, item_id, field_id,
                 text_value, number_value, bool_value, date_value,
                 member_ids, option_id, option_ids, url_value, link_label, file_id, updated_at
             )
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
             on conflict (item_id, field_id) do update
                set text_value   = excluded.text_value,
                    number_value = excluded.number_value,
                    bool_value   = excluded.bool_value,
                    date_value   = excluded.date_value,
                    member_ids   = excluded.member_ids,
                    option_id    = excluded.option_id,
                    option_ids   = excluded.option_ids,
                    url_value    = excluded.url_value,
                    link_label   = excluded.link_label,
                    file_id      = excluded.file_id,
                    updated_at   = excluded.updated_at",
        )
        .bind(workspace)
        .bind(list_id)
        .bind(item_id)
        .bind(field_id)
        .bind(text_val)
        .bind(num_val)
        .bind(bool_val)
        .bind(date_val)
        .bind(member_ids)
        .bind(option_id)
        .bind(option_ids)
        .bind(url_val)
        .bind(link_label)
        .bind(file_id)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Sends a direct message through the existing message/notification pipeline to each newly
/// assigned member who can read `list`, skipping self-assignments.
async fn notify_newly_assigned(
    change: &mut Change,
    actor: &Actor,
    list: &WorkList,
    item_title: &str,
    assignees: &[MemberId],
    now: Timestamp,
) -> Result<()> {
    if assignees.is_empty() {
        return Ok(());
    }
    let text = format!("Assigned you to *{}* in *{}*.", markup::escape(item_title), markup::escape(&list.name));
    for &assignee in assignees {
        if assignee == actor.member {
            continue;
        }
        let role: Option<Role> = sqlx::query_scalar("select role from members where workspace_id = $1 and id = $2")
            .bind(actor.workspace)
            .bind(assignee)
            .fetch_optional(change.db())
            .await?;
        let Some(role) = role else {
            continue;
        };
        // Never leak a private list's name or item title to someone who cannot read the list.
        if !member_can_read(change.db(), actor.workspace, assignee, role > Role::Guest, list.id).await? {
            continue;
        }
        let dm = channels::ensure_direct(change, actor.member, assignee, now).await?;
        messages::post_assignment_dm(change, actor, dm, &text, now).await?;
    }
    Ok(())
}

/// Computes a fractional-index rank key for placing an item inside `(list_id, parent_id)`.
///
/// Only rebalances the single sibling group if the computed key would exceed [`MAX_RANK_LEN`].
async fn compute_position(
    change: &mut Change,
    list_id: ListId,
    parent_id: Option<ListItemId>,
    exclude: Option<ListItemId>,
    after: Option<ListItemId>,
    before: Option<ListItemId>,
) -> Result<String> {
    if let (Some(a), Some(b)) = (after, before)
        && a == b
    {
        return Err(ApiError::invalid("Choose two different items to place between.").into());
    }
    if exclude.is_some() && (after == exclude || before == exclude) {
        return Err(ApiError::invalid("An item can't be placed relative to itself.").into());
    }

    let workspace = change.workspace();
    for attempt in 0..2 {
        let (lo, hi) = resolve_bounds(change.db(), workspace, list_id, parent_id, exclude, after, before).await?;
        if let Some(pos) = rank_between(lo.as_deref(), hi.as_deref())
            && pos.len() <= MAX_RANK_LEN
        {
            return Ok(pos);
        }
        if attempt == 0 {
            let mut changed = rebalance_siblings(change.db(), workspace, list_id, parent_id).await?;
            // The moved item gets its final rank in the full item event below.
            changed.retain(|(id, _)| Some(*id) != exclude);
            for batch in changed.chunks(RANK_BATCH) {
                let event = Event::ListPositionsUpdated { list: list_id, positions: batch.to_vec() };
                change.log(Audience::List(list_id), &event).await?;
            }
        }
    }
    Err(ApiError::invalid("Couldn't place the item there. Try again.").into())
}

/// Looks up one sibling item's rank string within `(list_id, parent_id)`.
async fn fetch_sibling_pos(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    parent_id: Option<ListItemId>,
    id: ListItemId,
) -> Result<String> {
    let pos: Option<String> = sqlx::query_scalar(
        "select position from list_items
          where workspace_id = $1 and list_id = $2 and id = $3 and parent_id is not distinct from $4",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(id)
    .bind(parent_id)
    .fetch_optional(db)
    .await?;
    pos.ok_or_else(|| Error::from(ApiError::invalid("The neighbor item doesn't exist in that group.")))
}

/// Resolves the immediate `(lower, upper)` position strings around the requested slot.
async fn resolve_bounds(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    parent_id: Option<ListItemId>,
    exclude: Option<ListItemId>,
    after: Option<ListItemId>,
    before: Option<ListItemId>,
) -> Result<(Option<String>, Option<String>)> {
    match (after, before) {
        (None, None) => {
            let last: Option<String> = sqlx::query_scalar(
                "select position from list_items
                  where workspace_id = $1 and list_id = $2 and parent_id is not distinct from $3
                    and ($4::uuid is null or id <> $4)
                  order by position collate \"C\" desc
                  limit 1",
            )
            .bind(workspace)
            .bind(list_id)
            .bind(parent_id)
            .bind(exclude)
            .fetch_optional(&mut *db)
            .await?;
            Ok((last, None))
        }
        (Some(after_id), None) => {
            let a_pos = fetch_sibling_pos(db, workspace, list_id, parent_id, after_id).await?;
            let next: Option<String> = sqlx::query_scalar(
                "select position from list_items
                  where workspace_id = $1 and list_id = $2 and parent_id is not distinct from $3
                    and position > $4 collate \"C\"
                    and ($5::uuid is null or id <> $5)
                  order by position collate \"C\" asc
                  limit 1",
            )
            .bind(workspace)
            .bind(list_id)
            .bind(parent_id)
            .bind(&a_pos)
            .bind(exclude)
            .fetch_optional(&mut *db)
            .await?;
            Ok((Some(a_pos), next))
        }
        (None, Some(before_id)) => {
            let b_pos = fetch_sibling_pos(db, workspace, list_id, parent_id, before_id).await?;
            let prev: Option<String> = sqlx::query_scalar(
                "select position from list_items
                  where workspace_id = $1 and list_id = $2 and parent_id is not distinct from $3
                    and position < $4 collate \"C\"
                    and ($5::uuid is null or id <> $5)
                  order by position collate \"C\" desc
                  limit 1",
            )
            .bind(workspace)
            .bind(list_id)
            .bind(parent_id)
            .bind(&b_pos)
            .bind(exclude)
            .fetch_optional(&mut *db)
            .await?;
            Ok((prev, Some(b_pos)))
        }
        (Some(after_id), Some(before_id)) => {
            let a_pos = fetch_sibling_pos(db, workspace, list_id, parent_id, after_id).await?;
            let b_pos = fetch_sibling_pos(db, workspace, list_id, parent_id, before_id).await?;
            if a_pos >= b_pos {
                return Err(ApiError::invalid("The `after` item must come before the `before` item.").into());
            }
            let next: Option<String> = sqlx::query_scalar(
                "select position from list_items
                  where workspace_id = $1 and list_id = $2 and parent_id is not distinct from $3
                    and position > $4 collate \"C\" and position <= $5 collate \"C\"
                    and ($6::uuid is null or id <> $6)
                  order by position collate \"C\" asc
                  limit 1",
            )
            .bind(workspace)
            .bind(list_id)
            .bind(parent_id)
            .bind(&a_pos)
            .bind(&b_pos)
            .bind(exclude)
            .fetch_optional(&mut *db)
            .await?;
            Ok((Some(a_pos), next.or(Some(b_pos))))
        }
    }
}

/// Reassigns evenly spaced rank keys within one sibling group (preserving current order) in the
/// rare event a single key grows past [`MAX_RANK_LEN`].
async fn rebalance_siblings(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    parent_id: Option<ListItemId>,
) -> Result<Vec<(ListItemId, String)>> {
    let rows: Vec<(ListItemId, String)> = sqlx::query_as(
        "select id, position from list_items
          where workspace_id = $1 and list_id = $2 and parent_id is not distinct from $3
          order by position collate \"C\" asc, id asc",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(parent_id)
    .fetch_all(&mut *db)
    .await?;
    let fresh = even_ranks(rows.len());
    let (ids, ranks): (Vec<_>, Vec<_>) =
        rows.into_iter().zip(fresh).filter_map(|((id, old), rank)| (old != rank).then_some((id, rank))).unzip();
    // Move changed keys outside the rank alphabet first to avoid unique index collisions.
    sqlx::query(
        "update list_items set position = '!' || id::text
          where workspace_id = $1 and list_id = $2 and id = any($3)",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(&ids)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "update list_items i set position = r.rank
           from unnest($3::uuid[], $4::text[]) as r(id, rank)
          where i.workspace_id = $1 and i.list_id = $2 and i.id = r.id",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(&ids)
    .bind(&ranks)
    .execute(db)
    .await?;
    Ok(ids.into_iter().zip(ranks).collect())
}

/// Copies all top-level items, subitems and field values from `source_list` into `dest_list`
/// without triggering assignment notifications.
#[expect(clippy::too_many_arguments, reason = "explicit duplication inputs avoid a one-off wrapper struct")]
pub(super) async fn duplicate_items(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    source_list: ListId,
    dest_list: ListId,
    creator: MemberId,
    field_map: &FieldIdMap,
    option_map: &OptionIdMap,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<()> {
    let source_items: Vec<ItemRow> = sqlx::query_as(
        "select id, list_id, parent_id, title, position, completed_at, completed_by,
                subitem_count, comment_count, created_by, created_at, updated_at
           from list_items
          where workspace_id = $1 and list_id = $2
          order by (parent_id is not null) asc, position collate \"C\" asc, id asc",
    )
    .bind(workspace)
    .bind(source_list)
    .fetch_all(&mut *db)
    .await?;

    let mut item_map: HashMap<ListItemId, ListItemId> = HashMap::with_capacity(source_items.len());
    for item in &source_items {
        item_map.insert(item.id, ListItemId::new());
    }

    for item in &source_items {
        let new_id = item_map[&item.id];
        let new_parent = item.parent_id.and_then(|pid| item_map.get(&pid).copied());
        sqlx::query(
            "insert into list_items (
                 id, workspace_id, list_id, parent_id, title, position,
                 completed_at, completed_by, subitem_count, comment_count, created_by, created_at, updated_at
             )
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, $10, $11, $11)",
        )
        .bind(new_id)
        .bind(workspace)
        .bind(dest_list)
        .bind(new_parent)
        .bind(&item.title)
        .bind(&item.position)
        .bind(item.completed_at)
        .bind(item.completed_by)
        .bind(item.subitem_count)
        .bind(creator)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
    }

    let source_values: Vec<ValueRow> = sqlx::query_as(
        "select item_id, field_id, text_value, number_value, bool_value, date_value,
                member_ids, option_id, option_ids, url_value, link_label, file_id
           from list_item_values
          where workspace_id = $1 and list_id = $2",
    )
    .bind(workspace)
    .bind(source_list)
    .fetch_all(&mut *db)
    .await?;

    for val in source_values {
        let (Some(&new_item_id), Some(&new_field_id)) = (item_map.get(&val.item_id), field_map.get(&val.field_id)) else {
            continue;
        };
        let new_option_id = val.option_id.and_then(|o| option_map.get(&o).copied());
        let new_option_ids = val.option_ids.map(|opts| opts.into_iter().filter_map(|o| option_map.get(&o).copied()).collect::<Vec<_>>());
        if val.option_id.is_some() && new_option_id.is_none() {
            continue;
        }
        if new_option_ids.as_ref().is_some_and(Vec::is_empty) {
            continue;
        }
        sqlx::query(
            "insert into list_item_values (
                 workspace_id, list_id, item_id, field_id,
                 text_value, number_value, bool_value, date_value,
                 member_ids, option_id, option_ids, url_value, link_label, file_id, updated_at
             )
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(workspace)
        .bind(dest_list)
        .bind(new_item_id)
        .bind(new_field_id)
        .bind(val.text_value)
        .bind(val.number_value)
        .bind(val.bool_value)
        .bind(val.date_value)
        .bind(val.member_ids)
        .bind(new_option_id)
        .bind(new_option_ids)
        .bind(val.url_value)
        .bind(val.link_label)
        .bind(val.file_id)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Item CRUD RPC handlers
// ---------------------------------------------------------------------------

/// Handles `lists.createItem`, creating a top-level item or one-level-deep subitem.
pub(super) async fn create_item(app: App, actor: Actor, req: CreateItem) -> Result<ListItem> {
    let title = check_item_title(&req.title)?.to_owned();
    let now = crate::reminders::pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_edit_content(change.db(), &actor, req.list).await?;

    let total_items: i64 = sqlx::query_scalar("select count(*) from list_items where workspace_id = $1 and list_id = $2")
        .bind(actor.workspace)
        .bind(req.list)
        .fetch_one(change.db())
        .await?;
    if total_items >= i64::try_from(app.list_limits.items_per_list).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A list can have up to {} items.", app.list_limits.items_per_list)).into());
    }

    if let Some(parent_id) = req.parent {
        let parent_row: Option<(Option<ListItemId>, i32)> =
            sqlx::query_as("select parent_id, subitem_count from list_items where workspace_id = $1 and list_id = $2 and id = $3")
                .bind(actor.workspace)
                .bind(req.list)
                .bind(parent_id)
                .fetch_optional(change.db())
                .await?;
        let Some((grandparent, sub_count)) = parent_row else {
            return Err(ApiError::not_found("The parent item doesn't exist.").into());
        };
        if grandparent.is_some() {
            return Err(ApiError::invalid("Subitems can only be nested one level deep.").into());
        }
        if usize::try_from(sub_count).unwrap_or(usize::MAX) >= app.list_limits.subitems_per_item {
            return Err(ApiError::invalid(format!("An item can have up to {} subitems.", app.list_limits.subitems_per_item)).into());
        }
    }

    let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
    let wrapped: BTreeMap<FieldId, Option<FieldValue>> = req.values.into_iter().map(|(k, v)| (k, Some(v))).collect();
    let normalized = fields::validate_values(change.db(), &actor, &list_fields, wrapped, now).await?;
    let position = compute_position(&mut change, req.list, req.parent, None, req.after, req.before).await?;

    let item_id = ListItemId::new();
    sqlx::query(
        "insert into list_items (id, workspace_id, list_id, parent_id, title, position, created_by, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(item_id)
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.parent)
    .bind(&title)
    .bind(&position)
    .bind(actor.member)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    if let Some(parent_id) = req.parent {
        sqlx::query("update list_items set subitem_count = subitem_count + 1, updated_at = $2 where id = $1")
            .bind(parent_id)
            .bind(now_sql)
            .execute(change.db())
            .await?;
    }

    apply_value_changes(change.db(), actor.workspace, req.list, item_id, &normalized, now_sql).await?;

    let mut assigned = Vec::new();
    let mut seen = HashSet::new();
    for val in normalized.values().flatten() {
        if let FieldValue::Person(ids) = val {
            for &id in ids {
                if seen.insert(id) {
                    assigned.push(id);
                }
            }
        }
    }

    let item = fetch_item(change.db(), actor.workspace, req.list, item_id, &list_fields).await?;
    change.log(Audience::List(req.list), &Event::ListItemUpdated { item: item.clone() }).await?;
    if let Some(parent_id) = req.parent {
        let parent = fetch_item(change.db(), actor.workspace, req.list, parent_id, &list_fields).await?;
        change.log(Audience::List(req.list), &Event::ListItemUpdated { item: parent }).await?;
    }
    notify_newly_assigned(&mut change, &actor, &resolved.list, &item.title, &assigned, now).await?;
    change.commit().await?;
    Ok(item)
}

/// Handles `lists.getItem`, returning one item with its field values and counts.
pub(super) async fn get_item(app: App, actor: Actor, req: GetItem) -> Result<ListItem> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_view(&mut tx, &actor, req.list).await?;
    let list_fields = fields::fetch_fields(&mut tx, actor.workspace, req.list).await?;
    let item = fetch_item(&mut tx, actor.workspace, req.list, req.item, &list_fields).await?;
    tx.commit().await?;
    Ok(item)
}

/// Handles `lists.updateItem`, partially updating an item's title, completion, and/or selected
/// field values so edits to disjoint fields both win while edits to the same field take last write.
pub(super) async fn update_item(app: App, actor: Actor, req: UpdateItem) -> Result<ListItem> {
    let title = req.title.as_deref().map(check_item_title).transpose()?.map(str::to_owned);
    let now = crate::reminders::pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_edit_content(change.db(), &actor, req.list).await?;
    let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
    let before = fetch_item(change.db(), actor.workspace, req.list, req.item, &list_fields).await?;

    let normalized = fields::validate_values(change.db(), &actor, &list_fields, req.values, now).await?;
    if title.is_none() && req.completed.is_none() && normalized.is_empty() {
        return Ok(before);
    }

    let next_title = title.as_deref().unwrap_or(&before.title);
    let (next_completed_at, next_completed_by) = match req.completed {
        None => (before.completed_at.map(jiff_sqlx::Timestamp::from), before.completed_by),
        Some(true) if before.completed => (before.completed_at.map(jiff_sqlx::Timestamp::from), before.completed_by),
        Some(true) => (Some(now_sql), Some(actor.member)),
        Some(false) => (None, None),
    };

    sqlx::query(
        "update list_items
            set title = $4, completed_at = $5, completed_by = $6, updated_at = $7
          where workspace_id = $1 and list_id = $2 and id = $3",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.item)
    .bind(next_title)
    .bind(next_completed_at)
    .bind(next_completed_by)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    // Compute newly assigned members on any modified `Person` field before overwriting rows.
    let mut newly_assigned = Vec::new();
    let mut seen_assigned = HashSet::new();
    for (&field_id, next_val) in &normalized {
        if let Some(FieldValue::Person(next_people)) = next_val {
            let prev_people: HashSet<MemberId> = match before.values.get(&field_id) {
                Some(FieldValue::Person(prev)) => prev.iter().copied().collect(),
                _ => HashSet::new(),
            };
            for &member_id in next_people {
                if !prev_people.contains(&member_id) && seen_assigned.insert(member_id) {
                    newly_assigned.push(member_id);
                }
            }
        }
    }

    apply_value_changes(change.db(), actor.workspace, req.list, req.item, &normalized, now_sql).await?;

    let updated = fetch_item(change.db(), actor.workspace, req.list, req.item, &list_fields).await?;
    change.log(Audience::List(req.list), &Event::ListItemUpdated { item: updated.clone() }).await?;
    notify_newly_assigned(&mut change, &actor, &resolved.list, &updated.title, &newly_assigned, now).await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `lists.moveItem`, updating one item's rank key (and optionally its parent) without
/// renumbering siblings.
pub(super) async fn move_item(app: App, actor: Actor, req: MoveItem) -> Result<ListItem> {
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_content(change.db(), &actor, req.list).await?;

    let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
    let before = fetch_item(change.db(), actor.workspace, req.list, req.item, &list_fields).await?;

    let target_parent = match req.parent {
        ParentChange::Keep => before.parent,
        ParentChange::TopLevel => None,
        ParentChange::Under(parent_id) => {
            if parent_id == before.id {
                return Err(ApiError::invalid("An item can't be a subitem of itself.").into());
            }
            if before.subitem_count > 0 {
                return Err(ApiError::invalid("An item with subitems can't become a subitem.").into());
            }
            let parent_row: Option<(Option<ListItemId>, i32)> =
                sqlx::query_as("select parent_id, subitem_count from list_items where workspace_id = $1 and list_id = $2 and id = $3")
                    .bind(actor.workspace)
                    .bind(req.list)
                    .bind(parent_id)
                    .fetch_optional(change.db())
                    .await?;
            let Some((grandparent, sub_count)) = parent_row else {
                return Err(ApiError::not_found("The parent item doesn't exist.").into());
            };
            if grandparent.is_some() {
                return Err(ApiError::invalid("Subitems can only be nested one level deep.").into());
            }
            if before.parent != Some(parent_id) && usize::try_from(sub_count).unwrap_or(usize::MAX) >= app.list_limits.subitems_per_item {
                return Err(ApiError::invalid(format!("An item can have up to {} subitems.", app.list_limits.subitems_per_item)).into());
            }
            Some(parent_id)
        }
    };

    let new_pos = compute_position(&mut change, req.list, target_parent, Some(before.id), req.after, req.before).await?;

    sqlx::query(
        "update list_items set parent_id = $4, position = $5, updated_at = $6
          where workspace_id = $1 and list_id = $2 and id = $3",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(before.id)
    .bind(target_parent)
    .bind(&new_pos)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    if target_parent != before.parent {
        if let Some(old_parent) = before.parent {
            sqlx::query("update list_items set subitem_count = greatest(subitem_count - 1, 0), updated_at = $2 where id = $1")
                .bind(old_parent)
                .bind(now_sql)
                .execute(change.db())
                .await?;
            let p = fetch_item(change.db(), actor.workspace, req.list, old_parent, &list_fields).await?;
            change.log(Audience::List(req.list), &Event::ListItemUpdated { item: p }).await?;
        }
        if let Some(new_parent) = target_parent {
            sqlx::query("update list_items set subitem_count = subitem_count + 1, updated_at = $2 where id = $1")
                .bind(new_parent)
                .bind(now_sql)
                .execute(change.db())
                .await?;
            let p = fetch_item(change.db(), actor.workspace, req.list, new_parent, &list_fields).await?;
            change.log(Audience::List(req.list), &Event::ListItemUpdated { item: p }).await?;
        }
    }

    let updated = fetch_item(change.db(), actor.workspace, req.list, before.id, &list_fields).await?;
    change.log(Audience::List(req.list), &Event::ListItemUpdated { item: updated.clone() }).await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `lists.deleteItem`, deleting an item (and cascading its subitems and comments).
pub(super) async fn delete_item(app: App, actor: Actor, req: DeleteItem) -> Result<Empty> {
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_content(change.db(), &actor, req.list).await?;

    let parent: Option<Option<ListItemId>> =
        sqlx::query_scalar("select parent_id from list_items where workspace_id = $1 and list_id = $2 and id = $3")
            .bind(actor.workspace)
            .bind(req.list)
            .bind(req.item)
            .fetch_optional(change.db())
            .await?;
    let Some(parent) = parent else {
        return Err(ApiError::not_found("That item doesn't exist.").into());
    };

    sqlx::query("delete from list_items where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.item)
        .execute(change.db())
        .await?;

    if let Some(parent_id) = parent {
        sqlx::query("update list_items set subitem_count = greatest(subitem_count - 1, 0), updated_at = $2 where id = $1")
            .bind(parent_id)
            .bind(now_sql)
            .execute(change.db())
            .await?;
        let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
        let updated_parent = fetch_item(change.db(), actor.workspace, req.list, parent_id, &list_fields).await?;
        change.log(Audience::List(req.list), &Event::ListItemUpdated { item: updated_parent }).await?;
    }

    change.log(Audience::List(req.list), &Event::ListItemDeleted { list: req.list, item: req.item }).await?;
    change.commit().await?;
    Ok(Empty {})
}

// ---------------------------------------------------------------------------
// Filtered, sorted, keyset-paged `lists.listItems` (100% static SQL)
// ---------------------------------------------------------------------------

/// JSON representation bound into `$4::jsonb` for [`item_filter_clause!`].
#[derive(Serialize)]
struct SqlFilter {
    /// Filter variant tag matched in the SQL `case`.
    kind: &'static str,
    /// Target field ID when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    field_id: Option<FieldId>,
    /// Boolean value for `completed`, `is_empty`, or `checkbox`.
    #[serde(skip_serializing_if = "Option::is_none")]
    bool_val: Option<bool>,
    /// Escaped LIKE substring for `text_contains`.
    #[serde(skip_serializing_if = "Option::is_none")]
    text_val: Option<String>,
    /// Inclusive numeric minimum for `number_range`.
    #[serde(skip_serializing_if = "Option::is_none")]
    num_min: Option<f64>,
    /// Inclusive numeric maximum for `number_range`.
    #[serde(skip_serializing_if = "Option::is_none")]
    num_max: Option<f64>,
    /// Inclusive start date (`YYYY-MM-DD`) for `date_range`.
    #[serde(skip_serializing_if = "Option::is_none")]
    date_min: Option<Date>,
    /// Inclusive end date (`YYYY-MM-DD`) for `date_range`.
    #[serde(skip_serializing_if = "Option::is_none")]
    date_max: Option<Date>,
    /// Required member ID for `has_person`.
    #[serde(skip_serializing_if = "Option::is_none")]
    member_id: Option<MemberId>,
    /// Allowed option IDs for `has_option`.
    #[serde(skip_serializing_if = "Option::is_none")]
    option_ids: Option<Vec<OptionId>>,
}

/// Escapes SQL `ilike` wildcards (`\`, `%`, `_`) so user queries match literally.
fn escape_like(input: &str) -> String {
    input.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Converts a validated [`ItemFilter`] into a bound [`SqlFilter`].
fn to_sql_filter(filter: ItemFilter) -> SqlFilter {
    match filter {
        ItemFilter::Completed { value } => SqlFilter {
            kind: "completed",
            field_id: None,
            bool_val: Some(value),
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::IsEmpty { field, empty } => SqlFilter {
            kind: "is_empty",
            field_id: Some(field),
            bool_val: Some(empty),
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::TextContains { field, query } => SqlFilter {
            kind: "text_contains",
            field_id: Some(field),
            bool_val: None,
            text_val: Some(escape_like(&query)),
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::Checkbox { field, value } => SqlFilter {
            kind: "checkbox",
            field_id: Some(field),
            bool_val: Some(value),
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::NumberRange { field, min, max } => SqlFilter {
            kind: "number_range",
            field_id: Some(field),
            bool_val: None,
            text_val: None,
            num_min: min,
            num_max: max,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::DateRange { field, from, to } => SqlFilter {
            kind: "date_range",
            field_id: Some(field),
            bool_val: None,
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: from,
            date_max: to,
            member_id: None,
            option_ids: None,
        },
        ItemFilter::HasPerson { field, member } => SqlFilter {
            kind: "has_person",
            field_id: Some(field),
            bool_val: None,
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: Some(member),
            option_ids: None,
        },
        ItemFilter::HasOption { field, options } => SqlFilter {
            kind: "has_option",
            field_id: Some(field),
            bool_val: None,
            text_val: None,
            num_min: None,
            num_max: None,
            date_min: None,
            date_max: None,
            member_id: None,
            option_ids: Some(options),
        },
    }
}

/// Which static SQL sort family executes a given [`ItemSort`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortPlan {
    /// Manual ASCII fractional rank (`i.position`).
    Position,
    /// Case-insensitive title (`lower(i.title)`).
    Title,
    /// Item creation timestamp (`i.created_at`).
    CreatedAt,
    /// Item update timestamp (`i.updated_at`).
    UpdatedAt,
    /// Item completion flag (`i.completed_at is not null`).
    Completed,
    /// Text, long text, or link field value (lowercased, NULLs last).
    FieldText(FieldId),
    /// Person field first assignee's display name (lowercased, NULLs last).
    FieldPerson(FieldId),
    /// Number field value (NULLs last).
    FieldNumber(FieldId),
    /// Checkbox field value (NULLs last).
    FieldCheckbox(FieldId),
    /// Date field value (NULLs last).
    FieldDate(FieldId),
    /// Single-choice option display position (NULLs last).
    FieldChoice(FieldId),
}

impl SortPlan {
    /// Short tag stored in encoded cursors so a cursor from one sort cannot be reused on another.
    fn cursor_tag(self, dir: SortDirection) -> String {
        let d = match dir {
            SortDirection::Asc => 'a',
            SortDirection::Desc => 'd',
        };
        match self {
            Self::Position => format!("pos:{d}"),
            Self::Title => format!("title:{d}"),
            Self::CreatedAt => format!("created:{d}"),
            Self::UpdatedAt => format!("updated:{d}"),
            Self::Completed => format!("done:{d}"),
            Self::FieldText(f) => format!("ft:{f}:{d}"),
            Self::FieldPerson(f) => format!("fp:{f}:{d}"),
            Self::FieldNumber(f) => format!("fn:{f}:{d}"),
            Self::FieldCheckbox(f) => format!("fb:{f}:{d}"),
            Self::FieldDate(f) => format!("fd:{f}:{d}"),
            Self::FieldChoice(f) => format!("fc:{f}:{d}"),
        }
    }
}

/// Typed sort value captured from the last item of a page for keyset pagination.
#[derive(Clone, Debug)]
enum CursorVal {
    /// Null sort value (always sorted last).
    Null,
    /// String key (`position`, lowercased text, or lowercased display name).
    Text(String),
    /// Exact IEEE-754 `f64` number.
    Number(f64),
    /// Boolean value.
    Bool(bool),
    /// Calendar date.
    Date(Date),
    /// Microsecond timestamp.
    Timestamp(Timestamp),
    /// Integer option position.
    Int(i32),
}

/// Decoded keyset cursor for `lists.listItems`.
#[derive(Clone, Debug)]
struct ItemCursor {
    /// Sort value from the previous page's last row.
    val: CursorVal,
    /// Tie-breaking item ID from the previous page's last row.
    id: ListItemId,
}

impl ItemCursor {
    /// Encodes this cursor tagged with `plan` and `dir`.
    fn encode(&self, plan: SortPlan, dir: SortDirection) -> String {
        let tag = plan.cursor_tag(dir);
        let payload = match &self.val {
            CursorVal::Null => format!("{tag}|N|{}|", self.id),
            CursorVal::Text(s) => format!("{tag}|S|{}|{}", self.id, URL_SAFE_NO_PAD.encode(s.as_bytes())),
            CursorVal::Number(n) => format!("{tag}|F|{}|{:016x}", self.id, n.to_bits()),
            CursorVal::Bool(b) => format!("{tag}|B|{}|{}", self.id, if *b { '1' } else { '0' }),
            CursorVal::Date(d) => format!("{tag}|D|{}|{d}", self.id),
            CursorVal::Timestamp(t) => format!("{tag}|T|{}|{}", self.id, t.as_microsecond()),
            CursorVal::Int(i) => format!("{tag}|I|{}|{i}", self.id),
        };
        URL_SAFE_NO_PAD.encode(payload.as_bytes())
    }

    /// Decodes a cursor and verifies it matches `plan` and `dir`.
    fn decode(encoded: &str, plan: SortPlan, dir: SortDirection) -> Result<Self> {
        let bad = || Error::from(ApiError::invalid("That cursor isn't valid."));
        if encoded.len() > MAX_CURSOR_BYTES {
            return Err(bad());
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| bad())?;
        let text = String::from_utf8(bytes).map_err(|_| bad())?;
        let mut parts = text.splitn(4, '|');
        let tag = parts.next().ok_or_else(bad)?;
        let kind = parts.next().ok_or_else(bad)?;
        let id_str = parts.next().ok_or_else(bad)?;
        let raw_val = parts.next().ok_or_else(bad)?;
        if tag != plan.cursor_tag(dir) {
            return Err(bad());
        }
        let id: ListItemId = id_str.parse().map_err(|_| bad())?;
        let val = match kind {
            "N" if raw_val.is_empty() => CursorVal::Null,
            "S" => {
                let s_bytes = URL_SAFE_NO_PAD.decode(raw_val).map_err(|_| bad())?;
                CursorVal::Text(String::from_utf8(s_bytes).map_err(|_| bad())?)
            }
            "F" if raw_val.len() == 16 => {
                let bits = u64::from_str_radix(raw_val, 16).map_err(|_| bad())?;
                let num = f64::from_bits(bits);
                if !num.is_finite() {
                    return Err(bad());
                }
                CursorVal::Number(num)
            }
            "B" if raw_val == "0" => CursorVal::Bool(false),
            "B" if raw_val == "1" => CursorVal::Bool(true),
            "D" => CursorVal::Date(raw_val.parse::<Date>().map_err(|_| bad())?),
            "T" => {
                let micros: i64 = raw_val.parse().map_err(|_| bad())?;
                CursorVal::Timestamp(Timestamp::from_microsecond(micros).map_err(|_| bad())?)
            }
            "I" => CursorVal::Int(raw_val.parse::<i32>().map_err(|_| bad())?),
            _ => return Err(bad()),
        };
        Ok(Self { val, id })
    }
}

/// Resolves a validated [`ItemSort`] into its static SQL [`SortPlan`].
fn plan_sort(fields: &[Field], sort: ItemSort) -> Result<SortPlan> {
    Ok(match sort.target {
        SortTarget::Position => SortPlan::Position,
        SortTarget::Title => SortPlan::Title,
        SortTarget::CreatedAt => SortPlan::CreatedAt,
        SortTarget::UpdatedAt => SortPlan::UpdatedAt,
        SortTarget::Completed => SortPlan::Completed,
        SortTarget::Field { field } => {
            let Some(f) = fields.iter().find(|f| f.id == field) else {
                return Err(ApiError::invalid("The sort field doesn't exist on this list.").into());
            };
            match f.kind {
                FieldKind::Text | FieldKind::LongText | FieldKind::Link => SortPlan::FieldText(field),
                FieldKind::Person => SortPlan::FieldPerson(field),
                FieldKind::Number => SortPlan::FieldNumber(field),
                FieldKind::Checkbox => SortPlan::FieldCheckbox(field),
                FieldKind::Date => SortPlan::FieldDate(field),
                FieldKind::SingleChoice => SortPlan::FieldChoice(field),
                FieldKind::MultiChoice | FieldKind::File => {
                    return Err(ApiError::invalid("You can't sort by multiple-choice or file fields.").into());
                }
            }
        }
    })
}

/// Converts a board [`GroupFilter`] into an equivalent [`ItemFilter`] against `group_field`.
fn group_to_filter(fields: &[Field], group_field: FieldId, group: GroupFilter) -> Result<ItemFilter> {
    let Some(field) = fields.iter().find(|f| f.id == group_field) else {
        return Err(ApiError::invalid("That view's grouping field doesn't exist.").into());
    };
    match group {
        GroupFilter::Unassigned => Ok(ItemFilter::IsEmpty { field: group_field, empty: true }),
        GroupFilter::Option { option } => {
            if field.kind != FieldKind::SingleChoice {
                return Err(ApiError::invalid("Option groups only apply to boards grouped by a single-choice field.").into());
            }
            if !field.options.iter().any(|o| o.id == option) {
                return Err(ApiError::invalid("That option doesn't belong to the grouping field.").into());
            }
            Ok(ItemFilter::HasOption { field: group_field, options: vec![option] })
        }
        GroupFilter::Person { member } => {
            if field.kind != FieldKind::Person {
                return Err(ApiError::invalid("Person groups only apply to boards grouped by a person field.").into());
            }
            Ok(ItemFilter::HasPerson { field: group_field, member })
        }
    }
}

/// One row paired with an optional typed sort value returned by a static keyset-paged query.
#[derive(sqlx::FromRow)]
struct PagedRow<V> {
    /// Item columns.
    #[sqlx(flatten)]
    item: ItemRow,
    /// Sort value from the query (`None` when the sort field is unset).
    sort_val: Option<V>,
}

/// Handles `lists.listItems`, returning one keyset-paged slice with server-side filters and sort.
pub(super) async fn list_items(app: App, actor: Actor, req: ListItems) -> Result<ListItemsOutput> {
    let limit = i64::from(req.limit.clamp(1, MAX_ITEM_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_view(&mut tx, &actor, req.list).await?;

    if let Some(parent_id) = req.parent {
        let exists: bool = sqlx::query_scalar("select exists(select from list_items where workspace_id = $1 and list_id = $2 and id = $3)")
            .bind(actor.workspace)
            .bind(req.list)
            .bind(parent_id)
            .fetch_one(&mut *tx)
            .await?;
        if !exists {
            return Err(ApiError::not_found("The parent item doesn't exist.").into());
        }
    }

    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let list_fields = fields::fetch_fields(&mut tx, actor.workspace, req.list).await?;
    let view = match req.view {
        Some(vid) => Some(views::fetch_view(&mut tx, actor.workspace, req.list, vid).await?),
        None => None,
    };

    let raw_filters = match req.filters {
        Some(explicit) => explicit,
        None => view.as_ref().map_or_else(Vec::new, |v| v.filters.clone()),
    };
    let mut validated_filters = views::validate_filters(&list_fields, raw_filters)?;
    if let Some(group) = req.group {
        let Some(ref v) = view else {
            return Err(ApiError::invalid("Specify a board view to filter by group.").into());
        };
        let (ViewKind::Board, Some(group_field)) = (v.kind, v.group_by) else {
            return Err(ApiError::invalid("Group filtering only works on a board view.").into());
        };
        validated_filters.push(group_to_filter(&list_fields, group_field, group)?);
    }

    let sort = match req.sort {
        Some(explicit) => views::validate_sort(&list_fields, explicit)?,
        None => view.as_ref().and_then(|v| v.sort).unwrap_or_default(),
    };
    let plan = plan_sort(&list_fields, sort)?;
    let cursor = req.after.as_deref().map(|raw| ItemCursor::decode(raw, plan, sort.direction)).transpose()?;
    let sql_filters: Vec<SqlFilter> = validated_filters.into_iter().map(to_sql_filter).collect();

    let (mut rows, mut last_cursor) =
        fetch_paged_items(&mut tx, actor.workspace, req.list, req.parent, &sql_filters, plan, sort.direction, cursor, limit + 1).await?;

    let wanted = usize::try_from(limit).unwrap_or_default();
    let more = rows.len() > wanted;
    if more {
        rows.truncate(wanted);
        // Recompute the cursor from the actual last returned row (index `wanted - 1`).
        last_cursor.truncate(wanted);
    }
    let next = last_cursor.last().filter(|_| more).map(|c| c.encode(plan, sort.direction));

    let item_ids: Vec<ListItemId> = rows.iter().map(|r| r.id).collect();
    let mut values_map = fetch_values_map(&mut tx, actor.workspace, req.list, &list_fields, &item_ids).await?;
    tx.commit().await?;

    let items = rows
        .into_iter()
        .map(|row| {
            let id = row.id;
            row.into_item(values_map.remove(&id).unwrap_or_default())
        })
        .collect();
    Ok(ListItemsOutput { items, next, seq })
}

/// Dispatches to the static SQL query for `(plan, dir)` and returns `(rows, cursors_for_each_row)`.
#[expect(clippy::too_many_arguments, reason = "explicit bound parameters keep every SQL query static")]
async fn fetch_paged_items(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    parent_id: Option<ListItemId>,
    filters: &[SqlFilter],
    plan: SortPlan,
    dir: SortDirection,
    cursor: Option<ItemCursor>,
    limit: i64,
) -> Result<(Vec<ItemRow>, Vec<ItemCursor>)> {
    let has_cursor = cursor.is_some();
    let after_id = cursor.as_ref().map(|c| c.id);
    let after_is_null = matches!(cursor.as_ref().map(|c| &c.val), Some(CursorVal::Null));
    let filters_json = Json(filters);

    match plan {
        SortPlan::Position => {
            let after_pos = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Text(s)) => Some(s.as_str()),
                None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.position as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.position collate \"C\", i.id) > ($6 collate \"C\", $7))
                      order by i.position collate \"C\" asc, i.id asc
                      limit $8"
                ),
                SortDirection::Desc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.position as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.position collate \"C\", i.id) < ($6 collate \"C\", $7))
                      order by i.position collate \"C\" desc, i.id desc
                      limit $8"
                ),
            };
            let rows: Vec<PagedRow<String>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(has_cursor)
                .bind(after_pos)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_text_rows(rows))
        }
        SortPlan::Title => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Text(s)) => Some(s.as_str()),
                None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            lower(i.title) as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (lower(i.title), i.id) > ($6, $7))
                      order by lower(i.title) asc, i.id asc
                      limit $8"
                ),
                SortDirection::Desc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            lower(i.title) as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (lower(i.title), i.id) < ($6, $7))
                      order by lower(i.title) desc, i.id desc
                      limit $8"
                ),
            };
            let rows: Vec<PagedRow<String>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(has_cursor)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_text_rows(rows))
        }
        SortPlan::CreatedAt | SortPlan::UpdatedAt => {
            let after_ts = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Timestamp(t)) => Some(jiff_sqlx::Timestamp::from(*t)),
                None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match (plan, dir) {
                (SortPlan::CreatedAt, SortDirection::Asc) => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.created_at as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.created_at, i.id) > ($6, $7))
                      order by i.created_at asc, i.id asc
                      limit $8"
                ),
                (SortPlan::CreatedAt, SortDirection::Desc) => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.created_at as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.created_at, i.id) < ($6, $7))
                      order by i.created_at desc, i.id desc
                      limit $8"
                ),
                (SortPlan::UpdatedAt, SortDirection::Asc) => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.updated_at as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.updated_at, i.id) > ($6, $7))
                      order by i.updated_at asc, i.id asc
                      limit $8"
                ),
                _ => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            i.updated_at as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or (i.updated_at, i.id) < ($6, $7))
                      order by i.updated_at desc, i.id desc
                      limit $8"
                ),
            };
            let rows: Vec<PagedRow<jiff_sqlx::Timestamp>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(has_cursor)
                .bind(after_ts)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            let mut items = Vec::with_capacity(rows.len());
            let mut cursors = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row.item.id;
                let val = row.sort_val.map_or(CursorVal::Null, |t| CursorVal::Timestamp(t.to_jiff()));
                items.push(row.item);
                cursors.push(ItemCursor { val, id });
            }
            Ok((items, cursors))
        }
        SortPlan::Completed => {
            let after_bool = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Bool(b)) => Some(*b),
                None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            (i.completed_at is not null) as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or ((i.completed_at is not null), i.id) > ($6, $7))
                      order by (i.completed_at is not null) asc, i.id asc
                      limit $8"
                ),
                SortDirection::Desc => concat!(
                    "select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                            i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                            (i.completed_at is not null) as sort_val
                       from list_items i
                      where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " and (not $5 or ((i.completed_at is not null), i.id) < ($6, $7))
                      order by (i.completed_at is not null) desc, i.id desc
                      limit $8"
                ),
            };
            let rows: Vec<PagedRow<bool>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(has_cursor)
                .bind(after_bool)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_bool_rows(rows))
        }
        SortPlan::FieldText(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Text(s)) => Some(s.as_str()),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                lower(coalesce(sv.text_value, sv.link_label, sv.url_value)) as sort_val,
                                (coalesce(sv.text_value, sv.link_label, sv.url_value) is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                lower(coalesce(sv.text_value, sv.link_label, sv.url_value)) as sort_val,
                                (coalesce(sv.text_value, sv.link_label, sv.url_value) is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<String>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_text_rows(rows))
        }
        SortPlan::FieldPerson(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Text(s)) => Some(s.as_str()),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                lower(m.display_name) as sort_val,
                                (m.display_name is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                           left join members m on m.id = sv.member_ids[1] and m.workspace_id = i.workspace_id
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                lower(m.display_name) as sort_val,
                                (m.display_name is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                           left join members m on m.id = sv.member_ids[1] and m.workspace_id = i.workspace_id
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<String>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_text_rows(rows))
        }
        SortPlan::FieldNumber(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Number(n)) => Some(*n),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.number_value as sort_val,
                                (sv.number_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.number_value as sort_val,
                                (sv.number_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<f64>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            let mut items = Vec::with_capacity(rows.len());
            let mut cursors = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row.item.id;
                let val = row.sort_val.map_or(CursorVal::Null, CursorVal::Number);
                items.push(row.item);
                cursors.push(ItemCursor { val, id });
            }
            Ok((items, cursors))
        }
        SortPlan::FieldCheckbox(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Bool(b)) => Some(*b),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.bool_value as sort_val,
                                (sv.bool_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.bool_value as sort_val,
                                (sv.bool_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<bool>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            Ok(split_bool_rows(rows))
        }
        SortPlan::FieldDate(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Date(d)) => Some(jiff_sqlx::Date::from(*d)),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.date_value as sort_val,
                                (sv.date_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                sv.date_value as sort_val,
                                (sv.date_value is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<jiff_sqlx::Date>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            let mut items = Vec::with_capacity(rows.len());
            let mut cursors = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row.item.id;
                let val = row.sort_val.map_or(CursorVal::Null, |d| CursorVal::Date(d.to_jiff()));
                items.push(row.item);
                cursors.push(ItemCursor { val, id });
            }
            Ok((items, cursors))
        }
        SortPlan::FieldChoice(field_id) => {
            let after_val = match cursor.as_ref().map(|c| &c.val) {
                Some(CursorVal::Int(i)) => Some(*i),
                Some(CursorVal::Null) | None => None,
                _ => return Err(ApiError::invalid("That cursor isn't valid.").into()),
            };
            let sql = match dir {
                SortDirection::Asc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                opt.position as sort_val,
                                (opt.position is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                           left join list_field_options opt on opt.id = sv.option_id
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id > $9)
                         or (not $7 and (is_null or (sort_val, id) > ($8, $9)))
                      order by is_null asc, sort_val asc, id asc
                      limit $10"
                ),
                SortDirection::Desc => concat!(
                    "with ranked as (
                         select i.id, i.list_id, i.parent_id, i.title, i.position, i.completed_at, i.completed_by,
                                i.subitem_count, i.comment_count, i.created_by, i.created_at, i.updated_at,
                                opt.position as sort_val,
                                (opt.position is null) as is_null
                           from list_items i
                           left join list_item_values sv on sv.item_id = i.id and sv.field_id = $5
                           left join list_field_options opt on opt.id = sv.option_id
                          where i.workspace_id = $1 and i.list_id = $2 and i.parent_id is not distinct from $3 ",
                    item_filter_clause!(),
                    " )
                     select id, list_id, parent_id, title, position, completed_at, completed_by,
                            subitem_count, comment_count, created_by, created_at, updated_at, sort_val
                       from ranked
                      where not $6
                         or ($7 and is_null and id < $9)
                         or (not $7 and (is_null or (sort_val, id) < ($8, $9)))
                      order by is_null asc, sort_val desc, id desc
                      limit $10"
                ),
            };
            let rows: Vec<PagedRow<i32>> = sqlx::query_as(sql)
                .bind(workspace)
                .bind(list_id)
                .bind(parent_id)
                .bind(filters_json)
                .bind(field_id)
                .bind(has_cursor)
                .bind(after_is_null)
                .bind(after_val)
                .bind(after_id)
                .bind(limit)
                .fetch_all(db)
                .await?;
            let mut items = Vec::with_capacity(rows.len());
            let mut cursors = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row.item.id;
                let val = row.sort_val.map_or(CursorVal::Null, CursorVal::Int);
                items.push(row.item);
                cursors.push(ItemCursor { val, id });
            }
            Ok((items, cursors))
        }
    }
}

/// Splits [`PagedRow<String>`] rows into owned [`ItemRow`]s and matching [`ItemCursor`]s.
fn split_text_rows(rows: Vec<PagedRow<String>>) -> (Vec<ItemRow>, Vec<ItemCursor>) {
    let mut items = Vec::with_capacity(rows.len());
    let mut cursors = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.item.id;
        let val = row.sort_val.map_or(CursorVal::Null, CursorVal::Text);
        items.push(row.item);
        cursors.push(ItemCursor { val, id });
    }
    (items, cursors)
}

/// Splits [`PagedRow<bool>`] rows into owned [`ItemRow`]s and matching [`ItemCursor`]s.
fn split_bool_rows(rows: Vec<PagedRow<bool>>) -> (Vec<ItemRow>, Vec<ItemCursor>) {
    let mut items = Vec::with_capacity(rows.len());
    let mut cursors = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.item.id;
        let val = row.sort_val.map_or(CursorVal::Null, CursorVal::Bool);
        items.push(row.item);
        cursors.push(ItemCursor { val, id });
    }
    (items, cursors)
}
