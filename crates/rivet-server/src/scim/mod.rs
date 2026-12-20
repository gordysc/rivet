//! SCIM 2.0 provisioning (RFC 7643 and RFC 7644) and organisation SCIM token management.
//!
//! # Architecture
//!
//! - Organisation admins (`org_members.role in ('admin', 'owner')`) create, list, and revoke SCIM
//!   bearer tokens through `scim.createToken`, `scim.listTokens`, and `scim.revokeToken`. Tokens
//!   are shown once, stored only as SHA-256 hashes, and audited in the admin's organisation
//!   workspaces.
//! - All `/scim/v2/*` HTTP endpoints authenticate strictly with a SCIM bearer token before
//!   reading a single byte of the request body, enforce per-token rate limits and a strict body
//!   size limit, and emit metrics and tracing spans keyed only by static route templates.
//! - Users map to Rivet accounts and workspace memberships strictly within the organisation's
//!   operator-verified domains (`RIVET_SSO_VERIFIED_DOMAINS`). Groups map to Rivet user groups in
//!   the organisation's SSO `default_workspace_id` without ever taking over human-created groups
//!   silently.

/// SCIM 2.0 filter expression and PATCH value-path parser.
mod filter;
/// SCIM 2.0 `/Groups` endpoints mapped to Rivet user groups in the default workspace.
mod groups;
/// SCIM 2.0 `/Users` endpoints mapped to Rivet accounts and organisation workspace memberships.
mod users;

use std::future::Future;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use jiff::SignedDuration;
use rivet_core::scim::{
    CreateToken, CreatedScimToken, ListTokens, RevokeToken, SCIM_BASE_PATH, ScimTokenInfo, ScimTokenList, check_token_name,
};
use rivet_core::{AccountId, ApiError, Empty, ErrorCode, MemberId, OrgId, ScimTokenId, WorkspaceId};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tracing::Instrument as _;

use crate::auth::{SignedIn, new_token, token_hash};
use crate::limits::Bucket;
use crate::members::pg_timestamp;
use crate::metrics::Outcome;
use crate::rpc::Rpc;
use crate::sso::{commit_with_org_audit, require_org_admin};
use crate::{App, Error, Result};

/// Token prefix for SCIM 2.0 bearer tokens (`rvsc_...`).
pub const SCIM_TOKEN_PREFIX: &str = "rvsc";

/// Maximum request body size accepted by any `/scim/v2/*` endpoint (1 MiB).
pub const MAX_SCIM_BODY: usize = 1024 * 1024;

/// Maximum number of group member entries accepted in a single SCIM request.
pub const MAX_SCIM_GROUP_MEMBERS: usize = 500;

/// Maximum group member additions or removals applied inside one workspace [`Change`](crate::change::Change)
/// transaction so large syncs never hold the workspace lock for long.
pub(crate) const GROUP_MEMBER_BATCH: usize = 50;

/// Default page size for SCIM list queries when `count` is omitted.
pub(crate) const DEFAULT_PAGE_COUNT: usize = 100;

/// Hard maximum page size for SCIM list queries.
pub(crate) const MAX_PAGE_COUNT: usize = 100;

/// Content-Type returned by all JSON SCIM 2.0 responses (RFC 7644 Section 3.1).
const SCIM_CONTENT_TYPE: &str = "application/scim+json";

/// SCIM 2.0 core User schema URN.
pub(crate) const SCHEMA_USER: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
/// SCIM 2.0 core Group schema URN.
pub(crate) const SCHEMA_GROUP: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
/// SCIM 2.0 ListResponse message URN.
pub(crate) const SCHEMA_LIST_RESPONSE: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
/// SCIM 2.0 Error message URN.
pub(crate) const SCHEMA_ERROR: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
/// SCIM 2.0 ServiceProviderConfig schema URN.
const SCHEMA_SERVICE_PROVIDER_CONFIG: &str = "urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig";
/// SCIM 2.0 ResourceType schema URN.
const SCHEMA_RESOURCE_TYPE: &str = "urn:ietf:params:scim:schemas:core:2.0:ResourceType";
/// SCIM 2.0 Schema metadata schema URN.
const SCHEMA_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Schema";

/// Registers the SCIM token management RPC methods of [`rivet_core::scim`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create_token).on(list_tokens).on(revoke_token)
}

