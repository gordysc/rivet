//! Workspace Slack archive imports: owner-only upload, dry-run check, resumable multi-server
//! worker, stop/continue, crash takeover, drain handling, and archive deletion.
//!
//! Every upload, check, start, stop, continue, and delete is restricted to workspace owners,
//! closed to bots, and recorded in the workspace audit log without secrets or message text.
//! Workers read archives and prepare files outside workspace locks. Each short [`Change`] saves its own checkpoint.
//! When a run stops, fails or completes with new data, one [`Event::WorkspaceImported`] asks clients to reload.

/// Safe outbound HTTPS downloader for optional remote Slack file links.
mod fetch;
/// Slack JSON dry-run checker, markup converter, and resumable batch importer.
mod slack;
/// Hardened constant-memory streaming ZIP/ZIP64 reader with path and bomb protections.
pub mod zip;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::response::Json;
use axum::routing::post;
use futures_util::StreamExt as _;
use jiff::SignedDuration;
use rivet_core::account::Secret;
use rivet_core::file::clean_name;
use rivet_core::imports::{
    CheckImport, ContinueImport, DEFAULT_IMPORTS_PAGE, DeleteImport, GetImport, ImportCheck, ImportProgress, ImportReport, ImportStatus,
    ListImports, ListImportsOutput, MAX_IMPORTS_PAGE, StartImport, StopImport, WorkspaceImport,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, Empty, Event, ImportId, MemberId, WorkspaceId};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{self, MissedTickBehavior};
use tokio_rustls::TlsConnector;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::admin::record_audit;
use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::config::Config;
use crate::imports::slack::{CheckError, ImportCursor, ImportJob, ImportRunOutcome, ImportStop, check_archive, run_import};
use crate::imports::zip::ArchiveLimits;
use crate::links::build_tls_connector;
use crate::metrics::Worker;
use crate::reminders::pg_timestamp;
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::{App, Result, files};

/// Default maximum compressed size of one uploaded Slack import ZIP, in megabytes (1 GiB).
pub const DEFAULT_IMPORT_MAX_ARCHIVE_MB: u64 = 1024;
/// Default maximum total unpacked size across all entries in one Slack archive, in megabytes (4 GiB).
pub const DEFAULT_IMPORT_MAX_UNPACKED_MB: u64 = 4096;
/// Default maximum number of entries allowed inside one Slack import ZIP.
pub const DEFAULT_IMPORT_MAX_ENTRIES: usize = 100_000;
/// Default maximum unpacked-to-compressed ratio allowed for large entries.
pub const DEFAULT_IMPORT_MAX_COMPRESSION_RATIO: u64 = 100;
/// Default maximum unpacked size of a single JSON entry inside a Slack archive, in megabytes.
pub const DEFAULT_IMPORT_MAX_JSON_MB: u64 = 16;
/// Default maximum JSON container nesting depth allowed inside a Slack archive.
pub const DEFAULT_IMPORT_MAX_JSON_DEPTH: usize = 64;
/// Default maximum seconds a worker may spend on one import attempt (2 hours).
pub const DEFAULT_IMPORT_MAX_DURATION_SECS: u64 = 2 * 60 * 60;
/// Default maximum simultaneous imports running on one server.
pub const DEFAULT_IMPORT_MAX_CONCURRENT_SERVER: usize = 1;
/// Default maximum simultaneous imports running for one workspace across all servers.
pub const DEFAULT_IMPORT_MAX_CONCURRENT_WORKSPACE: u32 = 1;

/// Default worker lease duration before another server may take over after a crash.
const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(60);
/// Default idle poll interval when no local wakeup arrived.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Default maximum worker claim attempts before a repeatedly crashing import fails cleanly.
const DEFAULT_MAX_ATTEMPTS: i32 = 3;
/// Default entities processed per short workspace [`Change`] batch.
const DEFAULT_BATCH_SIZE: usize = 100;
/// Maximum pending or running imports allowed in one workspace at the same time.
const MAX_ACTIVE_PER_WORKSPACE: i64 = 3;
/// Fixed 32-bit advisory-lock namespace (`"RVIM"`) isolating import claim locks per workspace.
const CLAIM_LOCK_NAMESPACE: i32 = 0x5256_494D;
/// Default connect timeout per hop for optional remote Slack file downloads.
const DEFAULT_FILE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default total timeout per file for optional remote Slack file downloads.
const DEFAULT_FILE_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Archive limits, concurrency caps, worker timings, and remote-download settings for Slack imports.
#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Hard cap on the compressed size of an uploaded ZIP archive, in bytes.
    pub max_archive_bytes: u64,
    /// Hard cap on total unpacked bytes across all entries in an archive.
    pub max_unpacked_bytes: u64,
    /// Hard cap on entry count inside an archive.
    pub max_entries: usize,
    /// Hard cap on unpacked-to-compressed ratio for large entries.
    pub max_compression_ratio: u64,
    /// Hard cap on unpacked size of a single JSON entry, in bytes.
    pub max_json_bytes: u64,
    /// Hard cap on JSON nesting depth.
    pub max_json_depth: usize,
    /// Hard cap on duration spent on one import attempt.
    pub max_duration: Duration,
    /// Maximum simultaneous imports running on this server.
    pub max_concurrent_server: usize,
    /// Maximum simultaneous imports running for one workspace across all servers.
    pub max_concurrent_workspace: u32,
    /// Lease duration held by a worker before another server may take over after a crash.
    pub lease_ttl: Duration,
    /// Idle poll interval for discovering imports queued on other servers.
    pub poll_interval: Duration,
    /// Maximum worker attempts before a repeatedly crashing import is marked failed.
    pub max_attempts: i32,
    /// Entities written per short [`Change`] batch (tests can lower this to test stop/continue).
    pub batch_size: usize,
    /// Connect/DNS timeout per hop for remote Slack file downloads.
    pub file_connect_timeout: Duration,
    /// Total timeout per file for remote Slack file downloads.
    pub file_total_timeout: Duration,
    /// Explicit loopback `(ip, port)` targets permitted for tests only; always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
    /// Whether [`App::with_options`] spawns the automatic background import worker.
    /// Production leaves this `true`; tests can set `false` to step jobs deterministically.
    pub run_background_worker: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            max_archive_bytes: DEFAULT_IMPORT_MAX_ARCHIVE_MB * 1024 * 1024,
            max_unpacked_bytes: DEFAULT_IMPORT_MAX_UNPACKED_MB * 1024 * 1024,
            max_entries: DEFAULT_IMPORT_MAX_ENTRIES,
            max_compression_ratio: DEFAULT_IMPORT_MAX_COMPRESSION_RATIO,
            max_json_bytes: DEFAULT_IMPORT_MAX_JSON_MB * 1024 * 1024,
            max_json_depth: DEFAULT_IMPORT_MAX_JSON_DEPTH,
            max_duration: Duration::from_secs(DEFAULT_IMPORT_MAX_DURATION_SECS),
            max_concurrent_server: DEFAULT_IMPORT_MAX_CONCURRENT_SERVER,
            max_concurrent_workspace: DEFAULT_IMPORT_MAX_CONCURRENT_WORKSPACE,
            lease_ttl: DEFAULT_LEASE_TTL,
            poll_interval: DEFAULT_POLL_INTERVAL,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            batch_size: DEFAULT_BATCH_SIZE,
            file_connect_timeout: DEFAULT_FILE_CONNECT_TIMEOUT,
            file_total_timeout: DEFAULT_FILE_TOTAL_TIMEOUT,
            allowed_loopback_targets: Vec::new(),
            run_background_worker: true,
        }
    }
}

