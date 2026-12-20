//! Workspace data exports in Slack's ZIP format: API methods, short-lived downloads, background
//! streaming worker, crash takeover, and expiry cleanup.
//!
//! Exports are never announced over the gateway. Every start, download, cancel, and delete writes
//! an audit log entry inside a [`Change`]. Heavy archive generation runs outside any workspace
//! lock or long transaction: workers claim one job at a time with `FOR UPDATE SKIP LOCKED`,
//! renew a lease heartbeat, stream the ZIP directly into [`crate::storage::Storage`], stop cleanly
//! on cancellation or server drain, and hand expired or deleted archives to `storage_deletions`.

/// Slack-compatible JSON/mrkdwn archive generator streaming into [`zip::StreamingZip`].
mod slack;
/// Pure-Rust constant-memory streaming ZIP/ZIP64 writer and test reader.
pub mod zip;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use axum::routing::get;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_core::account::Secret;
use rivet_core::channel::ChannelKind;
use rivet_core::compliance::{
    CancelExport, DEFAULT_EXPORTS_PAGE, DeleteExport, DownloadExport, ExportDownload, ExportProgress, ExportStatus, GetExport, ListExports,
    ListExportsOutput, MAX_EXPORT_CHANNELS, MAX_EXPORTS_PAGE, StartExport, WorkspaceExport,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, EventSeq, ExportId, MemberId, SessionId, WorkspaceId};
use serde_json::json;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::admin::record_audit;
use crate::auth::{self, Actor};
use crate::change::Change;
use crate::config::Config;
use crate::exports::slack::{ExportJob, ExportStop, build_archive};
use crate::exports::zip::StreamingZip;
use crate::metrics::Worker;
use crate::reminders::pg_timestamp;
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::{App, Result, files};

/// Default number of days a finished export ZIP remains downloadable before expiring.
pub const DEFAULT_EXPORT_RETENTION_DAYS: u32 = 7;
/// Default maximum size of one generated export ZIP, in megabytes (1 GiB).
pub const DEFAULT_EXPORT_MAX_MB: u64 = 1024;
/// Default maximum duration a worker may spend building one export, in seconds (30 minutes).
pub const DEFAULT_EXPORT_MAX_DURATION_SECS: u64 = 30 * 60;
/// Default maximum exports one server may build simultaneously.
pub const DEFAULT_EXPORT_MAX_CONCURRENT_SERVER: usize = 2;
/// Default maximum exports that may run simultaneously for one workspace across all servers.
pub const DEFAULT_EXPORT_MAX_CONCURRENT_WORKSPACE: u32 = 1;

/// Default lifetime of a short-lived export download link (5 minutes).
const DEFAULT_DOWNLOAD_TTL: Duration = Duration::from_secs(5 * 60);
/// Default worker lease duration before another server may take over after a crash.
const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(60);
/// Default interval between worker lease heartbeats and progress updates.
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Default idle poll interval when no local wakeup arrived.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Default interval between export expiry sweeps.
const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Default maximum worker claim attempts before a repeatedly crashing export fails cleanly.
const DEFAULT_MAX_ATTEMPTS: i32 = 3;
/// Maximum pending + running exports allowed in one workspace at the same time.
const MAX_ACTIVE_PER_WORKSPACE: i64 = 5;
/// Rows expired per transaction inside [`expire_exports_once`].
const EXPIRE_BATCH: i64 = 100;
/// Fixed 32-bit advisory-lock namespace (`"RVEX"`) isolating export claim locks per workspace.
const CLAIM_LOCK_NAMESPACE: i32 = 0x5256_4558;

/// Limits, lifetimes, and worker timings for workspace data exports.
#[derive(Clone, Copy, Debug)]
pub struct ExportOptions {
    /// How long a finished export archive remains downloadable before expiring.
    pub retention_ttl: Duration,
    /// How long a minted short-lived download link stays valid.
    pub download_ttl: Duration,
    /// Hard cap on the size of one generated ZIP archive, in bytes.
    pub max_bytes: u64,
    /// Hard cap on the time spent building one archive before failing it.
    pub max_duration: Duration,
    /// Maximum simultaneous export jobs running on this server.
    pub max_concurrent_server: usize,
    /// Maximum simultaneous export jobs running for one workspace across all servers.
    pub max_concurrent_workspace: u32,
    /// Lease duration held by a worker before another server may take over after a crash.
    pub lease_ttl: Duration,
    /// Interval between lease renewals and progress flushes while an export runs.
    pub heartbeat_interval: Duration,
    /// Idle poll interval for discovering exports queued on other servers.
    pub poll_interval: Duration,
    /// Interval between background expiry sweeps.
    pub sweep_interval: Duration,
    /// Maximum worker attempts before a repeatedly crashing export is marked failed.
    pub max_attempts: i32,
    /// Whether [`App::with_options`] spawns the automatic background export worker and sweep.
    /// Production leaves this `true`; tests can set `false` to step jobs deterministically.
    pub run_background_worker: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            retention_ttl: Duration::from_secs(u64::from(DEFAULT_EXPORT_RETENTION_DAYS) * 24 * 60 * 60),
            download_ttl: DEFAULT_DOWNLOAD_TTL,
            max_bytes: DEFAULT_EXPORT_MAX_MB * 1024 * 1024,
            max_duration: Duration::from_secs(DEFAULT_EXPORT_MAX_DURATION_SECS),
            max_concurrent_server: DEFAULT_EXPORT_MAX_CONCURRENT_SERVER,
            max_concurrent_workspace: DEFAULT_EXPORT_MAX_CONCURRENT_WORKSPACE,
            lease_ttl: DEFAULT_LEASE_TTL,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            poll_interval: DEFAULT_POLL_INTERVAL,
            sweep_interval: DEFAULT_SWEEP_INTERVAL,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            run_background_worker: true,
        }
    }
}

