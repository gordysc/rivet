//! Saved table and board views, filter and sort validation, duplication, and schema-delete cleanup.

use std::collections::{HashMap, HashSet};

use rivet_core::lists::{
    CreateView, DeleteView, Field, FieldKind, ItemFilter, ItemSort, ListView, MAX_FILTER_OPTIONS, MAX_FILTER_TEXT, MAX_VIEW_FILTERS,
    OptionalChange, SortTarget, UpdateView, ViewKind, check_view_name,
};
use rivet_core::{ApiError, Empty, Event, FieldId, ListId, ListViewId, MemberId, OptionId, WorkspaceId};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::lists::{FieldIdMap, OptionIdMap, fields, require_edit_structure};
use crate::{App, Result};

/// One row from `list_views`.
#[derive(Debug, sqlx::FromRow)]
struct ViewRow {
    /// View ID.
    id: ListViewId,
    /// Owning list ID.
    list_id: ListId,
    /// View tab name.
    name: String,
    /// Table or board layout.
    kind: ViewKind,
    /// Board grouping field, if `kind == ViewKind::Board`.
    group_by_field: Option<FieldId>,
    /// JSONB array of saved [`ItemFilter`] clauses.
    filters: Json<Vec<ItemFilter>>,
    /// Optional JSONB [`ItemSort`].
    sort: Option<Json<ItemSort>>,
    /// Ordered visible field IDs.
    visible_fields: Vec<FieldId>,
    /// Zero-based tab order.
    position: i32,
    /// Who created the view.
    created_by: MemberId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last update timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<ViewRow> for ListView {
    fn from(row: ViewRow) -> Self {
        Self {
            id: row.id,
            list: row.list_id,
            name: row.name,
            kind: row.kind,
            group_by: row.group_by_field,
            filters: row.filters.0,
            sort: row.sort.map(|s| s.0),
            visible_fields: row.visible_fields,
            position: u32::try_from(row.position).unwrap_or_default(),
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Fetches every saved view on `list_id` in display order.
///
/// # Errors
///
/// When the database query fails.
pub(super) async fn fetch_views(db: &mut PgConnection, workspace: WorkspaceId, list_id: ListId) -> Result<Vec<ListView>> {
    let rows: Vec<ViewRow> = sqlx::query_as(
        "select id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at
           from list_views
          where workspace_id = $1 and list_id = $2
          order by position asc, id asc",
    )
    .bind(workspace)
    .bind(list_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Fetches one saved view on `list_id`, returning `NotFound` if absent.
pub(super) async fn fetch_view(db: &mut PgConnection, workspace: WorkspaceId, list_id: ListId, view_id: ListViewId) -> Result<ListView> {
    let row: Option<ViewRow> = sqlx::query_as(
        "select id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at
           from list_views
          where workspace_id = $1 and list_id = $2 and id = $3",
    )
    .bind(workspace)
    .bind(list_id)
    .bind(view_id)
    .fetch_optional(db)
    .await?;
    Ok(row.ok_or_else(|| ApiError::not_found("That view doesn't exist."))?.into())
}

/// Validates a list of [`ItemFilter`] clauses against the fields on a list.
pub(super) fn validate_filters(fields: &[Field], filters: Vec<ItemFilter>) -> Result<Vec<ItemFilter>> {
    if filters.len() > MAX_VIEW_FILTERS {
        return Err(ApiError::invalid(format!("You can apply up to {MAX_VIEW_FILTERS} filters at once.")).into());
    }
    let by_id: HashMap<FieldId, &Field> = fields.iter().map(|f| (f.id, f)).collect();
    let mut out = Vec::with_capacity(filters.len());
    for filter in filters {
        match filter {
            ItemFilter::Completed { value } => out.push(ItemFilter::Completed { value }),
            ItemFilter::IsEmpty { field, empty } => {
                if !by_id.contains_key(&field) {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                }
                out.push(ItemFilter::IsEmpty { field, empty });
            }
            ItemFilter::TextContains { field, query } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if !matches!(f.kind, FieldKind::Text | FieldKind::LongText | FieldKind::Link) {
                    return Err(ApiError::invalid("Text filters only work on text, long text, or link fields.").into());
                }
                let trimmed = query.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::invalid("Enter text to filter by.").into());
                }
                if trimmed.chars().count() > MAX_FILTER_TEXT {
                    return Err(ApiError::invalid(format!("Filter text can be up to {MAX_FILTER_TEXT} characters.")).into());
                }
                if trimmed.chars().any(char::is_control) {
                    return Err(ApiError::invalid("Filter text must stay on one line.").into());
                }
                out.push(ItemFilter::TextContains { field, query: trimmed.to_owned() });
            }
            ItemFilter::Checkbox { field, value } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if f.kind != FieldKind::Checkbox {
                    return Err(ApiError::invalid("Checkbox filters only work on checkbox fields.").into());
                }
                out.push(ItemFilter::Checkbox { field, value });
            }
            ItemFilter::NumberRange { field, min, max } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if f.kind != FieldKind::Number {
                    return Err(ApiError::invalid("Number filters only work on number fields.").into());
                }
                if min.is_none() && max.is_none() {
                    return Err(ApiError::invalid("Set a minimum, a maximum, or both for a number filter.").into());
                }
                if min.is_some_and(|v| !v.is_finite()) || max.is_some_and(|v| !v.is_finite()) {
                    return Err(ApiError::invalid("Number filter bounds must be finite.").into());
                }
                if let (Some(lo), Some(hi)) = (min, max)
                    && lo > hi
                {
                    return Err(ApiError::invalid("The minimum number can't be greater than the maximum.").into());
                }
                out.push(ItemFilter::NumberRange { field, min, max });
            }
            ItemFilter::DateRange { field, from, to } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if f.kind != FieldKind::Date {
                    return Err(ApiError::invalid("Date filters only work on date fields.").into());
                }
                if from.is_none() && to.is_none() {
                    return Err(ApiError::invalid("Set a start date, an end date, or both for a date filter.").into());
                }
                if let (Some(lo), Some(hi)) = (from, to)
                    && lo > hi
                {
                    return Err(ApiError::invalid("The start date can't be after the end date.").into());
                }
                out.push(ItemFilter::DateRange { field, from, to });
            }
            ItemFilter::HasPerson { field, member } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if f.kind != FieldKind::Person {
                    return Err(ApiError::invalid("Person filters only work on person fields.").into());
                }
                out.push(ItemFilter::HasPerson { field, member });
            }
            ItemFilter::HasOption { field, options } => {
                let Some(f) = by_id.get(&field) else {
                    return Err(ApiError::invalid("A filter references a field that doesn't exist on this list.").into());
                };
                if !matches!(f.kind, FieldKind::SingleChoice | FieldKind::MultiChoice) {
                    return Err(ApiError::invalid("Option filters only work on choice fields.").into());
                }
                let mut seen = HashSet::with_capacity(options.len());
                let unique: Vec<OptionId> = options.into_iter().filter(|id| seen.insert(*id)).collect();
                if unique.is_empty() {
                    return Err(ApiError::invalid("Pick at least one option to filter by.").into());
                }
                if unique.len() > MAX_FILTER_OPTIONS {
                    return Err(ApiError::invalid(format!("You can filter by up to {MAX_FILTER_OPTIONS} options at once.")).into());
                }
                let valid: HashSet<OptionId> = f.options.iter().map(|o| o.id).collect();
                if unique.iter().any(|id| !valid.contains(id)) {
                    return Err(ApiError::invalid("A filter references an option that doesn't belong to that field.").into());
                }
                out.push(ItemFilter::HasOption { field, options: unique });
            }
        }
    }
    Ok(out)
}

