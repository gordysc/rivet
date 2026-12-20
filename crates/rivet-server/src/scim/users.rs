//! SCIM 2.0 `/Users` endpoints mapped to Rivet accounts and organisation workspace memberships.

use std::collections::HashSet;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use rivet_core::member::{MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_TITLE};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, MemberId, OrgId, SessionId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::accounts::tidy_email;
use crate::admin::{DeactivateOutcome, deactivate_member_in_change, has_another_owner, reactivate_member_in_change, record_audit};
use crate::bus::Notice;
use crate::change::Change;
use crate::error::is_duplicate;
use crate::members::{MemberRow, check_line, check_time_zone, member_columns};
use crate::scim::filter::{UserFilterClause, is_extension_urn_path, normalize_patch_path, parse_scim_bool, parse_user_filter};
use crate::scim::{
    SCHEMA_USER, ScimAuth, ScimError, default_workspace_id, list_response, parse_list_params, resolve_audit_actor, run_with_body,
    run_without_body, scim_created, scim_json, scim_location,
};
use crate::sso::{derive_account_name, email_domain, lock_domain_shared, lock_domains_shared, remove_unconfirmed_access};
use crate::{App, members, workspaces};

/// Longest `externalId` accepted on a SCIM User resource, in characters.
const MAX_EXTERNAL_ID: usize = 256;

/// Longest `userName` accepted on a SCIM User resource, in characters.
const MAX_USER_NAME: usize = 254;

/// Maximum number of PATCH operations accepted in one `PATCH /Users/{id}` request.
const MAX_PATCH_OPERATIONS: usize = 100;

/// Database projection representing one SCIM User visible to an organisation.
#[derive(Debug, sqlx::FromRow)]
struct UserViewRow {
    /// Account ID, exposed as SCIM `id`.
    account_id: AccountId,
    /// Verified lowercase email address on `accounts`.
    email: String,
    /// SCIM `userName` (from `scim_users`, falling back to `email`).
    user_name: String,
    /// Provider's `externalId`, if stored.
    external_id: Option<String>,
    /// Stored given name for `name.givenName`.
    given_name: String,
    /// Stored family name for `name.familyName`.
    family_name: String,
    /// Live display name from the organisation's representative workspace membership (or fallback).
    display_name: String,
    /// Live full name from the representative workspace membership (or `accounts.name`).
    full_name: String,
    /// Live job title.
    title: String,
    /// Live phone number.
    phone: String,
    /// Live canonical IANA time zone, if set.
    time_zone: Option<String>,
    /// Effective active state in this organisation.
    active: bool,
    /// Resource creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Resource last-modified timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

/// Stored row from `scim_users` holding the last values sent by the identity provider.
#[derive(Clone, Debug, sqlx::FromRow)]
struct ScimUserRecord {
    /// Provider's `externalId`, if set.
    external_id: Option<String>,
    /// Provider's `userName`.
    user_name: String,
    /// Stored given name.
    given_name: String,
    /// Stored family name.
    family_name: String,
    /// Last `displayName` sent by SCIM.
    synced_display_name: String,
    /// Last `full_name` sent by SCIM.
    synced_full_name: String,
    /// Last `title` sent by SCIM.
    synced_title: String,
    /// Last `phone` sent by SCIM.
    synced_phone: String,
    /// Last `time_zone` sent by SCIM.
    synced_time_zone: Option<String>,
    /// Last SCIM `active` flag.
    active: bool,
}

/// Outbound SCIM 2.0 `name` sub-object.
#[derive(Serialize)]
struct ScimNameOut {
    /// Full formatted name.
    formatted: String,
    /// Given (first) name, omitted when empty.
    #[serde(rename = "givenName", skip_serializing_if = "String::is_empty")]
    given_name: String,
    /// Family (last) name, omitted when empty.
    #[serde(rename = "familyName", skip_serializing_if = "String::is_empty")]
    family_name: String,
}

/// Outbound SCIM 2.0 multi-valued email or phone entry.
#[derive(Serialize)]
struct ScimMultiValueOut {
    /// Entry value (email address or phone number).
    value: String,
    /// Entry type (always `"work"`).
    #[serde(rename = "type")]
    kind: &'static str,
    /// Always `true` for the single primary entry.
    primary: bool,
}

/// Outbound SCIM 2.0 `meta` object.
#[derive(Serialize)]
struct ScimMetaOut {
    /// Always `"User"`.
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

/// Outbound SCIM 2.0 User resource (RFC 7643 Section 4.1).
#[derive(Serialize)]
struct ScimUserOut {
    /// Core User schema URN.
    schemas: [&'static str; 1],
    /// Rivet account UUID.
    id: String,
    /// Provider external identifier, when set.
    #[serde(rename = "externalId", skip_serializing_if = "Option::is_none")]
    external_id: Option<String>,
    /// Unique username within the organisation.
    #[serde(rename = "userName")]
    user_name: String,
    /// Structured name components.
    name: ScimNameOut,
    /// Display name shown in chat.
    #[serde(rename = "displayName")]
    display_name: String,
    /// Job title, omitted when empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    title: String,
    /// IANA time zone name, omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    /// Whether the user is active in this organisation.
    active: bool,
    /// Primary email entry.
    emails: Vec<ScimMultiValueOut>,
    /// Primary phone number entry, omitted when unset.
    #[serde(rename = "phoneNumbers", skip_serializing_if = "Vec::is_empty")]
    phone_numbers: Vec<ScimMultiValueOut>,
    /// Resource metadata.
    meta: ScimMetaOut,
}

impl UserViewRow {
    /// Formats this database row into an RFC 7643 User response.
    fn into_scim(self, app: &App) -> ScimUserOut {
        let id = self.account_id.to_string();
        let phone_numbers =
            if self.phone.is_empty() { Vec::new() } else { vec![ScimMultiValueOut { value: self.phone, kind: "work", primary: true }] };
        ScimUserOut {
            schemas: [SCHEMA_USER],
            external_id: self.external_id,
            user_name: self.user_name,
            name: ScimNameOut { formatted: self.full_name, given_name: self.given_name, family_name: self.family_name },
            display_name: self.display_name,
            title: self.title,
            timezone: self.time_zone,
            active: self.active,
            emails: vec![ScimMultiValueOut { value: self.email, kind: "work", primary: true }],
            phone_numbers,
            meta: ScimMetaOut {
                resource_type: "User",
                created: self.created_at.to_jiff().to_string(),
                last_modified: self.updated_at.to_jiff().to_string(),
                location: scim_location(app, &format!("/Users/{id}")),
            },
            id,
        }
    }
}

/// Incoming SCIM `name` sub-object accepted on `POST` and `PUT`.
#[derive(Default, Deserialize)]
struct ScimNameIn {
    /// Full formatted name.
    #[serde(default)]
    formatted: Option<String>,
    /// Given (first) name.
    #[serde(rename = "givenName", default)]
    given_name: Option<String>,
    /// Family (last) name.
    #[serde(rename = "familyName", default)]
    family_name: Option<String>,
}

/// Incoming SCIM multi-valued entry (email or phone) accepted on `POST`, `PUT`, and `PATCH`.
#[derive(Default, Deserialize)]
struct ScimMultiValueIn {
    /// Entry string value.
    #[serde(default)]
    value: Option<String>,
    /// Entry type (such as `"work"` or `"mobile"`).
    #[serde(rename = "type", default)]
    kind: Option<String>,
    /// Primary flag (accepted as JSON bool or Entra string `"True"`/`"False"`).
    #[serde(default)]
    primary: Option<Value>,
}

/// Incoming SCIM User payload accepted on `POST /Users` and `PUT /Users/{id}`.
#[derive(Deserialize)]
struct ScimUserIn {
    /// Required unique username.
    #[serde(rename = "userName", default)]
    user_name: Option<String>,
    /// Optional provider external ID.
    #[serde(rename = "externalId", default)]
    external_id: Option<String>,
    /// Optional structured name.
    #[serde(default)]
    name: Option<ScimNameIn>,
    /// Optional display name.
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    /// Optional job title.
    #[serde(default)]
    title: Option<String>,
    /// Optional IANA time zone.
    #[serde(default)]
    timezone: Option<String>,
    /// Optional active flag (boolean or `"True"`/`"False"` string).
    #[serde(default)]
    active: Option<Value>,
    /// Optional emails array.
    #[serde(default)]
    emails: Option<Vec<ScimMultiValueIn>>,
    /// Optional phone numbers array.
    #[serde(rename = "phoneNumbers", default)]
    phone_numbers: Option<Vec<ScimMultiValueIn>>,
}

/// Validated, normalized user fields extracted from a `POST` or `PUT` payload.
struct NormalizedUserInput {
    /// Unique SCIM `userName`.
    user_name: String,
    /// Lowercase verified email address.
    email: String,
    /// Lowercase email domain.
    domain: String,
    /// Optional provider `externalId`.
    external_id: Option<String>,
    /// Given name (may be empty).
    given_name: String,
    /// Family name (may be empty).
    family_name: String,
    /// Derived full name (1..=100 chars).
    full_name: String,
    /// Derived display name (1..=80 chars).
    display_name: String,
    /// Job title (0..=120 chars).
    title: String,
    /// Phone number (0..=40 chars).
    phone: String,
    /// Canonical IANA time zone, if set.
    time_zone: Option<String>,
    /// Desired active status.
    active: bool,
}

/// Incoming RFC 7644 `PatchOp` request body.
#[derive(Deserialize)]
struct PatchRequest {
    /// Ordered list of patch operations.
    #[serde(rename = "Operations", alias = "operations", default)]
    operations: Vec<PatchOperation>,
}

/// One operation inside a SCIM `PatchOp` request.
#[derive(Deserialize)]
struct PatchOperation {
    /// Operation name (`add`, `replace`, or `remove`, case-insensitive).
    op: String,
    /// Optional target attribute path.
    #[serde(default)]
    path: Option<String>,
    /// Optional replacement/addition value.
    #[serde(default)]
    value: Option<Value>,
}

/// Accumulated user changes parsed from one `PATCH /Users/{id}` request.
#[derive(Default)]
struct UserPatchChanges {
    /// New `userName`, if changed.
    user_name: Option<String>,
    /// New email address, if changed.
    email: Option<String>,
    /// New `externalId` (`Some(None)` clears it).
    external_id: Option<Option<String>>,
    /// New `name.givenName`.
    given_name: Option<String>,
    /// New `name.familyName`.
    family_name: Option<String>,
    /// Explicit `name.formatted`.
    formatted_name: Option<String>,
    /// New `displayName`.
    display_name: Option<String>,
    /// New `title`.
    title: Option<String>,
    /// New `phone`.
    phone: Option<String>,
    /// New `timezone` (`Some(None)` clears it).
    time_zone: Option<Option<String>>,
    /// New `active` state.
    active: Option<bool>,
}

/// Picks the preferred non-empty entry from a SCIM multi-valued array (`primary == true` first,
/// then `type == "work"`, then first non-empty entry).
fn pick_multi_value(entries: &[ScimMultiValueIn]) -> Option<String> {
    let valid: Vec<(&ScimMultiValueIn, &str)> =
        entries.iter().filter_map(|e| e.value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|v| (e, v))).collect();
    if let Some((_, v)) = valid.iter().find(|(e, _)| e.primary.as_ref().and_then(|p| parse_scim_bool(p, "primary").ok()) == Some(true)) {
        return Some((*v).to_owned());
    }
    if let Some((_, v)) = valid.iter().find(|(e, _)| e.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("work"))) {
        return Some((*v).to_owned());
    }
    valid.first().map(|(_, v)| (*v).to_owned())
}

/// Validates and trims an optional SCIM `externalId`.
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

/// Validates and trims a required SCIM `userName`.
fn normalize_user_name(raw: &str) -> Result<String, ScimError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_USER_NAME || trimmed.chars().any(char::is_control) {
        return Err(ScimError::invalid_value(format!("userName must be one line of up to {MAX_USER_NAME} characters.")));
    }
    Ok(trimmed.to_owned())
}