impl ExportOptions {
    /// Builds export options from validated server [`Config`].
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            retention_ttl: Duration::from_secs(u64::from(config.export_retention_days).saturating_mul(24 * 60 * 60)),
            max_bytes: config.export_max_mb.saturating_mul(1024 * 1024),
            max_duration: Duration::from_secs(config.export_max_duration_secs),
            max_concurrent_server: config.export_max_concurrent_server,
            max_concurrent_workspace: config.export_max_concurrent_workspace,
            ..Self::default()
        }
    }
}

/// Shared runtime handles for background export processing on one server instance.
#[derive(Debug)]
pub struct ExportRuntime {
    /// Active export limits, lifetimes, and worker timings.
    pub(crate) options: ExportOptions,
    /// Limits simultaneous export builds on this server.
    slots: Arc<Semaphore>,
    /// Wakes the local export worker immediately when a new export is queued.
    wake: Notify,
}

impl ExportRuntime {
    /// Creates a new runtime from `options`.
    #[must_use]
    pub fn new(options: ExportOptions) -> Self {
        let slots = Arc::new(Semaphore::new(options.max_concurrent_server.max(1)));
        Self { options, slots, wake: Notify::new() }
    }

    /// Signals the local background worker that a new export is ready to claim.
    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

/// Registers the export RPC methods (`exports.*`).
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(start).on(list).on(get_export).on(cancel).on(delete).on(download)
}

/// Registers the short-lived HTTP export download route.
///
/// The route template `/exports/{id}/download/{token}` keeps the token out of `ops::trace_request`
/// spans and logs.
pub fn http_routes() -> Router<App> {
    Router::new().route("/exports/{id}/download/{token}", get(serve_download))
}

/// One row from `workspace_exports`.
#[derive(Debug, sqlx::FromRow)]
struct ExportRow {
    /// Export job ID.
    id: ExportId,
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Member who requested the export.
    requested_by: MemberId,
    /// Lifecycle state.
    status: ExportStatus,
    /// Optional inclusive UTC start date.
    from_date: Option<jiff_sqlx::Date>,
    /// Optional inclusive UTC end date.
    to_date: Option<jiff_sqlx::Date>,
    /// Explicit channel IDs, or empty for all eligible conversations.
    channel_ids: Vec<ChannelId>,
    /// Whether private channels, group messages, and direct messages are included.
    include_private: bool,
    /// Whether file bytes are bundled in the ZIP.
    include_files: bool,
    /// Whether preserved legal-hold items are included.
    include_held: bool,
    /// Snapshot cutoff timestamp.
    snapshot_at: jiff_sqlx::Timestamp,
    /// Snapshot cutoff workspace event sequence number.
    snapshot_seq: EventSeq,
    /// Conversations written so far.
    channels_done: i64,
    /// Total conversations selected.
    channels_total: i64,
    /// Message entries written so far.
    messages_written: i64,
    /// File byte payloads streamed so far.
    files_written: i64,
    /// ZIP bytes written so far.
    bytes_written: i64,
    /// Current lease token, when running.
    lease_token: Option<Uuid>,
    /// Current lease expiry, when running.
    lease_expires_at: Option<jiff_sqlx::Timestamp>,
    /// Claim attempt counter.
    attempts: i32,
    /// Stored ZIP object key, when ready.
    storage_key: Option<String>,
    /// Final ZIP byte size, when ready.
    size_bytes: Option<i64>,
    /// Plain, actionable failure message, when failed.
    failure_reason: Option<String>,
    /// When the export was requested.
    created_at: jiff_sqlx::Timestamp,
    /// When the row last changed.
    updated_at: jiff_sqlx::Timestamp,
    /// When work first started.
    started_at: Option<jiff_sqlx::Timestamp>,
    /// When work ended.
    finished_at: Option<jiff_sqlx::Timestamp>,
    /// Member who cancelled the export, if any.
    cancelled_by: Option<MemberId>,
    /// When it was cancelled, if any.
    cancelled_at: Option<jiff_sqlx::Timestamp>,
    /// When the finished archive expires.
    expires_at: Option<jiff_sqlx::Timestamp>,
}

/// Expands at compile time to the column list matching [`ExportRow`], optionally prefixed with a
/// table alias such as `"e."`, keeping SQL strings `&'static str`.
macro_rules! export_columns {
    () => {
        export_columns!("")
    };
    ($p:literal) => {
        concat!(
            $p,
            "id, ",
            $p,
            "workspace_id, ",
            $p,
            "requested_by, ",
            $p,
            "status, ",
            $p,
            "from_date, ",
            $p,
            "to_date, ",
            $p,
            "channel_ids, ",
            $p,
            "include_private, ",
            $p,
            "include_files, ",
            $p,
            "include_held, ",
            $p,
            "snapshot_at, ",
            $p,
            "snapshot_seq, ",
            $p,
            "channels_done, ",
            $p,
            "channels_total, ",
            $p,
            "messages_written, ",
            $p,
            "files_written, ",
            $p,
            "bytes_written, ",
            $p,
            "lease_token, ",
            $p,
            "lease_expires_at, ",
            $p,
            "attempts, ",
            $p,
            "storage_key, ",
            $p,
            "size_bytes, ",
            $p,
            "failure_reason, ",
            $p,
            "created_at, ",
            $p,
            "updated_at, ",
            $p,
            "started_at, ",
            $p,
            "finished_at, ",
            $p,
            "cancelled_by, ",
            $p,
            "cancelled_at, ",
            $p,
            "expires_at"
        )
    };
}