impl ImportOptions {
    /// Builds import options from validated server [`Config`].
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            max_archive_bytes: config.import_max_archive_mb.saturating_mul(1024 * 1024),
            max_unpacked_bytes: config.import_max_unpacked_mb.saturating_mul(1024 * 1024),
            max_entries: config.import_max_entries,
            max_compression_ratio: config.import_max_compression_ratio,
            max_json_bytes: config.import_max_json_mb.saturating_mul(1024 * 1024),
            max_json_depth: config.import_max_json_depth,
            max_duration: Duration::from_secs(config.import_max_duration_secs),
            max_concurrent_server: config.import_max_concurrent_server,
            max_concurrent_workspace: config.import_max_concurrent_workspace,
            ..Self::default()
        }
    }

    /// Builds [`ArchiveLimits`] pairing archive safety caps with the server's `max_file_bytes`.
    #[must_use]
    pub(crate) fn archive_limits(&self, max_file_bytes: u64) -> ArchiveLimits {
        ArchiveLimits {
            max_archive_bytes: self.max_archive_bytes,
            max_unpacked_bytes: self.max_unpacked_bytes,
            max_entries: self.max_entries,
            max_compression_ratio: self.max_compression_ratio,
            max_json_bytes: self.max_json_bytes,
            max_file_bytes,
            max_json_depth: self.max_json_depth,
        }
    }
}

/// Shared runtime handles for background Slack import processing on one server instance.
pub struct ImportRuntime {
    /// Active limits, worker timings, and test hooks.
    pub(crate) options: ImportOptions,
    /// Limits simultaneous imports running on this server.
    slots: Arc<Semaphore>,
    /// Shared rustls TLS connector for optional remote Slack file downloads.
    pub(crate) tls: TlsConnector,
    /// Wakes the local import worker immediately when an import is started or continued.
    wake: Notify,
}

impl std::fmt::Debug for ImportRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportRuntime").field("options", &self.options).finish_non_exhaustive()
    }
}

impl ImportRuntime {
    /// Creates a new import runtime from `options`.
    #[must_use]
    pub fn new(options: ImportOptions) -> Self {
        let slots = Arc::new(Semaphore::new(options.max_concurrent_server.max(1)));
        Self { options, slots, tls: build_tls_connector(), wake: Notify::new() }
    }

    /// Signals the local background worker that an import is ready to claim.
    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

/// Registers the closed-to-bots RPC methods (`imports.*`).
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(check).on(start).on(list).on(get_import).on(stop).on(continue_import).on(delete)
}

/// Registers the streaming HTTP archive upload route (`POST /imports`).
///
/// Disables Axum's 2 MiB default body cap and enforces `ImportOptions::max_archive_bytes` while
/// streaming straight into object storage.
pub fn http_routes() -> Router<App> {
    Router::new().route("/imports", post(upload).layer(DefaultBodyLimit::disable()))
}