/// Cleans a name component (`givenName` / `familyName`), allowing empty values.
fn clean_name_part(raw: Option<&str>) -> Result<String, ScimError> {
    let Some(raw) = raw else { return Ok(String::new()) };
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_FULL_NAME || trimmed.chars().any(char::is_control) {
        return Err(ScimError::invalid_value(format!("Name components must be one line of up to {MAX_FULL_NAME} characters.")));
    }
    Ok(trimmed.to_owned())
}

/// Derives a valid Rivet `full_name` and `display_name` from SCIM name fields and email.
fn derive_names(
    formatted: Option<&str>,
    given_name: &str,
    family_name: &str,
    display_name_in: Option<&str>,
    email: &str,
) -> Result<(String, String), ScimError> {
    let formatted_clean = formatted.map(str::trim).filter(|s| !s.is_empty());
    let display_clean = display_name_in.map(str::trim).filter(|s| !s.is_empty());

    let combined = match (given_name.is_empty(), family_name.is_empty()) {
        (false, false) => Some(format!("{given_name} {family_name}")),
        (false, true) => Some(given_name.to_owned()),
        (true, false) => Some(family_name.to_owned()),
        (true, true) => None,
    };

    let full_candidate = formatted_clean.or(combined.as_deref()).or(display_clean);
    let full_name = match full_candidate {
        Some(raw) => check_line(raw, MAX_FULL_NAME, "Full name", true)?,
        None => derive_account_name(None, email),
    };

    let display_candidate = display_clean
        .or_else(|| (!given_name.is_empty()).then_some(given_name))
        .or_else(|| full_name.split_whitespace().next())
        .unwrap_or(&full_name);
    let display_name = if display_clean.is_some() {
        check_line(display_candidate, MAX_DISPLAY_NAME, "Display name", true)?
    } else {
        let truncated: String = display_candidate.chars().filter(|c| !c.is_control()).take(MAX_DISPLAY_NAME).collect();
        let trimmed = truncated.trim();
        if trimmed.is_empty() { "User".into() } else { trimmed.to_owned() }
    };

    Ok((full_name, display_name))
}

/// Validates and normalizes an incoming `POST` or `PUT` SCIM User payload.
fn normalize_user_input(input: ScimUserIn) -> Result<NormalizedUserInput, ScimError> {
    let raw_user_name = input.user_name.as_deref().ok_or_else(|| ScimError::invalid_value("userName is required."))?;
    let user_name = normalize_user_name(raw_user_name)?;
    let external_id = normalize_external_id(input.external_id.as_deref())?;

    let raw_email = input
        .emails
        .as_deref()
        .and_then(pick_multi_value)
        .or_else(|| user_name.contains('@').then(|| user_name.clone()))
        .ok_or_else(|| ScimError::invalid_value("Provide a valid email address in emails or userName."))?;
    let email = tidy_email(&raw_email)?;
    let domain = email_domain(&email).ok_or_else(|| ScimError::invalid_value("Provide a valid email address."))?;

    let name_in = input.name.unwrap_or_default();
    let given_name = clean_name_part(name_in.given_name.as_deref())?;
    let family_name = clean_name_part(name_in.family_name.as_deref())?;
    let (full_name, display_name) =
        derive_names(name_in.formatted.as_deref(), &given_name, &family_name, input.display_name.as_deref(), &email)?;

    let title = match input.title.as_deref() {
        Some(raw) => check_line(raw, MAX_TITLE, "Title", false)?,
        None => String::new(),
    };
    let phone = match input.phone_numbers.as_deref().and_then(pick_multi_value) {
        Some(raw) => check_line(&raw, MAX_PHONE, "Phone number", false)?,
        None => String::new(),
    };
    let time_zone = match input.timezone.as_deref() {
        Some(raw) => check_time_zone(raw)?,
        None => None,
    };
    let active = match input.active.as_ref() {
        Some(val) => parse_scim_bool(val, "active")?,
        None => true,
    };

    Ok(NormalizedUserInput {
        user_name,
        email,
        domain,
        external_id,
        given_name,
        family_name,
        full_name,
        display_name,
        title,
        phone,
        time_zone,
        active,
    })
}

/// Appends the `with org_users as (...)` CTE scoping visible SCIM users strictly to `org_id`'s
/// verified domains and (`scim_users` or memberships in `org_id`'s workspaces).
fn push_org_users_cte(
    qb: &mut QueryBuilder<Postgres>,
    org_id: OrgId,
    default_ws: Option<WorkspaceId>,
    verified_domains: Vec<String>,
    now: Timestamp,
) {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    qb.push(
        "with org_users as (
             select a.id as account_id,
                    a.email::text as email,
                    coalesce(su.user_name::text, a.email::text) as user_name,
                    su.external_id,
                    coalesce(su.given_name, '') as given_name,
                    coalesce(su.family_name, '') as family_name,
                    coalesce(rep.display_name, nullif(su.synced_display_name, ''), a.name) as display_name,
                    coalesce(rep.full_name, nullif(su.synced_full_name, ''), a.name) as full_name,
                    coalesce(rep.title, su.synced_title, '') as title,
                    coalesce(rep.phone, su.synced_phone, '') as phone,
                    coalesce(rep.time_zone, su.synced_time_zone) as time_zone,
                    case
                        when state.active_count > 0 then true
                        when state.total_count > 0 then false
                        else coalesce(su.active, false)
                    end as active,
                    coalesce(su.created_at, a.created_at) as created_at,
                    coalesce(su.updated_at, a.created_at) as updated_at
               from accounts a
               left join scim_users su on su.org_id = ",
    )
    .push_bind(org_id)
    .push(
        " and su.account_id = a.id
               left join lateral (
                   select m.display_name, m.full_name, m.title, m.phone, m.time_zone
                     from members m
                     join workspaces w on w.id = m.workspace_id
                    where w.org_id = ",
    )
    .push_bind(org_id)
    .push(" and m.account_id = a.id and not m.is_bot order by (m.workspace_id = ")
    .push_bind(default_ws)
    .push(
        ") desc nulls last, m.joined_at asc, m.id asc limit 1
               ) rep on true
               left join lateral (
                   select count(*) as total_count,
                          count(*) filter (
                              where m.deactivated_at is null
                                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > ",
    )
    .push_bind(now_sql)
    .push(
        ")
                          ) as active_count
                     from members m
                     join workspaces w on w.id = m.workspace_id
                    where w.org_id = ",
    )
    .push_bind(org_id)
    .push(
        " and m.account_id = a.id and not m.is_bot
               ) state on true
              where lower(split_part(a.email::text, '@', 2)) = any(",
    )
    .push_bind(verified_domains)
    .push(
        ")
                and (su.account_id is not null or state.total_count > 0)
         ) ",
    );
}