impl ExportRow {
    /// Converts this database row into the wire [`WorkspaceExport`] type.
    fn into_export(self) -> WorkspaceExport {
        WorkspaceExport {
            id: self.id,
            requested_by: self.requested_by,
            status: self.status,
            from: self.from_date.map(|d| d.to_jiff()),
            to: self.to_date.map(|d| d.to_jiff()),
            channels: self.channel_ids,
            include_private: self.include_private,
            include_files: self.include_files,
            include_held: self.include_held,
            snapshot_at: self.snapshot_at.to_jiff(),
            progress: ExportProgress {
                channels_done: u64::try_from(self.channels_done).unwrap_or_default(),
                channels_total: u64::try_from(self.channels_total).unwrap_or_default(),
                messages_written: u64::try_from(self.messages_written).unwrap_or_default(),
                files_written: u64::try_from(self.files_written).unwrap_or_default(),
                bytes_written: u64::try_from(self.bytes_written).unwrap_or_default(),
            },
            size_bytes: self.size_bytes.and_then(|n| u64::try_from(n).ok()),
            failure_reason: self.failure_reason,
            created_at: self.created_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
            started_at: self.started_at.map(|t| t.to_jiff()),
            finished_at: self.finished_at.map(|t| t.to_jiff()),
            cancelled_by: self.cancelled_by,
            cancelled_at: self.cancelled_at.map(|t| t.to_jiff()),
            expires_at: self.expires_at.map(|t| t.to_jiff()),
        }
    }

    /// Required minimum role to view, cancel, delete, or download this export.
    const fn required_role(&self) -> Role {
        if self.include_private || self.include_held { Role::Owner } else { Role::Admin }
    }
}

/// Checks that `actor` holds the role required by `row`.
fn require_export_access(actor: &Actor, row: &ExportRow, doing: &str) -> Result<()> {
    if actor.role < row.required_role() {
        return Err(
            ApiError::forbidden(format!("Only an owner can {doing} exports that include private conversations or held content.")).into()
        );
    }
    Ok(())
}

/// Builds the downloadable ZIP filename from a workspace slug and creation date.
fn export_file_name(slug: &str, created_at: Timestamp) -> String {
    let safe_slug = slack::sanitize_path_segment(slug, "workspace");
    let date = TimeZone::UTC.to_datetime(created_at).date();
    format!("{safe_slug}-export-{date}.zip")
}

/// Handles `exports.start`: validates options and permissions, queues a pending export job, and
/// writes an audit entry.
async fn start(app: App, actor: Actor, req: StartExport) -> Result<WorkspaceExport> {
    if let (Some(from), Some(to)) = (req.from, req.to)
        && from > to
    {
        return Err(ApiError::invalid("Choose an end date on or after the start date.").into());
    }
    if req.to.is_some_and(|d| d.tomorrow().is_err()) {
        return Err(ApiError::invalid("Choose an end date before 9999-12-31.").into());
    }

    let mut seen_channels = HashSet::with_capacity(req.channels.len());
    let mut channels = Vec::with_capacity(req.channels.len());
    for id in req.channels {
        if seen_channels.insert(id) {
            channels.push(id);
        }
    }
    if channels.len() > MAX_EXPORT_CHANNELS {
        return Err(ApiError::invalid(format!("Choose up to {MAX_EXPORT_CHANNELS} channels in one export.")).into());
    }

    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "export workspace data")?;
    if req.include_private {
        actor.require(Role::Owner, "export private channels and direct messages")?;
    }
    if req.include_held {
        actor.require(Role::Owner, "export content under legal hold")?;
    }

    if !channels.is_empty() {
        let rows: Vec<(ChannelId, ChannelKind, bool)> = sqlx::query_as(
            "select c.id, c.kind,
                    exists(select 1 from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
               from channels c
              where c.workspace_id = $1 and c.id = any($2)",
        )
        .bind(actor.workspace)
        .bind(&channels)
        .bind(actor.member)
        .fetch_all(change.db())
        .await?;
        let found: HashMap<ChannelId, (ChannelKind, bool)> = rows.into_iter().map(|(id, kind, joined)| (id, (kind, joined))).collect();
        for &ch_id in &channels {
            let Some(&(kind, joined)) = found.get(&ch_id) else {
                return Err(ApiError::not_found("That channel doesn't exist.").into());
            };
            if kind != ChannelKind::Public && !req.include_private {
                if actor.role < Role::Owner && !joined {
                    return Err(ApiError::not_found("That channel doesn't exist.").into());
                }
                return Err(ApiError::invalid("Set include_private to export private channels and direct messages.").into());
            }
        }
    }

    let active_count: i64 = sqlx::query_scalar(
        "select count(*) from workspace_exports
          where workspace_id = $1 and status in ('pending', 'running')",
    )
    .bind(actor.workspace)
    .fetch_one(change.db())
    .await?;
    if active_count >= MAX_ACTIVE_PER_WORKSPACE {
        return Err(ApiError::conflict(
            "Too many exports are already in progress for this workspace. Wait for one to finish or cancel it first.",
        )
        .into());
    }

    let snapshot_seq = change.position();
    let export_id = ExportId::new();
    // `greatest($10, clock_timestamp())` stays at or after both the server clock (`app.now()`) and
    // Postgres's `now()` default on prior inserts, preventing 1ms clock skew from hiding recent rows.
    let row: ExportRow = sqlx::query_as(concat!(
        "insert into workspace_exports (
             id, workspace_id, requested_by, status, from_date, to_date, channel_ids,
             include_private, include_files, include_held, snapshot_at, snapshot_seq,
             created_at, updated_at
         )
         values ($1, $2, $3, 'pending', $4, $5, $6, $7, $8, $9, greatest($10, clock_timestamp()), $11, $10, $10)
         returning ",
        export_columns!()
    ))
    .bind(export_id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.from.map(jiff_sqlx::Date::from))
    .bind(req.to.map(jiff_sqlx::Date::from))
    .bind(&channels)
    .bind(req.include_private)
    .bind(req.include_files)
    .bind(req.include_held)
    .bind(now_sql)
    .bind(snapshot_seq)
    .fetch_one(change.db())
    .await?;

    let details = json!({
        "include_private": req.include_private,
        "include_files": req.include_files,
        "include_held": req.include_held,
        "from": req.from,
        "to": req.to,
        "channels": channels,
    });
    record_audit(&mut change, actor.workspace, actor.member, "export.started", "export", Some(export_id.0), details, now).await?;
    change.commit().await?;

    app.exports.wake();
    Ok(row.into_export())
}