/// One row from `workspace_imports`.
#[derive(Debug, sqlx::FromRow)]
struct ImportRow {
    /// Import job ID.
    id: ImportId,
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Owner who uploaded the archive.
    requested_by: MemberId,
    /// Current lifecycle state.
    status: ImportStatus,
    /// Sanitized archive display name.
    archive_name: String,
    /// Stored ZIP object key.
    storage_key: Option<String>,
    /// Uploaded ZIP size in bytes.
    archive_size_bytes: i64,
    /// Slack team identifier.
    slack_team_id: String,
    /// Whether remote file downloads are enabled.
    download_files: bool,
    /// Whether Slack users matching an unverified workspace member are left out of email matching.
    skip_unverified_matches: bool,
    /// Encrypted optional Slack Bearer token (never exposed in API responses).
    encrypted_slack_token: Option<Vec<u8>>,
    /// Saved dry-run check JSON, if checked.
    check_report: Option<sqlx::types::Json<Value>>,
    /// Saved resumable cursor JSON.
    cursor_state: sqlx::types::Json<ImportCursor>,
    /// Saved progress counters JSON.
    progress_state: sqlx::types::Json<Value>,
    /// Saved cumulative/final report JSON.
    report_state: sqlx::types::Json<Value>,
    /// Current worker lease token, when running.
    lease_token: Option<Uuid>,
    /// Claim attempt counter.
    attempts: i32,
    /// Plain, actionable failure reason, when failed.
    failure_reason: Option<String>,
    /// Upload timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
    /// When work first started.
    started_at: Option<jiff_sqlx::Timestamp>,
    /// When work completed or failed.
    finished_at: Option<jiff_sqlx::Timestamp>,
    /// Owner who stopped the import, if stopped.
    stopped_by: Option<MemberId>,
    /// When the import was stopped, if stopped.
    stopped_at: Option<jiff_sqlx::Timestamp>,
}

/// Expands at compile time to the column list matching [`ImportRow`].
macro_rules! import_columns {
    () => {
        "id, workspace_id, requested_by, status, archive_name, storage_key, archive_size_bytes, \
         slack_team_id, download_files, skip_unverified_matches, encrypted_slack_token, check_report, cursor_state, \
         progress_state, report_state, lease_token, attempts, failure_reason, \
         created_at, updated_at, started_at, finished_at, stopped_by, stopped_at"
    };
}

impl ImportRow {
    /// Converts this database row into the safe public [`WorkspaceImport`] type (never returning
    /// `encrypted_slack_token` or `storage_key`).
    fn into_import(self) -> WorkspaceImport {
        let progress: ImportProgress = serde_json::from_value(self.progress_state.0).unwrap_or_default();
        let check: Option<ImportCheck> = self.check_report.and_then(|v| serde_json::from_value(v.0).ok());
        let has_report =
            matches!(self.status, ImportStatus::Running | ImportStatus::Stopped | ImportStatus::Completed | ImportStatus::Failed);
        let report: Option<ImportReport> = if has_report { serde_json::from_value(self.report_state.0).ok() } else { None };
        WorkspaceImport {
            id: self.id,
            requested_by: self.requested_by,
            status: self.status,
            archive_name: self.archive_name,
            archive_size_bytes: u64::try_from(self.archive_size_bytes).unwrap_or_default(),
            slack_team_id: self.slack_team_id,
            download_files: self.download_files,
            progress,
            check,
            report,
            failure_reason: self.failure_reason,
            created_at: self.created_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
            started_at: self.started_at.map(|t| t.to_jiff()),
            finished_at: self.finished_at.map(|t| t.to_jiff()),
            stopped_by: self.stopped_by,
            stopped_at: self.stopped_at.map(|t| t.to_jiff()),
        }
    }
}

/// Query string accepted by `POST /imports`.
#[derive(Debug, Deserialize)]
struct UploadQuery {
    /// Optional archive filename; defaults to `"slack-export.zip"`.
    name: Option<String>,
}

/// `POST /imports`: streams a Slack export ZIP straight to object storage for workspace owners,
/// enforcing `ImportOptions::max_archive_bytes` and recording an `import.uploaded` audit entry.
async fn upload(State(app): State<App>, actor: Actor, Query(query): Query<UploadQuery>, body: Body) -> Result<Json<WorkspaceImport>> {
    actor.require_human("upload a workspace import archive")?;
    actor.require(Role::Owner, "upload a workspace import archive")?;

    // Re-check live membership and owner role before accepting a large upload stream.
    {
        let mut tx = app.snapshot().await?;
        let live = actor.refresh(&mut tx, app.now()).await?;
        live.require_human("upload a workspace import archive")?;
        live.require(Role::Owner, "upload a workspace import archive")?;
        tx.commit().await?;
    }

    let archive_name = match query.name {
        Some(raw) => clean_name(&raw)?,
        None => "slack-export.zip".to_owned(),
    };

    let key = Storage::new_key("imports");
    files::claim_key(&app, &key).await?;

    let size_u64 = match stream_archive_upload(&app, &key, body).await {
        Ok(size) => size,
        Err(error) => {
            files::release_key(&app, &key).await;
            return Err(error);
        }
    };

    let saved = save_uploaded_import(&app, actor, &archive_name, &key, size_u64).await;
    match saved {
        Ok(import) => Ok(Json(import)),
        Err(error) => {
            files::release_key(&app, &key).await;
            Err(error)
        }
    }
}

/// Streams the raw HTTP ZIP body directly into object storage with constant memory and a strict
/// byte cap.
async fn stream_archive_upload(app: &App, key: &str, body: Body) -> Result<u64> {
    let limit = app.imports.options.max_archive_bytes;
    let mut writer = app.storage.start_upload(key)?;
    let mut stream = body.into_data_stream();
    let mut size: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                writer.abort().await;
                tracing::debug!(%error, "import archive upload stream ended early");
                return Err(ApiError::invalid("The archive upload was interrupted.").into());
            }
        };
        let next = size.saturating_add(chunk.len() as u64);
        if next > limit {
            writer.abort().await;
            return Err(ApiError::invalid(format!("That archive exceeds the {} upload limit.", format_size_limit(limit))).into());
        }
        size = next;
        if let Err(error) = writer.write(chunk).await {
            writer.abort().await;
            return Err(error.into());
        }
    }
    if size == 0 {
        writer.abort().await;
        return Err(ApiError::invalid("Upload a non-empty ZIP archive.").into());
    }
    writer.finish().await?;
    Ok(size)
}