/// Registers all SCIM 2.0 HTTP routes under `/scim/v2`.
///
/// Disables Axum's default body limit so every route authenticates and rate-limits the bearer
/// token before reading a single byte of the request body, then enforces [`MAX_SCIM_BODY`] with a
/// SCIM `413` error response.
pub fn http_routes() -> Router<App> {
    Router::new()
        .route("/scim/v2/ServiceProviderConfig", get(service_provider_config))
        .route("/scim/v2/ResourceTypes", get(list_resource_types))
        .route("/scim/v2/ResourceTypes/{id}", get(get_resource_type))
        .route("/scim/v2/Schemas", get(list_schemas))
        .route("/scim/v2/Schemas/{id}", get(get_schema))
        .route("/scim/v2/Users", get(users::list).post(users::create))
        .route("/scim/v2/Users/{id}", get(users::get).put(users::replace).patch(users::patch).delete(users::delete))
        .route("/scim/v2/Groups", get(groups::list).post(groups::create))
        .route("/scim/v2/Groups/{id}", get(groups::get).put(groups::replace).patch(groups::patch).delete(groups::delete))
        .layer(DefaultBodyLimit::disable())
}

/// One row read from `scim_tokens` for [`ScimTokenInfo`].
#[derive(Debug, sqlx::FromRow)]
struct TokenRow {
    /// Token ID.
    id: ScimTokenId,
    /// Owning organisation ID.
    org_id: OrgId,
    /// Human-readable label.
    name: String,
    /// Account of the admin who created this token.
    created_by: AccountId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Optional expiry timestamp.
    expires_at: Option<jiff_sqlx::Timestamp>,
    /// Approximate last-used timestamp.
    last_used_at: Option<jiff_sqlx::Timestamp>,
    /// Revocation timestamp, if revoked.
    revoked_at: Option<jiff_sqlx::Timestamp>,
}

impl From<TokenRow> for ScimTokenInfo {
    /// Converts a stored `scim_tokens` row into its public metadata without any secret.
    fn from(row: TokenRow) -> Self {
        Self {
            id: row.id,
            org_id: row.org_id,
            name: row.name,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            expires_at: row.expires_at.map(|t| t.to_jiff()),
            last_used_at: row.last_used_at.map(|t| t.to_jiff()),
            revoked_at: row.revoked_at.map(|t| t.to_jiff()),
        }
    }
}

/// Handles `scim.createToken`: issues a new `rvsc_...` bearer token for an organisation, stores
/// only its SHA-256 hash, and writes an audit entry to the admin's workspaces in that organisation.
async fn create_token(app: App, caller: SignedIn, req: CreateToken) -> Result<CreatedScimToken> {
    let name = check_token_name(&req.name)?;
    let now = app.now();
    let expires_at = match req.expires_at {
        Some(ts) => {
            let ts = pg_timestamp(ts)?;
            if ts <= now {
                return Err(ApiError::invalid("Choose a token expiry date in the future.").into());
            }
            Some(ts)
        }
        None => None,
    };

    let token_id = ScimTokenId::new();
    let token = new_token(SCIM_TOKEN_PREFIX);
    let hash = token_hash(token.expose());

    let mut tx = app.begin_db().await?;
    // Global lock order: Tier 2 (`organizations`) -> Tier 4 (`scim_tokens`) -> Tier 5 (`workspaces` via audit).
    require_org_admin(&mut tx, req.org_id, caller.account).await?;
    sqlx::query("select id from organizations where id = $1 for update").bind(req.org_id).execute(&mut *tx).await?;

    let row: TokenRow = sqlx::query_as(
        "insert into scim_tokens (id, org_id, name, token_hash, created_by, created_at, expires_at)
         values ($1, $2, $3, $4, $5, $6, $7)
         returning id, org_id, name, created_by, created_at, expires_at, last_used_at, revoked_at",
    )
    .bind(token_id)
    .bind(req.org_id)
    .bind(&name)
    .bind(&hash[..])
    .bind(caller.account)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(expires_at.map(jiff_sqlx::Timestamp::from))
    .fetch_one(&mut *tx)
    .await?;

    let info: ScimTokenInfo = row.into();
    // Never write the token secret or its hash into the audit log.
    let details = json!({ "name": name, "expires_at": info.expires_at });
    commit_with_org_audit(&app, tx, req.org_id, caller.account, "scim.token_created", "scim_token", Some(token_id.0), details, now).await?;
    Ok(CreatedScimToken { info, token })
}