/// Appends parsed [`UserFilterClause`] predicates to `qb` after `where true`.
fn push_user_filter_clauses(qb: &mut QueryBuilder<Postgres>, clauses: &[UserFilterClause]) {
    for clause in clauses {
        match clause {
            UserFilterClause::UserName(val) => {
                qb.push(" and lower(u.user_name) = lower(").push_bind(val.clone()).push(")");
            }
            UserFilterClause::ExternalId(val) => {
                qb.push(" and u.external_id = ").push_bind(val.clone());
            }
            UserFilterClause::Id(Some(id)) => {
                qb.push(" and u.account_id = ").push_bind(*id);
            }
            UserFilterClause::Id(None) => {
                qb.push(" and false");
            }
            UserFilterClause::Email(val) => {
                qb.push(" and lower(u.email) = lower(").push_bind(val.clone()).push(")");
            }
            UserFilterClause::DisplayName(val) => {
                qb.push(" and lower(u.display_name) = lower(").push_bind(val.clone()).push(")");
            }
            UserFilterClause::Active(active) => {
                qb.push(" and u.active = ").push_bind(*active);
            }
        }
    }
}

/// Fetches a single visible SCIM User for `auth` by `account_id`, returning `None` if the account
/// is outside the organisation or outside its verified domains.
async fn fetch_user_view(
    db: &mut PgConnection,
    app: &App,
    auth: &ScimAuth,
    account_id: AccountId,
    now: Timestamp,
) -> Result<Option<UserViewRow>, ScimError> {
    let verified = app.sso.verified_domains_for_org(auth.org_id, &auth.org_slug);
    if verified.is_empty() {
        return Ok(None);
    }
    let default_ws = default_workspace_id(db, auth.org_id).await?;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("");
    push_org_users_cte(&mut qb, auth.org_id, default_ws, verified, now);
    qb.push(
        "select u.account_id, u.email, u.user_name, u.external_id, u.given_name, u.family_name,
                u.display_name, u.full_name, u.title, u.phone, u.time_zone, u.active, u.created_at, u.updated_at
           from org_users u
          where u.account_id = ",
    )
    .push_bind(account_id);
    let row: Option<UserViewRow> = qb.build_query_as().fetch_optional(db).await?;
    Ok(row)
}