/// Saves the uploaded `workspace_imports` row, claims permanent ownership of `storage_key`, and
/// writes an `import.uploaded` audit entry inside one short [`Change`].
async fn save_uploaded_import(app: &App, actor: Actor, archive_name: &str, storage_key: &str, size_u64: u64) -> Result<WorkspaceImport> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let size_i64 = i64::try_from(size_u64).map_err(|_| ApiError::invalid("That archive is too large."))?;

    let (mut change, actor) = Change::begin(app, actor).await?;
    actor.require_human("upload a workspace import archive")?;
    actor.require(Role::Owner, "upload a workspace import archive")?;

    let import_id = ImportId::new();
    let row: ImportRow = sqlx::query_as(concat!(
        "insert into workspace_imports (
             id, workspace_id, requested_by, status, archive_name, storage_key, archive_size_bytes,
             created_at, updated_at
         )
         values ($1, $2, $3, 'uploaded', $4, $5, $6, $7, $7)
         returning ",
        import_columns!()
    ))
    .bind(import_id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(archive_name)
    .bind(storage_key)
    .bind(size_i64)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    if !files::keep_key(change.db(), storage_key).await? {
        return Err(ApiError::invalid("The archive upload took too long. Try again.").into());
    }
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.uploaded",
        "import",
        Some(import_id.0),
        json!({ "archive_size_bytes": size_u64 }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(row.into_import())
}

/// Handles `imports.check`: inspects an uploaded archive in streaming constant memory without
/// writing workspace data, stores the dry-run check report, and writes an `import.checked` audit entry.
async fn check(app: App, actor: Actor, req: CheckImport) -> Result<WorkspaceImport> {
    let now = pg_timestamp(app.now())?;
    let (storage_key, archive_size) = {
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, now).await?;
        actor.require_human("check a workspace import")?;
        actor.require(Role::Owner, "check a workspace import")?;
        let row: Option<ImportRow> =
            sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2"))
                .bind(req.import)
                .bind(actor.workspace)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let row = row.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;
        if row.status.is_active() {
            return Err(ApiError::conflict("Wait for this import to stop before checking the archive again.").into());
        }
        let key = row.storage_key.ok_or_else(|| ApiError::conflict("That import archive is no longer available."))?;
        let size = u64::try_from(row.archive_size_bytes).unwrap_or_default();
        (key, size)
    };

    let limits = app.imports.options.archive_limits(app.max_file_bytes);
    let report = match check_archive(&app, actor.workspace, &storage_key, archive_size, limits).await {
        Ok(report) => report,
        Err(CheckError::Archive(err)) => return Err(ApiError::invalid(err.to_string()).into()),
        Err(CheckError::Server(err)) => return Err(err),
    };

    let check_json = serde_json::to_value(&report).map_err(|e| crate::Error::Internal(e.into()))?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("check a workspace import")?;
    actor.require(Role::Owner, "check a workspace import")?;

    let current: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2 for update"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let current = current.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;
    if current.status.is_active() {
        return Err(ApiError::conflict("Wait for this import to stop before checking the archive again.").into());
    }
    let next_status = if current.status == ImportStatus::Uploaded { ImportStatus::Checked } else { current.status };
    let team_id = if current.slack_team_id.is_empty() { report.slack_team_id.clone() } else { current.slack_team_id };

    let updated: ImportRow = sqlx::query_as(concat!(
        "update workspace_imports
            set status = $2,
                slack_team_id = $3,
                check_report = $4,
                updated_at = $5
          where id = $1
         returning ",
        import_columns!()
    ))
    .bind(current.id)
    .bind(next_status)
    .bind(&team_id)
    .bind(check_json)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.checked",
        "import",
        Some(current.id.0),
        json!({
            "users": report.counts.users,
            "bots": report.counts.bots,
            "channels": report.counts.public_channels + report.counts.private_channels + report.counts.dms + report.counts.mpims,
            "messages": report.counts.messages,
            "matched_users": report.matched_users_total,
            "channel_clashes": report.channel_clashes_total,
            "issues": report.issues.len() as u64 + report.issues_truncated,
        }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated.into_import())
}

/// Validates and encrypts an optional Slack download token bound to `import_id`.
///
/// Refuses to store a token when `RIVET_SECRET_KEY` is not configured so tokens are never stored
/// in clear text.
fn encrypt_optional_token(app: &App, import_id: ImportId, token: Option<&Secret>) -> Result<Option<Vec<u8>>> {
    let Some(token) = token else {
        return Ok(None);
    };
    let trimmed = token.expose().trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let key = app
        .secret_key
        .as_ref()
        .ok_or_else(|| ApiError::forbidden("Downloading Slack files with a token requires RIVET_SECRET_KEY on the server."))?;
    let blob = key.encrypt_import_token(import_id, trimmed.as_bytes())?;
    Ok(Some(blob))
}