/// Handles `scim.listTokens`: lists SCIM bearer token metadata for an organisation newest first.
async fn list_tokens(app: App, caller: SignedIn, req: ListTokens) -> Result<ScimTokenList> {
    let mut tx = app.snapshot().await?;
    require_org_admin(&mut tx, req.org_id, caller.account).await?;
    let rows: Vec<TokenRow> = sqlx::query_as(
        "select id, org_id, name, created_by, created_at, expires_at, last_used_at, revoked_at
           from scim_tokens
          where org_id = $1
            and ($2 or revoked_at is null)
          order by id desc",
    )
    .bind(req.org_id)
    .bind(req.include_revoked)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ScimTokenList { tokens: rows.into_iter().map(Into::into).collect() })
}

/// Handles `scim.revokeToken`: revokes a SCIM bearer token immediately and audits the change.
async fn revoke_token(app: App, caller: SignedIn, req: RevokeToken) -> Result<Empty> {
    let now = app.now();
    let mut tx = app.begin_db().await?;
    // Global lock order: Tier 2 (`organizations`) -> Tier 4 (`scim_tokens`) -> Tier 5 (`workspaces` via audit).
    require_org_admin(&mut tx, req.org_id, caller.account).await?;
    sqlx::query("select id from organizations where id = $1 for update").bind(req.org_id).execute(&mut *tx).await?;

    let found: Option<(String, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select name, revoked_at from scim_tokens where id = $1 and org_id = $2 for update")
            .bind(req.token)
            .bind(req.org_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((name, revoked_at)) = found else {
        return Err(ApiError::not_found("That SCIM token doesn't exist.").into());
    };
    if revoked_at.is_some() {
        tx.commit().await?;
        return Ok(Empty {});
    }
    sqlx::query("update scim_tokens set revoked_at = $2 where id = $1")
        .bind(req.token)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *tx)
        .await?;
    commit_with_org_audit(
        &app,
        tx,
        req.org_id,
        caller.account,
        "scim.token_revoked",
        "scim_token",
        Some(req.token.0),
        json!({ "name": name }),
        now,
    )
    .await?;
    Ok(Empty {})
}

/// Authenticated SCIM 2.0 caller resolved from a verified `rvsc_...` bearer token.
#[derive(Clone, Debug)]
pub(crate) struct ScimAuth {
    /// Authenticated token ID (used as the rate-limit key and in audit metadata).
    pub(crate) token_id: ScimTokenId,
    /// Organisation this token is bound to.
    pub(crate) org_id: OrgId,
    /// Organisation URL slug, used alongside `org_id` when checking `RIVET_SSO_VERIFIED_DOMAINS`.
    pub(crate) org_slug: String,
    /// Account of the admin who issued the token, used to attribute workspace audit entries.
    pub(crate) created_by: AccountId,
}

/// RFC 7644 Section 3.12 SCIM error response.
#[derive(Debug)]
pub(crate) struct ScimError {
    /// HTTP status code.
    status: StatusCode,
    /// Optional RFC 7644 `scimType` detail keyword (such as `"uniqueness"` or `"invalidFilter"`).
    scim_type: Option<&'static str>,
    /// Safe human-readable explanation (never contains tokens, emails, passwords, or SQL errors).
    detail: String,
}

impl ScimError {
    /// Builds a `400 Bad Request` error with optional `scimType`.
    pub(crate) fn bad_request(scim_type: Option<&'static str>, detail: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, scim_type, detail: detail.into() }
    }

    /// Builds a `400 Bad Request` error with `scimType: "invalidFilter"`.
    pub(crate) fn invalid_filter(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("invalidFilter"), detail)
    }

    /// Builds a `400 Bad Request` error with `scimType: "invalidSyntax"`.
    pub(crate) fn invalid_syntax(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("invalidSyntax"), detail)
    }

    /// Builds a `400 Bad Request` error with `scimType: "invalidValue"`.
    pub(crate) fn invalid_value(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("invalidValue"), detail)
    }

    /// Builds a `400 Bad Request` error with `scimType: "invalidPath"`.
    pub(crate) fn invalid_path(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("invalidPath"), detail)
    }

    /// Builds a `400 Bad Request` error with `scimType: "noTarget"`.
    pub(crate) fn no_target(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("noTarget"), detail)
    }

    /// Builds a `400 Bad Request` error with `scimType: "tooMany"`.
    pub(crate) fn too_many(detail: impl Into<String>) -> Self {
        Self::bad_request(Some("tooMany"), detail)
    }

    /// Builds a `401 Unauthorized` error.
    pub(crate) fn unauthorized(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::UNAUTHORIZED, scim_type: None, detail: detail.into() }
    }

    /// Builds a `403 Forbidden` error.
    pub(crate) fn forbidden(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::FORBIDDEN, scim_type: None, detail: detail.into() }
    }

    /// Builds a `404 Not Found` error.
    pub(crate) fn not_found(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::NOT_FOUND, scim_type: None, detail: detail.into() }
    }

    /// Builds a `409 Conflict` error with `scimType: "uniqueness"`.
    pub(crate) fn uniqueness(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::CONFLICT, scim_type: Some("uniqueness"), detail: detail.into() }
    }

    /// Builds a `409 Conflict` error without `scimType` (for example, refusing to deactivate the last owner).
    pub(crate) fn conflict(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::CONFLICT, scim_type: None, detail: detail.into() }
    }

    /// Builds a `413 Payload Too Large` error.
    pub(crate) fn payload_too_large() -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            scim_type: Some("tooMany"),
            detail: "The request body exceeds the maximum allowed size.".into(),
        }
    }

    /// Builds a `429 Too Many Requests` error.
    pub(crate) fn rate_limited(detail: impl Into<String>) -> Self {
        Self { status: StatusCode::TOO_MANY_REQUESTS, scim_type: None, detail: detail.into() }
    }

    /// Builds a `500 Internal Server Error` without exposing internal details.
    pub(crate) fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            scim_type: None,
            detail: "An internal server error occurred. Try again in a moment.".into(),
        }
    }
}