/// `GET /scim/v2/Users`: lists and filters users belonging to the authenticated organisation.
pub(super) async fn list(State(app): State<App>, req: Request) -> Response {
    run_without_body(app, "scim.users.list", req, |app, auth, query| async move {
        let params = parse_list_params(query.as_deref())?;
        let clauses = match params.filter.as_deref() {
            Some(raw) => parse_user_filter(raw)?,
            None => Vec::new(),
        };
        let verified = app.sso.verified_domains_for_org(auth.org_id, &auth.org_slug);
        if verified.is_empty() {
            let body = list_response(0, params.start_index, Vec::<Value>::new());
            return Ok(scim_json(StatusCode::OK, &body));
        }

        let now = app.now();
        let mut tx = app.snapshot().await?;
        let default_ws = default_workspace_id(&mut tx, auth.org_id).await?;

        let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new("");
        push_org_users_cte(&mut count_qb, auth.org_id, default_ws, verified.clone(), now);
        count_qb.push("select count(*) from org_users u where true");
        push_user_filter_clauses(&mut count_qb, &clauses);
        let total: i64 = count_qb.build_query_scalar().fetch_one(&mut *tx).await?;

        if params.count == 0 || total == 0 {
            tx.commit().await?;
            let body = list_response(total, params.start_index, Vec::<Value>::new());
            return Ok(scim_json(StatusCode::OK, &body));
        }

        let offset = i64::try_from(params.start_index.saturating_sub(1)).unwrap_or(i64::MAX);
        let limit = i64::try_from(params.count).unwrap_or(100);
        let mut page_qb: QueryBuilder<Postgres> = QueryBuilder::new("");
        push_org_users_cte(&mut page_qb, auth.org_id, default_ws, verified, now);
        page_qb.push(
            "select u.account_id, u.email, u.user_name, u.external_id, u.given_name, u.family_name,
                    u.display_name, u.full_name, u.title, u.phone, u.time_zone, u.active, u.created_at, u.updated_at
               from org_users u
              where true",
        );
        push_user_filter_clauses(&mut page_qb, &clauses);
        page_qb.push(" order by u.account_id asc limit ").push_bind(limit).push(" offset ").push_bind(offset);

        let rows: Vec<UserViewRow> = page_qb.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;

        let resources: Vec<ScimUserOut> = rows.into_iter().map(|r| r.into_scim(&app)).collect();
        let body = list_response(total, params.start_index, resources);
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// `GET /scim/v2/Users/{id}`: fetches one user visible to the authenticated organisation.
pub(super) async fn get(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.users.get", req, move |app, auth, _query| async move {
        let Ok(account_id) = raw_id.parse::<AccountId>() else {
            return Err(ScimError::not_found("That user doesn't exist."));
        };
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let row = fetch_user_view(&mut tx, &app, &auth, account_id, now).await?;
        tx.commit().await?;
        let user = row.ok_or_else(|| ScimError::not_found("That user doesn't exist."))?;
        Ok(scim_json(StatusCode::OK, &user.into_scim(&app)))
    })
    .await
}

/// `POST /scim/v2/Users`: creates or links an account in a verified domain and adds it to the
/// organisation's default workspace.
pub(super) async fn create(State(app): State<App>, req: Request) -> Response {
    run_with_body(app, "scim.users.create", req, |app, auth, body| async move {
        let input: ScimUserIn =
            serde_json::from_slice(&body).map_err(|_| ScimError::invalid_syntax("The User request body isn't valid JSON."))?;
        let norm = normalize_user_input(input)?;

        if !app.sso.is_domain_verified(auth.org_id, &auth.org_slug, &norm.domain) {
            return Err(ScimError::forbidden(
                "That email domain isn't verified for this organisation. Ask the server operator to add it to RIVET_SSO_VERIFIED_DOMAINS.",
            ));
        }

        let now = app.now();
        let now_sql = jiff_sqlx::Timestamp::from(now);

        let default_ws = {
            let mut conn = app.db.acquire().await?;
            default_workspace_id(&mut conn, auth.org_id).await?
        }
        .ok_or_else(|| {
            ScimError::invalid_value(
                "Configure a default workspace on your organisation's SSO provider before provisioning users with SCIM.",
            )
        })?;

        let mut tx = app.begin_db().await?;
        // Global lock order: Tier 1 (domain) -> Tier 3 (account) -> Tier 4 (`scim_users`, `sessions`) -> Tier 5 (workspaces).
        lock_domain_shared(&mut tx, &norm.domain).await?;

        let existing_account: Option<(AccountId, bool)> =
            sqlx::query_as("select id, email_verified_at is not null from accounts where email = $1::citext for update")
                .bind(&norm.email)
                .fetch_optional(&mut *tx)
                .await?;

        let mut ended_sessions: Vec<SessionId> = Vec::new();
        let account_id = if let Some((account_id, email_confirmed)) = existing_account {
            // A retried create for an account already linked to this organisation must return 409 uniqueness.
            let already_linked: bool = sqlx::query_scalar("select exists(select from scim_users where org_id = $1 and account_id = $2)")
                .bind(auth.org_id)
                .bind(account_id)
                .fetch_one(&mut *tx)
                .await?;
            if already_linked {
                return Err(ScimError::uniqueness("A SCIM user for this email already exists in this organisation."));
            }
            if !email_confirmed {
                // Apply the exact same account takeover protection as the first OpenID Connect sign-in.
                ended_sessions = remove_unconfirmed_access(&mut tx, auth.org_id, account_id, now).await?;
            }
            sqlx::query("update accounts set email_verified_at = coalesce(email_verified_at, $2) where id = $1")
                .bind(account_id)
                .bind(now_sql)
                .execute(&mut *tx)
                .await?;
            account_id
        } else {
            let new_id = AccountId::new();
            let inserted = sqlx::query(
                "insert into accounts (id, email, name, password_hash, email_verified_at, created_at)
                 values ($1, $2, $3, null, $4, $4)",
            )
            .bind(new_id)
            .bind(&norm.email)
            .bind(&norm.full_name)
            .bind(now_sql)
            .execute(&mut *tx)
            .await;
            if let Err(error) = inserted {
                if is_duplicate(&error, "accounts_email_key") {
                    return Err(ScimError::uniqueness("An account with that email already exists."));
                }
                return Err(error.into());
            }
            new_id
        };

        let linked = sqlx::query(
            "insert into scim_users (org_id, account_id, external_id, user_name, given_name, family_name,
                                     synced_display_name, synced_full_name, synced_title, synced_phone,
                                     synced_time_zone, active, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
        )
        .bind(auth.org_id)
        .bind(account_id)
        .bind(norm.external_id.as_deref())
        .bind(&norm.user_name)
        .bind(&norm.given_name)
        .bind(&norm.family_name)
        .bind(&norm.display_name)
        .bind(&norm.full_name)
        .bind(&norm.title)
        .bind(&norm.phone)
        .bind(norm.time_zone.as_deref())
        .bind(norm.active)
        .bind(now_sql)
        .execute(&mut *tx)
        .await;
        if let Err(error) = linked {
            if is_duplicate(&error, "scim_users_pkey")
                || is_duplicate(&error, "scim_users_org_id_user_name_key")
                || is_duplicate(&error, "scim_users_org_external_id")
            {
                return Err(ScimError::uniqueness("A SCIM user with that userName or externalId already exists."));
            }
            return Err(error.into());
        }

        // If creating directly as inactive, end sessions when the account has no active access to
        // any other organisation (Tier 4, before Tier 5 workspace locks).
        if !norm.active {
            let revoked = end_org_scoped_sessions(&mut tx, auth.org_id, account_id, now).await?;
            ended_sessions.extend(revoked);
        }

        // Collect all workspaces in this organisation to touch in strictly ascending ID order.
        let mut target_workspaces: Vec<WorkspaceId> = sqlx::query_scalar(
            "select w.id
               from members m
               join workspaces w on w.id = m.workspace_id
              where w.org_id = $1 and m.account_id = $2 and not m.is_bot
              order by w.id",
        )
        .bind(auth.org_id)
        .bind(account_id)
        .fetch_all(&mut *tx)
        .await?;
        if !target_workspaces.contains(&default_ws) {
            target_workspaces.push(default_ws);
            target_workspaces.sort_unstable();
        }

        let mut ended_members: Vec<(WorkspaceId, MemberId)> = Vec::new();
        let mut change = Change::within(&app, tx, target_workspaces[0]).await?;
        for (idx, &ws_id) in target_workspaces.iter().enumerate() {
            if idx > 0 {
                change.advance_workspace(ws_id).await?;
            }
            let existing = members::fetch_member_by_account(change.db(), ws_id, account_id).await?;
            let audit_actor = resolve_audit_actor(change.db(), ws_id, auth.created_by).await?;

            if ws_id == default_ws && existing.is_none() {
                if norm.active {
                    let member_id = workspaces::add_member_with_guest(
                        &mut change,
                        ws_id,
                        account_id,
                        Role::Member,
                        now,
                        None,
                        &[],
                        workspaces::ClaimPolicy::VerifiedOnly,
                    )
                    .await?;
                    // Apply SCIM profile fields onto the newly created membership row.
                    apply_profile_fields_in_change(
                        &mut change,
                        ws_id,
                        member_id,
                        Some(&norm.display_name),
                        Some(&norm.full_name),
                        Some(&norm.title),
                        Some(&norm.phone),
                        Some(norm.time_zone.as_deref()),
                        now,
                    )
                    .await?;
                    let actor_id = audit_actor.unwrap_or(member_id);
                    record_audit(
                        &mut change,
                        ws_id,
                        actor_id,
                        "member.joined",
                        "member",
                        Some(member_id.0),
                        json!({ "via": "scim", "token_id": auth.token_id, "role": Role::Member }),
                        now,
                    )
                    .await?;
                } else {
                    let claimed = workspaces::claim_unclaimed_member_inactive(
                        &mut change,
                        ws_id,
                        account_id,
                        &norm.display_name,
                        &norm.full_name,
                        &norm.title,
                        &norm.phone,
                        norm.time_zone.as_deref(),
                        audit_actor,
                        now,
                    )
                    .await?;
                    let row: MemberRow = match claimed {
                        Some(row) => row,
                        None => {
                            let member_id = MemberId::new();
                            sqlx::query_as(concat!(
                                "insert into members (id, workspace_id, account_id, role, display_name, full_name, title, phone,
                                                      time_zone, deactivated_at, deactivated_by, left_voluntarily, joined_at)
                                 values ($1, $2, $3, 'member', $4, $5, $6, $7, $8, $9, $10, false, $9)
                                 returning ",
                                member_columns!()
                            ))
                            .bind(member_id)
                            .bind(ws_id)
                            .bind(account_id)
                            .bind(&norm.display_name)
                            .bind(&norm.full_name)
                            .bind(&norm.title)
                            .bind(&norm.phone)
                            .bind(norm.time_zone.as_deref())
                            .bind(now_sql)
                            .bind(audit_actor)
                            .fetch_one(change.db())
                            .await?
                        }
                    };
                    let member_id = row.id;
                    members::announce(&mut change, row.into_member(now)).await?;
                    if let Some(actor_id) = audit_actor {
                        record_audit(
                            &mut change,
                            ws_id,
                            actor_id,
                            "member.deactivated",
                            "member",
                            Some(member_id.0),
                            json!({ "via": "scim", "token_id": auth.token_id, "role": Role::Member }),
                            now,
                        )
                        .await?;
                    }
                }
                continue;
            }

            let Some(before) = existing else { continue };
            let member_id = before.id;
            if norm.active {
                if before.is_inactive(now) {
                    let (_, changed) =
                        reactivate_member_in_change(&mut change, ws_id, before, None, audit_actor, Some("scim"), now).await?;
                    if changed {
                        ensure_joined_default_channels_if_empty(&mut change, ws_id, member_id, now).await?;
                    }
                }
                apply_profile_fields_in_change(
                    &mut change,
                    ws_id,
                    member_id,
                    Some(&norm.display_name),
                    Some(&norm.full_name),
                    (!norm.title.is_empty()).then_some(norm.title.as_str()),
                    (!norm.phone.is_empty()).then_some(norm.phone.as_str()),
                    norm.time_zone.as_deref().map(Some),
                    now,
                )
                .await?;
            } else {
                // Check last-owner before modifying profile fields so a 409 conflict rolls back
                // cleanly, then apply profile fields before deactivating so synced values stay in sync.
                if before.role == Role::Owner
                    && before.deactivated_at.is_none()
                    && !has_another_owner(change.db(), ws_id, member_id).await?
                {
                    return Err(last_owner_conflict());
                }
                apply_profile_fields_in_change(
                    &mut change,
                    ws_id,
                    member_id,
                    Some(&norm.display_name),
                    Some(&norm.full_name),
                    (!norm.title.is_empty()).then_some(norm.title.as_str()),
                    (!norm.phone.is_empty()).then_some(norm.phone.as_str()),
                    norm.time_zone.as_deref().map(Some),
                    now,
                )
                .await?;
                let fresh = members::fetch_member(change.db(), ws_id, member_id).await?.unwrap_or(before);
                match deactivate_member_in_change(&mut change, ws_id, fresh, audit_actor, audit_actor, Some("scim"), now).await? {
                    DeactivateOutcome::Deactivated(_) => ended_members.push((ws_id, member_id)),
                    DeactivateOutcome::AlreadyDeactivated(_) => {}
                    DeactivateOutcome::LastOwner => {
                        return Err(last_owner_conflict());
                    }
                }
            }
        }

        change.commit().await?;
        publish_deactivation_notices(&app, ended_members, ended_sessions).await;

        let mut tx = app.snapshot().await?;
        let created = fetch_user_view(&mut tx, &app, &auth, account_id, now).await?.ok_or_else(ScimError::internal)?;
        tx.commit().await?;
        let out = created.into_scim(&app);
        let location = out.meta.location.clone();
        Ok(scim_created(&out, &location))
    })
    .await
}