/// Handles `imports.start`: queues an uploaded or checked import for background execution,
/// encrypting any optional Slack token at rest, and writes an `import.started` audit entry.
async fn start(app: App, actor: Actor, req: StartImport) -> Result<WorkspaceImport> {
    let source_team = req.source_team.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(team) = source_team
        && (team.chars().count() > 64 || team.chars().any(char::is_control))
    {
        return Err(ApiError::invalid("Source team ID must be one line of up to 64 characters.").into());
    }
    if req.slack_token.as_ref().is_some_and(|t| !t.expose().trim().is_empty()) && !req.download_files {
        return Err(ApiError::invalid("Set download_files to true when supplying a Slack download token.").into());
    }

    let encrypted_token = encrypt_optional_token(&app, req.import, req.slack_token.as_ref())?;
    let has_token = encrypted_token.is_some();

    // Pre-check outside any workspace lock for Slack users matching an existing unverified member.
    // Structurally broken archives pass through here so the worker can mark them `failed` cleanly.
    if !req.skip_unverified_matches {
        let mut tx = app.snapshot().await?;
        let snap_actor = actor.refresh(&mut tx, app.now()).await?;
        snap_actor.require_human("start a workspace import")?;
        snap_actor.require(Role::Owner, "start a workspace import")?;
        let meta: Option<(ImportStatus, Option<String>, i64)> =
            sqlx::query_as("select status, storage_key, archive_size_bytes from workspace_imports where id = $1 and workspace_id = $2")
                .bind(req.import)
                .bind(snap_actor.workspace)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;

        if let Some((ImportStatus::Uploaded | ImportStatus::Checked, Some(storage_key), size_bytes)) = meta {
            let limits = app.imports.options.archive_limits(app.max_file_bytes);
            let archive_size = u64::try_from(size_bytes).unwrap_or_default();
            let unverified_count =
                slack::count_unverified_email_matches(&app, snap_actor.workspace, &storage_key, archive_size, limits).await?;
            if unverified_count > 0 {
                return Err(ApiError::conflict(
                    "Some workspace members match Slack users by an unverified email address. Ask these members to verify their email first, or start the import with skip_unverified_matches enabled.",
                )
                .into());
            }
        }
    }

    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("start a workspace import")?;
    actor.require(Role::Owner, "start a workspace import")?;

    let before: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2 for update"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;
    if !matches!(before.status, ImportStatus::Uploaded | ImportStatus::Checked) {
        return Err(ApiError::conflict(
            "Only an uploaded or checked import can be started. Use imports.continue to resume a stopped import.",
        )
        .into());
    }
    if before.storage_key.is_none() {
        return Err(ApiError::conflict("That import archive is no longer available.").into());
    }

    let active_count: i64 =
        sqlx::query_scalar("select count(*) from workspace_imports where workspace_id = $1 and status in ('pending', 'running')")
            .bind(actor.workspace)
            .fetch_one(change.db())
            .await?;
    if active_count >= MAX_ACTIVE_PER_WORKSPACE {
        return Err(ApiError::conflict(
            "Too many imports are already in progress for this workspace. Wait for one to finish or stop it first.",
        )
        .into());
    }

    let team_id = source_team.map(str::to_owned).unwrap_or(before.slack_team_id);
    let updated: ImportRow = sqlx::query_as(concat!(
        "update workspace_imports
            set status = 'pending',
                slack_team_id = $2,
                download_files = $3,
                skip_unverified_matches = $4,
                encrypted_slack_token = $5,
                failure_reason = null,
                updated_at = $6
          where id = $1
         returning ",
        import_columns!()
    ))
    .bind(before.id)
    .bind(&team_id)
    .bind(req.download_files)
    .bind(req.skip_unverified_matches)
    .bind(encrypted_token)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.started",
        "import",
        Some(before.id.0),
        json!({
            "download_files": req.download_files,
            "has_token": has_token,
            "skip_unverified_matches": req.skip_unverified_matches,
        }),
        now,
    )
    .await?;
    change.commit().await?;

    app.imports.wake();
    Ok(updated.into_import())
}

/// Handles `imports.list`: lists workspace imports newest first for workspace owners.
async fn list(app: App, actor: Actor, req: ListImports) -> Result<ListImportsOutput> {
    let limit = req.limit.unwrap_or(DEFAULT_IMPORTS_PAGE).clamp(1, MAX_IMPORTS_PAGE);
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require_human("list workspace imports")?;
    actor.require(Role::Owner, "list workspace imports")?;

    let fetch_limit = i64::from(limit) + 1;
    let mut rows: Vec<ImportRow> = sqlx::query_as(concat!(
        "select ",
        import_columns!(),
        " from workspace_imports
          where workspace_id = $1
            and ($2::uuid is null or id < $2)
          order by id desc
          limit $3"
    ))
    .bind(actor.workspace)
    .bind(req.after)
    .bind(fetch_limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let wanted = usize::from(limit);
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    let next = rows.last().filter(|_| more).map(|r| r.id);
    Ok(ListImportsOutput { imports: rows.into_iter().map(ImportRow::into_import).collect(), next })
}

/// Handles `imports.get`: fetches the current status, progress, check output, and report of one import.
async fn get_import(app: App, actor: Actor, req: GetImport) -> Result<WorkspaceImport> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require_human("view workspace imports")?;
    actor.require(Role::Owner, "view workspace imports")?;

    let row: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;

    let row = row.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;
    Ok(row.into_import())
}

/// Handles `imports.stop`: stops a pending or running import cleanly while preserving its saved
/// position so `imports.continue` can resume later.
async fn stop(app: App, actor: Actor, req: StopImport) -> Result<WorkspaceImport> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("stop workspace imports")?;
    actor.require(Role::Owner, "stop workspace imports")?;

    let before: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2 for update"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;

    if before.status == ImportStatus::Stopped {
        return Ok(before.into_import());
    }
    if !before.status.is_active() {
        return Err(ApiError::conflict("Only a pending or running import can be stopped.").into());
    }

    let updated: ImportRow = sqlx::query_as(concat!(
        "update workspace_imports
            set status = 'stopped',
                lease_token = null,
                lease_expires_at = null,
                stopped_by = $2,
                stopped_at = $3,
                updated_at = $3
          where id = $1
         returning ",
        import_columns!()
    ))
    .bind(before.id)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    if updated.cursor_state.wrote_anything {
        change.log(Audience::Workspace, &Event::WorkspaceImported).await?;
    }
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.stopped",
        "import",
        Some(before.id.0),
        json!({ "previous_status": before.status }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated.into_import())
}