/// Handles `exports.list`: lists workspace exports visible to the caller, newest first.
async fn list(app: App, actor: Actor, req: ListExports) -> Result<ListExportsOutput> {
    let limit = req.limit.unwrap_or(DEFAULT_EXPORTS_PAGE).clamp(1, MAX_EXPORTS_PAGE);
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Admin, "list workspace exports")?;

    let is_owner = actor.role >= Role::Owner;
    let fetch_limit = i64::from(limit) + 1;
    let mut rows: Vec<ExportRow> = sqlx::query_as(concat!(
        "select ",
        export_columns!(),
        " from workspace_exports
          where workspace_id = $1
            and ($2 or (not include_private and not include_held))
            and ($3::uuid is null or id < $3)
          order by id desc
          limit $4"
    ))
    .bind(actor.workspace)
    .bind(is_owner)
    .bind(req.after)
    .bind(fetch_limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let wanted = usize::from(limit);
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    let next = rows.last().filter(|_| more).map(|r| r.id);
    Ok(ListExportsOutput { exports: rows.into_iter().map(ExportRow::into_export).collect(), next })
}

/// Handles `exports.get`: fetches the current status and progress of one workspace export.
async fn get_export(app: App, actor: Actor, req: GetExport) -> Result<WorkspaceExport> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Admin, "view workspace exports")?;

    let row: Option<ExportRow> =
        sqlx::query_as(concat!("select ", export_columns!(), " from workspace_exports where id = $1 and workspace_id = $2"))
            .bind(req.export)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;

    let row = row.ok_or_else(|| ApiError::not_found("That export doesn't exist."))?;
    require_export_access(&actor, &row, "view")?;
    Ok(row.into_export())
}

/// Handles `exports.cancel`: stops a pending or running export and records an audit entry.
async fn cancel(app: App, actor: Actor, req: CancelExport) -> Result<WorkspaceExport> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "cancel workspace exports")?;

    let before: Option<ExportRow> =
        sqlx::query_as(concat!("select ", export_columns!(), " from workspace_exports where id = $1 and workspace_id = $2 for update"))
            .bind(req.export)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That export doesn't exist."))?;
    require_export_access(&actor, &before, "cancel")?;

    if before.status == ExportStatus::Cancelled {
        return Ok(before.into_export());
    }
    if !before.status.is_active() {
        return Err(ApiError::conflict("That export has already finished.").into());
    }

    let updated: ExportRow = sqlx::query_as(concat!(
        "update workspace_exports
            set status = 'cancelled',
                lease_token = null,
                lease_expires_at = null,
                cancelled_by = $2,
                cancelled_at = $3,
                finished_at = $3,
                updated_at = $3
          where id = $1
         returning ",
        export_columns!()
    ))
    .bind(before.id)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "export.cancelled",
        "export",
        Some(before.id.0),
        json!({ "include_private": before.include_private, "include_held": before.include_held }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated.into_export())
}

/// Handles `exports.delete`: removes a finished, failed, cancelled, or expired export, queues and
/// purges its stored ZIP, and writes an audit entry.
async fn delete(app: App, actor: Actor, req: DeleteExport) -> Result<Empty> {
    let now = pg_timestamp(app.now())?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "delete workspace exports")?;

    let before: Option<ExportRow> =
        sqlx::query_as(concat!("select ", export_columns!(), " from workspace_exports where id = $1 and workspace_id = $2 for update"))
            .bind(req.export)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let before = before.ok_or_else(|| ApiError::not_found("That export doesn't exist."))?;
    require_export_access(&actor, &before, "delete")?;

    if before.status.is_active() {
        return Err(ApiError::conflict("Cancel this export before deleting it.").into());
    }

    sqlx::query("delete from workspace_exports where id = $1").bind(before.id).execute(change.db()).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "export.deleted",
        "export",
        Some(before.id.0),
        json!({
            "status": before.status,
            "include_private": before.include_private,
            "include_held": before.include_held,
        }),
        now,
    )
    .await?;
    change.commit().await?;

    if let Some(key) = before.storage_key {
        files::purge_keys(&app, vec![key]).await;
    }
    Ok(Empty {})
}

/// Handles `exports.download`: creates a short-lived download URL tied to the caller's live
/// membership and session, and writes an audit entry.
async fn download(app: App, actor: Actor, req: DownloadExport) -> Result<ExportDownload> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let signed_in = actor.require_human("download workspace exports")?;
    actor.require(Role::Admin, "download workspace exports")?;

    let row: Option<ExportRow> =
        sqlx::query_as(concat!("select ", export_columns!(), " from workspace_exports where id = $1 and workspace_id = $2"))
            .bind(req.export)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let row = row.ok_or_else(|| ApiError::not_found("That export doesn't exist."))?;
    require_export_access(&actor, &row, "download")?;

    if row.status == ExportStatus::Expired || row.expires_at.is_some_and(|exp| exp.to_jiff() <= now) {
        return Err(ApiError::conflict("That export has expired.").into());
    }
    if row.status != ExportStatus::Ready {
        return Err(ApiError::conflict("That export is not ready to download yet.").into());
    }
    let (Some(_storage_key), Some(size_bytes), Some(export_expires_at)) = (&row.storage_key, row.size_bytes, row.expires_at) else {
        return Err(ApiError::conflict("That export is no longer available.").into());
    };

    let ttl = SignedDuration::try_from(app.exports.options.download_ttl).unwrap_or(SignedDuration::from_secs(300));
    let link_expires = now.checked_add(ttl).unwrap_or(export_expires_at.to_jiff()).min(export_expires_at.to_jiff());

    let token = auth::new_token("rve");
    let hash = auth::token_hash(token.expose());
    sqlx::query(
        "insert into export_downloads (id, workspace_id, export_id, member_id, session_id, token_hash, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(Uuid::now_v7())
    .bind(actor.workspace)
    .bind(row.id)
    .bind(actor.member)
    .bind(signed_in.session)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(link_expires))
    .bind(now_sql)
    .execute(change.db())
    .await?;

    let slug: String = sqlx::query_scalar("select slug from workspaces where id = $1").bind(actor.workspace).fetch_one(change.db()).await?;
    let file_name = export_file_name(&slug, row.created_at.to_jiff());

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "export.downloaded",
        "export",
        Some(row.id.0),
        json!({
            "include_private": row.include_private,
            "include_files": row.include_files,
            "include_held": row.include_held,
        }),
        now,
    )
    .await?;
    change.commit().await?;

    Ok(ExportDownload {
        path: Secret::new(format!("/exports/{}/download/{}", row.id, token.expose())),
        expires_at: link_expires,
        size_bytes: u64::try_from(size_bytes).unwrap_or_default(),
        file_name,
    })
}