/// `PUT /scim/v2/Users/{id}`: replaces a SCIM User resource, keeping a person's own later profile
/// edits unless the identity provider sends a value different from its last synced value.
pub(super) async fn replace(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_with_body(app, "scim.users.replace", req, move |app, auth, body| async move {
        let Ok(account_id) = raw_id.parse::<AccountId>() else {
            return Err(ScimError::not_found("That user doesn't exist."));
        };
        let input: ScimUserIn =
            serde_json::from_slice(&body).map_err(|_| ScimError::invalid_syntax("The User request body isn't valid JSON."))?;
        let norm = normalize_user_input(input)?;

        if !app.sso.is_domain_verified(auth.org_id, &auth.org_slug, &norm.domain) {
            return Err(ScimError::forbidden(
                "That email domain isn't verified for this organisation. Ask the server operator to add it to RIVET_SSO_VERIFIED_DOMAINS.",
            ));
        }

        let now = app.now();
        let snapshot_user = {
            let mut tx = app.snapshot().await?;
            let found = fetch_user_view(&mut tx, &app, &auth, account_id, now).await?;
            tx.commit().await?;
            found.ok_or_else(|| ScimError::not_found("That user doesn't exist."))?
        };

        let changes = UserPatchChanges {
            user_name: Some(norm.user_name),
            email: (!norm.email.eq_ignore_ascii_case(&snapshot_user.email)).then_some(norm.email),
            external_id: Some(norm.external_id),
            given_name: Some(norm.given_name),
            family_name: Some(norm.family_name),
            formatted_name: Some(norm.full_name),
            display_name: Some(norm.display_name),
            title: Some(norm.title),
            phone: Some(norm.phone),
            time_zone: Some(norm.time_zone),
            active: Some(norm.active),
        };
        apply_user_changes(&app, &auth, account_id, changes, now).await?;

        let mut tx = app.snapshot().await?;
        let updated = fetch_user_view(&mut tx, &app, &auth, account_id, now)
            .await?
            .ok_or_else(|| ScimError::not_found("That user doesn't exist."))?;
        tx.commit().await?;
        Ok(scim_json(StatusCode::OK, &updated.into_scim(&app)))
    })
    .await
}

/// `PATCH /scim/v2/Users/{id}`: applies RFC 7644 `PatchOp` operations, including Okta and
/// Microsoft Entra ID variants (`Add`/`Replace`/`Remove`, pathless `replace`, string `"False"`,
/// and bracketed `emails[type eq "work"].value` / `phoneNumbers[...].value`).
pub(super) async fn patch(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_with_body(app, "scim.users.patch", req, move |app, auth, body| async move {
        let Ok(account_id) = raw_id.parse::<AccountId>() else {
            return Err(ScimError::not_found("That user doesn't exist."));
        };
        let patch_req: PatchRequest = serde_json::from_slice(&body)
            .map_err(|_| ScimError::invalid_syntax("The PatchOp request body isn't valid JSON."))?;
        if patch_req.operations.len() > MAX_PATCH_OPERATIONS {
            return Err(ScimError::too_many(format!("A PATCH request can include up to {MAX_PATCH_OPERATIONS} operations.")));
        }
        let changes = parse_user_patch_ops(&patch_req.operations)?;

        if let Some(new_email) = changes.email.as_deref() {
            let domain = email_domain(new_email).ok_or_else(|| ScimError::invalid_value("Provide a valid email address."))?;
            if !app.sso.is_domain_verified(auth.org_id, &auth.org_slug, &domain) {
                return Err(ScimError::forbidden(
                    "That email domain isn't verified for this organisation. Ask the server operator to add it to RIVET_SSO_VERIFIED_DOMAINS.",
                ));
            }
        }

        let now = app.now();
        apply_user_changes(&app, &auth, account_id, changes, now).await?;

        let mut tx = app.snapshot().await?;
        let updated = fetch_user_view(&mut tx, &app, &auth, account_id, now)
            .await?
            .ok_or_else(|| ScimError::not_found("That user doesn't exist."))?;
        tx.commit().await?;
        Ok(scim_json(StatusCode::OK, &updated.into_scim(&app)))
    })
    .await
}

/// `DELETE /scim/v2/Users/{id}`: deactivates the user in every workspace of this organisation,
/// ends eligible sessions and open gateways, and answers `204 No Content`.
pub(super) async fn delete(State(app): State<App>, Path(raw_id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.users.delete", req, move |app, auth, _query| async move {
        let Ok(account_id) = raw_id.parse::<AccountId>() else {
            return Err(ScimError::not_found("That user doesn't exist."));
        };
        let now = app.now();
        let changes = UserPatchChanges { active: Some(false), ..UserPatchChanges::default() };
        apply_user_changes(&app, &auth, account_id, changes, now).await?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

/// Parses all operations in a `PATCH /Users/{id}` request into a [`UserPatchChanges`] delta.
fn parse_user_patch_ops(ops: &[PatchOperation]) -> Result<UserPatchChanges, ScimError> {
    let mut out = UserPatchChanges::default();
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
                apply_pathless_user_object(&mut out, map)?;
            }
            (verb, Some(raw_path)) => {
                if is_extension_urn_path(raw_path) {
                    // Ignore standard SCIM extension attributes (such as Enterprise User department/manager).
                    continue;
                }
                let normalized = normalize_patch_path(raw_path)?;
                apply_user_patch_field(&mut out, verb, &normalized, op.value.as_ref())?;
            }
            _ => unreachable!(),
        }
    }
    Ok(out)
}

/// Applies every key/value pair inside a pathless `add` / `replace` object, handling both nested
/// objects (`{"name": {"givenName": "Ada"}}`) and Entra-style dotted/filtered keys
/// (`{"name.givenName": "Ada", "emails[type eq \"work\"].value": "ada@acme.com"}`).
fn apply_pathless_user_object(out: &mut UserPatchChanges, map: &Map<String, Value>) -> Result<(), ScimError> {
    for (raw_key, val) in map {
        if is_extension_urn_path(raw_key) || raw_key.eq_ignore_ascii_case("schemas") || raw_key.eq_ignore_ascii_case("id") {
            continue;
        }
        let normalized = normalize_patch_path(raw_key)?;
        apply_user_patch_field(out, "replace", &normalized, Some(val))?;
    }
    Ok(())
}

/// Applies one normalized attribute update to [`UserPatchChanges`].
fn apply_user_patch_field(out: &mut UserPatchChanges, verb: &str, path: &str, value: Option<&Value>) -> Result<(), ScimError> {
    let is_remove = verb == "remove";
    match path {
        "active" => {
            if is_remove {
                return Err(ScimError::invalid_value("active cannot be removed."));
            }
            let val = value.ok_or_else(|| ScimError::invalid_value("active requires a boolean value."))?;
            out.active = Some(parse_scim_bool(val, "active")?);
        }
        "username" => {
            if is_remove {
                return Err(ScimError::invalid_value("userName cannot be removed."));
            }
            let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("userName must be a string."))?;
            out.user_name = Some(normalize_user_name(raw)?);
        }
        "externalid" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.external_id = Some(None);
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("externalId must be a string."))?;
                out.external_id = Some(normalize_external_id(Some(raw))?);
            }
        }
        "displayname" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.display_name = Some(String::new());
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("displayName must be a string."))?;
                out.display_name = Some(check_line(raw, MAX_DISPLAY_NAME, "Display name", false)?);
            }
        }
        "title" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.title = Some(String::new());
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("title must be a string."))?;
                out.title = Some(check_line(raw, MAX_TITLE, "Title", false)?);
            }
        }
        "timezone" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.time_zone = Some(None);
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("timezone must be a string."))?;
                out.time_zone = Some(check_time_zone(raw)?);
            }
        }
        "name" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.given_name = Some(String::new());
                out.family_name = Some(String::new());
            } else {
                let Some(obj) = value.and_then(Value::as_object) else {
                    return Err(ScimError::invalid_value("name must be an object."));
                };
                if let Some(v) = obj.get("givenName") {
                    out.given_name = Some(clean_name_part(v.as_str())?);
                }
                if let Some(v) = obj.get("familyName") {
                    out.family_name = Some(clean_name_part(v.as_str())?);
                }
                if let Some(v) = obj.get("formatted") {
                    out.formatted_name = Some(match v.as_str() {
                        Some(s) => check_line(s, MAX_FULL_NAME, "Full name", false)?,
                        None if v.is_null() => String::new(),
                        None => return Err(ScimError::invalid_value("name.formatted must be a string.")),
                    });
                }
            }
        }
        "name.givenname" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.given_name = Some(String::new());
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("name.givenName must be a string."))?;
                out.given_name = Some(clean_name_part(Some(raw))?);
            }
        }
        "name.familyname" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.family_name = Some(String::new());
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("name.familyName must be a string."))?;
                out.family_name = Some(clean_name_part(Some(raw))?);
            }
        }
        "name.formatted" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.formatted_name = Some(String::new());
            } else {
                let raw = value.and_then(Value::as_str).ok_or_else(|| ScimError::invalid_value("name.formatted must be a string."))?;
                out.formatted_name = Some(check_line(raw, MAX_FULL_NAME, "Full name", false)?);
            }
        }
        "emails" | "emails.value" => {
            if is_remove {
                return Err(ScimError::invalid_value("A user's primary email address cannot be removed."));
            }
            let extracted = extract_patch_multi_value(value, "emails")?;
            let Some(raw) = extracted else {
                return Err(ScimError::invalid_value("Provide a non-empty email address."));
            };
            out.email = Some(tidy_email(&raw)?);
        }
        "phonenumbers" | "phonenumbers.value" => {
            if is_remove || matches!(value, None | Some(Value::Null)) {
                out.phone = Some(String::new());
            } else {
                let extracted = extract_patch_multi_value(value, "phoneNumbers")?;
                out.phone = Some(match extracted {
                    Some(raw) => check_line(&raw, MAX_PHONE, "Phone number", false)?,
                    None => String::new(),
                });
            }
        }
        // Ignore other standard RFC 7643 User attributes that Rivet does not store (such as
        // preferredLanguage, locale, nickName, profileUrl, userType, addresses, ims, photos,
        // entitlements, roles, x509Certificates) so real Okta/Entra mappings succeed cleanly.
        "preferredlanguage"
        | "locale"
        | "nickname"
        | "profileurl"
        | "usertype"
        | "addresses"
        | "ims"
        | "photos"
        | "entitlements"
        | "roles"
        | "x509certificates"
        | "name.middlename"
        | "name.honorificprefix"
        | "name.honorificsuffix" => {}
        _ if path.starts_with("addresses.") || path.starts_with("emails.") || path.starts_with("phonenumbers.") => {}
        _ => return Err(ScimError::invalid_path("Unsupported attribute path in User PATCH.")),
    }
    Ok(())
}