/// Handles `imports.continue`: resumes a stopped or failed import from its saved position.
async fn continue_import(app: App, actor: Actor, req: ContinueImport) -> Result<WorkspaceImport> {
    let new_encrypted_token = encrypt_optional_token(&app, req.import, req.slack_token.as_ref())?;
    let has_new_token = new_encrypted_token.is_some();

    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("continue workspace imports")?;
    actor.require(Role::Owner, "continue workspace imports")?;

    let before: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2 for update"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;

    if !matches!(before.status, ImportStatus::Stopped | ImportStatus::Failed) {
        return Err(ApiError::conflict("Only a stopped or failed import can be continued.").into());
    }
    if before.storage_key.is_none() {
        return Err(ApiError::conflict("That import archive is no longer available.").into());
    }
    if has_new_token && !before.download_files {
        return Err(ApiError::invalid("This import was started without remote file downloads.").into());
    }

    let active_count: i64 =
        sqlx::query_scalar("select count(*) from workspace_imports where workspace_id = $1 and status in ('pending', 'running')")
            .bind(actor.workspace)
            .fetch_one(change.db())
            .await?;
    if active_count >= MAX_ACTIVE_PER_WORKSPACE {
        return Err(ApiError::conflict(
            "Too many imports are already in progress for this workspace. Wait for one to finish or stop it first.",
        )
        .into());
    }

    // Stop and failure already announced the saved batches. Only later writes need another reload.
    let updated: ImportRow = sqlx::query_as(concat!(
        "update workspace_imports
            set status = 'pending',
                cursor_state = cursor_state - 'wrote_anything',
                attempts = 0,
                failure_reason = null,
                finished_at = null,
                encrypted_slack_token = coalesce($2, encrypted_slack_token),
                updated_at = $3
          where id = $1
         returning ",
        import_columns!()
    ))
    .bind(before.id)
    .bind(new_encrypted_token)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.continued",
        "import",
        Some(before.id.0),
        json!({ "previous_status": before.status, "has_token": has_new_token }),
        now,
    )
    .await?;
    change.commit().await?;

    app.imports.wake();
    Ok(updated.into_import())
}

/// Handles `imports.delete`: deletes an inactive import record, removes its uploaded archive from
/// storage, and keeps `import_mappings` intact so later imports stay duplicate-free.
async fn delete(app: App, actor: Actor, req: DeleteImport) -> Result<Empty> {
    let now = pg_timestamp(app.now())?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("delete workspace imports")?;
    actor.require(Role::Owner, "delete workspace imports")?;

    let before: Option<ImportRow> =
        sqlx::query_as(concat!("select ", import_columns!(), " from workspace_imports where id = $1 and workspace_id = $2 for update"))
            .bind(req.import)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That import doesn't exist."))?;

    if before.status.is_active() {
        return Err(ApiError::conflict("Stop this import before deleting it.").into());
    }

    sqlx::query("delete from workspace_imports where id = $1").bind(before.id).execute(change.db()).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "import.deleted",
        "import",
        Some(before.id.0),
        json!({ "status": before.status }),
        now,
    )
    .await?;
    change.commit().await?;

    if let Some(key) = before.storage_key {
        files::purge_keys(&app, vec![key]).await;
    }
    Ok(Empty {})
}

// -------------------------------------------------------------------------------------------------
// Multi-server background worker: claim, heartbeat, crash takeover, drain, and test stepping
// -------------------------------------------------------------------------------------------------

/// Maps a [`WorkspaceId`] into a deterministic 32-bit advisory lock key paired with
/// [`CLAIM_LOCK_NAMESPACE`].
fn workspace_claim_lock_key(id: WorkspaceId) -> i32 {
    let bytes = id.0.as_bytes();
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut acc = 0u32;
    for chunk in chunks {
        acc ^= u32::from_be_bytes(*chunk);
    }
    i32::from_ne_bytes(acc.to_ne_bytes())
}

/// Claims the next eligible pending or lease-expired import job, runs it to completion (or stop),
/// and returns its [`ImportId`] if a job was claimed.
///
/// Safe across several servers sharing one database and callable directly in integration tests.
///
/// # Errors
///
/// When Postgres fails while claiming or updating the job.
pub async fn process_next_import(app: &App) -> Result<Option<ImportId>> {
    process_next_import_limited(app, None).await
}

/// Claims the next eligible import job and executes at most `max_batches` short workspace batches,
/// leaving the job in `running` state (with its lease held) if more batches remain so tests can
/// simulate mid-import stops or server crashes deterministically.
///
/// # Errors
///
/// When Postgres fails while claiming or updating the job.
pub async fn step_import_batches(app: &App, max_batches: usize) -> Result<Option<ImportId>> {
    process_next_import_limited(app, Some(max_batches.max(1))).await
}

/// Shared worker driver for [`process_next_import`] and [`step_import_batches`].
async fn process_next_import_limited(app: &App, max_batches: Option<usize>) -> Result<Option<ImportId>> {
    let Ok(permit) = Arc::clone(&app.imports.slots).try_acquire_owned() else {
        return Ok(None);
    };
    let Some(claimed) = claim_next_import(app).await? else {
        drop(permit);
        return Ok(None);
    };
    let import_id = claimed.id;
    run_claimed_import(app.clone(), claimed, permit, max_batches).await;
    Ok(Some(import_id))
}