/// Row loaded when validating a short-lived export download link in one repeatable-read snapshot.
#[derive(Debug, sqlx::FromRow)]
struct DownloadLinkRow {
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Member who minted the link.
    member_id: MemberId,
    /// Session that minted the link.
    session_id: SessionId,
    /// When the download token expires.
    link_expires_at: jiff_sqlx::Timestamp,
    /// Current export status.
    status: ExportStatus,
    /// Whether the export includes private conversations.
    include_private: bool,
    /// Whether the export includes legal-hold content.
    include_held: bool,
    /// Object-storage key of the ZIP archive, if still retained.
    storage_key: Option<String>,
    /// ZIP archive size in bytes.
    size_bytes: Option<i64>,
    /// When the export archive expires.
    export_expires_at: Option<jiff_sqlx::Timestamp>,
    /// Workspace slug used in `Content-Disposition`.
    workspace_slug: String,
    /// Export creation timestamp used in `Content-Disposition`.
    export_created_at: jiff_sqlx::Timestamp,
}

/// `GET /exports/{id}/download/{token}`: streams the finished ZIP archive after re-checking the
/// link expiry, session validity, live member active status, live role, and export expiry.
async fn serve_download(
    State(app): State<App>,
    Path((export_id, token)): Path<(ExportId, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let hash = auth::token_hash(&token);

    let mut tx = app.snapshot().await?;
    let row: Option<DownloadLinkRow> = sqlx::query_as(
        "select d.workspace_id, d.member_id, d.session_id, d.expires_at as link_expires_at,
                e.status, e.include_private, e.include_held, e.storage_key, e.size_bytes,
                e.expires_at as export_expires_at, w.slug as workspace_slug, e.created_at as export_created_at
           from export_downloads d
           join workspace_exports e on e.id = d.export_id and e.workspace_id = d.workspace_id
           join workspaces w on w.id = d.workspace_id
          where d.export_id = $1
            and d.token_hash = $2",
    )
    .bind(export_id)
    .bind(&hash[..])
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::not_found("That download link is not valid or has expired.").into());
    };
    if row.link_expires_at.to_jiff() <= now {
        return Err(ApiError::new(ErrorCode::Unauthenticated, "That download link has expired. Request a new download.").into());
    }

    let session_live: bool = sqlx::query_scalar("select exists(select 1 from sessions where id = $1 and expires_at > $2)")
        .bind(row.session_id)
        .bind(now_sql)
        .fetch_one(&mut *tx)
        .await?;
    if !session_live {
        return Err(ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again.").into());
    }

    let live_role: Option<Role> = sqlx::query_scalar(
        "select role from members
          where workspace_id = $1 and id = $2
            and not is_bot
            and deactivated_at is null
            and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
    )
    .bind(row.workspace_id)
    .bind(row.member_id)
    .bind(now_sql)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(live_role) = live_role else {
        return Err(ApiError::forbidden("You can no longer download this export.").into());
    };
    let required = if row.include_private || row.include_held { Role::Owner } else { Role::Admin };
    if live_role < required {
        return Err(ApiError::forbidden("You no longer have permission to download this export.").into());
    }

    if row.status != ExportStatus::Ready || row.export_expires_at.is_none_or(|exp| exp.to_jiff() <= now) {
        return Err(ApiError::not_found("That export is no longer available.").into());
    }
    let (Some(storage_key), Some(size_bytes)) = (row.storage_key, row.size_bytes) else {
        return Err(ApiError::not_found("That export is no longer available.").into());
    };
    tx.commit().await?;

    let file_name = export_file_name(&row.workspace_slug, row.export_created_at.to_jiff());
    let disposition = files::content_disposition(&file_name, false);
    let etag = format!("\"{export_id}\"");
    let size = u64::try_from(size_bytes).unwrap_or_default();
    let mut response = files::serve_object(&app.storage, &storage_key, size, "application/zip", &disposition, &etag, &headers).await?;
    // Never allow browsers or intermediate proxies to cache a workspace export archive.
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// -------------------------------------------------------------------------------------------------
// Background worker: multi-server claiming, crash takeover, execution, and expiry sweep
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

/// Claims the next eligible pending or lease-expired export job, runs it to completion (or stop),
/// and returns its [`ExportId`] if a job was claimed.
///
/// Safe across several servers sharing one database and callable directly in integration tests.
///
/// # Errors
///
/// When Postgres fails while claiming or updating the job.
pub async fn process_next_export(app: &App) -> Result<Option<ExportId>> {
    let Ok(permit) = Arc::clone(&app.exports.slots).try_acquire_owned() else {
        return Ok(None);
    };
    let Some(claimed) = claim_next_export(app).await? else {
        drop(permit);
        return Ok(None);
    };
    let export_id = claimed.id;
    run_claimed_export(app.clone(), claimed, permit).await;
    Ok(Some(export_id))
}

/// Atomically claims one pending or stale-leased export row across all servers, enforcing
/// `max_concurrent_workspace` without holding any workspace [`Change`] lock.
async fn claim_next_export(app: &App) -> Result<Option<ExportRow>> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let lease_ttl = SignedDuration::try_from(app.exports.options.lease_ttl).unwrap_or(SignedDuration::from_secs(60));
    let lease_expires = now.checked_add(lease_ttl).unwrap_or(now);
    let lease_token = Uuid::now_v7();
    let max_per_ws = i64::from(app.exports.options.max_concurrent_workspace.max(1));

    let mut tx = app.begin_db().await?;
    // Exclude workspaces already at `max_concurrent_workspace` BEFORE applying `limit 20`, and pick
    // at most the oldest claimable export per eligible workspace so busy workspaces cannot starve
    // ready ones. Taking a per-workspace advisory transaction lock before the final `update` still
    // guarantees two servers never claim past one workspace's limit simultaneously.
    let candidates: Vec<(ExportId, WorkspaceId)> = sqlx::query_as(
        "select id, workspace_id
           from (
               select distinct on (e.workspace_id) e.id, e.workspace_id, e.created_at
                 from workspace_exports e
                where (
                          e.status = 'pending'
                          or (e.status = 'running' and e.lease_expires_at <= $1)
                      )
                  and (
                      select count(*)
                        from workspace_exports active
                       where active.workspace_id = e.workspace_id
                         and active.status = 'running'
                         and active.lease_expires_at > $1
                         and active.id <> e.id
                  ) < $2
                order by e.workspace_id asc, e.created_at asc, e.id asc
           ) eligible
          order by created_at asc, id asc
          limit 20",
    )
    .bind(now_sql)
    .bind(max_per_ws)
    .fetch_all(&mut *tx)
    .await?;

    for (export_id, workspace_id) in candidates {
        let locked: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1, $2)")
            .bind(CLAIM_LOCK_NAMESPACE)
            .bind(workspace_claim_lock_key(workspace_id))
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            continue;
        }
        let claimed: Option<ExportRow> = sqlx::query_as(concat!(
            "with target as (
                 select e.id
                   from workspace_exports e
                  where e.id = $1
                    and (e.status = 'pending' or (e.status = 'running' and e.lease_expires_at <= $2))
                    and (
                        select count(*)
                          from workspace_exports active
                         where active.workspace_id = e.workspace_id
                           and active.status = 'running'
                           and active.lease_expires_at > $2
                           and active.id <> e.id
                    ) < $3
                  for update skip locked
             )
             update workspace_exports e
                set status = 'running',
                    lease_token = $4,
                    lease_expires_at = $5,
                    started_at = coalesce(e.started_at, $2),
                    attempts = e.attempts + 1,
                    channels_done = 0,
                    channels_total = 0,
                    messages_written = 0,
                    files_written = 0,
                    bytes_written = 0,
                    updated_at = $2
               from target
              where e.id = target.id
             returning ",
            export_columns!("e.")
        ))
        .bind(export_id)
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