/// Extracts one value string from a PATCH `value` targeting `emails` or `phoneNumbers` (accepts a
/// plain string, a single `{ "value": "..." }` object, or an array of such objects).
fn extract_patch_multi_value(value: Option<&Value>, field: &str) -> Result<Option<String>, ScimError> {
    let Some(value) = value else { return Ok(None) };
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Value::Object(_) => {
            let entry: ScimMultiValueIn =
                serde_json::from_value(value.clone()).map_err(|_| ScimError::invalid_value(format!("{field} entry is malformed.")))?;
            Ok(pick_multi_value(&[entry]))
        }
        Value::Array(_) => {
            let entries: Vec<ScimMultiValueIn> =
                serde_json::from_value(value.clone()).map_err(|_| ScimError::invalid_value(format!("{field} array is malformed.")))?;
            Ok(pick_multi_value(&entries))
        }
        _ => Err(ScimError::invalid_value(format!("{field} value is invalid."))),
    }
}

/// Applies validated [`UserPatchChanges`] to `account_id` inside `auth.org_id`, obeying the global
/// lock order, preserving user edits when the provider sends unchanged values, and skipping
/// workspace locks entirely when no workspace-visible state changes.
async fn apply_user_changes(
    app: &App,
    auth: &ScimAuth,
    account_id: AccountId,
    changes: UserPatchChanges,
    now: Timestamp,
) -> Result<(), ScimError> {
    let verified = app.sso.verified_domains_for_org(auth.org_id, &auth.org_slug);
    if verified.is_empty() {
        return Err(ScimError::not_found("That user doesn't exist."));
    }

    // Read the current email and representative view outside locks so we know which domain(s) to
    // lock at Tier 1 and fail fast without touching any lock for unknown/cross-org users.
    let pre_view = {
        let mut tx = app.snapshot().await?;
        let found = fetch_user_view(&mut tx, app, auth, account_id, now).await?;
        tx.commit().await?;
        found.ok_or_else(|| ScimError::not_found("That user doesn't exist."))?
    };

    let mut domains_to_lock = Vec::with_capacity(2);
    if let Some(old_dom) = email_domain(&pre_view.email) {
        domains_to_lock.push(old_dom);
    }
    if let Some(new_email) = changes.email.as_deref()
        && let Some(new_dom) = email_domain(new_email)
    {
        domains_to_lock.push(new_dom);
    }

    let now_sql = jiff_sqlx::Timestamp::from(now);
    let mut tx = app.begin_db().await?;
    // Tier 1: shared domain advisory lock(s) in ascending order.
    lock_domains_shared(&mut tx, &domains_to_lock).await?;

    // Tier 3: lock the account row and re-verify it still belongs to a verified domain of this org.
    let account_row: Option<(String, String)> =
        sqlx::query_as("select email::text, name from accounts where id = $1 for update").bind(account_id).fetch_optional(&mut *tx).await?;
    let Some((current_email, current_account_name)) = account_row else {
        return Err(ScimError::not_found("That user doesn't exist."));
    };
    let current_domain = email_domain(&current_email).ok_or_else(|| ScimError::not_found("That user doesn't exist."))?;
    if !app.sso.is_domain_verified(auth.org_id, &auth.org_slug, &current_domain) {
        return Err(ScimError::not_found("That user doesn't exist."));
    }

    // Tier 4: load `scim_users` if present, and confirm the account belongs to this org.
    let existing_scim: Option<ScimUserRecord> = sqlx::query_as(
        "select external_id, user_name::text as user_name, given_name, family_name,
                synced_display_name, synced_full_name, synced_title, synced_phone,
                synced_time_zone, active
           from scim_users
          where org_id = $1 and account_id = $2
          for update",
    )
    .bind(auth.org_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;

    let org_workspaces: Vec<WorkspaceId> = sqlx::query_scalar(
        "select w.id
           from members m
           join workspaces w on w.id = m.workspace_id
          where w.org_id = $1 and m.account_id = $2 and not m.is_bot
          order by w.id",
    )
    .bind(auth.org_id)
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await?;

    if existing_scim.is_none() && org_workspaces.is_empty() {
        return Err(ScimError::not_found("That user doesn't exist."));
    }

    // Build baseline synced values: from `scim_users` when already linked, otherwise from the
    // person's live profile so fields explicitly changed in this request take effect.
    let base = match existing_scim.clone() {
        Some(rec) => rec,
        None => ScimUserRecord {
            external_id: None,
            user_name: current_email.clone(),
            given_name: String::new(),
            family_name: String::new(),
            synced_display_name: pre_view.display_name.clone(),
            synced_full_name: pre_view.full_name.clone(),
            synced_title: pre_view.title.clone(),
            synced_phone: pre_view.phone.clone(),
            synced_time_zone: pre_view.time_zone.clone(),
            active: pre_view.active,
        },
    };

    // Handle email change (only inside verified domains and only when not active in another org).
    let next_email = match changes.email {
        Some(ref candidate) if !candidate.eq_ignore_ascii_case(&current_email) => {
            let new_dom = email_domain(candidate).ok_or_else(|| ScimError::invalid_value("Provide a valid email address."))?;
            if !app.sso.is_domain_verified(auth.org_id, &auth.org_slug, &new_dom) {
                return Err(ScimError::forbidden("That email domain isn't verified for this organisation."));
            }
            if has_other_org_access(&mut tx, auth.org_id, account_id, now).await? {
                return Err(ScimError::forbidden("Cannot change the email address of an account that belongs to another organisation."));
            }
            let updated =
                sqlx::query("update accounts set email = $2 where id = $1").bind(account_id).bind(candidate).execute(&mut *tx).await;
            if let Err(error) = updated {
                if is_duplicate(&error, "accounts_email_key") {
                    return Err(ScimError::uniqueness("Another account already uses that email address."));
                }
                return Err(error.into());
            }
            candidate.clone()
        }
        _ => current_email.clone(),
    };

    let next_user_name = changes.user_name.unwrap_or_else(|| base.user_name.clone());
    let next_external_id = match changes.external_id {
        Some(v) => v,
        None => base.external_id.clone(),
    };
    let next_given = changes.given_name.unwrap_or_else(|| base.given_name.clone());
    let next_family = changes.family_name.unwrap_or_else(|| base.family_name.clone());

    // Compute provider's incoming full_name (if name/formatted changed).
    let incoming_full_name: Option<String> = if let Some(formatted) = changes.formatted_name.as_deref() {
        let trimmed = formatted.trim();
        if !trimmed.is_empty() {
            Some(check_line(trimmed, MAX_FULL_NAME, "Full name", true)?)
        } else {
            let combined = format!("{next_given} {next_family}").trim().to_owned();
            (!combined.is_empty()).then_some(combined)
        }
    } else if next_given != base.given_name || next_family != base.family_name {
        let combined = format!("{next_given} {next_family}").trim().to_owned();
        (!combined.is_empty()).then_some(combined)
    } else {
        None
    };

    // Three-way merge: only overwrite a member's profile field when the provider sends a value
    // that differs from the last value SCIM synced (`base.synced_*`). This preserves a person's
    // own later edits in Rivet across periodic provider syncs.
    let apply_full_name = incoming_full_name.filter(|v| v != &base.synced_full_name);
    let apply_display_name = changes.display_name.filter(|v| !v.is_empty() && v != &base.synced_display_name);
    let apply_title = changes.title.filter(|v| v != &base.synced_title);
    let apply_phone = changes.phone.filter(|v| v != &base.synced_phone);
    let apply_time_zone = changes.time_zone.filter(|v| v != &base.synced_time_zone);

    let next_synced_full_name = apply_full_name.clone().unwrap_or_else(|| base.synced_full_name.clone());
    let next_synced_display_name = apply_display_name.clone().unwrap_or_else(|| base.synced_display_name.clone());
    let next_synced_title = apply_title.clone().unwrap_or_else(|| base.synced_title.clone());
    let next_synced_phone = apply_phone.clone().unwrap_or_else(|| base.synced_phone.clone());
    let next_synced_time_zone = apply_time_zone.clone().unwrap_or_else(|| base.synced_time_zone.clone());
    let desired_active = changes.active;
    let next_active_flag = desired_active.unwrap_or(base.active);

    // Update `accounts.name` only when SCIM changed `full_name` and no other org uses this account.
    if let Some(ref new_full) = apply_full_name
        && new_full != &current_account_name
        && !has_other_org_access(&mut tx, auth.org_id, account_id, now).await?
    {
        sqlx::query("update accounts set name = $2 where id = $1").bind(account_id).bind(new_full).execute(&mut *tx).await?;
    }

    // Upsert `scim_users` (Tier 4).
    let scim_metadata_changed = existing_scim.is_none()
        || next_external_id != base.external_id
        || !next_user_name.eq_ignore_ascii_case(&base.user_name)
        || next_given != base.given_name
        || next_family != base.family_name
        || next_synced_display_name != base.synced_display_name
        || next_synced_full_name != base.synced_full_name
        || next_synced_title != base.synced_title
        || next_synced_phone != base.synced_phone
        || next_synced_time_zone != base.synced_time_zone
        || next_active_flag != base.active;

    if scim_metadata_changed {
        let upserted = sqlx::query(
            "insert into scim_users (org_id, account_id, external_id, user_name, given_name, family_name,
                                     synced_display_name, synced_full_name, synced_title, synced_phone,
                                     synced_time_zone, active, created_at, updated_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)
             on conflict (org_id, account_id) do update
                set external_id = excluded.external_id,
                    user_name = excluded.user_name,
                    given_name = excluded.given_name,
                    family_name = excluded.family_name,
                    synced_display_name = excluded.synced_display_name,
                    synced_full_name = excluded.synced_full_name,
                    synced_title = excluded.synced_title,
                    synced_phone = excluded.synced_phone,
                    synced_time_zone = excluded.synced_time_zone,
                    active = excluded.active,
                    updated_at = excluded.updated_at",
        )
        .bind(auth.org_id)
        .bind(account_id)
        .bind(next_external_id.as_deref())
        .bind(&next_user_name)
        .bind(&next_given)
        .bind(&next_family)
        .bind(&next_synced_display_name)
        .bind(&next_synced_full_name)
        .bind(&next_synced_title)
        .bind(&next_synced_phone)
        .bind(next_synced_time_zone.as_deref())
        .bind(next_active_flag)
        .bind(now_sql)
        .execute(&mut *tx)
        .await;
        if let Err(error) = upserted {
            if is_duplicate(&error, "scim_users_org_id_user_name_key") || is_duplicate(&error, "scim_users_org_external_id") {
                return Err(ScimError::uniqueness("Another SCIM user in this organisation already uses that userName or externalId."));
            }
            return Err(error.into());
        }
    }

    let has_profile_updates = apply_display_name.is_some()
        || apply_full_name.is_some()
        || apply_title.is_some()
        || apply_phone.is_some()
        || apply_time_zone.is_some();

    let mut target_workspaces = org_workspaces;
    let mut needs_active_change = false;
    if let Some(want_active) = desired_active {
        if want_active {
            if target_workspaces.is_empty() {
                if let Some(default_ws) = default_workspace_id(&mut tx, auth.org_id).await? {
                    target_workspaces.push(default_ws);
                    needs_active_change = true;
                }
            } else {
                // Only lock workspaces for reactivation if at least one membership is actually inactive.
                needs_active_change = sqlx::query_scalar(
                    "select exists(
                         select from members m
                         join workspaces w on w.id = m.workspace_id
                        where w.org_id = $1 and m.account_id = $2 and not m.is_bot
                          and (m.deactivated_at is not null
                               or (m.role = 'guest' and m.guest_expires_at is not null and m.guest_expires_at <= $3))
                     )",
                )
                .bind(auth.org_id)
                .bind(account_id)
                .bind(now_sql)
                .fetch_one(&mut *tx)
                .await?;
            }
        } else {
            // Only lock workspaces for deactivation if at least one membership isn't already admin/SCIM-deactivated.
            needs_active_change = sqlx::query_scalar(
                "select exists(
                     select from members m
                     join workspaces w on w.id = m.workspace_id
                    where w.org_id = $1 and m.account_id = $2 and not m.is_bot
                      and (m.deactivated_at is null or m.left_voluntarily)
                 )",
            )
            .bind(auth.org_id)
            .bind(account_id)
            .fetch_one(&mut *tx)
            .await?;
        }
    }

    // End sessions at Tier 4 (before Tier 5 workspace locks) when deactivating, so a last-owner
    // failure in Tier 5 rolls back session deletion atomically alongside every workspace.
    let ended_sessions =
        if desired_active == Some(false) { end_org_scoped_sessions(&mut tx, auth.org_id, account_id, now).await? } else { Vec::new() };

    let needs_workspace_write = needs_active_change || has_profile_updates;
    if !needs_workspace_write || target_workspaces.is_empty() {
        tx.commit().await?;
        if !ended_sessions.is_empty() {
            app.bus.publish(Notice::SessionsEnded { sessions: ended_sessions }).await;
        }
        return Ok(());
    }

    // Avoid locking workspaces when `active` is unchanged and no profile fields changed.
    let mut ended_members: Vec<(WorkspaceId, MemberId)> = Vec::new();
    let mut change = Change::within(app, tx, target_workspaces[0]).await?;
    for (idx, &ws_id) in target_workspaces.iter().enumerate() {
        if idx > 0 {
            change.advance_workspace(ws_id).await?;
        }
        let audit_actor = resolve_audit_actor(change.db(), ws_id, auth.created_by).await?;
        let existing = members::fetch_member_by_account(change.db(), ws_id, account_id).await?;

        let Some(before) = existing else {
            // Only reachable when reactivating a SCIM user who had no workspace membership yet.
            if desired_active == Some(true) {
                let member_id = workspaces::add_member_with_guest(
                    &mut change,
                    ws_id,
                    account_id,
                    Role::Member,
                    now,
                    None,
                    &[],
                    workspaces::ClaimPolicy::VerifiedOnly,
                )
                .await?;
                apply_profile_fields_in_change(
                    &mut change,
                    ws_id,
                    member_id,
                    Some(&next_synced_display_name),
                    Some(&next_synced_full_name),
                    Some(&next_synced_title),
                    Some(&next_synced_phone),
                    Some(next_synced_time_zone.as_deref()),
                    now,
                )
                .await?;
                let actor_id = audit_actor.unwrap_or(member_id);
                record_audit(
                    &mut change,
                    ws_id,
                    actor_id,
                    "member.joined",
                    "member",
                    Some(member_id.0),
                    json!({ "via": "scim", "token_id": auth.token_id, "role": Role::Member }),
                    now,
                )
                .await?;
            }
            continue;
        };

        let member_id = before.id;
        match desired_active {
            Some(false) => {
                // Pre-verify last-owner protection before applying profile updates so a 409
                // conflict rolls back cleanly, then apply any profile changes before deactivating
                // so `synced_*` and the stored member profile never diverge on later reactivation.
                if before.role == Role::Owner
                    && before.deactivated_at.is_none()
                    && !has_another_owner(change.db(), ws_id, member_id).await?
                {
                    return Err(last_owner_conflict());
                }
                let before = if has_profile_updates {
                    let changed_fields = apply_profile_fields_in_change(
                        &mut change,
                        ws_id,
                        member_id,
                        apply_display_name.as_deref(),
                        apply_full_name.as_deref(),
                        apply_title.as_deref(),
                        apply_phone.as_deref(),
                        apply_time_zone.as_ref().map(|opt| opt.as_deref()),
                        now,
                    )
                    .await?;
                    if !changed_fields.is_empty()
                        && let Some(actor_id) = audit_actor
                    {
                        record_audit(
                            &mut change,
                            ws_id,
                            actor_id,
                            "member.profile_updated",
                            "member",
                            Some(member_id.0),
                            json!({ "via": "scim", "token_id": auth.token_id, "fields": changed_fields }),
                            now,
                        )
                        .await?;
                    }
                    members::fetch_member(change.db(), ws_id, member_id).await?.unwrap_or(before)
                } else {
                    before
                };
                match deactivate_member_in_change(&mut change, ws_id, before, audit_actor, audit_actor, Some("scim"), now).await? {
                    DeactivateOutcome::Deactivated(_) => ended_members.push((ws_id, member_id)),
                    DeactivateOutcome::AlreadyDeactivated(_) => {}
                    DeactivateOutcome::LastOwner => return Err(last_owner_conflict()),
                }
            }
            Some(true) => {
                if before.is_inactive(now) {
                    let (_, changed) =
                        reactivate_member_in_change(&mut change, ws_id, before, None, audit_actor, Some("scim"), now).await?;
                    if changed {
                        ensure_joined_default_channels_if_empty(&mut change, ws_id, member_id, now).await?;
                    }
                }
                if has_profile_updates {
                    let changed_fields = apply_profile_fields_in_change(
                        &mut change,
                        ws_id,
                        member_id,
                        apply_display_name.as_deref(),
                        apply_full_name.as_deref(),
                        apply_title.as_deref(),
                        apply_phone.as_deref(),
                        apply_time_zone.as_ref().map(|opt| opt.as_deref()),
                        now,
                    )
                    .await?;
                    if !changed_fields.is_empty()
                        && let Some(actor_id) = audit_actor
                    {
                        record_audit(
                            &mut change,
                            ws_id,
                            actor_id,
                            "member.profile_updated",
                            "member",
                            Some(member_id.0),
                            json!({ "via": "scim", "token_id": auth.token_id, "fields": changed_fields }),
                            now,
                        )
                        .await?;
                    }
                }
            }
            None => {
                if has_profile_updates {
                    let changed_fields = apply_profile_fields_in_change(
                        &mut change,
                        ws_id,
                        member_id,
                        apply_display_name.as_deref(),
                        apply_full_name.as_deref(),
                        apply_title.as_deref(),
                        apply_phone.as_deref(),
                        apply_time_zone.as_ref().map(|opt| opt.as_deref()),
                        now,
                    )
                    .await?;
                    if !changed_fields.is_empty()
                        && let Some(actor_id) = audit_actor
                    {
                        record_audit(
                            &mut change,
                            ws_id,
                            actor_id,
                            "member.profile_updated",
                            "member",
                            Some(member_id.0),
                            json!({ "via": "scim", "token_id": auth.token_id, "fields": changed_fields }),
                            now,
                        )
                        .await?;
                    }
                }
            }
        }
    }

    // Silence unused variable warning if `next_email` was updated only for clarity.
    let _ = next_email;
    change.commit().await?;
    publish_deactivation_notices(app, ended_members, ended_sessions).await;
    Ok(())
}