/// Validates an [`ItemSort`] against `fields`, rejecting field types without a scalar sort order.
pub(super) fn validate_sort(fields: &[Field], sort: ItemSort) -> Result<ItemSort> {
    if let SortTarget::Field { field } = sort.target {
        let Some(f) = fields.iter().find(|f| f.id == field) else {
            return Err(ApiError::invalid("The sort field doesn't exist on this list.").into());
        };
        if matches!(f.kind, FieldKind::MultiChoice | FieldKind::File) {
            return Err(ApiError::invalid("You can't sort by multiple-choice or file fields.").into());
        }
    }
    Ok(sort)
}

/// Validates board/table grouping, filters, sort and visible fields together.
fn validate_view_parts(
    fields: &[Field],
    kind: ViewKind,
    group_by: Option<FieldId>,
    filters: Vec<ItemFilter>,
    sort: Option<ItemSort>,
    visible_fields: Vec<FieldId>,
) -> Result<(Option<FieldId>, Vec<ItemFilter>, Option<ItemSort>, Vec<FieldId>)> {
    match (kind, group_by) {
        (ViewKind::Table, Some(_)) => {
            return Err(ApiError::invalid("Table views can't set a grouping field.").into());
        }
        (ViewKind::Board, None) => {
            return Err(ApiError::invalid("Choose a single-choice or person field to group a board view.").into());
        }
        (ViewKind::Board, Some(field_id)) => {
            let Some(field) = fields.iter().find(|f| f.id == field_id) else {
                return Err(ApiError::invalid("That grouping field doesn't exist on this list.").into());
            };
            if !matches!(field.kind, FieldKind::SingleChoice | FieldKind::Person) {
                return Err(ApiError::invalid("Board views can only group by a single-choice or person field.").into());
            }
        }
        (ViewKind::Table, None) => {}
    }

    let filters = validate_filters(fields, filters)?;
    let sort = sort.map(|s| validate_sort(fields, s)).transpose()?;

    let valid_fields: HashSet<FieldId> = fields.iter().map(|f| f.id).collect();
    let mut seen = HashSet::with_capacity(visible_fields.len());
    let mut clean_visible = Vec::with_capacity(visible_fields.len());
    for id in visible_fields {
        if !valid_fields.contains(&id) {
            return Err(ApiError::invalid("A visible field doesn't exist on this list.").into());
        }
        if seen.insert(id) {
            clean_visible.push(id);
        }
    }
    Ok((group_by, filters, sort, clean_visible))
}