impl From<Error> for ScimError {
    /// Converts a server [`Error`] into an RFC 7644 [`ScimError`] without leaking internals.
    fn from(error: Error) -> Self {
        match error {
            Error::Api(api) => match api.code {
                ErrorCode::Invalid => Self::invalid_value(api.message),
                ErrorCode::Unauthenticated => Self::unauthorized(api.message),
                ErrorCode::Forbidden => Self::forbidden(api.message),
                ErrorCode::NotFound => Self::not_found(api.message),
                ErrorCode::Conflict => Self::conflict(api.message),
                ErrorCode::RateLimited => Self::rate_limited(api.message),
                _ => Self::internal(),
            },
            Error::Internal(internal) => {
                tracing::error!(%internal, "unexpected internal error in SCIM handler");
                Self::internal()
            }
        }
    }
}

impl From<sqlx::Error> for ScimError {
    /// Logs a Postgres failure and returns a generic SCIM 500 error.
    fn from(error: sqlx::Error) -> Self {
        tracing::error!(%error, "database error in SCIM handler");
        Self::internal()
    }
}

impl IntoResponse for ScimError {
    /// Serializes this error into an `application/scim+json` HTTP response.
    fn into_response(self) -> Response {
        /// Serialised RFC 7644 error body.
        #[derive(Serialize)]
        struct ErrorBody {
            /// Always `[SCHEMA_ERROR]`.
            schemas: [&'static str; 1],
            /// HTTP status code as a decimal string per RFC 7644 Section 3.12.
            status: String,
            /// Optional SCIM error subtype.
            #[serde(rename = "scimType", skip_serializing_if = "Option::is_none")]
            scim_type: Option<&'static str>,
            /// Human-readable error explanation.
            detail: String,
        }
        let body =
            ErrorBody { schemas: [SCHEMA_ERROR], status: self.status.as_u16().to_string(), scim_type: self.scim_type, detail: self.detail };
        scim_json(self.status, &body)
    }
}

/// Serializes `value` as an `application/scim+json` HTTP response with `status`.
pub(crate) fn scim_json<T: Serialize>(status: StatusCode, value: &T) -> Response {
    match serde_json::to_vec(value) {
        Ok(bytes) => (status, [(CONTENT_TYPE, HeaderValue::from_static(SCIM_CONTENT_TYPE))], bytes).into_response(),
        Err(error) => {
            tracing::error!(%error, "failed to serialize SCIM JSON response");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(CONTENT_TYPE, HeaderValue::from_static(SCIM_CONTENT_TYPE))],
                r#"{"schemas":["urn:ietf:params:scim:api:messages:2.0:Error"],"status":"500","detail":"Internal error."}"#,
            )
                .into_response()
        }
    }
}

/// Builds a `201 Created` `application/scim+json` response with a `Location` header.
pub(crate) fn scim_created<T: Serialize>(value: &T, location: &str) -> Response {
    let mut response = scim_json(StatusCode::CREATED, value);
    if let Ok(header) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, header);
    }
    response
}

/// Builds an RFC 7644 `ListResponse` JSON object.
pub(crate) fn list_response<T: Serialize>(total_results: i64, start_index: usize, resources: Vec<T>) -> Value {
    let items_per_page = resources.len();
    json!({
        "schemas": [SCHEMA_LIST_RESPONSE],
        "totalResults": total_results,
        "startIndex": start_index,
        "itemsPerPage": items_per_page,
        "Resources": resources,
    })
}

