//! Typed fields, choice options, template seeding, duplication, and server-side value validation.

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::Timestamp;
use rivet_core::lists::{
    AddField, AddOption, ChoiceOption, DeleteField, DeleteOption, Field, FieldKind, FieldValue, ListTemplate, ListView,
    MAX_VALUES_PER_UPDATE, OptionColor, ReorderFields, ReorderOptions, UpdateField, UpdateOption, ViewKind, check_field_name,
    check_option_name, normalize_field_value,
};
use rivet_core::{ApiError, Empty, Event, FieldId, FileId, ListId, ListViewId, MemberId, OptionId, WorkspaceId};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::lists::{FieldIdMap, OptionIdMap, require_edit_structure, views};
use crate::{App, Result, files, members};

/// One row from `list_fields`.
#[derive(Debug, sqlx::FromRow)]
struct FieldRow {
    /// Field ID.
    id: FieldId,
    /// Owning list ID.
    list_id: ListId,
    /// Column name.
    name: String,
    /// Immutable field type.
    kind: FieldKind,
    /// Whether a `person` field accepts multiple members.
    allow_multiple: bool,
    /// Zero-based display order.
    position: i32,
}

/// One row from `list_field_options`.
#[derive(Debug, sqlx::FromRow)]
struct OptionRow {
    /// Option ID.
    id: OptionId,
    /// Owning choice field ID.
    field_id: FieldId,
    /// Option display name.
    name: String,
    /// Badge colour name.
    color: OptionColor,
    /// Zero-based display order inside the field.
    position: i32,
}

impl From<OptionRow> for ChoiceOption {
    fn from(row: OptionRow) -> Self {
        Self { id: row.id, name: row.name, color: row.color, position: u32::try_from(row.position).unwrap_or_default() }
    }
}

/// Fetches every typed field (with its choice options in display order) for `list_id`.
///
/// # Errors
///
/// When the database query fails.
pub(super) async fn fetch_fields(db: &mut PgConnection, workspace: WorkspaceId, list_id: ListId) -> Result<Vec<Field>> {
    let field_rows: Vec<FieldRow> = sqlx::query_as(
        "select id, list_id, name, kind, allow_multiple, position
           from list_fields
          where workspace_id = $1 and list_id = $2
          order by position asc, id asc",
    )
    .bind(workspace)
    .bind(list_id)
    .fetch_all(&mut *db)
    .await?;

    let option_rows: Vec<OptionRow> = sqlx::query_as(
        "select id, field_id, name, color, position
           from list_field_options
          where workspace_id = $1 and list_id = $2
          order by field_id asc, position asc, id asc",
    )
    .bind(workspace)
    .bind(list_id)
    .fetch_all(&mut *db)
    .await?;

    let mut by_field: HashMap<FieldId, Vec<ChoiceOption>> = HashMap::new();
    for opt in option_rows {
        by_field.entry(opt.field_id).or_default().push(opt.into());
    }

    Ok(field_rows
        .into_iter()
        .map(|row| Field {
            id: row.id,
            list: row.list_id,
            name: row.name,
            kind: row.kind,
            allow_multiple: row.allow_multiple,
            position: u32::try_from(row.position).unwrap_or_default(),
            options: by_field.remove(&row.id).unwrap_or_default(),
        })
        .collect())
}