/// Copies saved views from `source_list` into `dest_list`, remapping all field and option IDs.
#[expect(clippy::too_many_arguments, reason = "explicit duplication inputs avoid a one-off wrapper struct")]
pub(super) async fn duplicate_views(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    source_list: ListId,
    dest_list: ListId,
    creator: MemberId,
    field_map: &FieldIdMap,
    option_map: &OptionIdMap,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<Vec<ListView>> {
    let source = fetch_views(db, workspace, source_list).await?;
    let mut copied = Vec::with_capacity(source.len());
    for view in source {
        let new_id = ListViewId::new();
        let group_by = view.group_by.and_then(|fid| field_map.get(&fid).copied());
        let kind = if group_by.is_some() { ViewKind::Board } else { ViewKind::Table };
        let filters: Vec<ItemFilter> = view.filters.into_iter().filter_map(|f| remap_filter(f, field_map, option_map)).collect();
        let sort = view.sort.and_then(|s| match s.target {
            SortTarget::Field { field } => field_map
                .get(&field)
                .copied()
                .map(|mapped| ItemSort { target: SortTarget::Field { field: mapped }, direction: s.direction }),
            other => Some(ItemSort { target: other, direction: s.direction }),
        });
        let visible_fields: Vec<FieldId> = view.visible_fields.into_iter().filter_map(|fid| field_map.get(&fid).copied()).collect();
        let pos = i32::try_from(view.position).unwrap_or(i32::MAX);
        sqlx::query(
            "insert into list_views (
                 id, workspace_id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at
             )
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)",
        )
        .bind(new_id)
        .bind(workspace)
        .bind(dest_list)
        .bind(&view.name)
        .bind(kind)
        .bind(group_by)
        .bind(Json(&filters))
        .bind(sort.map(Json))
        .bind(&visible_fields)
        .bind(pos)
        .bind(creator)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
        copied.push(ListView {
            id: new_id,
            list: dest_list,
            name: view.name,
            kind,
            group_by,
            filters,
            sort,
            visible_fields,
            position: view.position,
            created_by: creator,
            created_at: now_sql.to_jiff(),
            updated_at: now_sql.to_jiff(),
        });
    }
    Ok(copied)
}