/// Builds a SCIM `meta.location` or `Location` URL for `suffix` (such as `"/Users/{id}"`).
pub(crate) fn scim_location(app: &App, suffix: &str) -> String {
    match app.sso.public_url() {
        Some(base) => format!("{}{SCIM_BASE_PATH}{suffix}", base.trim_end_matches('/')),
        None => format!("{SCIM_BASE_PATH}{suffix}"),
    }
}

/// Parsed SCIM list pagination and filter query parameters.
#[derive(Debug)]
pub(crate) struct ListParams {
    /// Optional raw SCIM `filter` expression.
    pub(crate) filter: Option<String>,
    /// 1-based start index (values below 1 clamp to 1 per RFC 7644 Section 3.4.2.4).
    pub(crate) start_index: usize,
    /// Maximum items to return (negative values clamp to 0; values above [`MAX_PAGE_COUNT`] clamp to it).
    pub(crate) count: usize,
    /// Whether `excludedAttributes` asked to omit `members` on Group responses.
    pub(crate) exclude_members: bool,
}

/// Parses `filter`, `startIndex`, `count`, and `excludedAttributes` from a raw URL query string.
pub(crate) fn parse_list_params(query: Option<&str>) -> std::result::Result<ListParams, ScimError> {
    let mut filter = None;
    let mut start_index: usize = 1;
    let mut count: usize = DEFAULT_PAGE_COUNT;
    let mut exclude_members = false;

    if let Some(raw_query) = query {
        for (key, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if key.eq_ignore_ascii_case("filter") {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    filter = Some(trimmed.to_owned());
                }
            } else if key.eq_ignore_ascii_case("startIndex") {
                let parsed: i64 = value.trim().parse().map_err(|_| ScimError::invalid_value("startIndex must be a whole number."))?;
                start_index = usize::try_from(parsed.max(1)).unwrap_or(usize::MAX);
            } else if key.eq_ignore_ascii_case("count") {
                let parsed: i64 = value.trim().parse().map_err(|_| ScimError::invalid_value("count must be a whole number."))?;
                count = usize::try_from(parsed.max(0)).unwrap_or(MAX_PAGE_COUNT).min(MAX_PAGE_COUNT);
            } else if key.eq_ignore_ascii_case("excludedAttributes")
                && value.split(',').any(|attr| attr.trim().eq_ignore_ascii_case("members"))
            {
                exclude_members = true;
            }
        }
    }

    Ok(ListParams { filter, start_index, count, exclude_members })
}

/// Authenticates a SCIM bearer token from request headers, enforces per-token rate limiting, and
/// cheaply refreshes `last_used_at` — all strictly before any request body bytes are read.
async fn authenticate_scim(app: &App, parts: &Parts) -> std::result::Result<ScimAuth, ScimError> {
    let raw_token = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty())
        .map(|(_, token)| token.trim())
        .ok_or_else(|| ScimError::unauthorized("Provide a valid SCIM bearer token in the Authorization header."))?;

    let hash = token_hash(raw_token);
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    /// Row returned by the indexed SCIM token lookup.
    #[derive(sqlx::FromRow)]
    struct AuthRow {
        /// Token ID.
        id: ScimTokenId,
        /// Owning organisation ID.
        org_id: OrgId,
        /// Owning organisation slug.
        org_slug: String,
        /// Admin who created this token.
        created_by: AccountId,
        /// Approximate last-used timestamp.
        last_used_at: Option<jiff_sqlx::Timestamp>,
    }

    let found: Option<AuthRow> = sqlx::query_as(
        "select t.id, t.org_id, o.slug as org_slug, t.created_by, t.last_used_at
           from scim_tokens t
           join organizations o on o.id = t.org_id
          where t.token_hash = $1
            and t.revoked_at is null
            and (t.expires_at is null or t.expires_at > $2)",
    )
    .bind(&hash[..])
    .bind(now_sql)
    .fetch_optional(&app.db)
    .await?;

    let row = found.ok_or_else(|| ScimError::unauthorized("That SCIM bearer token isn't valid, has expired, or has been revoked."))?;

    app.limits.check(Bucket::ScimToken, &row.id.to_string()).await?;

    // Update `last_used_at` at most once per `bot_token_touch_interval` so normal requests do no write.
    let interval = SignedDuration::try_from(app.timing.bot_token_touch_interval).unwrap_or(SignedDuration::from_secs(5 * 60));
    let should_touch = row.last_used_at.is_none_or(|last| now.duration_since(last.to_jiff()) >= interval);
    if should_touch {
        let cutoff = now.checked_sub(interval).unwrap_or(now);
        sqlx::query("update scim_tokens set last_used_at = $2 where id = $1 and (last_used_at is null or last_used_at <= $3)")
            .bind(row.id)
            .bind(now_sql)
            .bind(jiff_sqlx::Timestamp::from(cutoff))
            .execute(&app.db)
            .await?;
    }

    Ok(ScimAuth { token_id: row.id, org_id: row.org_id, org_slug: row.org_slug, created_by: row.created_by })
}