/// Runs one already-claimed export job while holding its server concurrency permit and a drain guard.
async fn run_claimed_export(app: App, row: ExportRow, _permit: OwnedSemaphorePermit) {
    let _worker_guard = app.drain.track_worker();
    let span = tracing::info_span!("worker.run", worker = Worker::WorkspaceExports.as_str());
    async move {
        let (Some(lease_token), Some(lease_expires_at)) = (row.lease_token, row.lease_expires_at) else {
            return;
        };
        let attempt_started_at = match pg_timestamp(app.now()) {
            Ok(ts) => ts,
            Err(_) => return,
        };
        if row.attempts > app.exports.options.max_attempts {
            let reason = "This export stopped unexpectedly too many times. Start a new export, or narrow the date range or channels.";
            let _ = mark_failed(&app, row.id, lease_token, reason).await;
            app.metrics.record_worker_run(Worker::WorkspaceExports, false);
            return;
        }

        let job = ExportJob {
            id: row.id,
            workspace: row.workspace_id,
            from_date: row.from_date.map(|d| d.to_jiff()),
            to_date: row.to_date.map(|d| d.to_jiff()),
            channels: row.channel_ids,
            include_private: row.include_private,
            include_files: row.include_files,
            include_held: row.include_held,
            snapshot_at: row.snapshot_at.to_jiff(),
            snapshot_seq: row.snapshot_seq,
            lease_token,
            lease_expires_at: lease_expires_at.to_jiff(),
            attempt_started_at,
        };

        let storage_key = Storage::new_key("exports");
        if let Err(error) = files::claim_key(&app, &storage_key).await {
            tracing::warn!(%error, export = %job.id, "couldn't claim storage key for workspace export");
            let _ = release_to_pending(&app, job.id, lease_token).await;
            app.metrics.record_worker_run(Worker::WorkspaceExports, false);
            return;
        }

        let upload = match app.storage.start_upload(&storage_key) {
            Ok(upload) => upload,
            Err(error) => {
                tracing::warn!(%error, export = %job.id, "couldn't start export archive upload");
                files::release_key(&app, &storage_key).await;
                let _ = mark_failed(&app, job.id, lease_token, "The export could not be completed. Try starting it again.").await;
                app.metrics.record_worker_run(Worker::WorkspaceExports, false);
                return;
            }
        };

        let zip = StreamingZip::new(upload, app.exports.options.max_bytes);
        match build_archive(&app, &job, zip).await {
            Ok(built) => match mark_ready(&app, job.id, lease_token, &storage_key, built.size_bytes, built.progress).await {
                Ok(true) => app.metrics.record_worker_run(Worker::WorkspaceExports, true),
                Ok(false) => {
                    // Export was cancelled or taken over right as upload finished; discard our object.
                    files::release_key(&app, &storage_key).await;
                    app.metrics.record_worker_run(Worker::WorkspaceExports, true);
                }
                Err(error) => {
                    tracing::warn!(%error, export = %job.id, "couldn't finalize completed workspace export");
                    files::release_key(&app, &storage_key).await;
                    app.metrics.record_worker_run(Worker::WorkspaceExports, false);
                }
            },
            Err(ExportStop::Draining) => {
                files::release_key(&app, &storage_key).await;
                let _ = release_to_pending(&app, job.id, lease_token).await;
            }
            Err(ExportStop::CancelledOrLost) => {
                files::release_key(&app, &storage_key).await;
                app.metrics.record_worker_run(Worker::WorkspaceExports, true);
            }
            Err(ExportStop::SizeLimitExceeded) => {
                files::release_key(&app, &storage_key).await;
                let limit = format_size_limit(app.exports.options.max_bytes);
                let reason = format!(
                    "This export exceeded the {limit} size limit. Narrow the date range, choose fewer channels, or leave out files."
                );
                let _ = mark_failed(&app, job.id, lease_token, &reason).await;
                app.metrics.record_worker_run(Worker::WorkspaceExports, true);
            }
            Err(ExportStop::TimeLimitExceeded) => {
                files::release_key(&app, &storage_key).await;
                let limit = format_duration_limit(app.exports.options.max_duration);
                let reason = format!(
                    "This export took longer than the {limit} time limit. Narrow the date range, choose fewer channels, or leave out files."
                );
                let _ = mark_failed(&app, job.id, lease_token, &reason).await;
                app.metrics.record_worker_run(Worker::WorkspaceExports, true);
            }
            Err(ExportStop::Internal(error)) => {
                files::release_key(&app, &storage_key).await;
                if !app.db.is_closed() {
                    tracing::warn!(%error, export = %job.id, "workspace export failed");
                    let _ = mark_failed(&app, job.id, lease_token, "The export could not be completed. Try starting it again.").await;
                    app.metrics.record_worker_run(Worker::WorkspaceExports, false);
                }
            }
        }
    }
    .instrument(span)
    .await;
}