/// Atomically claims one pending or stale-leased import row across all servers, enforcing
/// `max_concurrent_workspace` without holding any workspace [`Change`] lock and preserving saved
/// `cursor_state`, `progress_state`, and `report_state`.
async fn claim_next_import(app: &App) -> Result<Option<ImportRow>> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let lease_ttl = SignedDuration::try_from(app.imports.options.lease_ttl).unwrap_or(SignedDuration::from_secs(60));
    let lease_expires = now.checked_add(lease_ttl).unwrap_or(now);
    let lease_token = Uuid::now_v7();
    let max_per_ws = i64::from(app.imports.options.max_concurrent_workspace.max(1));

    let mut tx = app.begin_db().await?;
    let candidates: Vec<(ImportId, WorkspaceId)> = sqlx::query_as(
        "select id, workspace_id
           from workspace_imports
          where status = 'pending'
             or (status = 'running' and lease_expires_at <= $1)
          order by created_at asc, id asc
          limit 20",
    )
    .bind(now_sql)
    .fetch_all(&mut *tx)
    .await?;

    for (import_id, workspace_id) in candidates {
        let locked: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1, $2)")
            .bind(CLAIM_LOCK_NAMESPACE)
            .bind(workspace_claim_lock_key(workspace_id))
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            continue;
        }
        let claimed: Option<ImportRow> = sqlx::query_as(concat!(
            "with target as (
                 select i.id as import_id
                   from workspace_imports i
                  where i.id = $1
                    and (i.status = 'pending' or (i.status = 'running' and i.lease_expires_at <= $2))
                    and (
                        select count(*)
                          from workspace_imports active
                         where active.workspace_id = i.workspace_id
                           and active.status = 'running'
                           and active.lease_expires_at > $2
                           and active.id <> i.id
                    ) < $3
                  for update skip locked
             )
             update workspace_imports i
                set status = 'running',
                    lease_token = $4,
                    lease_expires_at = $5,
                    started_at = coalesce(i.started_at, $2),
                    attempts = i.attempts + 1,
                    updated_at = $2
               from target
              where i.id = target.import_id
             returning ",
            import_columns!()
        ))
        .bind(import_id)
        .bind(now_sql)
        .bind(max_per_ws)
        .bind(lease_token)
        .bind(jiff_sqlx::Timestamp::from(lease_expires))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = claimed {
            tx.commit().await?;
            return Ok(Some(row));
        }
    }
    tx.rollback().await?;
    Ok(None)
}

/// Runs one already-claimed import job while holding its server concurrency permit and drain guard.
async fn run_claimed_import(app: App, row: ImportRow, _permit: OwnedSemaphorePermit, max_batches: Option<usize>) {
    let _worker_guard = app.drain.track_worker();
    let span = tracing::info_span!("worker.run", worker = Worker::WorkspaceImports.as_str());
    async move {
        let Some(lease_token) = row.lease_token else {
            return;
        };
        let attempt_started_at = match pg_timestamp(app.now()) {
            Ok(ts) => ts,
            Err(_) => return,
        };
        if row.attempts > app.imports.options.max_attempts {
            let reason = "This import stopped unexpectedly too many times. Check the archive and continue it when ready.";
            let _ = mark_failed(&app, row.workspace_id, row.id, lease_token, reason).await;
            app.metrics.record_worker_run(Worker::WorkspaceImports, false);
            return;
        }
        let Some(storage_key) = row.storage_key else {
            let _ = mark_failed(&app, row.workspace_id, row.id, lease_token, "The uploaded archive is no longer available.").await;
            app.metrics.record_worker_run(Worker::WorkspaceImports, false);
            return;
        };

        let slack_token = match row.encrypted_slack_token {
            Some(blob) => {
                let Some(ref key) = app.secret_key else {
                    let _ = mark_failed(
                        &app,
                        row.workspace_id,
                        row.id,
                        lease_token,
                        "RIVET_SECRET_KEY is required on the server to decrypt the stored Slack download token.",
                    )
                    .await;
                    app.metrics.record_worker_run(Worker::WorkspaceImports, false);
                    return;
                };
                match key.decrypt_import_token(row.id, &blob).and_then(|raw| {
                    String::from_utf8(raw).map(Secret::new).map_err(|_| anyhow::anyhow!("decrypted Slack token is not UTF-8"))
                }) {
                    Ok(secret) => Some(secret),
                    Err(error) => {
                        tracing::warn!(%error, import = %row.id, "couldn't decrypt stored Slack import token");
                        let _ = mark_failed(
                            &app,
                            row.workspace_id,
                            row.id,
                            lease_token,
                            "Could not decrypt the stored Slack download token. Check RIVET_SECRET_KEY and continue the import.",
                        )
                        .await;
                        app.metrics.record_worker_run(Worker::WorkspaceImports, false);
                        return;
                    }
                }
            }
            None => None,
        };

        let cursor = row.cursor_state.0;
        let progress: ImportProgress = serde_json::from_value(row.progress_state.0).unwrap_or_default();
        let report: ImportReport = serde_json::from_value(row.report_state.0).unwrap_or_default();

        let job = ImportJob {
            id: row.id,
            workspace: row.workspace_id,
            storage_key,
            archive_size: u64::try_from(row.archive_size_bytes).unwrap_or_default(),
            slack_team_id: row.slack_team_id,
            download_files: row.download_files,
            skip_unverified_matches: row.skip_unverified_matches,
            slack_token,
            lease_token,
            attempt_started_at,
            cursor,
            progress,
            report,
        };

        match run_import(&app, &job, max_batches).await {
            Ok(ImportRunOutcome::Completed | ImportRunOutcome::Stepped) => {
                app.metrics.record_worker_run(Worker::WorkspaceImports, true);
            }
            Err(ImportStop::Draining) => {
                let _ = release_to_pending(&app, job.id, lease_token).await;
            }
            Err(ImportStop::StoppedOrLost) => {
                app.metrics.record_worker_run(Worker::WorkspaceImports, true);
            }
            Err(ImportStop::InvalidArchive(reason)) => {
                let _ = mark_failed(&app, job.workspace, job.id, lease_token, &reason).await;
                app.metrics.record_worker_run(Worker::WorkspaceImports, true);
            }
            Err(ImportStop::TimeLimitExceeded) => {
                let limit = format_duration_limit(app.imports.options.max_duration);
                let reason =
                    format!("This import reached the {limit} time limit for one run. Continue it to pick up from where it stopped.");
                let _ = mark_failed(&app, job.workspace, job.id, lease_token, &reason).await;
                app.metrics.record_worker_run(Worker::WorkspaceImports, true);
            }
            Err(ImportStop::Internal(error)) => {
                if !app.db.is_closed() {
                    tracing::warn!(%error, import = %job.id, "workspace import failed");
                    let _ = mark_failed(
                        &app,
                        job.workspace,
                        job.id,
                        lease_token,
                        "The import could not be completed. Continue it to try again.",
                    )
                    .await;
                    app.metrics.record_worker_run(Worker::WorkspaceImports, false);
                }
            }
        }
    }
    .instrument(span)
    .await;
}