/// Applies non-`None` profile field updates to `member_id` inside an open [`Change`], announcing
/// [`Event::MemberUpdated`](rivet_core::Event::MemberUpdated) only when at least one column changes.
#[expect(clippy::too_many_arguments, reason = "maps directly to the five SCIM-synced member profile columns")]
async fn apply_profile_fields_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    member_id: MemberId,
    display_name: Option<&str>,
    full_name: Option<&str>,
    title: Option<&str>,
    phone: Option<&str>,
    time_zone: Option<Option<&str>>,
    now: Timestamp,
) -> Result<Vec<&'static str>, ScimError> {
    let Some(before) = members::fetch_member(change.db(), workspace, member_id).await? else {
        return Ok(Vec::new());
    };
    let next_display = display_name.filter(|s| !s.is_empty()).unwrap_or(&before.display_name);
    let next_full = full_name.filter(|s| !s.is_empty()).unwrap_or(&before.full_name);
    let next_title = title.unwrap_or(&before.title);
    let next_phone = phone.unwrap_or(&before.phone);
    let next_tz: Option<&str> = match time_zone {
        Some(tz) => tz,
        None => before.time_zone.as_deref(),
    };

    let mut changed = Vec::new();
    if next_display != before.display_name {
        changed.push("display_name");
    }
    if next_full != before.full_name {
        changed.push("full_name");
    }
    if next_title != before.title {
        changed.push("title");
    }
    if next_phone != before.phone {
        changed.push("phone");
    }
    if next_tz != before.time_zone.as_deref() {
        changed.push("time_zone");
    }
    if changed.is_empty() {
        return Ok(changed);
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members
            set display_name = $2, full_name = $3, title = $4, phone = $5, time_zone = $6
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(member_id)
    .bind(next_display)
    .bind(next_full)
    .bind(next_title)
    .bind(next_phone)
    .bind(next_tz)
    .fetch_one(change.db())
    .await?;
    members::announce(change, updated.into_member(now)).await?;
    Ok(changed)
}