/// Seeds starter fields, options and default views for a newly created list from `template`.
pub(super) async fn insert_template_schema(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    list_id: ListId,
    creator: MemberId,
    template: &ListTemplate,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<(Vec<Field>, Vec<ListView>)> {
    let mut created_fields = Vec::with_capacity(template.fields.len());
    for (idx, spec) in template.fields.iter().enumerate() {
        let field_id = FieldId::new();
        let pos = i32::try_from(idx).unwrap_or(i32::MAX);
        sqlx::query(
            "insert into list_fields (id, workspace_id, list_id, name, kind, allow_multiple, position, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(field_id)
        .bind(workspace)
        .bind(list_id)
        .bind(&spec.name)
        .bind(spec.kind)
        .bind(spec.allow_multiple)
        .bind(pos)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;

        let mut opts = Vec::with_capacity(spec.options.len());
        for (opt_idx, opt_spec) in spec.options.iter().enumerate() {
            let opt_id = OptionId::new();
            let opt_pos = i32::try_from(opt_idx).unwrap_or(i32::MAX);
            sqlx::query(
                "insert into list_field_options (id, workspace_id, list_id, field_id, name, color, position, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
            )
            .bind(opt_id)
            .bind(workspace)
            .bind(list_id)
            .bind(field_id)
            .bind(&opt_spec.name)
            .bind(opt_spec.color)
            .bind(opt_pos)
            .bind(now_sql)
            .execute(&mut *db)
            .await?;
            opts.push(ChoiceOption {
                id: opt_id,
                name: opt_spec.name.clone(),
                color: opt_spec.color,
                position: u32::try_from(opt_idx).unwrap_or_default(),
            });
        }
        created_fields.push(Field {
            id: field_id,
            list: list_id,
            name: spec.name.clone(),
            kind: spec.kind,
            allow_multiple: spec.allow_multiple,
            position: u32::try_from(idx).unwrap_or_default(),
            options: opts,
        });
    }

    let mut created_views = Vec::with_capacity(template.views.len());
    for (idx, view_spec) in template.views.iter().enumerate() {
        let view_id = ListViewId::new();
        let pos = i32::try_from(idx).unwrap_or(i32::MAX);
        let group_by = match view_spec.kind {
            ViewKind::Board => view_spec.group_by_field_index.and_then(|i| created_fields.get(i)).map(|f| f.id),
            ViewKind::Table => None,
        };
        let empty_filters: Vec<rivet_core::lists::ItemFilter> = Vec::new();
        let visible_fields: Vec<FieldId> = Vec::new();
        sqlx::query(
            "insert into list_views (
                 id, workspace_id, list_id, name, kind, group_by_field, filters, sort, visible_fields, position, created_by, created_at, updated_at
             )
             values ($1, $2, $3, $4, $5, $6, $7, null, $8, $9, $10, $11, $11)",
        )
        .bind(view_id)
        .bind(workspace)
        .bind(list_id)
        .bind(&view_spec.name)
        .bind(view_spec.kind)
        .bind(group_by)
        .bind(Json(&empty_filters))
        .bind(&visible_fields)
        .bind(pos)
        .bind(creator)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
        created_views.push(ListView {
            id: view_id,
            list: list_id,
            name: view_spec.name.clone(),
            kind: view_spec.kind,
            group_by,
            filters: Vec::new(),
            sort: None,
            visible_fields: Vec::new(),
            position: u32::try_from(idx).unwrap_or_default(),
            created_by: creator,
            created_at: now_sql.to_jiff(),
            updated_at: now_sql.to_jiff(),
        });
    }

    Ok((created_fields, created_views))
}

/// Copies all fields and options from `source_list` into `dest_list`, returning old-to-new ID maps
/// and the copied [`Field`] definitions.
pub(super) async fn duplicate_fields(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    source_list: ListId,
    dest_list: ListId,
    now_sql: jiff_sqlx::Timestamp,
) -> Result<(FieldIdMap, OptionIdMap, Vec<Field>)> {
    let source = fetch_fields(db, workspace, source_list).await?;
    let mut field_map = HashMap::with_capacity(source.len());
    let mut option_map = HashMap::new();
    let mut copied = Vec::with_capacity(source.len());

    for field in source {
        let new_field_id = FieldId::new();
        field_map.insert(field.id, new_field_id);
        let pos = i32::try_from(field.position).unwrap_or(i32::MAX);
        sqlx::query(
            "insert into list_fields (id, workspace_id, list_id, name, kind, allow_multiple, position, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(new_field_id)
        .bind(workspace)
        .bind(dest_list)
        .bind(&field.name)
        .bind(field.kind)
        .bind(field.allow_multiple)
        .bind(pos)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;

        let mut new_opts = Vec::with_capacity(field.options.len());
        for opt in field.options {
            let new_opt_id = OptionId::new();
            option_map.insert(opt.id, new_opt_id);
            let opt_pos = i32::try_from(opt.position).unwrap_or(i32::MAX);
            sqlx::query(
                "insert into list_field_options (id, workspace_id, list_id, field_id, name, color, position, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
            )
            .bind(new_opt_id)
            .bind(workspace)
            .bind(dest_list)
            .bind(new_field_id)
            .bind(&opt.name)
            .bind(opt.color)
            .bind(opt_pos)
            .bind(now_sql)
            .execute(&mut *db)
            .await?;
            new_opts.push(ChoiceOption { id: new_opt_id, name: opt.name, color: opt.color, position: opt.position });
        }
        copied.push(Field {
            id: new_field_id,
            list: dest_list,
            name: field.name,
            kind: field.kind,
            allow_multiple: field.allow_multiple,
            position: field.position,
            options: new_opts,
        });
    }

    Ok((field_map, option_map, copied))
}

/// Validates and normalizes a map of partial field changes against `fields` plus live database
/// checks for workspace members (`Person`) and readable files (`File`).
///
/// Returns a map where `Some(value)` means upsert that normalized value and `None` means clear the
/// cell.
pub(super) async fn validate_values(
    db: &mut PgConnection,
    actor: &Actor,
    fields: &[Field],
    input: BTreeMap<FieldId, Option<FieldValue>>,
    now: Timestamp,
) -> Result<BTreeMap<FieldId, Option<FieldValue>>> {
    if input.len() > MAX_VALUES_PER_UPDATE {
        return Err(ApiError::invalid(format!("You can update up to {MAX_VALUES_PER_UPDATE} fields at once.")).into());
    }
    let by_id: HashMap<FieldId, &Field> = fields.iter().map(|f| (f.id, f)).collect();
    let mut normalized = BTreeMap::new();
    let mut all_people: Vec<MemberId> = Vec::new();
    let mut all_files: Vec<FileId> = Vec::new();

    for (field_id, opt_value) in input {
        let Some(field) = by_id.get(&field_id) else {
            return Err(ApiError::not_found("One of those fields doesn't exist on this list.").into());
        };
        let clean = match opt_value {
            None => None,
            Some(raw) => normalize_field_value(field, raw)?,
        };
        if let Some(FieldValue::Person(ref ids)) = clean {
            all_people.extend(ids.iter().copied());
        }
        if let Some(FieldValue::File(file_id)) = clean {
            all_files.push(file_id);
        }
        normalized.insert(field_id, clean);
    }

    if !all_people.is_empty() {
        all_people.sort_unstable();
        all_people.dedup();
        if !members::all_visible(db, actor, &all_people).await? {
            return Err(ApiError::not_found("Someone you chose isn't an active member of this workspace.").into());
        }
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let valid_count: i64 = sqlx::query_scalar(
            "select count(*) from members
              where workspace_id = $1
                and id = any($2)
                and not is_bot
                and deactivated_at is null
                and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
        )
        .bind(actor.workspace)
        .bind(&all_people)
        .bind(now_sql)
        .fetch_one(&mut *db)
        .await?;
        if usize::try_from(valid_count) != Ok(all_people.len()) {
            return Err(ApiError::invalid("You can only assign active workspace members.").into());
        }
    }

    if !all_files.is_empty() {
        all_files.sort_unstable();
        all_files.dedup();
        for file_id in all_files {
            // Reuses the file module's exact workspace and readability check.
            files::load_readable_in(db, actor, file_id).await?;
        }
    }

    Ok(normalized)
}

/// Handles `lists.addField`, appending a new typed field (and optional initial choices).
pub(super) async fn add_field(app: App, actor: Actor, req: AddField) -> Result<Field> {
    let name = check_field_name(&req.name)?.to_owned();
    if req.allow_multiple && req.kind != FieldKind::Person {
        return Err(ApiError::invalid("Only person fields can allow multiple selections.").into());
    }
    let is_choice = matches!(req.kind, FieldKind::SingleChoice | FieldKind::MultiChoice);
    if !req.options.is_empty() && !is_choice {
        return Err(ApiError::invalid("Only choice fields can have options.").into());
    }
    if req.options.len() > app.list_limits.options_per_field {
        return Err(ApiError::invalid(format!("A choice field can have up to {} options.", app.list_limits.options_per_field)).into());
    }
    let mut clean_opts = Vec::with_capacity(req.options.len());
    for opt in &req.options {
        clean_opts.push((check_option_name(&opt.name)?.to_owned(), opt.color));
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let (count, next_pos): (i64, i32) =
        sqlx::query_as("select count(*), coalesce(max(position) + 1, 0) from list_fields where workspace_id = $1 and list_id = $2")
            .bind(actor.workspace)
            .bind(req.list)
            .fetch_one(change.db())
            .await?;
    if count >= i64::try_from(app.list_limits.fields_per_list).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A list can have up to {} fields.", app.list_limits.fields_per_list)).into());
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let field_id = FieldId::new();
    sqlx::query(
        "insert into list_fields (id, workspace_id, list_id, name, kind, allow_multiple, position, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(field_id)
    .bind(actor.workspace)
    .bind(req.list)
    .bind(&name)
    .bind(req.kind)
    .bind(req.allow_multiple)
    .bind(next_pos)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    let mut options = Vec::with_capacity(clean_opts.len());
    for (idx, (opt_name, color)) in clean_opts.into_iter().enumerate() {
        let opt_id = OptionId::new();
        let pos = i32::try_from(idx).unwrap_or(i32::MAX);
        sqlx::query(
            "insert into list_field_options (id, workspace_id, list_id, field_id, name, color, position, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(opt_id)
        .bind(actor.workspace)
        .bind(req.list)
        .bind(field_id)
        .bind(&opt_name)
        .bind(color)
        .bind(pos)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        options.push(ChoiceOption { id: opt_id, name: opt_name, color, position: u32::try_from(idx).unwrap_or_default() });
    }

    let created = Field {
        id: field_id,
        list: req.list,
        name,
        kind: req.kind,
        allow_multiple: req.allow_multiple,
        position: u32::try_from(next_pos).unwrap_or_default(),
        options,
    };
    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    change.commit().await?;
    Ok(created)
}

/// Handles `lists.updateField`, renaming an existing field while keeping its type immutable.
pub(super) async fn update_field(app: App, actor: Actor, req: UpdateField) -> Result<Field> {
    let name = check_field_name(&req.name)?.to_owned();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let updated = sqlx::query("update list_fields set name = $4, updated_at = $5 where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .bind(&name)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::not_found("That field doesn't exist.").into());
    }

    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    let field = all_fields.iter().find(|f| f.id == req.field).cloned().ok_or_else(|| ApiError::not_found("That field doesn't exist."))?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    change.commit().await?;
    Ok(field)
}

/// Handles `lists.reorderFields`, updating every field's zero-based position in one transaction.
pub(super) async fn reorder_fields(app: App, actor: Actor, req: ReorderFields) -> Result<Vec<Field>> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let existing: Vec<FieldId> =
        sqlx::query_scalar("select id from list_fields where workspace_id = $1 and list_id = $2 order by position asc")
            .bind(actor.workspace)
            .bind(req.list)
            .fetch_all(change.db())
            .await?;
    let expected: HashSet<FieldId> = existing.iter().copied().collect();
    let provided: HashSet<FieldId> = req.order.iter().copied().collect();
    if req.order.len() != existing.len() || provided != expected {
        return Err(ApiError::invalid("Provide every field on the list once to reorder them.").into());
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    for (idx, field_id) in req.order.iter().enumerate() {
        let pos = i32::try_from(idx).unwrap_or(i32::MAX);
        sqlx::query("update list_fields set position = $4, updated_at = $5 where workspace_id = $1 and list_id = $2 and id = $3")
            .bind(actor.workspace)
            .bind(req.list)
            .bind(field_id)
            .bind(pos)
            .bind(now_sql)
            .execute(change.db())
            .await?;
    }

    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields.clone() }).await?;
    change.commit().await?;
    Ok(all_fields)
}

/// Handles `lists.deleteField`, safely removing the field, its item values, and view references.
pub(super) async fn delete_field(app: App, actor: Actor, req: DeleteField) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;

    let pos: Option<i32> = sqlx::query_scalar("select position from list_fields where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .fetch_optional(change.db())
        .await?;
    let Some(pos) = pos else {
        return Err(ApiError::not_found("That field doesn't exist.").into());
    };

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    // Clean up saved views first so no board view still references this field when it is deleted.
    let views_changed = views::cleanup_views_on_field_deleted(change.db(), actor.workspace, req.list, req.field, now_sql).await?;

    // Cascades to `list_field_options` and `list_item_values` for this field.
    sqlx::query("delete from list_fields where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .execute(change.db())
        .await?;
    sqlx::query("update list_fields set position = position - 1 where workspace_id = $1 and list_id = $2 and position > $3")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(pos)
        .execute(change.db())
        .await?;

    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    if views_changed {
        let all_views = views::fetch_views(change.db(), actor.workspace, req.list).await?;
        change.log(Audience::List(req.list), &Event::ListViewsUpdated { list: req.list, views: all_views }).await?;
    }
    change.commit().await?;
    Ok(Empty {})
}

/// Ensures `field` exists on `list` in `workspace` and is a choice field, returning its [`FieldKind`].
async fn require_choice_field(db: &mut PgConnection, workspace: WorkspaceId, list: ListId, field: FieldId) -> Result<FieldKind> {
    let kind: Option<FieldKind> = sqlx::query_scalar("select kind from list_fields where workspace_id = $1 and list_id = $2 and id = $3")
        .bind(workspace)
        .bind(list)
        .bind(field)
        .fetch_optional(db)
        .await?;
    let Some(kind) = kind else {
        return Err(ApiError::not_found("That field doesn't exist.").into());
    };
    if !matches!(kind, FieldKind::SingleChoice | FieldKind::MultiChoice) {
        return Err(ApiError::invalid("Only choice fields have options.").into());
    }
    Ok(kind)
}

/// Handles `lists.addOption`, appending a new option to a choice field.
pub(super) async fn add_option(app: App, actor: Actor, req: AddOption) -> Result<ChoiceOption> {
    let name = check_option_name(&req.name)?.to_owned();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;
    require_choice_field(change.db(), actor.workspace, req.list, req.field).await?;

    let (count, next_pos): (i64, i32) = sqlx::query_as(
        "select count(*), coalesce(max(position) + 1, 0) from list_field_options where workspace_id = $1 and list_id = $2 and field_id = $3",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .fetch_one(change.db())
    .await?;
    if count >= i64::try_from(app.list_limits.options_per_field).unwrap_or(i64::MAX) {
        return Err(ApiError::invalid(format!("A choice field can have up to {} options.", app.list_limits.options_per_field)).into());
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let opt_id = OptionId::new();
    sqlx::query(
        "insert into list_field_options (id, workspace_id, list_id, field_id, name, color, position, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(opt_id)
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .bind(&name)
    .bind(req.color)
    .bind(next_pos)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    let option = ChoiceOption { id: opt_id, name, color: req.color, position: u32::try_from(next_pos).unwrap_or_default() };
    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    change.commit().await?;
    Ok(option)
}

/// Handles `lists.updateOption`, renaming or recolouring a choice option.
pub(super) async fn update_option(app: App, actor: Actor, req: UpdateOption) -> Result<ChoiceOption> {
    let name = req.name.as_deref().map(check_option_name).transpose()?.map(str::to_owned);
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;
    require_choice_field(change.db(), actor.workspace, req.list, req.field).await?;

    let existing: Option<OptionRow> = sqlx::query_as(
        "select id, field_id, name, color, position
           from list_field_options
          where workspace_id = $1 and list_id = $2 and field_id = $3 and id = $4",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .bind(req.option)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("That option doesn't exist.").into());
    };

    let next_name = name.unwrap_or(existing.name.clone());
    let next_color = req.color.unwrap_or(existing.color);
    if next_name == existing.name && next_color == existing.color {
        return Ok(existing.into());
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    let row: OptionRow = sqlx::query_as(
        "update list_field_options set name = $5, color = $6, updated_at = $7
          where workspace_id = $1 and list_id = $2 and field_id = $3 and id = $4
         returning id, field_id, name, color, position",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .bind(req.option)
    .bind(&next_name)
    .bind(next_color)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let option: ChoiceOption = row.into();
    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    change.commit().await?;
    Ok(option)
}

/// Handles `lists.reorderOptions`, updating every option's zero-based position in one transaction.
pub(super) async fn reorder_options(app: App, actor: Actor, req: ReorderOptions) -> Result<Vec<ChoiceOption>> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;
    require_choice_field(change.db(), actor.workspace, req.list, req.field).await?;

    let existing: Vec<OptionId> = sqlx::query_scalar(
        "select id from list_field_options where workspace_id = $1 and list_id = $2 and field_id = $3 order by position asc",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .fetch_all(change.db())
    .await?;
    let expected: HashSet<OptionId> = existing.iter().copied().collect();
    let provided: HashSet<OptionId> = req.order.iter().copied().collect();
    if req.order.len() != existing.len() || provided != expected {
        return Err(ApiError::invalid("Provide every option on the field once to reorder them.").into());
    }

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    for (idx, opt_id) in req.order.iter().enumerate() {
        let pos = i32::try_from(idx).unwrap_or(i32::MAX);
        sqlx::query(
            "update list_field_options set position = $5, updated_at = $6
              where workspace_id = $1 and list_id = $2 and field_id = $3 and id = $4",
        )
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .bind(opt_id)
        .bind(pos)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    let options = all_fields.iter().find(|f| f.id == req.field).map(|f| f.options.clone()).unwrap_or_default();
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    change.commit().await?;
    Ok(options)
}

/// Handles `lists.deleteOption`, safely clearing single-choice values, trimming multi-choice
/// arrays, and cleaning up saved view filters.
pub(super) async fn delete_option(app: App, actor: Actor, req: DeleteOption) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_structure(change.db(), &actor, req.list).await?;
    let kind = require_choice_field(change.db(), actor.workspace, req.list, req.field).await?;

    let pos: Option<i32> = sqlx::query_scalar(
        "select position from list_field_options where workspace_id = $1 and list_id = $2 and field_id = $3 and id = $4",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .bind(req.option)
    .fetch_optional(change.db())
    .await?;
    let Some(pos) = pos else {
        return Err(ApiError::not_found("That option doesn't exist.").into());
    };

    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);
    if kind == FieldKind::MultiChoice {
        sqlx::query(
            "update list_item_values
                set option_ids = array_remove(option_ids, $4), updated_at = $5
              where workspace_id = $1 and list_id = $2 and field_id = $3 and $4 = any(option_ids)",
        )
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .bind(req.option)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        sqlx::query(
            "delete from list_item_values
              where workspace_id = $1 and list_id = $2 and field_id = $3
                and (option_ids is null or cardinality(option_ids) = 0)",
        )
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .execute(change.db())
        .await?;
    }

    // For `SingleChoice`, the composite FK `on delete cascade` clears matching `list_item_values` rows.
    sqlx::query("delete from list_field_options where workspace_id = $1 and list_id = $2 and field_id = $3 and id = $4")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.field)
        .bind(req.option)
        .execute(change.db())
        .await?;
    sqlx::query(
        "update list_field_options set position = position - 1
          where workspace_id = $1 and list_id = $2 and field_id = $3 and position > $4",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.field)
    .bind(pos)
    .execute(change.db())
    .await?;

    let views_changed =
        views::cleanup_views_on_option_deleted(change.db(), actor.workspace, req.list, req.field, req.option, now_sql).await?;

    let all_fields = fetch_fields(change.db(), actor.workspace, req.list).await?;
    change.log(Audience::List(req.list), &Event::ListFieldsUpdated { list: req.list, fields: all_fields }).await?;
    if views_changed {
        let all_views = views::fetch_views(change.db(), actor.workspace, req.list).await?;
        change.log(Audience::List(req.list), &Event::ListViewsUpdated { list: req.list, views: all_views }).await?;
    }
    change.commit().await?;
    Ok(Empty {})
}