/// Fails the current attempt and announces only data from committed checkpoints.
async fn mark_failed(app: &App, workspace: WorkspaceId, import_id: ImportId, lease_token: Uuid, reason: &str) -> Result<()> {
    let mut change = Change::begin_background(app, workspace).await?;
    let now = pg_timestamp(app.now())?;
    // The worker's in-memory cursor may include a batch that rolled back. Read the saved cursor instead.
    let cursor: Option<sqlx::types::Json<ImportCursor>> = sqlx::query_scalar(
        "update workspace_imports
            set status = 'failed',
                failure_reason = $3,
                encrypted_slack_token = null,
                lease_token = null,
                lease_expires_at = null,
                finished_at = $4,
                updated_at = $4
          where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $4
            and workspace_id = $5
          returning cursor_state",
    )
    .bind(import_id)
    .bind(lease_token)
    .bind(reason)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(cursor) = cursor else {
        return Ok(());
    };
    if cursor.wrote_anything {
        change.log(Audience::Workspace, &Event::WorkspaceImported).await?;
    }
    change.commit().await
}

/// Returns an interrupted import cleanly to `pending` on graceful server drain so another server
/// picks it up immediately from its saved cursor without burning an attempt.
async fn release_to_pending(app: &App, import_id: ImportId, lease_token: Uuid) -> Result<()> {
    let now = pg_timestamp(app.now())?;
    sqlx::query(
        "update workspace_imports
            set status = 'pending',
                lease_token = null,
                lease_expires_at = null,
                attempts = greatest(attempts - 1, 0),
                updated_at = $3
          where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $3",
    )
    .bind(import_id)
    .bind(lease_token)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Updates the `workspace_imports` oldest-due-work age metric using the claimable index.
async fn record_oldest_pending_age(app: &App) -> Result<()> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let oldest: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
        "select min(case when status = 'pending' then created_at else lease_expires_at end)
           from workspace_imports
          where status = 'pending'
             or (status = 'running' and lease_expires_at <= $1)",
    )
    .bind(now_sql)
    .fetch_one(&app.db)
    .await?;
    let age = oldest.map_or(Duration::ZERO, |ts| Duration::try_from(now.duration_since(ts.to_jiff())).unwrap_or(Duration::ZERO));
    app.metrics.set_worker_oldest_due_age(Worker::WorkspaceImports, age);
    Ok(())
}

/// Background loop claiming queued and stale-leased workspace imports up to
/// [`ImportOptions::max_concurrent_server`], stopping cleanly when the server drains.
pub(crate) async fn run_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut ticks = time::interval(app.imports.options.poll_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        let woke = app.imports.wake.notified();
        tokio::pin!(woke);
        woke.as_mut().enable();

        if let Err(error) = record_oldest_pending_age(&app).await {
            if app.db.is_closed() {
                return;
            }
            tracing::warn!(%error, "couldn't check pending workspace imports");
        }

        let mut claimed_any = false;
        while !app.drain.is_stopping() {
            let Ok(permit) = Arc::clone(&app.imports.slots).try_acquire_owned() else {
                break;
            };
            match claim_next_import(&app).await {
                Ok(Some(row)) => {
                    claimed_any = true;
                    tokio::spawn(run_claimed_import(app.clone(), row, permit, None));
                }
                Ok(None) => {
                    drop(permit);
                    break;
                }
                Err(error) => {
                    drop(permit);
                    if app.db.is_closed() {
                        return;
                    }
                    app.metrics.record_worker_run(Worker::WorkspaceImports, false);
                    tracing::warn!(%error, "couldn't claim a workspace import");
                    break;
                }
            }
        }
        if claimed_any {
            continue;
        }

        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            () = woke => {}
            _ = ticks.tick() => {}
        }
    }
}

/// Formats a byte limit into a plain human-readable phrase for user-facing error messages.
fn format_size_limit(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= MIB {
        format!("{} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KB", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Formats a duration limit into a plain human-readable phrase for user-facing failure reasons.
fn format_duration_limit(duration: Duration) -> String {
    let secs = duration.as_secs().max(1);
    if secs.is_multiple_of(60) && secs >= 60 {
        let mins = secs / 60;
        if mins == 1 { "1 minute".to_owned() } else { format!("{mins} minutes") }
    } else if secs == 1 {
        "1 second".to_owned()
    } else {
        format!("{secs} seconds")
    }
}