/// Runs a SCIM HTTP endpoint that does not read a request body (`GET`, `DELETE`), authenticating
/// and recording bounded metrics under the static `route_label`.
pub(crate) async fn run_without_body<F, Fut>(app: App, route_label: &'static str, req: Request, handler: F) -> Response
where
    F: FnOnce(App, ScimAuth, Option<String>) -> Fut,
    Fut: Future<Output = std::result::Result<Response, ScimError>>,
{
    let started = Instant::now();
    let span = tracing::info_span!("api.call", method = route_label, outcome = tracing::field::Empty);
    let response = async {
        let (parts, _body) = req.into_parts();
        let auth = match authenticate_scim(&app, &parts).await {
            Ok(auth) => auth,
            Err(err) => return err.into_response(),
        };
        let query = parts.uri.query().map(str::to_owned);
        match handler(app.clone(), auth, query).await {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        }
    }
    .instrument(span.clone())
    .await;
    record_scim_metrics(&app, &span, route_label, response.status(), started);
    response
}

/// Runs a SCIM HTTP endpoint that reads a JSON body (`POST`, `PUT`, `PATCH`), authenticating and
/// rate-limiting the token strictly before reading any body bytes and capping body reads at
/// [`MAX_SCIM_BODY`].
pub(crate) async fn run_with_body<F, Fut>(app: App, route_label: &'static str, req: Request, handler: F) -> Response
where
    F: FnOnce(App, ScimAuth, Bytes) -> Fut,
    Fut: Future<Output = std::result::Result<Response, ScimError>>,
{
    let started = Instant::now();
    let span = tracing::info_span!("api.call", method = route_label, outcome = tracing::field::Empty);
    let response = async {
        // Split headers from the unconsumed body so rejected callers fail at once without reading
        // a single byte of a slow, unfinished, or oversized request body.
        let (parts, body) = req.into_parts();
        let auth = match authenticate_scim(&app, &parts).await {
            Ok(auth) => auth,
            Err(err) => return err.into_response(),
        };
        // Reject a declared `Content-Length` above `MAX_SCIM_BODY` right after authentication so
        // oversized requests fail immediately without waiting for body bytes; `read_scim_body`
        // still enforces the same cap for chunked or lengthless bodies.
        if let Some(declared_len) =
            parts.headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok())
            && declared_len > MAX_SCIM_BODY as u64
        {
            return ScimError::payload_too_large().into_response();
        }
        let bytes = match read_scim_body(body).await {
            Ok(bytes) => bytes,
            Err(err) => return err.into_response(),
        };
        match handler(app.clone(), auth, bytes).await {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        }
    }
    .instrument(span.clone())
    .await;
    record_scim_metrics(&app, &span, route_label, response.status(), started);
    response
}

/// Reads at most [`MAX_SCIM_BODY`] bytes from `body`, returning a SCIM `413` error when exceeded.
async fn read_scim_body(body: Body) -> std::result::Result<Bytes, ScimError> {
    to_bytes(body, MAX_SCIM_BODY).await.map_err(|_| ScimError::payload_too_large())
}

/// Records the span outcome and Prometheus duration/counter metrics for one SCIM request.
fn record_scim_metrics(app: &App, span: &tracing::Span, route_label: &'static str, status: StatusCode, started: Instant) {
    let outcome = match status {
        s if s.is_success() => Outcome::Ok,
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => Outcome::Invalid,
        StatusCode::UNAUTHORIZED => Outcome::Unauthenticated,
        StatusCode::FORBIDDEN => Outcome::Forbidden,
        StatusCode::NOT_FOUND => Outcome::NotFound,
        StatusCode::CONFLICT => Outcome::Conflict,
        StatusCode::TOO_MANY_REQUESTS => Outcome::RateLimited,
        _ => Outcome::Internal,
    };
    span.record("outcome", outcome.as_str());
    app.metrics.record_api_call(route_label, outcome, started.elapsed());
}

/// Reports whether `account_id` is currently deactivated by SCIM provisioning for `org_id`
/// (`scim_users.active = false`).
///
/// Callers must hold a Tier 3 lock on `accounts` before invoking this inside a write transaction
/// so concurrent SCIM deactivations and access-granting paths serialize cleanly.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn is_deactivated_in_org(db: &mut PgConnection, org_id: OrgId, account_id: AccountId) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists(select from scim_users where org_id = $1 and account_id = $2 and not active)")
        .bind(org_id)
        .bind(account_id)
        .fetch_one(db)
        .await?)
}