/// Remaps one [`ItemFilter`]'s field and option IDs during list duplication.
fn remap_filter(filter: ItemFilter, field_map: &FieldIdMap, option_map: &OptionIdMap) -> Option<ItemFilter> {
    match filter {
        ItemFilter::Completed { value } => Some(ItemFilter::Completed { value }),
        ItemFilter::IsEmpty { field, empty } => Some(ItemFilter::IsEmpty { field: *field_map.get(&field)?, empty }),
        ItemFilter::TextContains { field, query } => Some(ItemFilter::TextContains { field: *field_map.get(&field)?, query }),
        ItemFilter::Checkbox { field, value } => Some(ItemFilter::Checkbox { field: *field_map.get(&field)?, value }),
        ItemFilter::NumberRange { field, min, max } => Some(ItemFilter::NumberRange { field: *field_map.get(&field)?, min, max }),
        ItemFilter::DateRange { field, from, to } => Some(ItemFilter::DateRange { field: *field_map.get(&field)?, from, to }),
        ItemFilter::HasPerson { field, member } => Some(ItemFilter::HasPerson { field: *field_map.get(&field)?, member }),
        ItemFilter::HasOption { field, options } => {
            let new_field = *field_map.get(&field)?;
            let new_opts: Vec<OptionId> = options.into_iter().filter_map(|id| option_map.get(&id).copied()).collect();
            (!new_opts.is_empty()).then_some(ItemFilter::HasOption { field: new_field, options: new_opts })
        }
    }
}