/// Joins a reactivated non-guest member to the workspace's default channels if they currently belong
/// to zero channels (for example, when they were originally provisioned with `active: false`).
async fn ensure_joined_default_channels_if_empty(
    change: &mut Change,
    workspace: WorkspaceId,
    member_id: MemberId,
    now: Timestamp,
) -> Result<(), ScimError> {
    let is_guest_or_in_channel: bool = sqlx::query_scalar(
        "select (select role = 'guest' from members where id = $1)
             or exists(select from channel_members where member_id = $1)",
    )
    .bind(member_id)
    .fetch_one(change.db())
    .await?;
    if !is_guest_or_in_channel {
        workspaces::join_default_channels(change, workspace, member_id, now).await?;
    }
    Ok(())
}

/// Returns `true` when `account_id` has an active workspace membership in any other organisation
/// or belongs to `org_members` for any other organisation.
async fn has_other_org_access(db: &mut PgConnection, org_id: OrgId, account_id: AccountId, now: Timestamp) -> Result<bool, ScimError> {
    let other_ws: bool = sqlx::query_scalar(
        "select exists(
             select from members m
             join workspaces w on w.id = m.workspace_id
            where m.account_id = $1
              and w.org_id <> $2
              and not m.is_bot
              and m.deactivated_at is null
              and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
         ) or exists(
             select from org_members om
            where om.account_id = $1 and om.org_id <> $2
         )",
    )
    .bind(account_id)
    .bind(org_id)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(db)
    .await?;
    Ok(other_ws)
}

/// Deletes unused SSO exchange codes for `org_id`'s provider and, when `account_id` has no active
/// access to any other organisation, deletes all of its login sessions and 2FA challenges so its
/// sessions and gateways close immediately without ever disrupting another organisation.
async fn end_org_scoped_sessions(
    db: &mut PgConnection,
    org_id: OrgId,
    account_id: AccountId,
    now: Timestamp,
) -> Result<Vec<SessionId>, ScimError> {
    // Always invalidate pending SSO exchange codes issued by this organisation's provider.
    sqlx::query(
        "delete from sso_exchange_codes
          where account_id = $1
            and provider_id in (select id from sso_providers where org_id = $2)",
    )
    .bind(account_id)
    .bind(org_id)
    .execute(&mut *db)
    .await?;

    if has_other_org_access(&mut *db, org_id, account_id, now).await? {
        return Ok(Vec::new());
    }

    sqlx::query("delete from two_factor_challenges where account_id = $1").bind(account_id).execute(&mut *db).await?;
    let ended: Vec<SessionId> =
        sqlx::query_scalar("delete from sessions where account_id = $1 returning id").bind(account_id).fetch_all(db).await?;
    Ok(ended)
}

/// Publishes post-commit `MemberEnded` and `SessionsEnded` notices across all server instances.
async fn publish_deactivation_notices(app: &App, ended_members: Vec<(WorkspaceId, MemberId)>, ended_sessions: Vec<SessionId>) {
    for (workspace, member) in ended_members {
        app.bus.publish(Notice::MemberEnded { workspace, member }).await;
    }
    if !ended_sessions.is_empty() {
        let mut seen = HashSet::with_capacity(ended_sessions.len());
        let unique: Vec<SessionId> = ended_sessions.into_iter().filter(|id| seen.insert(*id)).collect();
        app.bus.publish(Notice::SessionsEnded { sessions: unique }).await;
    }
}

/// Builds the `409 Conflict` SCIM error returned when deactivating the last owner of a workspace.
fn last_owner_conflict() -> ScimError {
    ScimError::conflict("Cannot deactivate the last active owner of a workspace. Transfer ownership to another member first.")
}