/// Looks up the organisation's configured SSO `default_workspace_id` and verifies it still belongs
/// to `org_id`.
pub(crate) async fn default_workspace_id(db: &mut PgConnection, org_id: OrgId) -> std::result::Result<Option<WorkspaceId>, ScimError> {
    let ws: Option<WorkspaceId> = sqlx::query_scalar(
        "select w.id
           from sso_providers p
           join workspaces w on w.id = p.default_workspace_id and w.org_id = p.org_id
          where p.org_id = $1",
    )
    .bind(org_id)
    .fetch_optional(db)
    .await?;
    Ok(ws)
}

/// Resolves a workspace member ID to attribute SCIM-initiated `audit_logs` rows to: prefers the
/// token creator's membership in `workspace`, falling back to the earliest active owner there.
pub(crate) async fn resolve_audit_actor(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    token_creator: AccountId,
) -> std::result::Result<Option<MemberId>, ScimError> {
    let creator_member: Option<MemberId> =
        sqlx::query_scalar("select id from members where workspace_id = $1 and account_id = $2 and not is_bot")
            .bind(workspace)
            .bind(token_creator)
            .fetch_optional(&mut *db)
            .await?;
    if creator_member.is_some() {
        return Ok(creator_member);
    }
    let owner_member: Option<MemberId> = sqlx::query_scalar(
        "select id from members
          where workspace_id = $1 and role = 'owner' and not is_bot and deactivated_at is null
          order by id
          limit 1",
    )
    .bind(workspace)
    .fetch_optional(db)
    .await?;
    Ok(owner_member)
}

