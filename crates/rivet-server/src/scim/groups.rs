//! SCIM 2.0 `/Groups` endpoints mapped to Rivet user groups in the organisation's default workspace.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use rivet_core::group::{MAX_HANDLE, RESERVED_HANDLES, normalize_handle};
use rivet_core::{AccountId, GroupId, MemberId, OrgId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::admin::record_audit;
use crate::change::Change;
use crate::error::is_duplicate;
use crate::scim::filter::{GroupFilterClause, normalize_patch_path, parse_group_filter, parse_member_value_filter_path};
use crate::scim::{
    GROUP_MEMBER_BATCH, MAX_SCIM_GROUP_MEMBERS, SCHEMA_GROUP, ScimAuth, ScimError, default_workspace_id, list_response, parse_list_params,
    resolve_audit_actor, run_with_body, run_without_body, scim_created, scim_json, scim_location,
};
use crate::{App, groups};

/// Longest `externalId` accepted on a SCIM Group resource, in characters.
const MAX_EXTERNAL_ID: usize = 256;

/// Maximum number of PATCH operations accepted in one `PATCH /Groups/{id}` request.
const MAX_PATCH_OPERATIONS: usize = 200;

/// Database projection for one SCIM Group resource.
#[derive(Debug, sqlx::FromRow)]
struct GroupViewRow {
    /// Rivet user group ID, exposed as SCIM `id`.
    group_id: GroupId,
    /// Display name.
    name: String,
    /// Stored SCIM `externalId`, if managed via SCIM with an external ID.
    external_id: Option<String>,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

/// One active group member projected for SCIM `Group.members`.
#[derive(Debug, sqlx::FromRow)]
struct GroupMemberViewRow {
    /// Owning group ID.
    group_id: GroupId,
    /// Member's Rivet account ID (SCIM User `id`).
    account_id: AccountId,
    /// Member's display name in the default workspace.
    display_name: String,
}

/// Outbound SCIM 2.0 `Group.members` entry.
#[derive(Serialize)]
struct ScimGroupMemberOut {
    /// SCIM User ID (`AccountId`).
    value: String,
    /// Member display name.
    display: String,
    /// URL reference to `/scim/v2/Users/{id}`.
    #[serde(rename = "$ref")]
    reference: String,
}

/// Outbound SCIM 2.0 `meta` object for a Group.
#[derive(Serialize)]
struct ScimGroupMetaOut {
    /// Always `"Group"`.
    #[serde(rename = "resourceType")]
    resource_type: &'static str,
    /// RFC 3339 creation time.
    created: String,
    /// RFC 3339 last modification time.
    #[serde(rename = "lastModified")]
    last_modified: String,
    /// Resource URL.
    location: String,
}

/// Outbound SCIM 2.0 Group resource (RFC 7643 Section 4.2).
#[derive(Serialize)]
struct ScimGroupOut {
    /// Core Group schema URN.
    schemas: [&'static str; 1],
    /// Rivet group UUID.
    id: String,
    /// Provider external identifier, when set.
    #[serde(rename = "externalId", skip_serializing_if = "Option::is_none")]
    external_id: Option<String>,
    /// Group display name.
    #[serde(rename = "displayName")]
    display_name: String,
    /// Active group members, omitted when `excludedAttributes=members` is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    members: Option<Vec<ScimGroupMemberOut>>,
    /// Resource metadata.
    meta: ScimGroupMetaOut,
}

/// Incoming member reference on `POST`, `PUT`, or `PATCH`.
#[derive(Deserialize)]
struct ScimMemberRefIn {
    /// SCIM User ID (`AccountId` UUID string).
    value: String,
}

/// Incoming SCIM Group payload on `POST /Groups` and `PUT /Groups/{id}`.
#[derive(Deserialize)]
struct ScimGroupIn {
    /// Required display name.
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    /// Optional provider external ID.
    #[serde(rename = "externalId", default)]
    external_id: Option<String>,
    /// Optional member list.
    #[serde(default)]
    members: Option<Vec<ScimMemberRefIn>>,
}

/// Incoming RFC 7644 `PatchOp` request body for `/Groups/{id}`.
#[derive(Deserialize)]
struct PatchRequest {
    /// Ordered list of patch operations.
    #[serde(rename = "Operations", alias = "operations", default)]
    operations: Vec<PatchOperation>,
}

/// One operation inside a Group `PatchOp` request.
#[derive(Deserialize)]
struct PatchOperation {
    /// Operation name (`add`, `replace`, or `remove`, case-insensitive).
    op: String,
    /// Optional target attribute path (such as `displayName`, `members`, or `members[value eq "..."]`).
    #[serde(default)]
    path: Option<String>,
    /// Optional operation value.
    #[serde(default)]
    value: Option<Value>,
}

/// Member list mutation accumulated across one `PATCH /Groups/{id}` request.
enum MemberPatch {
    /// Leave group members unchanged.
    Unchanged,
    /// Replace the entire member list with these account IDs.
    Replace(Vec<AccountId>),
    /// Apply incremental additions and removals (in order, deduplicated cleanly).
    Delta {
        /// Accounts to add.
        add: Vec<AccountId>,
        /// Accounts to remove.
        remove: Vec<AccountId>,
    },
}

/// Parsed changes for one `PATCH /Groups/{id}` request.
struct GroupPatchChanges {
    /// New display name, if changed.
    display_name: Option<String>,
    /// New external ID (`Some(None)` clears it).
    external_id: Option<Option<String>>,
    /// Member list change.
    members: MemberPatch,
}

/// Validates and trims an optional SCIM Group `externalId`.
fn normalize_external_id(raw: Option<&str>) -> Result<Option<String>, ScimError> {
    let Some(raw) = raw else { return Ok(None) };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_EXTERNAL_ID || trimmed.chars().any(char::is_control) {
        return Err(ScimError::invalid_value(format!("externalId must be one line of up to {MAX_EXTERNAL_ID} characters.")));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Parses and deduplicates SCIM member UUID references while enforcing [`MAX_SCIM_GROUP_MEMBERS`].
fn parse_member_refs(refs: &[ScimMemberRefIn]) -> Result<Vec<AccountId>, ScimError> {
    if refs.len() > MAX_SCIM_GROUP_MEMBERS {
        return Err(ScimError::too_many(format!("A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once.")));
    }
    let mut seen = HashSet::with_capacity(refs.len());
    let mut out = Vec::with_capacity(refs.len());
    for entry in refs {
        let id = entry
            .value
            .trim()
            .parse::<AccountId>()
            .map_err(|_| ScimError::invalid_value("Every group member value must be a valid user ID."))?;
        if seen.insert(id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Converts a group display name into a valid lowercase ASCII handle stem (without numbering).
fn derive_handle_stem(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_dash = false;
    for ch in name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            last_dash = false;
        } else if matches!(lower, '-' | '_' | '.') {
            if !out.is_empty() && !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() || !trimmed.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        "group".into()
    } else {
        trimmed.chars().take(MAX_HANDLE).collect::<String>().trim_end_matches('-').to_owned()
    }
}

/// Builds a candidate handle of at most [`MAX_HANDLE`] characters from `stem` and an optional suffix
/// (such as `"-2"`), ensuring it never ends the stem portion with a double hyphen.
fn format_handle_candidate(stem: &str, suffix: &str) -> String {
    let max_prefix = MAX_HANDLE.saturating_sub(suffix.len()).max(1);
    let prefix: String = stem.chars().take(max_prefix).collect();
    let trimmed = prefix.trim_end_matches('-');
    let safe_prefix = if trimmed.is_empty() { "g" } else { trimmed };
    format!("{safe_prefix}{suffix}")
}

/// Picks a valid, unique group handle inside `workspace` derived from `name`, numbering it (`-2`,
/// `-3`, ...) whenever the stem is reserved or already taken by another group or member.
async fn pick_unique_handle(db: &mut PgConnection, workspace: WorkspaceId, name: &str, group_id: GroupId) -> Result<String, ScimError> {
    let stem = derive_handle_stem(name);
    let base_is_reserved = RESERVED_HANDLES.contains(&stem.as_str());

    if !base_is_reserved && normalize_handle(&stem).is_ok() && is_handle_free(db, workspace, &stem).await? {
        return Ok(stem);
    }

    for n in 2..=1000u32 {
        let candidate = format_handle_candidate(&stem, &format!("-{n}"));
        if normalize_handle(&candidate).is_ok() && is_handle_free(db, workspace, &candidate).await? {
            return Ok(candidate);
        }
    }

    let uuid_hex = group_id.0.simple().to_string();
    let fallback = format_handle_candidate(&stem, &format!("-{}", &uuid_hex[..12]));
    normalize_handle(&fallback).map_err(|_| ScimError::internal())?;
    Ok(fallback)
}

/// Checks whether `handle` is free across both `user_groups` (including disabled groups) and
/// `members.display_name` in `workspace`.
async fn is_handle_free(db: &mut PgConnection, workspace: WorkspaceId, handle: &str) -> Result<bool, ScimError> {
    let taken: bool = sqlx::query_scalar(
        "select exists(select from user_groups where workspace_id = $1 and handle = $2)
             or exists(select from members where workspace_id = $1 and lower(display_name) = $2)",
    )
    .bind(workspace)
    .bind(handle)
    .fetch_one(db)
    .await?;
    Ok(!taken)
}

/// Resolves every `AccountId` in `account_ids` to its active non-bot `MemberId` in `workspace`,
/// refusing any account outside `org_id`'s verified domains or not an active member of `workspace`.
async fn resolve_org_group_members(
    db: &mut PgConnection,
    app: &App,
    auth: &ScimAuth,
    workspace: WorkspaceId,
    account_ids: &[AccountId],
    now: Timestamp,
) -> Result<Vec<MemberId>, ScimError> {
    if account_ids.is_empty() {
        return Ok(Vec::new());
    }
    let verified = app.sso.verified_domains_for_org(auth.org_id, &auth.org_slug);
    if verified.is_empty() {
        return Err(ScimError::invalid_value("Every group member must belong to a verified domain of this organisation."));
    }
    let rows: Vec<(AccountId, MemberId)> = sqlx::query_as(
        "select m.account_id, m.id
           from members m
           join accounts a on a.id = m.account_id
          where m.workspace_id = $1
            and m.account_id = any($2)
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
            and lower(split_part(a.email::text, '@', 2)) = any($4)",
    )
    .bind(workspace)
    .bind(account_ids)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(&verified)
    .fetch_all(db)
    .await?;

    if rows.len() != account_ids.len() {
        return Err(ScimError::invalid_value("Every group member must be an active user in this organisation's default workspace."));
    }
    let by_account: HashMap<AccountId, MemberId> = rows.into_iter().collect();
    Ok(account_ids.iter().filter_map(|id| by_account.get(id).copied()).collect())
}

/// Resolves removable `AccountId`s to any existing `MemberId`s in `workspace` (missing or already
/// removed users are silently skipped so retried removes remain idempotent).
async fn resolve_removable_members(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    account_ids: &[AccountId],
) -> Result<Vec<MemberId>, ScimError> {
    if account_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<MemberId> = sqlx::query_scalar(
        "select m.id
           from members m
          where m.workspace_id = $1 and m.account_id = any($2) and not m.is_bot",
    )
    .bind(workspace)
    .bind(account_ids)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

/// Loads active SCIM-visible members for one or more groups in `workspace`, grouped by `GroupId`.
async fn fetch_group_members_map(
    db: &mut PgConnection,
    app: &App,
    auth: &ScimAuth,
    workspace: WorkspaceId,
    group_ids: &[GroupId],
    now: Timestamp,
) -> Result<HashMap<GroupId, Vec<ScimGroupMemberOut>>, ScimError> {
    let mut map: HashMap<GroupId, Vec<ScimGroupMemberOut>> = HashMap::new();
    if group_ids.is_empty() {
        return Ok(map);
    }
    let verified = app.sso.verified_domains_for_org(auth.org_id, &auth.org_slug);
    if verified.is_empty() {
        return Ok(map);
    }
    let rows: Vec<GroupMemberViewRow> = sqlx::query_as(
        "select gm.group_id, m.account_id, m.display_name
           from group_members gm
           join members m on m.id = gm.member_id
           join accounts a on a.id = m.account_id
          where gm.group_id = any($1)
            and m.workspace_id = $2
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
            and lower(split_part(a.email::text, '@', 2)) = any($4)
          order by gm.group_id, m.account_id asc",
    )
    .bind(group_ids)
    .bind(workspace)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(&verified)
    .fetch_all(db)
    .await?;

    for row in rows {
        let id_str = row.account_id.to_string();
        map.entry(row.group_id).or_default().push(ScimGroupMemberOut {
            reference: scim_location(app, &format!("/Users/{id_str}")),
            value: id_str,
            display: row.display_name,
        });
    }
    Ok(map)
}

/// Formats one [`GroupViewRow`] and its optional member list into an RFC 7643 Group response.
fn build_group_out(app: &App, row: GroupViewRow, members: Option<Vec<ScimGroupMemberOut>>) -> ScimGroupOut {
    let id = row.group_id.to_string();
    ScimGroupOut {
        schemas: [SCHEMA_GROUP],
        external_id: row.external_id,
        display_name: row.name,
        members,
        meta: ScimGroupMetaOut {
            resource_type: "Group",
            created: row.created_at.to_jiff().to_string(),
            last_modified: row.updated_at.to_jiff().to_string(),
            location: scim_location(app, &format!("/Groups/{id}")),
        },
        id,
    }
}

/// Fetches a single non-disabled group in `workspace` by explicit ID (never across orgs).
async fn fetch_group_by_id(
    db: &mut PgConnection,
    org_id: OrgId,
    workspace: WorkspaceId,
    group_id: GroupId,
) -> Result<Option<GroupViewRow>, ScimError> {
    let row: Option<GroupViewRow> = sqlx::query_as(
        "select g.id as group_id, g.name, sg.external_id, g.created_at, g.updated_at
           from user_groups g
           left join scim_groups sg on sg.group_id = g.id and sg.org_id = $1
          where g.workspace_id = $2 and g.id = $3 and g.disabled_at is null",
    )
    .bind(org_id)
    .bind(workspace)
    .bind(group_id)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

/// Appends [`GroupFilterClause`] predicates to `qb`.
fn push_group_filter_clauses(qb: &mut QueryBuilder<Postgres>, clauses: &[GroupFilterClause]) {
    for clause in clauses {
        match clause {
            GroupFilterClause::DisplayName(val) => {
                qb.push(" and lower(g.name) = lower(").push_bind(val.clone()).push(")");
            }
            GroupFilterClause::ExternalId(val) => {
                qb.push(" and sg.external_id = ").push_bind(val.clone());
            }
            GroupFilterClause::Id(Some(id)) => {
                qb.push(" and g.id = ").push_bind(*id);
            }
            GroupFilterClause::Id(None) => {
                qb.push(" and false");
            }
        }
    }
}

/// `GET /scim/v2/Groups`: lists and filters SCIM-managed groups in the default workspace.
///
/// Groups created by people (without a `scim_groups` row) are never returned on unfiltered lists or
/// `displayName` lookups, preventing silent takeover; explicit `id eq "..."` filters may still
/// match by ID within the default workspace.
pub(super) async fn list(State(app): State<App>, req: Request) -> Response {
    run_without_body(app, "scim.groups.list", req, |app, auth, query| async move {
        let params = parse_list_params(query.as_deref())?;
        let clauses = match params.filter.as_deref() {
            Some(raw) => parse_group_filter(raw)?,
            None => Vec::new(),
        };
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let Some(default_ws) = default_workspace_id(&mut tx, auth.org_id).await? else {
            tx.commit().await?;
            let body = list_response(0, params.start_index, Vec::<Value>::new());
            return Ok(scim_json(StatusCode::OK, &body));
        };

        let explicit_id_filter = clauses.iter().any(|c| matches!(c, GroupFilterClause::Id(_)));
        let join_sql = if explicit_id_filter {
            " left join scim_groups sg on sg.group_id = g.id and sg.org_id = "
        } else {
            " join scim_groups sg on sg.group_id = g.id and sg.org_id = "
        };

        let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new("select count(*) from user_groups g");
        count_qb
            .push(join_sql)
            .push_bind(auth.org_id)
            .push(" where g.workspace_id = ")
            .push_bind(default_ws)
            .push(" and g.disabled_at is null");
        push_group_filter_clauses(&mut count_qb, &clauses);
        let total: i64 = count_qb.build_query_scalar().fetch_one(&mut *tx).await?;

        if params.count == 0 || total == 0 {
            tx.commit().await?;
            let body = list_response(total, params.start_index, Vec::<Value>::new());
            return Ok(scim_json(StatusCode::OK, &body));
        }

        let offset = i64::try_from(params.start_index.saturating_sub(1)).unwrap_or(i64::MAX);
        let limit = i64::try_from(params.count).unwrap_or(100);
        let mut page_qb: QueryBuilder<Postgres> =
            QueryBuilder::new("select g.id as group_id, g.name, sg.external_id, g.created_at, g.updated_at from user_groups g");
        page_qb
            .push(join_sql)
            .push_bind(auth.org_id)
            .push(" where g.workspace_id = ")
            .push_bind(default_ws)
            .push(" and g.disabled_at is null");
        push_group_filter_clauses(&mut page_qb, &clauses);
        page_qb.push(" order by g.id asc limit ").push_bind(limit).push(" offset ").push_bind(offset);

        let rows: Vec<GroupViewRow> = page_qb.build_query_as().fetch_all(&mut *tx).await?;
        let group_ids: Vec<GroupId> = rows.iter().map(|r| r.group_id).collect();
        let mut members_map = if params.exclude_members {
            HashMap::new()
        } else {
            fetch_group_members_map(&mut tx, &app, &auth, default_ws, &group_ids, now).await?
        };
        tx.commit().await?;

        let resources: Vec<ScimGroupOut> = rows
            .into_iter()
            .map(|row| {
                let members = if params.exclude_members { None } else { Some(members_map.remove(&row.group_id).unwrap_or_default()) };
                build_group_out(&app, row, members)
            })
            .collect();
        let body = list_response(total, params.start_index, resources);
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// `GET /scim/v2/Groups/{id}`: fetches one group in the default workspace by ID.
pub(super) async fn get(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.groups.get", req, move |app, auth, query| async move {
        let Ok(group_id) = raw_id.parse::<GroupId>() else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        let params = parse_list_params(query.as_deref())?;
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let Some(default_ws) = default_workspace_id(&mut tx, auth.org_id).await? else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        let row = fetch_group_by_id(&mut tx, auth.org_id, default_ws, group_id)
            .await?
            .ok_or_else(|| ScimError::not_found("That group doesn't exist."))?;
        let members = if params.exclude_members {
            None
        } else {
            let mut map = fetch_group_members_map(&mut tx, &app, &auth, default_ws, &[group_id], now).await?;
            Some(map.remove(&group_id).unwrap_or_default())
        };
        tx.commit().await?;
        Ok(scim_json(StatusCode::OK, &build_group_out(&app, row, members)))
    })
    .await
}

/// `POST /scim/v2/Groups`: creates a new SCIM-managed user group in the default workspace without
/// taking over any human-created group of the same name.
pub(super) async fn create(State(app): State<App>, req: Request) -> Response {
    run_with_body(app, "scim.groups.create", req, |app, auth, body| async move {
        let input: ScimGroupIn =
            serde_json::from_slice(&body).map_err(|_| ScimError::invalid_syntax("The Group request body isn't valid JSON."))?;
        let raw_name = input.display_name.as_deref().ok_or_else(|| ScimError::invalid_value("displayName is required."))?;
        let name = groups::check_name(raw_name)?;
        let external_id = normalize_external_id(input.external_id.as_deref())?;
        let desired_accounts = parse_member_refs(input.members.as_deref().unwrap_or(&[]))?;

        let now = app.now();
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let default_ws = {
            let mut conn = app.db.acquire().await?;
            default_workspace_id(&mut conn, auth.org_id).await?
        }
        .ok_or_else(|| {
            ScimError::invalid_value(
                "Configure a default workspace on your organisation's SSO provider before provisioning groups with SCIM.",
            )
        })?;

        let group_id = GroupId::new();
        let mut change = Change::begin_background(&app, default_ws).await?;

        // Retried creates must return 409 uniqueness; never match human-created groups outside `scim_groups`.
        if let Some(ref ext) = external_id {
            let ext_exists: bool = sqlx::query_scalar(
                "select exists(
                     select from scim_groups sg
                     join user_groups g on g.id = sg.group_id
                    where sg.org_id = $1 and sg.external_id = $2 and g.disabled_at is null
                 )",
            )
            .bind(auth.org_id)
            .bind(ext)
            .fetch_one(change.db())
            .await?;
            if ext_exists {
                return Err(ScimError::uniqueness("A SCIM group with that externalId already exists."));
            }
        }
        let scim_name_exists: bool = sqlx::query_scalar(
            "select exists(
                 select from scim_groups sg
                 join user_groups g on g.id = sg.group_id
                where sg.org_id = $1 and g.workspace_id = $2 and lower(g.name) = lower($3) and g.disabled_at is null
             )",
        )
        .bind(auth.org_id)
        .bind(default_ws)
        .bind(&name)
        .fetch_one(change.db())
        .await?;
        if scim_name_exists {
            return Err(ScimError::uniqueness("A SCIM group with that displayName already exists."));
        }

        let resolved_members = resolve_org_group_members(change.db(), &app, &auth, default_ws, &desired_accounts, now).await?;
        let handle = pick_unique_handle(change.db(), default_ws, &name, group_id).await?;
        let audit_actor = resolve_audit_actor(change.db(), default_ws, auth.created_by).await?;

        let first_batch_len = resolved_members.len().min(GROUP_MEMBER_BATCH);
        let (first_batch, remaining_members) = resolved_members.split_at(first_batch_len);

        let inserted = sqlx::query(
            "insert into user_groups (id, workspace_id, name, handle, description, member_count, created_by, created_at, updated_at)
             values ($1, $2, $3, $4, '', $5, $6, $7, $7)",
        )
        .bind(group_id)
        .bind(default_ws)
        .bind(&name)
        .bind(&handle)
        .bind(i64::try_from(first_batch.len()).unwrap_or(0))
        .bind(audit_actor)
        .bind(now_sql)
        .execute(change.db())
        .await;
        if let Err(error) = inserted {
            if is_duplicate(&error, "user_groups_handle") {
                return Err(ScimError::uniqueness("A group with that handle already exists."));
            }
            return Err(error.into());
        }

        let scim_row = sqlx::query(
            "insert into scim_groups (org_id, group_id, external_id, created_at, updated_at)
             values ($1, $2, $3, $4, $4)",
        )
        .bind(auth.org_id)
        .bind(group_id)
        .bind(external_id.as_deref())
        .bind(now_sql)
        .execute(change.db())
        .await;
        if let Err(error) = scim_row {
            if is_duplicate(&error, "scim_groups_org_external_id") {
                return Err(ScimError::uniqueness("A SCIM group with that externalId already exists."));
            }
            return Err(error.into());
        }

        if !first_batch.is_empty() {
            sqlx::query("insert into group_members (group_id, member_id, added_at) select $1, m, $3 from unnest($2::uuid[]) as m")
                .bind(group_id)
                .bind(first_batch)
                .bind(now_sql)
                .execute(change.db())
                .await?;
            groups::join_group_channels(&mut change, default_ws, group_id, first_batch, now).await?;
        }

        if remaining_members.is_empty()
            && let Some(group) = groups::fetch_regular(change.db(), default_ws, group_id).await?
        {
            groups::announce(&mut change, default_ws, group.clone(), now).await?;
            if let Some(actor_id) = audit_actor {
                record_audit(
                    &mut change,
                    default_ws,
                    actor_id,
                    "group.created",
                    "group",
                    Some(group_id.0),
                    json!({
                        "via": "scim",
                        "token_id": auth.token_id,
                        "name": group.name,
                        "handle": group.handle,
                        "member_count": group.member_count,
                    }),
                    now,
                )
                .await?;
            }
        }
        change.commit().await?;

        // Apply any remaining members in bounded chunks so large syncs never hold the workspace lock for long.
        if !remaining_members.is_empty() {
            apply_remaining_group_member_batches(&app, &auth, default_ws, group_id, remaining_members, &[], true, now).await?;
        }

        let mut tx = app.snapshot().await?;
        let row = fetch_group_by_id(&mut tx, auth.org_id, default_ws, group_id).await?.ok_or_else(ScimError::internal)?;
        let mut map = fetch_group_members_map(&mut tx, &app, &auth, default_ws, &[group_id], now).await?;
        tx.commit().await?;
        let out = build_group_out(&app, row, Some(map.remove(&group_id).unwrap_or_default()));
        let location = out.meta.location.clone();
        Ok(scim_created(&out, &location))
    })
    .await
}

/// `PUT /scim/v2/Groups/{id}`: replaces a group's `displayName`, `externalId`, and member list.
pub(super) async fn replace(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_with_body(app, "scim.groups.replace", req, move |app, auth, body| async move {
        let Ok(group_id) = raw_id.parse::<GroupId>() else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        let input: ScimGroupIn =
            serde_json::from_slice(&body).map_err(|_| ScimError::invalid_syntax("The Group request body isn't valid JSON."))?;
        let raw_name = input.display_name.as_deref().ok_or_else(|| ScimError::invalid_value("displayName is required."))?;
        let name = groups::check_name(raw_name)?;
        let external_id = normalize_external_id(input.external_id.as_deref())?;
        let desired_accounts = parse_member_refs(input.members.as_deref().unwrap_or(&[]))?;

        let changes =
            GroupPatchChanges { display_name: Some(name), external_id: Some(external_id), members: MemberPatch::Replace(desired_accounts) };
        let out = apply_group_changes(&app, &auth, group_id, changes, app.now()).await?;
        Ok(scim_json(StatusCode::OK, &out))
    })
    .await
}

/// `PATCH /scim/v2/Groups/{id}`: updates a group's attributes or membership using RFC 7644
/// `PatchOp` operations, including `members[value eq "..."]`, capitalized `Add`/`Replace`/`Remove`,
/// and pathless `replace`.
pub(super) async fn patch(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_with_body(app, "scim.groups.patch", req, move |app, auth, body| async move {
        let Ok(group_id) = raw_id.parse::<GroupId>() else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        let patch_req: PatchRequest =
            serde_json::from_slice(&body).map_err(|_| ScimError::invalid_syntax("The PatchOp request body isn't valid JSON."))?;
        if patch_req.operations.len() > MAX_PATCH_OPERATIONS {
            return Err(ScimError::too_many(format!("A PATCH request can include up to {MAX_PATCH_OPERATIONS} operations.")));
        }
        let changes = parse_group_patch_ops(&patch_req.operations)?;
        let out = apply_group_changes(&app, &auth, group_id, changes, app.now()).await?;
        Ok(scim_json(StatusCode::OK, &out))
    })
    .await
}

/// `DELETE /scim/v2/Groups/{id}`: disables the group in the default workspace, unlinks its
/// `scim_groups` row, and answers `204 No Content`.
pub(super) async fn delete(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.groups.delete", req, move |app, auth, _query| async move {
        let Ok(group_id) = raw_id.parse::<GroupId>() else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        let now = app.now();
        let default_ws = {
            let mut conn = app.db.acquire().await?;
            default_workspace_id(&mut conn, auth.org_id).await?
        }
        .ok_or_else(|| ScimError::not_found("That group doesn't exist."))?;

        let mut change = Change::begin_background(&app, default_ws).await?;
        let Some(before) = groups::fetch_regular(change.db(), default_ws, group_id).await? else {
            return Err(ScimError::not_found("That group doesn't exist."));
        };
        if before.disabled {
            return Err(ScimError::not_found("That group doesn't exist."));
        }

        let now_sql = jiff_sqlx::Timestamp::from(now);
        sqlx::query("delete from scim_groups where org_id = $1 and group_id = $2")
            .bind(auth.org_id)
            .bind(group_id)
            .execute(change.db())
            .await?;
        sqlx::query("update user_groups set disabled_at = $2, updated_at = $2 where id = $1")
            .bind(group_id)
            .bind(now_sql)
            .execute(change.db())
            .await?;

        if let Some(updated) = groups::fetch_regular(change.db(), default_ws, group_id).await? {
            groups::announce(&mut change, default_ws, updated.clone(), now).await?;
            if let Some(actor_id) = resolve_audit_actor(change.db(), default_ws, auth.created_by).await? {
                record_audit(
                    &mut change,
                    default_ws,
                    actor_id,
                    "group.disabled",
                    "group",
                    Some(group_id.0),
                    json!({ "via": "scim", "token_id": auth.token_id, "handle": updated.handle }),
                    now,
                )
                .await?;
            }
        }
        change.commit().await?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

/// Parses all operations in a `PATCH /Groups/{id}` request into a [`GroupPatchChanges`] delta while
/// enforcing [`MAX_SCIM_GROUP_MEMBERS`].
fn parse_group_patch_ops(ops: &[PatchOperation]) -> Result<GroupPatchChanges, ScimError> {
    let mut display_name: Option<String> = None;
    let mut external_id: Option<Option<String>> = None;
    let mut members_state = MemberPatch::Unchanged;
    let mut total_member_refs: usize = 0;

    for op in ops {
        let verb = op.op.trim().to_ascii_lowercase();
        if !matches!(verb.as_str(), "add" | "replace" | "remove") {
            return Err(ScimError::invalid_syntax("PATCH op must be add, replace, or remove."));
        }
        let path = op.path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match (verb.as_str(), path) {
            ("remove", None) => {
                return Err(ScimError::no_target("A remove PATCH operation requires a path."));
            }
            ("add" | "replace", None) => {
                let Some(Value::Object(map)) = op.value.as_ref() else {
                    return Err(ScimError::invalid_value("A PATCH operation without a path requires a JSON object value."));
                };
                apply_pathless_group_object(map, &mut display_name, &mut external_id, &mut members_state, &mut total_member_refs)?;
            }
            (verb, Some(raw_path)) => {
                if let Some(target_val) = parse_member_value_filter_path(raw_path)? {
                    let account_id = target_val
                        .trim()
                        .parse::<AccountId>()
                        .map_err(|_| ScimError::invalid_value("Member filter value must be a valid user ID."))?;
                    total_member_refs = total_member_refs.saturating_add(1);
                    if total_member_refs > MAX_SCIM_GROUP_MEMBERS {
                        return Err(ScimError::too_many(format!(
                            "A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once."
                        )));
                    }
                    if verb != "remove" {
                        return Err(ScimError::invalid_path("members[value eq \"...\"] is supported only with remove."));
                    }
                    apply_member_remove(&mut members_state, &[account_id]);
                    continue;
                }
                let normalized = normalize_patch_path(raw_path)?;
                match normalized.as_str() {
                    "displayname" => {
                        if verb == "remove" {
                            return Err(ScimError::invalid_value("displayName cannot be removed."));
                        }
                        let raw = op
                            .value
                            .as_ref()
                            .and_then(Value::as_str)
                            .ok_or_else(|| ScimError::invalid_value("displayName must be a string."))?;
                        display_name = Some(groups::check_name(raw)?);
                    }
                    "externalid" => {
                        if verb == "remove" || matches!(op.value, None | Some(Value::Null)) {
                            external_id = Some(None);
                        } else {
                            let raw = op
                                .value
                                .as_ref()
                                .and_then(Value::as_str)
                                .ok_or_else(|| ScimError::invalid_value("externalId must be a string."))?;
                            external_id = Some(normalize_external_id(Some(raw))?);
                        }
                    }
                    "members" => match verb {
                        "add" => {
                            let ids = parse_patch_member_values(op.value.as_ref())?;
                            total_member_refs = total_member_refs.saturating_add(ids.len());
                            if total_member_refs > MAX_SCIM_GROUP_MEMBERS {
                                return Err(ScimError::too_many(format!(
                                    "A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once."
                                )));
                            }
                            apply_member_add(&mut members_state, &ids);
                        }
                        "replace" => {
                            let ids = match op.value.as_ref() {
                                None | Some(Value::Null) => Vec::new(),
                                some => parse_patch_member_values(some)?,
                            };
                            total_member_refs = total_member_refs.saturating_add(ids.len());
                            if total_member_refs > MAX_SCIM_GROUP_MEMBERS {
                                return Err(ScimError::too_many(format!(
                                    "A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once."
                                )));
                            }
                            members_state = MemberPatch::Replace(ids);
                        }
                        "remove" => match op.value.as_ref() {
                            None | Some(Value::Null) => {
                                members_state = MemberPatch::Replace(Vec::new());
                            }
                            some => {
                                let ids = parse_patch_member_values(some)?;
                                total_member_refs = total_member_refs.saturating_add(ids.len());
                                if total_member_refs > MAX_SCIM_GROUP_MEMBERS {
                                    return Err(ScimError::too_many(format!(
                                        "A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once."
                                    )));
                                }
                                apply_member_remove(&mut members_state, &ids);
                            }
                        },
                        _ => unreachable!(),
                    },
                    _ => return Err(ScimError::invalid_path("Unsupported attribute path in Group PATCH.")),
                }
            }
            _ => unreachable!(),
        }
    }

    Ok(GroupPatchChanges { display_name, external_id, members: members_state })
}

/// Applies key/value entries from a pathless `add` / `replace` object on a Group PATCH.
fn apply_pathless_group_object(
    map: &Map<String, Value>,
    display_name: &mut Option<String>,
    external_id: &mut Option<Option<String>>,
    members_state: &mut MemberPatch,
    total_member_refs: &mut usize,
) -> Result<(), ScimError> {
    for (raw_key, val) in map {
        if raw_key.eq_ignore_ascii_case("schemas") || raw_key.eq_ignore_ascii_case("id") {
            continue;
        }
        let normalized = normalize_patch_path(raw_key)?;
        match normalized.as_str() {
            "displayname" => {
                let raw = val.as_str().ok_or_else(|| ScimError::invalid_value("displayName must be a string."))?;
                *display_name = Some(groups::check_name(raw)?);
            }
            "externalid" => {
                *external_id = Some(match val {
                    Value::Null => None,
                    Value::String(s) => normalize_external_id(Some(s))?,
                    _ => return Err(ScimError::invalid_value("externalId must be a string.")),
                });
            }
            "members" => {
                let ids = if val.is_null() { Vec::new() } else { parse_patch_member_values(Some(val))? };
                *total_member_refs = total_member_refs.saturating_add(ids.len());
                if *total_member_refs > MAX_SCIM_GROUP_MEMBERS {
                    return Err(ScimError::too_many(format!(
                        "A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once."
                    )));
                }
                *members_state = MemberPatch::Replace(ids);
            }
            _ => return Err(ScimError::invalid_path("Unsupported attribute in pathless Group PATCH.")),
        }
    }
    Ok(())
}

/// Parses a Group PATCH `members` value (array of `{"value": "..."}`, single `{"value": "..."}`,
/// or plain string UUID) into deduplicated `AccountId`s.
fn parse_patch_member_values(value: Option<&Value>) -> Result<Vec<AccountId>, ScimError> {
    let Some(value) = value else {
        return Err(ScimError::invalid_value("members value is required."));
    };
    match value {
        Value::Array(items) => {
            if items.len() > MAX_SCIM_GROUP_MEMBERS {
                return Err(ScimError::too_many(format!("A group request can include at most {MAX_SCIM_GROUP_MEMBERS} members at once.")));
            }
            let mut seen = HashSet::with_capacity(items.len());
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let raw = match item {
                    Value::String(s) => s.as_str(),
                    Value::Object(obj) => obj
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ScimError::invalid_value("Each group member entry must include a string value."))?,
                    _ => return Err(ScimError::invalid_value("Each group member entry must be an object with a value field.")),
                };
                let id = raw
                    .trim()
                    .parse::<AccountId>()
                    .map_err(|_| ScimError::invalid_value("Every group member value must be a valid user ID."))?;
                if seen.insert(id) {
                    out.push(id);
                }
            }
            Ok(out)
        }
        Value::Object(obj) => {
            let raw = obj
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| ScimError::invalid_value("Group member entry must include a string value."))?;
            let id =
                raw.trim().parse::<AccountId>().map_err(|_| ScimError::invalid_value("Group member value must be a valid user ID."))?;
            Ok(vec![id])
        }
        Value::String(raw) => {
            let id =
                raw.trim().parse::<AccountId>().map_err(|_| ScimError::invalid_value("Group member value must be a valid user ID."))?;
            Ok(vec![id])
        }
        _ => Err(ScimError::invalid_value("members must be an array of member objects.")),
    }
}

/// Folds an incremental `add` of `ids` into `state`.
fn apply_member_add(state: &mut MemberPatch, ids: &[AccountId]) {
    match state {
        MemberPatch::Unchanged => {
            *state = MemberPatch::Delta { add: ids.to_vec(), remove: Vec::new() };
        }
        MemberPatch::Replace(list) => {
            for &id in ids {
                if !list.contains(&id) {
                    list.push(id);
                }
            }
        }
        MemberPatch::Delta { add, remove } => {
            for &id in ids {
                remove.retain(|&x| x != id);
                if !add.contains(&id) {
                    add.push(id);
                }
            }
        }
    }
}

/// Folds an incremental `remove` of `ids` into `state`.
fn apply_member_remove(state: &mut MemberPatch, ids: &[AccountId]) {
    match state {
        MemberPatch::Unchanged => {
            *state = MemberPatch::Delta { add: Vec::new(), remove: ids.to_vec() };
        }
        MemberPatch::Replace(list) => {
            list.retain(|id| !ids.contains(id));
        }
        MemberPatch::Delta { add, remove } => {
            for &id in ids {
                add.retain(|&x| x != id);
                if !remove.contains(&id) {
                    remove.push(id);
                }
            }
        }
    }
}

/// Applies validated [`GroupPatchChanges`] to `group_id` in `auth.org_id`'s default workspace,
/// batching large member changes across short workspace [`Change`] transactions.
async fn apply_group_changes(
    app: &App,
    auth: &ScimAuth,
    group_id: GroupId,
    changes: GroupPatchChanges,
    now: Timestamp,
) -> Result<ScimGroupOut, ScimError> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let default_ws = {
        let mut conn = app.db.acquire().await?;
        default_workspace_id(&mut conn, auth.org_id).await?
    }
    .ok_or_else(|| ScimError::not_found("That group doesn't exist."))?;

    let mut change = Change::begin_background(app, default_ws).await?;
    let Some(before_group) = groups::fetch_regular(change.db(), default_ws, group_id).await? else {
        return Err(ScimError::not_found("That group doesn't exist."));
    };
    if before_group.disabled {
        return Err(ScimError::not_found("That group doesn't exist."));
    }

    let existing_scim: Option<Option<String>> =
        sqlx::query_scalar("select external_id from scim_groups where org_id = $1 and group_id = $2")
            .bind(auth.org_id)
            .bind(group_id)
            .fetch_optional(change.db())
            .await?;

    let next_name = changes.display_name.unwrap_or_else(|| before_group.name.clone());
    let name_changed = next_name != before_group.name;
    let next_external_id = match changes.external_id {
        Some(v) => v,
        None => existing_scim.clone().flatten(),
    };
    let scim_changed = existing_scim.as_ref().is_none_or(|prev| prev != &next_external_id);

    // Resolve the complete add/remove member sets while holding the first short lock.
    let (to_add, to_remove): (Vec<MemberId>, Vec<MemberId>) = match changes.members {
        MemberPatch::Unchanged => (Vec::new(), Vec::new()),
        MemberPatch::Replace(desired_accounts) => {
            let desired_members = resolve_org_group_members(change.db(), app, auth, default_ws, &desired_accounts, now).await?;
            let current: Vec<MemberId> =
                sqlx::query_scalar("select member_id from group_members where group_id = $1").bind(group_id).fetch_all(change.db()).await?;
            let current_set: HashSet<MemberId> = current.iter().copied().collect();
            let desired_set: HashSet<MemberId> = desired_members.iter().copied().collect();
            let added = desired_members.into_iter().filter(|id| !current_set.contains(id)).collect();
            let removed = current.into_iter().filter(|id| !desired_set.contains(id)).collect();
            (added, removed)
        }
        MemberPatch::Delta { add, remove } => {
            let add_members = resolve_org_group_members(change.db(), app, auth, default_ws, &add, now).await?;
            let remove_members = resolve_removable_members(change.db(), default_ws, &remove).await?;
            let current: HashSet<MemberId> = sqlx::query_scalar("select member_id from group_members where group_id = $1")
                .bind(group_id)
                .fetch_all(change.db())
                .await?
                .into_iter()
                .collect();
            let added = add_members.into_iter().filter(|id| !current.contains(id)).collect();
            let removed = remove_members.into_iter().filter(|id| current.contains(id)).collect();
            (added, removed)
        }
    };

    if !name_changed && !scim_changed && to_add.is_empty() && to_remove.is_empty() {
        change.rollback().await;
        let mut tx = app.snapshot().await?;
        let row = fetch_group_by_id(&mut tx, auth.org_id, default_ws, group_id)
            .await?
            .ok_or_else(|| ScimError::not_found("That group doesn't exist."))?;
        let mut map = fetch_group_members_map(&mut tx, app, auth, default_ws, &[group_id], now).await?;
        tx.commit().await?;
        return Ok(build_group_out(app, row, Some(map.remove(&group_id).unwrap_or_default())));
    }

    if scim_changed {
        let upserted = sqlx::query(
            "insert into scim_groups (org_id, group_id, external_id, created_at, updated_at)
             values ($1, $2, $3, $4, $4)
             on conflict (org_id, group_id) do update
                set external_id = excluded.external_id,
                    updated_at = excluded.updated_at",
        )
        .bind(auth.org_id)
        .bind(group_id)
        .bind(next_external_id.as_deref())
        .bind(now_sql)
        .execute(change.db())
        .await;
        if let Err(error) = upserted {
            if is_duplicate(&error, "scim_groups_org_external_id") {
                return Err(ScimError::uniqueness("Another SCIM group already uses that externalId."));
            }
            return Err(error.into());
        }
    }

    if name_changed {
        sqlx::query("update user_groups set name = $2, updated_at = $3 where id = $1")
            .bind(group_id)
            .bind(&next_name)
            .bind(now_sql)
            .execute(change.db())
            .await?;
    }

    let first_remove_len = to_remove.len().min(GROUP_MEMBER_BATCH);
    let (first_remove, rest_remove) = to_remove.split_at(first_remove_len);
    let add_room = GROUP_MEMBER_BATCH.saturating_sub(first_remove_len);
    let first_add_len = to_add.len().min(add_room);
    let (first_add, rest_add) = to_add.split_at(first_add_len);

    if !first_remove.is_empty() || !first_add.is_empty() {
        apply_member_batch_in_change(&mut change, default_ws, group_id, first_add, first_remove, now).await?;
    }

    let has_more_batches = !rest_add.is_empty() || !rest_remove.is_empty();
    let audit_actor = resolve_audit_actor(change.db(), default_ws, auth.created_by).await?;
    if !has_more_batches {
        if let Some(updated) = groups::fetch_regular(change.db(), default_ws, group_id).await? {
            if name_changed || !to_add.is_empty() || !to_remove.is_empty() {
                groups::announce(&mut change, default_ws, updated.clone(), now).await?;
            }
            if let Some(actor_id) = audit_actor {
                if name_changed {
                    record_audit(
                        &mut change,
                        default_ws,
                        actor_id,
                        "group.updated",
                        "group",
                        Some(group_id.0),
                        json!({ "via": "scim", "token_id": auth.token_id, "name": { "from": before_group.name, "to": next_name } }),
                        now,
                    )
                    .await?;
                }
                if !to_add.is_empty() || !to_remove.is_empty() {
                    record_audit(
                        &mut change,
                        default_ws,
                        actor_id,
                        "group.members_updated",
                        "group",
                        Some(group_id.0),
                        json!({
                            "via": "scim",
                            "token_id": auth.token_id,
                            "added": to_add.len(),
                            "removed": to_remove.len(),
                            "member_count": updated.member_count,
                        }),
                        now,
                    )
                    .await?;
                }
            }
        }
    } else if name_changed && let Some(actor_id) = audit_actor {
        record_audit(
            &mut change,
            default_ws,
            actor_id,
            "group.updated",
            "group",
            Some(group_id.0),
            json!({ "via": "scim", "token_id": auth.token_id, "name": { "from": before_group.name, "to": next_name } }),
            now,
        )
        .await?;
    }

    change.commit().await?;

    if has_more_batches {
        apply_remaining_group_member_batches(app, auth, default_ws, group_id, rest_add, rest_remove, false, now).await?;
    }

    let mut tx = app.snapshot().await?;
    let row = fetch_group_by_id(&mut tx, auth.org_id, default_ws, group_id)
        .await?
        .ok_or_else(|| ScimError::not_found("That group doesn't exist."))?;
    let mut map = fetch_group_members_map(&mut tx, app, auth, default_ws, &[group_id], now).await?;
    tx.commit().await?;
    Ok(build_group_out(app, row, Some(map.remove(&group_id).unwrap_or_default())))
}

/// Applies one bounded batch of `group_members` additions/removals inside an open [`Change`],
/// updating `user_groups.member_count` and joining newly added full members to default channels.
async fn apply_member_batch_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    group_id: GroupId,
    add: &[MemberId],
    remove: &[MemberId],
    now: Timestamp,
) -> Result<(), ScimError> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    if !remove.is_empty() {
        sqlx::query("delete from group_members where group_id = $1 and member_id = any($2)")
            .bind(group_id)
            .bind(remove)
            .execute(change.db())
            .await?;
    }
    if !add.is_empty() {
        sqlx::query(
            "insert into group_members (group_id, member_id, added_at)
             select $1, m, $3 from unnest($2::uuid[]) as m
             on conflict do nothing",
        )
        .bind(group_id)
        .bind(add)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }
    sqlx::query(
        "update user_groups
            set member_count = (select count(*) from group_members where group_id = $1),
                updated_at = $2
          where id = $1",
    )
    .bind(group_id)
    .bind(now_sql)
    .execute(change.db())
    .await?;
    if !add.is_empty() {
        groups::join_group_channels(change, workspace, group_id, add, now).await?;
    }
    Ok(())
}

/// Finishes applying large group member additions/removals in chunks of [`GROUP_MEMBER_BATCH`],
/// releasing the workspace lock between chunks so live workspace traffic is never starved.
#[expect(clippy::too_many_arguments, reason = "carries remaining batches and audit metadata across short transactions")]
async fn apply_remaining_group_member_batches(
    app: &App,
    auth: &ScimAuth,
    workspace: WorkspaceId,
    group_id: GroupId,
    rest_add: &[MemberId],
    rest_remove: &[MemberId],
    is_create: bool,
    now: Timestamp,
) -> Result<(), ScimError> {
    let mut batches: Vec<(&[MemberId], &[MemberId])> = Vec::new();
    for chunk in rest_remove.chunks(GROUP_MEMBER_BATCH) {
        batches.push((&[], chunk));
    }
    for chunk in rest_add.chunks(GROUP_MEMBER_BATCH) {
        batches.push((chunk, &[]));
    }
    let last_idx = batches.len().saturating_sub(1);
    for (idx, (add_chunk, remove_chunk)) in batches.into_iter().enumerate() {
        let mut change = Change::begin_background(app, workspace).await?;
        let Some(current) = groups::fetch_regular(change.db(), workspace, group_id).await? else {
            return Ok(());
        };
        if current.disabled {
            return Ok(());
        }
        apply_member_batch_in_change(&mut change, workspace, group_id, add_chunk, remove_chunk, now).await?;
        if idx == last_idx
            && let Some(updated) = groups::fetch_regular(change.db(), workspace, group_id).await?
        {
            groups::announce(&mut change, workspace, updated.clone(), now).await?;
            if let Some(actor_id) = resolve_audit_actor(change.db(), workspace, auth.created_by).await? {
                if is_create {
                    record_audit(
                        &mut change,
                        workspace,
                        actor_id,
                        "group.created",
                        "group",
                        Some(group_id.0),
                        json!({
                            "via": "scim",
                            "token_id": auth.token_id,
                            "name": updated.name,
                            "handle": updated.handle,
                            "member_count": updated.member_count,
                        }),
                        now,
                    )
                    .await?;
                } else {
                    record_audit(
                        &mut change,
                        workspace,
                        actor_id,
                        "group.members_updated",
                        "group",
                        Some(group_id.0),
                        json!({
                            "via": "scim",
                            "token_id": auth.token_id,
                            "member_count": updated.member_count,
                        }),
                        now,
                    )
                    .await?;
                }
            }
        }
        change.commit().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies handle derivation produces clean lowercase handles for punctuation, unicode, and reserved words.
    #[test]
    fn derives_clean_group_handle_stems() {
        assert_eq!(derive_handle_stem("Engineering Team"), "engineering-team");
        assert_eq!(derive_handle_stem("  SRE / On-Call #1  "), "sre-on-call-1");
        assert_eq!(derive_handle_stem("!!!"), "group");
        assert_eq!(format_handle_candidate("channel", "-2"), "channel-2");
        assert!(normalize_handle(&format_handle_candidate(&"a".repeat(100), "-42")).is_ok());
    }
}