/// Removes references to `deleted_field` from every saved view on `list_id`.
///
/// A board view grouped by `deleted_field` falls back to [`ViewKind::Table`] with `group_by = None`.
/// Returns `true` when at least one view row was modified.
pub(super) async fn cleanup_views_on_field_deleted(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    deleted_field: FieldId,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<bool> {
    let existing = fetch_views(db, workspace, list_id).await?;
    let mut changed = false;
    for view in existing {
        let mut next_kind = view.kind;
        let mut next_group = view.group_by;
        if next_group == Some(deleted_field) {
            next_kind = ViewKind::Table;
            next_group = None;
        }
        let next_filters: Vec<ItemFilter> = view.filters.iter().filter(|f| filter_field(f) != Some(deleted_field)).cloned().collect();
        let next_sort = match view.sort {
            Some(s) if s.target == SortTarget::Field { field: deleted_field } => None,
            other => other,
        };
        let next_visible: Vec<FieldId> = view.visible_fields.iter().copied().filter(|&id| id != deleted_field).collect();

        if next_kind != view.kind
            || next_group != view.group_by
            || next_filters != view.filters
            || next_sort != view.sort
            || next_visible != view.visible_fields
        {
            changed = true;
            sqlx::query(
                "update list_views
                    set kind = $4, group_by_field = $5, filters = $6, sort = $7, visible_fields = $8, updated_at = $9
                  where workspace_id = $1 and list_id = $2 and id = $3",
            )
            .bind(workspace)
            .bind(list_id)
            .bind(view.id)
            .bind(next_kind)
            .bind(next_group)
            .bind(Json(&next_filters))
            .bind(next_sort.map(Json))
            .bind(&next_visible)
            .bind(now_sql)
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(changed)
}

/// Removes references to `deleted_option` from every saved view filter on `list_id`.
///
/// Returns `true` when at least one view row was modified.
pub(super) async fn cleanup_views_on_option_deleted(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    field_id: FieldId,
    deleted_option: OptionId,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<bool> {
    let existing = fetch_views(db, workspace, list_id).await?;
    let mut changed = false;
    for view in existing {
        let mut next_filters = Vec::with_capacity(view.filters.len());
        let mut modified = false;
        for filter in &view.filters {
            match filter {
                ItemFilter::HasOption { field, options } if *field == field_id && options.contains(&deleted_option) => {
                    modified = true;
                    let remaining: Vec<OptionId> = options.iter().copied().filter(|&o| o != deleted_option).collect();
                    if !remaining.is_empty() {
                        next_filters.push(ItemFilter::HasOption { field: *field, options: remaining });
                    }
                }
                other => next_filters.push(other.clone()),
            }
        }
        if modified {
            changed = true;
            sqlx::query("update list_views set filters = $4, updated_at = $5 where workspace_id = $1 and list_id = $2 and id = $3")
                .bind(workspace)
                .bind(list_id)
                .bind(view.id)
                .bind(Json(&next_filters))
                .bind(now_sql)
                .execute(&mut *db)
                .await?;
        }
    }
    Ok(changed)
}

/// Returns the [`FieldId`] targeted by `filter`, or `None` for item-level filters.
fn filter_field(filter: &ItemFilter) -> Option<FieldId> {
    match filter {
        ItemFilter::Completed { .. } => None,
        ItemFilter::IsEmpty { field, .. }
        | ItemFilter::TextContains { field, .. }
        | ItemFilter::Checkbox { field, .. }
        | ItemFilter::NumberRange { field, .. }
        | ItemFilter::DateRange { field, .. }
        | ItemFilter::HasPerson { field, .. }
        | ItemFilter::HasOption { field, .. } => Some(*field),
    }
}

/// Handles `lists.createView`, creating a saved table or board view on a list.
pub(super) async fn create_view(app: App, actor: Actor, req: CreateView) -> Result<ListView> {
    let name = check_view_name(&req.name)?.to_owned();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let (count, next_pos): (i64, i32) =
        sqlx::query_as("select count(*), coalesce(max(position) + 1, 0) from list_views where workspace_id = $1 and list_id = $2")
            .bind(actor.workspace)
            .bind(req.list)
            .fetch_one(change.db())
            .await?;
    if count >= i64::try_from(app.list_limits.views_per_list).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A list can have up to {} views.", app.list_limits.views_per_list)).into());
    }

    let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
    let (group_by, filters, sort, visible_fields) =
        validate_view_parts(&list_fields, req.kind, req.group_by, req.filters, req.sort, req.visible_fields)?;

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let view_id = ListViewId::new();
    let row: ViewRow = sqlx::query_as(
        "insert into list_views (
             id, workspace_id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)
         returning id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at",
    )
    .bind(view_id)
    .bind(actor.workspace)
    .bind(req.list)
    .bind(&name)
    .bind(req.kind)
    .bind(group_by)
    .bind(Json(&filters))
    .bind(sort.map(Json))
    .bind(&visible_fields)
    .bind(next_pos)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let view: ListView = row.into();
    let all_views = fetch_views(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListViewsUpdated { list: req.list, views: all_views }).await?;
    change.commit().await?;
    Ok(view)
}

/// Handles `lists.updateView`, updating a saved view's layout, grouping, filters, sort or columns.
pub(super) async fn update_view(app: App, actor: Actor, req: UpdateView) -> Result<ListView> {
    let name = req.name.as_deref().map(check_view_name).transpose()?.map(str::to_owned);
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let before = fetch_view(change.db(), actor.workspace, req.list, req.view).await?;
    let next_name = name.unwrap_or_else(|| before.name.clone());
    let next_kind = req.kind.unwrap_or(before.kind);
    let next_group = match req.group_by {
        OptionalChange::Keep => {
            if next_kind == ViewKind::Table {
                None
            } else {
                before.group_by
            }
        }
        OptionalChange::Set(fid) => Some(fid),
        OptionalChange::Clear => None,
    };
    let next_filters = req.filters.unwrap_or_else(|| before.filters.clone());
    let next_sort = match req.sort {
        OptionalChange::Keep => before.sort,
        OptionalChange::Set(s) => Some(s),
        OptionalChange::Clear => None,
    };
    let next_visible = req.visible_fields.unwrap_or_else(|| before.visible_fields.clone());

    let list_fields = fields::fetch_fields(change.db(), actor.workspace, req.list).await?;
    let (group_by, filters, sort, visible_fields) =
        validate_view_parts(&list_fields, next_kind, next_group, next_filters, next_sort, next_visible)?;

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let row: ViewRow = sqlx::query_as(
        "update list_views
            set name = $4, kind = $5, group_by_field = $6, filters = $7, sort = $8, visible_fields = $9, updated_at = $10
          where workspace_id = $1 and list_id = $2 and id = $3
         returning id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.view)
    .bind(&next_name)
    .bind(next_kind)
    .bind(group_by)
    .bind(Json(&filters))
    .bind(sort.map(Json))
    .bind(&visible_fields)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let view: ListView = row.into();
    let all_views = fetch_views(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListViewsUpdated { list: req.list, views: all_views }).await?;
    change.commit().await?;
    Ok(view)
}

/// Handles `lists.deleteView`, removing a saved view and compacting remaining tab positions.
pub(super) async fn delete_view(app: App, actor: Actor, req: DeleteView) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let pos: Option<i32> = sqlx::query_scalar("select position from list_views where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.view)
        .fetch_optional(change.db())
        .await?;
    let Some(pos) = pos else {
        return Err(ApiError::not_found("That view doesn't exist.").into());
    };

    sqlx::query("delete from list_views where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.view)
        .execute(change.db())
        .await?;
    sqlx::query("update list_views set position = position - 1 where workspace_id = $1 and list_id = $2 and position > $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(pos)
        .execute(change.db())
        .await?;

    let all_views = fetch_views(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListViewsUpdated { list: req.list, views: all_views }).await?;
    change.commit().await?;
    Ok(Empty {})
}