/// Marks a running export `ready` and claims permanent ownership of `storage_key` in one
/// transaction. Returns `false` if the export was cancelled or its lease was taken over.
async fn mark_ready(
    app: &App,
    export_id: ExportId,
    lease_token: Uuid,
    storage_key: &str,
    size_bytes: u64,
    progress: ExportProgress,
) -> Result<bool> {
    let now = pg_timestamp(app.now())?;
    let ttl = SignedDuration::try_from(app.exports.options.retention_ttl).unwrap_or(SignedDuration::from_hours(7 * 24));
    let expires_at = now.checked_add(ttl).unwrap_or(now);

    let mut tx = app.begin_db().await?;
    let updated = sqlx::query(
        "update workspace_exports
            set status = 'ready',
                storage_key = $3,
                size_bytes = $4,
                channels_done = $5,
                channels_total = $6,
                messages_written = $7,
                files_written = $8,
                bytes_written = $9,
                lease_token = null,
                lease_expires_at = null,
                finished_at = $10,
                expires_at = $11,
                updated_at = $10
          where id = $1 and status = 'running' and lease_token = $2",
    )
    .bind(export_id)
    .bind(lease_token)
    .bind(storage_key)
    .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.channels_done).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.channels_total).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.messages_written).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.files_written).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.bytes_written).unwrap_or(i64::MAX))
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    if !files::keep_key(&mut tx, storage_key).await? {
        tx.rollback().await?;
        return Err(anyhow::anyhow!("storage key claim expired before export completed").into());
    }
    tx.commit().await?;
    Ok(true)
}

/// Marks a running export `failed` with a plain, user-facing `reason`.
async fn mark_failed(app: &App, export_id: ExportId, lease_token: Uuid, reason: &str) -> Result<()> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query(
        "update workspace_exports
            set status = 'failed',
                failure_reason = $3,
                lease_token = null,
                lease_expires_at = null,
                finished_at = $4,
                updated_at = $4
          where id = $1 and status = 'running' and lease_token = $2",
    )
    .bind(export_id)
    .bind(lease_token)
    .bind(reason)
    .bind(now_sql)
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Returns an interrupted export cleanly to `pending` on graceful server drain so another server
/// can pick it up immediately without waiting for `lease_expires_at`.
async fn release_to_pending(app: &App, export_id: ExportId, lease_token: Uuid) -> Result<()> {
    let now = pg_timestamp(app.now())?;
    sqlx::query(
        "update workspace_exports
            set status = 'pending',
                lease_token = null,
                lease_expires_at = null,
                attempts = greatest(attempts - 1, 0),
                updated_at = $3
          where id = $1 and status = 'running' and lease_token = $2",
    )
    .bind(export_id)
    .bind(lease_token)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Updates the `workspace_exports` oldest-due-work age metric using the claimable index.
async fn record_oldest_pending_age(app: &App) -> Result<()> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let oldest: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
        "select min(case when status = 'pending' then created_at else lease_expires_at end)
           from workspace_exports
          where status = 'pending'
             or (status = 'running' and lease_expires_at <= $1)",
    )
    .bind(now_sql)
    .fetch_one(&app.db)
    .await?;
    let age = oldest.map_or(Duration::ZERO, |ts| Duration::try_from(now.duration_since(ts.to_jiff())).unwrap_or(Duration::ZERO));
    app.metrics.set_worker_oldest_due_age(Worker::WorkspaceExports, age);
    Ok(())
}