/// `GET /scim/v2/ServiceProviderConfig` (RFC 7643 Section 5).
async fn service_provider_config(State(app): State<App>, req: Request) -> Response {
    run_without_body(app, "scim.service_provider_config", req, |app, _auth, _query| async move {
        let body = json!({
            "schemas": [SCHEMA_SERVICE_PROVIDER_CONFIG],
            "patch": { "supported": true },
            "bulk": { "supported": false, "maxOperations": 0, "maxPayloadSize": 0 },
            "filter": { "supported": true, "maxResults": MAX_PAGE_COUNT },
            "changePassword": { "supported": false },
            "sort": { "supported": false },
            "etag": { "supported": false },
            "authenticationSchemes": [
                {
                    "type": "oauthbearertoken",
                    "name": "OAuth Bearer Token",
                    "description": "Authentication scheme using the OAuth Bearer Token Standard",
                    "primary": true
                }
            ],
            "meta": {
                "resourceType": "ServiceProviderConfig",
                "location": scim_location(&app, "/ServiceProviderConfig"),
            }
        });
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// Builds the SCIM `User` ResourceType definition.
fn user_resource_type(app: &App) -> Value {
    json!({
        "schemas": [SCHEMA_RESOURCE_TYPE],
        "id": "User",
        "name": "User",
        "endpoint": "/Users",
        "description": "Rivet user account and workspace profile",
        "schema": SCHEMA_USER,
        "meta": {
            "resourceType": "ResourceType",
            "location": scim_location(app, "/ResourceTypes/User"),
        }
    })
}

/// Builds the SCIM `Group` ResourceType definition.
fn group_resource_type(app: &App) -> Value {
    json!({
        "schemas": [SCHEMA_RESOURCE_TYPE],
        "id": "Group",
        "name": "Group",
        "endpoint": "/Groups",
        "description": "Rivet user group in the organisation's default workspace",
        "schema": SCHEMA_GROUP,
        "meta": {
            "resourceType": "ResourceType",
            "location": scim_location(app, "/ResourceTypes/Group"),
        }
    })
}

/// `GET /scim/v2/ResourceTypes` (RFC 7643 Section 6).
async fn list_resource_types(State(app): State<App>, req: Request) -> Response {
    run_without_body(app, "scim.resource_types.list", req, |app, _auth, _query| async move {
        let resources = vec![user_resource_type(&app), group_resource_type(&app)];
        let body = list_response(2, 1, resources);
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// `GET /scim/v2/ResourceTypes/{id}`.
async fn get_resource_type(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.resource_types.get", req, move |app, _auth, _query| async move {
        let body = match id.as_str() {
            "User" => user_resource_type(&app),
            "Group" => group_resource_type(&app),
            _ => return Err(ScimError::not_found("That SCIM resource type doesn't exist.")),
        };
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// Builds the SCIM core `User` schema definition (RFC 7643 Section 8.7.1).
fn user_schema(app: &App) -> Value {
    json!({
        "schemas": [SCHEMA_SCHEMA],
        "id": SCHEMA_USER,
        "name": "User",
        "description": "User Account",
        "attributes": [
            { "name": "userName", "type": "string", "multiValued": false, "required": true, "caseExact": false, "mutability": "readWrite", "returned": "default", "uniqueness": "server" },
            {
                "name": "name",
                "type": "complex",
                "multiValued": false,
                "required": false,
                "mutability": "readWrite",
                "returned": "default",
                "subAttributes": [
                    { "name": "formatted", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "givenName", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "familyName", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" }
                ]
            },
            { "name": "displayName", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
            { "name": "title", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
            { "name": "timezone", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
            { "name": "active", "type": "boolean", "multiValued": false, "required": false, "mutability": "readWrite", "returned": "default" },
            {
                "name": "emails",
                "type": "complex",
                "multiValued": true,
                "required": false,
                "mutability": "readWrite",
                "returned": "default",
                "subAttributes": [
                    { "name": "value", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "type", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "primary", "type": "boolean", "multiValued": false, "required": false, "mutability": "readWrite", "returned": "default" }
                ]
            },
            {
                "name": "phoneNumbers",
                "type": "complex",
                "multiValued": true,
                "required": false,
                "mutability": "readWrite",
                "returned": "default",
                "subAttributes": [
                    { "name": "value", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "type", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "readWrite", "returned": "default" },
                    { "name": "primary", "type": "boolean", "multiValued": false, "required": false, "mutability": "readWrite", "returned": "default" }
                ]
            }
        ],
        "meta": {
            "resourceType": "Schema",
            "location": scim_location(app, &format!("/Schemas/{SCHEMA_USER}")),
        }
    })
}

/// Builds the SCIM core `Group` schema definition (RFC 7643 Section 8.7.1).
fn group_schema(app: &App) -> Value {
    json!({
        "schemas": [SCHEMA_SCHEMA],
        "id": SCHEMA_GROUP,
        "name": "Group",
        "description": "Group",
        "attributes": [
            { "name": "displayName", "type": "string", "multiValued": false, "required": true, "caseExact": false, "mutability": "readWrite", "returned": "default" },
            {
                "name": "members",
                "type": "complex",
                "multiValued": true,
                "required": false,
                "mutability": "readWrite",
                "returned": "default",
                "subAttributes": [
                    { "name": "value", "type": "string", "multiValued": false, "required": false, "caseExact": true, "mutability": "immutable", "returned": "default" },
                    { "name": "$ref", "type": "reference", "multiValued": false, "required": false, "caseExact": true, "mutability": "immutable", "returned": "default" },
                    { "name": "display", "type": "string", "multiValued": false, "required": false, "caseExact": false, "mutability": "immutable", "returned": "default" }
                ]
            }
        ],
        "meta": {
            "resourceType": "Schema",
            "location": scim_location(app, &format!("/Schemas/{SCHEMA_GROUP}")),
        }
    })
}

/// `GET /scim/v2/Schemas` (RFC 7643 Section 7).
async fn list_schemas(State(app): State<App>, req: Request) -> Response {
    run_without_body(app, "scim.schemas.list", req, |app, _auth, _query| async move {
        let resources = vec![user_schema(&app), group_schema(&app)];
        let body = list_response(2, 1, resources);
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}

/// `GET /scim/v2/Schemas/{id}`.
async fn get_schema(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    run_without_body(app, "scim.schemas.get", req, move |app, _auth, _query| async move {
        let body = match id.as_str() {
            SCHEMA_USER => user_schema(&app),
            SCHEMA_GROUP => group_schema(&app),
            _ => return Err(ScimError::not_found("That SCIM schema doesn't exist.")),
        };
        Ok(scim_json(StatusCode::OK, &body))
    })
    .await
}