/// Background loop claiming queued and stale-leased workspace exports up to
/// [`ExportOptions::max_concurrent_server`], stopping cleanly when the server drains.
pub(crate) async fn run_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut ticks = time::interval(app.exports.options.poll_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        // Register wake notification before checking the queue so a concurrent `exports.start`
        // cannot be missed.
        let woke = app.exports.wake.notified();
        tokio::pin!(woke);
        woke.as_mut().enable();

        if let Err(error) = record_oldest_pending_age(&app).await {
            if app.db.is_closed() {
                return;
            }
            tracing::warn!(%error, "couldn't check pending workspace exports");
        }

        let mut claimed_any = false;
        while !app.drain.is_stopping() {
            let Ok(permit) = Arc::clone(&app.exports.slots).try_acquire_owned() else {
                break;
            };
            match claim_next_export(&app).await {
                Ok(Some(row)) => {
                    claimed_any = true;
                    tokio::spawn(run_claimed_export(app.clone(), row, permit));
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
                    app.metrics.record_worker_run(Worker::WorkspaceExports, false);
                    tracing::warn!(%error, "couldn't claim a workspace export");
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

/// Expires finished exports past their `expires_at` timestamp (queueing their stored ZIP keys into
/// `storage_deletions` via the table trigger) and prunes expired short-lived download tokens.
///
/// Safe to run on several servers at once, and stops cleanly between batches on drain.
///
/// # Errors
///
/// When Postgres fails.
pub async fn expire_exports_once(app: &App) -> Result<u64> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let oldest: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
        "select min(expires_at) from workspace_exports
          where status = 'ready' and expires_at is not null and expires_at <= $1",
    )
    .bind(now_sql)
    .fetch_one(&app.db)
    .await?;
    let due_age = oldest.map_or(Duration::ZERO, |ts| Duration::try_from(now.duration_since(ts.to_jiff())).unwrap_or(Duration::ZERO));
    app.metrics.set_worker_oldest_due_age(Worker::ExportsSweep, due_age);

    // Prune expired short-lived download links in bounded batches.
    loop {
        if app.drain.is_stopping() {
            return Ok(0);
        }
        let deleted = sqlx::query(
            "delete from export_downloads
              where id in (
                  select id from export_downloads
                   where expires_at <= $1
                   order by expires_at asc
                   limit $2
                   for update skip locked
              )",
        )
        .bind(now_sql)
        .bind(EXPIRE_BATCH)
        .execute(&app.db)
        .await?;
        if i64::try_from(deleted.rows_affected()).unwrap_or(0) < EXPIRE_BATCH {
            break;
        }
    }

    let mut total_expired = 0u64;
    loop {
        if app.drain.is_stopping() {
            break;
        }
        let mut tx = app.begin_db().await?;
        let expired_ids: Vec<ExportId> = sqlx::query_scalar(
            "with victim as (
                 select id
                   from workspace_exports
                  where status = 'ready'
                    and expires_at is not null
                    and expires_at <= $1
                  order by expires_at asc, id asc
                  limit $2
                  for update skip locked
             )
             update workspace_exports e
                set status = 'expired',
                    storage_key = null,
                    updated_at = $1
               from victim
              where e.id = victim.id
             returning e.id",
        )
        .bind(now_sql)
        .bind(EXPIRE_BATCH)
        .fetch_all(&mut *tx)
        .await?;
        if expired_ids.is_empty() {
            tx.rollback().await?;
            break;
        }
        sqlx::query("delete from export_downloads where export_id = any($1)").bind(&expired_ids).execute(&mut *tx).await?;
        tx.commit().await?;

        let count = expired_ids.len() as u64;
        total_expired += count;
        if count < u64::try_from(EXPIRE_BATCH).unwrap_or(100) {
            break;
        }
    }

    Ok(total_expired)
}

/// Periodically runs [`expire_exports_once`] in the background, stopping cleanly on drain.
pub(crate) async fn run_sweep(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut ticks = time::interval(app.exports.options.sweep_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            _ = ticks.tick() => {}
        }
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        let span = tracing::info_span!("worker.run", worker = Worker::ExportsSweep.as_str());
        match expire_exports_once(&app).instrument(span).await {
            Ok(_) => app.metrics.record_worker_run(Worker::ExportsSweep, true),
            Err(error) => {
                if app.db.is_closed() {
                    return;
                }
                app.metrics.record_worker_run(Worker::ExportsSweep, false);
                tracing::warn!(%error, "workspace export expiry sweep failed");
            }
        }
    }
}

/// Formats a byte limit into a plain human-readable phrase for user-facing failure reasons.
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

#[cfg(test)]
mod tests {
    //! Unit tests for export filenames, advisory lock keys, and human-readable limit messages.

    use super::*;

    /// Confirms human-readable limit formatting stays clear across byte and duration scales.
    #[test]
    fn limit_formatting_is_human_readable() {
        assert_eq!(format_size_limit(1024 * 1024 * 1024), "1024 MB");
        assert_eq!(format_size_limit(4096), "4 KB");
        assert_eq!(format_size_limit(512), "512 bytes");
        assert_eq!(format_duration_limit(Duration::from_secs(1800)), "30 minutes");
        assert_eq!(format_duration_limit(Duration::from_secs(60)), "1 minute");
        assert_eq!(format_duration_limit(Duration::from_secs(45)), "45 seconds");
    }

    /// Confirms `export_file_name` produces a safe `.zip` name and `workspace_claim_lock_key` is stable.
    #[test]
    fn export_file_name_and_lock_key() {
        let ts = Timestamp::from_second(1_766_100_000).unwrap();
        let name = export_file_name("../acme", ts);
        assert!(name.ends_with(".zip"));
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));

        let ws = WorkspaceId::new();
        assert_eq!(workspace_claim_lock_key(ws), workspace_claim_lock_key(ws));

        // Every returned column in qualified `export_columns!("e.")` must start with `e.`.
        for col in export_columns!("e.").split(',') {
            assert!(col.trim().starts_with("e."), "unqualified column in export_columns: {col:?}");
        }
    }
}
