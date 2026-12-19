//! Slack-compatible workspace archive generator streaming directly into [`StreamingZip`].
//!
//! Reads workspace data in short, keyset-paginated Postgres queries (never holding a workspace
//! lock or one long transaction) bounded by the export's `(snapshot_at, snapshot_seq)` cutoff.
//! Streams `users.json`, `channels.json`, optional `groups.json`/`dms.json`/`mpims.json`, one
//! UTC day JSON file per active day in each conversation, and optional file payloads under
//! `files/<file_id>/<safe_name>`.

use std::collections::{HashMap, HashSet};

use futures_util::StreamExt as _;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_core::channel::ChannelKind;
use rivet_core::compliance::{ExportProgress, PreservationReason};
use rivet_core::message::MessageKind;
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, EventSeq, ExportId, FileId, GroupId, MemberId, MessageId, PreservedMessageId, WorkspaceId, markup};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::App;
use crate::exports::zip::{Method, StreamingZip, ZipError};
use crate::reminders::pg_timestamp;

/// Members read per database page when streaming `users.json`.
const MEMBER_PAGE: i64 = 500;
/// Live or preserved messages read per database page for one conversation.
const MESSAGE_PAGE: i64 = 200;
/// Maximum character length for a sanitized single path segment (folder or filename).
const MAX_PATH_SEGMENT_CHARS: usize = 100;
/// Maximum distinct recent repliers listed in Slack's `reply_users` array.
const MAX_REPLY_USERS: usize = 5;

/// Reserved top-level archive names (lowercased) that no conversation folder may collide with.
const RESERVED_ROOT_NAMES: &[&str] = &["files", "users.json", "channels.json", "groups.json", "dms.json", "mpims.json"];

/// Windows reserved device basenames (case-insensitive) that must never appear verbatim.
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4",
    "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Claimed export job specification passed from the worker to [`build_archive`].
#[derive(Clone, Debug)]
pub(crate) struct ExportJob {
    /// Export job ID.
    pub id: ExportId,
    /// Workspace being exported.
    pub workspace: WorkspaceId,
    /// Optional inclusive UTC start date.
    pub from_date: Option<Date>,
    /// Optional inclusive UTC end date.
    pub to_date: Option<Date>,
    /// Explicit channel IDs, or empty for all eligible conversations.
    pub channels: Vec<ChannelId>,
    /// Include private channels, group messages, and direct messages.
    pub include_private: bool,
    /// Include file byte payloads under `files/`.
    pub include_files: bool,
    /// Include preserved messages and files under active legal holds.
    pub include_held: bool,
    /// Snapshot timestamp recorded when the export was requested.
    pub snapshot_at: Timestamp,
    /// Workspace `event_seq` recorded when the export was requested.
    pub snapshot_seq: EventSeq,
    /// Worker lease token verified on every heartbeat and on completion.
    pub lease_token: Uuid,
    /// Server clock timestamp when this worker attempt began.
    pub attempt_started_at: Timestamp,
}

/// Non-fatal or terminal reason why streaming an export stopped before completion.
#[derive(Debug)]
pub(crate) enum ExportStop {
    /// Server entered graceful drain; return the job cleanly to `pending`.
    Draining,
    /// Job was cancelled or another server took over an expired lease.
    CancelledOrLost,
    /// Archive output exceeded the configured byte cap.
    SizeLimitExceeded,
    /// Export ran past the configured duration cap.
    TimeLimitExceeded,
    /// Unexpected storage, database, or serialization error (never shown verbatim to users).
    Internal(anyhow::Error),
}

impl From<ZipError> for ExportStop {
    fn from(err: ZipError) -> Self {
        match err {
            ZipError::SizeLimitExceeded => Self::SizeLimitExceeded,
            ZipError::Io(inner) => Self::Internal(inner),
        }
    }
}

impl From<sqlx::Error> for ExportStop {
    fn from(err: sqlx::Error) -> Self {
        Self::Internal(err.into())
    }
}

/// Tracks live progress, heartbeats, cancellation, drain, and time limits while building one archive.
struct JobControl<'a> {
    /// Server state for database heartbeats, clock reads, and drain checks.
    app: &'a App,
    /// Export job ID.
    export_id: ExportId,
    /// Lease token owned by this worker attempt.
    lease_token: Uuid,
    /// When this attempt began (measured against `app.exports.options.max_duration`).
    started_at: Timestamp,
    /// Last time the database lease and progress counters were updated.
    last_heartbeat: Timestamp,
    /// Accumulated progress written back on heartbeats and completion.
    progress: ExportProgress,
}

impl<'a> JobControl<'a> {
    /// Creates a new progress and lease controller for a claimed job.
    fn new(app: &'a App, job: &ExportJob) -> Self {
        Self {
            app,
            export_id: job.id,
            lease_token: job.lease_token,
            started_at: job.attempt_started_at,
            last_heartbeat: job.attempt_started_at,
            progress: ExportProgress::default(),
        }
    }

    /// Checks drain and duration limits, and renews the database lease + progress counters when
    /// `force` is `true` or `heartbeat_interval` has elapsed.
    async fn checkpoint(&mut self, bytes_written: u64, force: bool) -> Result<(), ExportStop> {
        self.progress.bytes_written = bytes_written;
        if self.app.drain.is_stopping() {
            return Err(ExportStop::Draining);
        }
        let now = pg_timestamp(self.app.now()).map_err(|e| ExportStop::Internal(anyhow::anyhow!("{e}")))?;
        let max_duration = SignedDuration::try_from(self.app.exports.options.max_duration).unwrap_or(SignedDuration::from_secs(1800));
        if now.duration_since(self.started_at) >= max_duration {
            return Err(ExportStop::TimeLimitExceeded);
        }
        let heartbeat_every =
            SignedDuration::try_from(self.app.exports.options.heartbeat_interval).unwrap_or(SignedDuration::from_secs(15));
        if !force && now.duration_since(self.last_heartbeat) < heartbeat_every {
            return Ok(());
        }
        let lease_ttl = SignedDuration::try_from(self.app.exports.options.lease_ttl).unwrap_or(SignedDuration::from_secs(60));
        let next_lease = now.checked_add(lease_ttl).unwrap_or(now);
        let updated = sqlx::query(
            "update workspace_exports
                set lease_expires_at = $3,
                    channels_done = $4,
                    channels_total = $5,
                    messages_written = $6,
                    files_written = $7,
                    bytes_written = $8,
                    updated_at = $9
              where id = $1 and status = 'running' and lease_token = $2",
        )
        .bind(self.export_id)
        .bind(self.lease_token)
        .bind(jiff_sqlx::Timestamp::from(next_lease))
        .bind(i64::try_from(self.progress.channels_done).unwrap_or(i64::MAX))
        .bind(i64::try_from(self.progress.channels_total).unwrap_or(i64::MAX))
        .bind(i64::try_from(self.progress.messages_written).unwrap_or(i64::MAX))
        .bind(i64::try_from(self.progress.files_written).unwrap_or(i64::MAX))
        .bind(i64::try_from(self.progress.bytes_written).unwrap_or(i64::MAX))
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&self.app.db)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(ExportStop::CancelledOrLost);
        }
        self.last_heartbeat = now;
        Ok(())
    }
}

/// Output returned after [`build_archive`] finishes streaming the complete ZIP archive to storage.
pub(crate) struct BuiltArchive {
    /// Final compressed archive size in bytes.
    pub size_bytes: u64,
    /// Final progress counters to store alongside `status = 'ready'`.
    pub progress: ExportProgress,
}

/// Builds the complete Slack-format ZIP archive for `job`, streaming directly into `zip`.
///
/// On error, the caller is responsible for releasing any claimed storage key; [`StreamingZip`] is
/// aborted automatically when any error stops generation.
pub(crate) async fn build_archive(app: &App, job: &ExportJob, mut zip: StreamingZip) -> Result<BuiltArchive, ExportStop> {
    let mut ctrl = JobControl::new(app, job);
    let result = build_archive_inner(app, job, &mut zip, &mut ctrl).await;
    match result {
        Ok(()) => {
            ctrl.checkpoint(zip.bytes_written(), true).await?;
            let size_bytes = zip.finish().await?;
            ctrl.progress.bytes_written = size_bytes;
            Ok(BuiltArchive { size_bytes, progress: ctrl.progress })
        }
        Err(stop) => {
            zip.abort().await;
            Err(stop)
        }
    }
}

/// Streams all top-level metadata files, per-conversation day JSON files, and optional file bytes.
async fn build_archive_inner(app: &App, job: &ExportJob, zip: &mut StreamingZip, ctrl: &mut JobControl<'_>) -> Result<(), ExportStop> {
    let (from_ts, to_ts_exclusive) = date_bounds(job.from_date, job.to_date)?;
    let snapshot_at = job.snapshot_at;

    // 1. Stream `users.json` in pages and collect bot member IDs (a tiny set) for message formatting.
    let bot_members = write_users_json(app, job, zip, ctrl).await?;

    // 2. Load user-group handles so `<!subteam^group_id>` renders with `@handle`.
    let group_handles = load_group_handles(app, job.workspace).await?;

    // 3. Resolve selected conversations, assign safe non-colliding folder names, and write
    //    `channels.json` (plus `groups.json`, `dms.json`, `mpims.json` when `include_private`).
    let conversations = load_conversations(app, job).await?;
    let mut deleted_held_channels = if job.include_held && job.include_private {
        load_deleted_held_channels(app, job, &conversations, from_ts, to_ts_exclusive).await?
    } else {
        Vec::new()
    };

    let mut used_folders: HashSet<String> = RESERVED_ROOT_NAMES.iter().map(|s| (*s).to_owned()).collect();
    let mut assigned: Vec<AssignedConversation> = Vec::with_capacity(conversations.len() + deleted_held_channels.len());
    for conv in conversations {
        let folder = assign_conversation_folder(conv.kind, conv.id, &conv.name, &mut used_folders);
        assigned.push(AssignedConversation {
            id: conv.id,
            kind: conv.kind,
            folder,
            raw_name: conv.name,
            topic: conv.topic,
            purpose: conv.purpose,
            created_by: conv.created_by,
            created_at: conv.created_at.to_jiff(),
            archived: conv.archived,
            is_default: conv.is_default,
            deleted_channel: false,
        });
    }
    for del_id in deleted_held_channels.drain(..) {
        let folder = assign_deleted_channel_folder(del_id, &mut used_folders);
        assigned.push(AssignedConversation {
            id: del_id,
            kind: ChannelKind::Private,
            folder,
            raw_name: String::new(),
            topic: String::new(),
            purpose: String::new(),
            created_by: None,
            created_at: snapshot_at,
            archived: true,
            is_default: false,
            deleted_channel: true,
        });
    }

    // Only include channel names that are eligible for this export so a public export never leaks a
    // private channel name inside a `<#id>` mention.
    let visible_channel_names = load_visible_channel_names(app, job.workspace, job.include_private, snapshot_at).await?;

    write_conversation_manifests(app, job, &assigned, zip, ctrl).await?;

    ctrl.progress.channels_total = assigned.len() as u64;
    ctrl.checkpoint(zip.bytes_written(), true).await?;

    // 4. Stream each conversation's messages day-by-day and any referenced file payloads.
    let fmt_ctx = FormatContext { bot_members: &bot_members, visible_channel_names: &visible_channel_names, group_handles: &group_handles };
    let mut written_files: HashSet<FileId> = HashSet::new();
    for conv in &assigned {
        ctrl.checkpoint(zip.bytes_written(), false).await?;
        export_conversation(app, job, conv, from_ts, to_ts_exclusive, &fmt_ctx, zip, ctrl, &mut written_files).await?;
        ctrl.progress.channels_done += 1;
        ctrl.checkpoint(zip.bytes_written(), true).await?;
    }

    Ok(())
}

/// Converts inclusive UTC dates into `[from_ts, to_ts_exclusive)` timestamps.
fn date_bounds(from_date: Option<Date>, to_date: Option<Date>) -> Result<(Option<Timestamp>, Option<Timestamp>), ExportStop> {
    let from_ts = match from_date {
        Some(date) => Some(TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)).map_err(|e| ExportStop::Internal(e.into()))?),
        None => None,
    };
    let to_ts_exclusive = match to_date {
        Some(date) => {
            let next = date.tomorrow().map_err(|e| ExportStop::Internal(e.into()))?;
            Some(TimeZone::UTC.to_timestamp(next.at(0, 0, 0, 0)).map_err(|e| ExportStop::Internal(e.into()))?)
        }
        None => None,
    };
    Ok((from_ts, to_ts_exclusive))
}

// -------------------------------------------------------------------------------------------------
// Users (`users.json`) and lookup tables
// -------------------------------------------------------------------------------------------------

/// Member row read in pages for `users.json`.
#[derive(Debug, sqlx::FromRow)]
struct ExportMemberRow {
    /// Member ID.
    id: MemberId,
    /// Member workspace role.
    role: Role,
    /// Display handle.
    display_name: String,
    /// Full name.
    full_name: String,
    /// Job title.
    title: String,
    /// Pronouns.
    pronouns: String,
    /// Phone number.
    phone: String,
    /// IANA time zone name, if set.
    time_zone: Option<String>,
    /// Status emoji short name without colons.
    status_emoji: String,
    /// Status text.
    status_text: String,
    /// Status expiry timestamp, if any.
    status_until: Option<jiff_sqlx::Timestamp>,
    /// Whether this member is a workspace app bot.
    is_bot: bool,
    /// Deactivation timestamp, if deactivated.
    deactivated_at: Option<jiff_sqlx::Timestamp>,
    /// Guest expiry timestamp, if any.
    guest_expires_at: Option<jiff_sqlx::Timestamp>,
    /// When the member joined the workspace.
    joined_at: jiff_sqlx::Timestamp,
    /// Account email address (`None` for bots).
    email: Option<String>,
}

/// Streams `users.json` in pages of [`MEMBER_PAGE`] and returns the set of bot member IDs.
async fn write_users_json(
    app: &App,
    job: &ExportJob,
    zip: &mut StreamingZip,
    ctrl: &mut JobControl<'_>,
) -> Result<HashSet<MemberId>, ExportStop> {
    let mut bots = HashSet::new();
    let workspace_str = job.workspace.to_string();
    let snapshot_sql = jiff_sqlx::Timestamp::from(job.snapshot_at);

    zip.start_entry("users.json", job.snapshot_at, Method::Deflate).await?;
    zip.write_entry_bytes(b"[\n").await?;

    let mut after: Option<MemberId> = None;
    let mut first = true;
    loop {
        ctrl.checkpoint(zip.bytes_written(), false).await?;
        let rows: Vec<ExportMemberRow> = sqlx::query_as(
            "select m.id, m.role, m.display_name, m.full_name, m.title, m.pronouns, m.phone,
                    m.time_zone, m.status_emoji, m.status_text, m.status_until,
                    m.is_bot, m.deactivated_at, m.guest_expires_at, m.joined_at,
                    coalesce(a.email::text, m.import_email::text) as email
               from members m
               left join accounts a on a.id = m.account_id
              where m.workspace_id = $1
                and m.joined_at <= $2
                and ($3::uuid is null or m.id > $3)
              order by m.id asc
              limit $4",
        )
        .bind(job.workspace)
        .bind(snapshot_sql)
        .bind(after)
        .bind(MEMBER_PAGE)
        .fetch_all(&app.db)
        .await?;

        let fetched = rows.len();
        for row in rows {
            after = Some(row.id);
            if row.is_bot {
                bots.insert(row.id);
            }
            if !first {
                zip.write_entry_bytes(b",\n").await?;
            }
            first = false;
            let user_json = format_slack_user(&row, &workspace_str, job.snapshot_at);
            let encoded = serde_json::to_vec(&user_json).map_err(|e| ExportStop::Internal(e.into()))?;
            zip.write_entry_bytes(&encoded).await?;
        }

        if fetched < usize::try_from(MEMBER_PAGE).unwrap_or(500) {
            break;
        }
    }

    zip.write_entry_bytes(b"\n]\n").await?;
    zip.finish_entry().await?;
    Ok(bots)
}

/// Formats one member row in Slack's `users.json` entry shape.
fn format_slack_user(row: &ExportMemberRow, workspace_id: &str, snapshot_at: Timestamp) -> Value {
    let deleted =
        row.deactivated_at.is_some() || (row.role == Role::Guest && row.guest_expires_at.is_some_and(|exp| exp.to_jiff() <= snapshot_at));
    let status_emoji = if row.status_emoji.is_empty() {
        String::new()
    } else if row.status_emoji.starts_with(':') && row.status_emoji.ends_with(':') {
        row.status_emoji.clone()
    } else {
        format!(":{}:", row.status_emoji)
    };
    let status_expiration = row.status_until.map_or(0, |ts| ts.to_jiff().as_second().max(0));

    let mut profile = Map::new();
    profile.insert("title".into(), json!(row.title));
    profile.insert("phone".into(), json!(row.phone));
    profile.insert("real_name".into(), json!(row.full_name));
    profile.insert("real_name_normalized".into(), json!(row.full_name));
    profile.insert("display_name".into(), json!(row.display_name));
    profile.insert("display_name_normalized".into(), json!(row.display_name));
    profile.insert("status_text".into(), json!(row.status_text));
    profile.insert("status_emoji".into(), json!(status_emoji));
    profile.insert("status_expiration".into(), json!(status_expiration));
    if !row.pronouns.is_empty() {
        profile.insert("pronouns".into(), json!(row.pronouns));
    }
    if let Some(email) = &row.email {
        profile.insert("email".into(), json!(email));
    }
    profile.insert("team".into(), json!(workspace_id));

    let mut user = Map::new();
    user.insert("id".into(), json!(row.id.to_string()));
    user.insert("team_id".into(), json!(workspace_id));
    user.insert("name".into(), json!(row.display_name));
    user.insert("deleted".into(), json!(deleted));
    user.insert("real_name".into(), json!(row.full_name));
    if let Some(tz) = &row.time_zone {
        user.insert("tz".into(), json!(tz));
    }
    user.insert("profile".into(), Value::Object(profile));
    user.insert("is_admin".into(), json!(row.role >= Role::Admin));
    user.insert("is_owner".into(), json!(row.role == Role::Owner));
    user.insert("is_primary_owner".into(), json!(false));
    user.insert("is_restricted".into(), json!(row.role == Role::Guest));
    user.insert("is_ultra_restricted".into(), json!(false));
    user.insert("is_bot".into(), json!(row.is_bot));
    user.insert("updated".into(), json!(row.joined_at.to_jiff().as_second().max(0)));
    Value::Object(user)
}

/// Loads all user-group handles in `workspace` for formatting `<!subteam^id|@handle>` mentions.
async fn load_group_handles(app: &App, workspace: WorkspaceId) -> Result<HashMap<GroupId, String>, ExportStop> {
    let rows: Vec<(GroupId, String)> =
        sqlx::query_as("select id, handle from user_groups where workspace_id = $1").bind(workspace).fetch_all(&app.db).await?;
    Ok(rows.into_iter().collect())
}

/// Loads names of channels whose names may appear inside `<#channel_id|name>` links in this export.
async fn load_visible_channel_names(
    app: &App,
    workspace: WorkspaceId,
    include_private: bool,
    snapshot_at: Timestamp,
) -> Result<HashMap<ChannelId, String>, ExportStop> {
    let rows: Vec<(ChannelId, String)> = if include_private {
        sqlx::query_as(
            "select id, name from channels
              where workspace_id = $1 and kind in ('public', 'private') and created_at <= $2",
        )
        .bind(workspace)
        .bind(jiff_sqlx::Timestamp::from(snapshot_at))
        .fetch_all(&app.db)
        .await?
    } else {
        sqlx::query_as(
            "select id, name from channels
              where workspace_id = $1 and kind = 'public' and created_at <= $2",
        )
        .bind(workspace)
        .bind(jiff_sqlx::Timestamp::from(snapshot_at))
        .fetch_all(&app.db)
        .await?
    };
    Ok(rows.into_iter().collect())
}

// -------------------------------------------------------------------------------------------------
// Conversations (`channels.json`, `groups.json`, `dms.json`, `mpims.json`)
// -------------------------------------------------------------------------------------------------

/// Channel row read from Postgres before assigning its safe ZIP folder name.
#[derive(Debug, sqlx::FromRow)]
struct ExportChannelRow {
    /// Channel ID.
    id: ChannelId,
    /// Conversation kind (`public`, `private`, `dm`, `group`).
    kind: ChannelKind,
    /// Channel name (empty for direct messages).
    name: String,
    /// Current topic text.
    topic: String,
    /// Current purpose text.
    purpose: String,
    /// Creator member ID, if any.
    created_by: Option<MemberId>,
    /// When the channel was created.
    created_at: jiff_sqlx::Timestamp,
    /// Whether the channel is archived.
    archived: bool,
    /// Whether new members join automatically (`#general`).
    is_default: bool,
}

/// Conversation with its finalized, collision-free archive folder name.
struct AssignedConversation {
    /// Channel ID.
    id: ChannelId,
    /// Conversation kind.
    kind: ChannelKind,
    /// Safe folder name inside the ZIP (never escapes, never collides).
    folder: String,
    /// Original database name (empty for DMs or deleted channels).
    raw_name: String,
    /// Channel topic text.
    topic: String,
    /// Channel purpose text.
    purpose: String,
    /// Creator member ID, if known.
    created_by: Option<MemberId>,
    /// Creation timestamp.
    created_at: Timestamp,
    /// Whether archived.
    archived: bool,
    /// Whether this is the workspace default channel (`is_general`).
    is_default: bool,
    /// `true` when the live channel was deleted and only legal-hold snapshots remain.
    deleted_channel: bool,
}

/// Pin row loaded for a conversation's top-level `pins` array.
#[derive(Debug, sqlx::FromRow)]
struct ChannelPinRow {
    /// Message creation time used to derive the stable Slack `ts`.
    message_created_at: jiff_sqlx::Timestamp,
    /// Message workspace sequence number used to derive the stable Slack `ts`.
    message_seq: EventSeq,
    /// Author of the pinned message.
    message_author: MemberId,
    /// Member who pinned the message.
    pinned_by: MemberId,
    /// When the message was pinned.
    pinned_at: jiff_sqlx::Timestamp,
}

/// Loads all live channels eligible for `job`, respecting `include_private`, `channels`, and
/// `snapshot_at`.
async fn load_conversations(app: &App, job: &ExportJob) -> Result<Vec<ExportChannelRow>, ExportStop> {
    let snapshot_sql = jiff_sqlx::Timestamp::from(job.snapshot_at);
    let rows: Vec<ExportChannelRow> = if job.channels.is_empty() {
        sqlx::query_as(
            "select id, kind, name, topic, purpose, created_by, created_at,
                    archived_at is not null as archived, auto_join as is_default
               from channels
              where workspace_id = $1
                and created_at <= $2
                and ($3 or kind = 'public')
              order by kind asc, name asc, id asc",
        )
        .bind(job.workspace)
        .bind(snapshot_sql)
        .bind(job.include_private)
        .fetch_all(&app.db)
        .await?
    } else {
        sqlx::query_as(
            "select id, kind, name, topic, purpose, created_by, created_at,
                    archived_at is not null as archived, auto_join as is_default
               from channels
              where workspace_id = $1
                and id = any($2)
                and created_at <= $3
                and ($4 or kind = 'public')
              order by kind asc, name asc, id asc",
        )
        .bind(job.workspace)
        .bind(&job.channels)
        .bind(snapshot_sql)
        .bind(job.include_private)
        .fetch_all(&app.db)
        .await?
    };
    Ok(rows)
}

/// Finds deleted channel IDs that still have active-hold `preserved_messages` in scope.
async fn load_deleted_held_channels(
    app: &App,
    job: &ExportJob,
    live: &[ExportChannelRow],
    from_ts: Option<Timestamp>,
    to_ts_exclusive: Option<Timestamp>,
) -> Result<Vec<ChannelId>, ExportStop> {
    let live_ids: HashSet<ChannelId> = live.iter().map(|c| c.id).collect();
    let rows: Vec<ChannelId> = sqlx::query_scalar(
        "select distinct pm.channel_id
           from preserved_messages pm
          where pm.workspace_id = $1
            and pm.captured_at <= $2
            and ($3::timestamptz is null or pm.message_created_at >= $3)
            and ($4::timestamptz is null or pm.message_created_at < $4)
            and ($5::uuid[] = '{}' or pm.channel_id = any($5))
            and not exists (select 1 from channels c where c.id = pm.channel_id)
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = pm.workspace_id
                   and h.released_at is null
                   and ((h.target_kind = 'channel' and h.target_id = pm.channel_id)
                     or (h.target_kind = 'member' and h.target_id = pm.author_id))
            )
          order by pm.channel_id asc",
    )
    .bind(job.workspace)
    .bind(jiff_sqlx::Timestamp::from(job.snapshot_at))
    .bind(from_ts.map(jiff_sqlx::Timestamp::from))
    .bind(to_ts_exclusive.map(jiff_sqlx::Timestamp::from))
    .bind(&job.channels)
    .fetch_all(&app.db)
    .await?;
    Ok(rows.into_iter().filter(|id| !live_ids.contains(id)).collect())
}

/// Writes `channels.json`, and when `include_private` is enabled, `groups.json`, `dms.json`, and
/// `mpims.json`.
async fn write_conversation_manifests(
    app: &App,
    job: &ExportJob,
    conversations: &[AssignedConversation],
    zip: &mut StreamingZip,
    ctrl: &mut JobControl<'_>,
) -> Result<(), ExportStop> {
    let public: Vec<&AssignedConversation> = conversations.iter().filter(|c| c.kind == ChannelKind::Public).collect();
    write_manifest_file(app, job, "channels.json", &public, ManifestKind::Public, zip, ctrl).await?;

    if job.include_private {
        let private: Vec<&AssignedConversation> = conversations.iter().filter(|c| c.kind == ChannelKind::Private).collect();
        let dms: Vec<&AssignedConversation> = conversations.iter().filter(|c| c.kind == ChannelKind::Dm).collect();
        let mpims: Vec<&AssignedConversation> = conversations.iter().filter(|c| c.kind == ChannelKind::Group).collect();
        write_manifest_file(app, job, "groups.json", &private, ManifestKind::Private, zip, ctrl).await?;
        write_manifest_file(app, job, "dms.json", &dms, ManifestKind::Dm, zip, ctrl).await?;
        write_manifest_file(app, job, "mpims.json", &mpims, ManifestKind::Mpim, zip, ctrl).await?;
    }
    Ok(())
}

/// Which top-level Slack conversation manifest file is being emitted.
#[derive(Clone, Copy)]
enum ManifestKind {
    /// `channels.json`
    Public,
    /// `groups.json`
    Private,
    /// `dms.json`
    Dm,
    /// `mpims.json`
    Mpim,
}

/// Streams one Slack conversation manifest file (`channels.json`, `groups.json`, `dms.json`, or
/// `mpims.json`) into `zip`.
async fn write_manifest_file(
    app: &App,
    job: &ExportJob,
    file_name: &str,
    items: &[&AssignedConversation],
    kind: ManifestKind,
    zip: &mut StreamingZip,
    ctrl: &mut JobControl<'_>,
) -> Result<(), ExportStop> {
    zip.start_entry(file_name, job.snapshot_at, Method::Deflate).await?;
    zip.write_entry_bytes(b"[\n").await?;

    let snapshot_sql = jiff_sqlx::Timestamp::from(job.snapshot_at);
    for (idx, conv) in items.iter().enumerate() {
        ctrl.checkpoint(zip.bytes_written(), false).await?;
        if idx > 0 {
            zip.write_entry_bytes(b",\n").await?;
        }
        let members: Vec<MemberId> = if conv.deleted_channel {
            Vec::new()
        } else {
            sqlx::query_scalar(
                "select member_id from channel_members
                  where channel_id = $1 and joined_at <= $2
                  order by member_id asc",
            )
            .bind(conv.id)
            .bind(snapshot_sql)
            .fetch_all(&app.db)
            .await?
        };
        let pins: Vec<ChannelPinRow> = if conv.deleted_channel {
            Vec::new()
        } else {
            sqlx::query_as(
                "select m.created_at as message_created_at, m.seq as message_seq,
                        m.author_id as message_author, p.pinned_by, p.pinned_at
                   from pins p
                   join messages m on m.id = p.message_id
                  where p.channel_id = $1
                    and p.seq <= $2
                    and m.seq <= $2
                    and m.deleted_at is null
                  order by p.seq asc",
            )
            .bind(conv.id)
            .bind(job.snapshot_seq)
            .fetch_all(&app.db)
            .await?
        };
        let obj = format_manifest_entry(conv, kind, &members, &pins);
        let encoded = serde_json::to_vec(&obj).map_err(|e| ExportStop::Internal(e.into()))?;
        zip.write_entry_bytes(&encoded).await?;
    }

    zip.write_entry_bytes(b"\n]\n").await?;
    zip.finish_entry().await?;
    Ok(())
}

/// Formats one entry in `channels.json`, `groups.json`, `dms.json`, or `mpims.json`.
fn format_manifest_entry(conv: &AssignedConversation, kind: ManifestKind, members: &[MemberId], pins: &[ChannelPinRow]) -> Value {
    let member_ids: Vec<String> = members.iter().map(ToString::to_string).collect();
    let pin_values: Vec<Value> = pins
        .iter()
        .map(|pin| {
            json!({
                "id": message_ts(pin.message_created_at.to_jiff(), pin.message_seq),
                "type": "C",
                "created": pin.pinned_at.to_jiff().as_second().max(0),
                "user": pin.pinned_by.to_string(),
                "owner": pin.message_author.to_string(),
            })
        })
        .collect();

    let mut obj = Map::new();
    obj.insert("id".into(), json!(conv.id.to_string()));
    if !matches!(kind, ManifestKind::Dm) {
        obj.insert("name".into(), json!(conv.folder));
    }
    obj.insert("created".into(), json!(conv.created_at.as_second().max(0)));
    if !matches!(kind, ManifestKind::Dm) {
        obj.insert("creator".into(), json!(conv.created_by.map_or_else(String::new, |id| id.to_string())));
        obj.insert("is_archived".into(), json!(conv.archived));
    }
    if matches!(kind, ManifestKind::Public) {
        obj.insert("is_general".into(), json!(conv.is_default));
    }
    if matches!(kind, ManifestKind::Private) {
        obj.insert("is_private".into(), json!(true));
        if conv.deleted_channel {
            obj.insert("rivet_deleted_channel".into(), json!(true));
        }
    }
    obj.insert("members".into(), json!(member_ids));
    if !pin_values.is_empty() {
        obj.insert("pins".into(), Value::Array(pin_values));
    }
    if !matches!(kind, ManifestKind::Dm) {
        obj.insert("topic".into(), json!({ "value": conv.topic, "creator": "", "last_set": 0 }));
        obj.insert("purpose".into(), json!({ "value": conv.purpose, "creator": "", "last_set": 0 }));
    }
    if !conv.raw_name.is_empty() && conv.raw_name != conv.folder && !matches!(kind, ManifestKind::Dm | ManifestKind::Mpim) {
        obj.insert("rivet_original_name".into(), json!(conv.raw_name));
    }
    Value::Object(obj)
}

// -------------------------------------------------------------------------------------------------
// Per-conversation message streaming & daily JSON files
// -------------------------------------------------------------------------------------------------

/// Shared read-only lookup maps used when formatting messages into Slack JSON.
struct FormatContext<'a> {
    /// Bot member IDs in the workspace.
    bot_members: &'a HashSet<MemberId>,
    /// Channel names visible inside this export scope (never includes private names in public exports).
    visible_channel_names: &'a HashMap<ChannelId, String>,
    /// User-group handles for `<!subteam^id|@handle>` mentions.
    group_handles: &'a HashMap<GroupId, String>,
}

/// One live message row fetched in keyset pages.
#[derive(Debug, sqlx::FromRow)]
struct LiveMessageRow {
    /// Message ID.
    id: MessageId,
    /// Workspace event sequence number.
    seq: EventSeq,
    /// Author member ID.
    author_id: MemberId,
    /// Message kind (`text`, `joined`, `left`, `notice`).
    kind: MessageKind,
    /// Message text body.
    text: String,
    /// Thread root ID when this is a reply.
    thread_id: Option<MessageId>,
    /// Whether a thread reply was also broadcast to the channel.
    broadcast: bool,
    /// Count of replies recorded on the row.
    reply_count: i64,
    /// When the message was posted.
    created_at: jiff_sqlx::Timestamp,
    /// When the message was last edited, if any.
    edited_at: Option<jiff_sqlx::Timestamp>,
    /// Whether the message is a soft-deleted thread tombstone.
    deleted: bool,
    /// Forwarded original message ID, if any.
    forwarded_message_id: Option<MessageId>,
    /// Forwarded original channel ID, if any.
    forwarded_channel_id: Option<ChannelId>,
    /// Forwarded original author ID, if any.
    forwarded_author_id: Option<MemberId>,
    /// Forwarded original creation timestamp, if any.
    forwarded_created_at: Option<jiff_sqlx::Timestamp>,
    /// Forwarded original text, if any.
    forwarded_text: Option<String>,
}

/// One preserved legal-hold message row fetched in keyset pages when `include_held` is enabled.
#[derive(Debug, sqlx::FromRow)]
struct PreservedExportRow {
    /// Preserved snapshot ID.
    id: PreservedMessageId,
    /// Original message ID.
    message_id: MessageId,
    /// Author member ID.
    author_id: MemberId,
    /// Original workspace event sequence number.
    seq: EventSeq,
    /// Original message kind.
    kind: MessageKind,
    /// Preserved text body.
    text: String,
    /// Thread root ID when this was a reply.
    thread_id: Option<MessageId>,
    /// Whether a reply was broadcast.
    broadcast: bool,
    /// Forwarded original message ID, if any.
    forwarded_message_id: Option<MessageId>,
    /// Forwarded original channel ID, if any.
    forwarded_channel_id: Option<ChannelId>,
    /// Forwarded original author ID, if any.
    forwarded_author_id: Option<MemberId>,
    /// Forwarded original creation timestamp, if any.
    forwarded_created_at: Option<jiff_sqlx::Timestamp>,
    /// Forwarded original text, if any.
    forwarded_text: Option<String>,
    /// Original message creation timestamp.
    message_created_at: jiff_sqlx::Timestamp,
    /// Original message edit timestamp before preservation, if any.
    message_edited_at: Option<jiff_sqlx::Timestamp>,
    /// Why this snapshot was captured.
    reason: PreservationReason,
    /// When this snapshot was captured.
    captured_at: jiff_sqlx::Timestamp,
}

/// Reaction row loaded for one page of live messages.
#[derive(Debug, sqlx::FromRow)]
struct ReactionRow {
    /// Owning message ID.
    message_id: MessageId,
    /// Emoji short name without colons.
    emoji: String,
    /// Reacting member ID.
    member_id: MemberId,
}

/// File metadata row loaded for one page of live, forwarded, or preserved messages.
#[derive(Clone, Debug, sqlx::FromRow)]
struct ExportFileRow {
    /// Message ID that carries this file.
    message_id: MessageId,
    /// File ID.
    file_id: FileId,
    /// Member who uploaded the file.
    uploaded_by: MemberId,
    /// Display filename.
    name: String,
    /// File size in bytes.
    size: i64,
    /// Sniffed MIME type.
    media_type: String,
    /// Image width in pixels, if known.
    width: Option<i32>,
    /// Image height in pixels, if known.
    height: Option<i32>,
    /// Object-storage key for streaming file bytes when `include_files` is enabled.
    storage_key: String,
    /// Original upload timestamp.
    created_at: jiff_sqlx::Timestamp,
}

/// Thread parent metadata used to populate `thread_ts` and `parent_user_id` on replies.
#[derive(Debug, sqlx::FromRow)]
struct ParentMetaRow {
    /// Parent root message ID.
    id: MessageId,
    /// Parent root author ID.
    author_id: MemberId,
    /// Parent root creation time.
    created_at: jiff_sqlx::Timestamp,
    /// Parent root sequence number.
    seq: EventSeq,
}

/// Reply summary row used to populate `replies`, `reply_users`, and `latest_reply` on thread roots.
#[derive(Debug, sqlx::FromRow)]
struct ReplySummaryRow {
    /// Owning thread root message ID.
    thread_id: MessageId,
    /// Reply author ID.
    author_id: MemberId,
    /// Reply creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Reply sequence number.
    seq: EventSeq,
}

/// Pin metadata for messages inside one page.
#[derive(Debug, sqlx::FromRow)]
struct MessagePinRow {
    /// Pinned message ID.
    message_id: MessageId,
    /// Member who pinned it.
    pinned_by: MemberId,
    /// When it was pinned.
    pinned_at: jiff_sqlx::Timestamp,
}

/// File queued during one day's JSON stream to be written into `files/<id>/<name>` right after
/// closing that day's JSON entry.
struct PendingFile {
    /// Object-storage key to stream bytes from.
    storage_key: String,
    /// Validated relative archive path (`files/<file_id>/<safe_name>`).
    archive_path: String,
    /// Sniffed MIME type used to pick STORE vs DEFLATE.
    media_type: String,
    /// Original file creation timestamp used in the ZIP header.
    created_at: Timestamp,
}

/// Keyset cursor over live `messages` in one conversation.
struct LiveCursor {
    /// Remaining prefetched rows for the current page, popped from the front.
    buf: std::collections::VecDeque<(LiveMessageRow, LivePageExtra)>,
    /// Last keyset tuple `(created_at, seq, id)` returned by Postgres.
    last: Option<(jiff_sqlx::Timestamp, EventSeq, MessageId)>,
    /// Whether the database has no more rows for this conversation.
    done: bool,
}

/// Per-message enrichment loaded in batches for one page of live messages.
#[derive(Default)]
struct LivePageExtra {
    /// Reactions grouped by emoji short name in order of first use.
    reactions: Vec<(String, Vec<MemberId>)>,
    /// Directly attached files.
    files: Vec<ExportFileRow>,
    /// Files attached to a forwarded snapshot.
    forwarded_files: Vec<ExportFileRow>,
    /// Thread parent `(author_id, ts)` when this message is a reply.
    parent: Option<(MemberId, String)>,
    /// Replies summary when this message is a thread root.
    replies: Vec<(MemberId, String)>,
    /// Pin metadata when this message is pinned in its channel.
    pin: Option<(MemberId, Timestamp)>,
}

/// Keyset cursor over active-hold `preserved_messages` in one conversation.
struct HeldCursor {
    /// Remaining prefetched rows paired with their preserved files and parent metadata.
    buf: std::collections::VecDeque<(PreservedExportRow, Vec<ExportFileRow>, Option<(MemberId, String)>)>,
    /// Last keyset tuple `(message_created_at, seq, captured_at, id)` returned by Postgres.
    last: Option<(jiff_sqlx::Timestamp, EventSeq, jiff_sqlx::Timestamp, PreservedMessageId)>,
    /// Whether no more preserved rows remain.
    done: bool,
}

/// Streams all messages (and optional legal-hold snapshots and file bytes) for one conversation.
#[expect(clippy::too_many_arguments, reason = "explicit export context avoids duplicating shared state")]
async fn export_conversation(
    app: &App,
    job: &ExportJob,
    conv: &AssignedConversation,
    from_ts: Option<Timestamp>,
    to_ts_exclusive: Option<Timestamp>,
    fmt_ctx: &FormatContext<'_>,
    zip: &mut StreamingZip,
    ctrl: &mut JobControl<'_>,
    written_files: &mut HashSet<FileId>,
) -> Result<(), ExportStop> {
    let mut live = LiveCursor { buf: std::collections::VecDeque::new(), last: None, done: conv.deleted_channel };
    let mut held = HeldCursor { buf: std::collections::VecDeque::new(), last: None, done: !job.include_held };

    let mut current_day: Option<Date> = None;
    let mut first_in_day = true;
    let mut pending_day_files: Vec<PendingFile> = Vec::new();
    // Counts preserved revisions per original message ID in chronological order for unique `ts`.
    let mut held_revisions: HashMap<MessageId, u32> = HashMap::new();

    loop {
        if live.buf.is_empty() && !live.done {
            refill_live_page(app, job, conv.id, from_ts, to_ts_exclusive, &mut live).await?;
            ctrl.checkpoint(zip.bytes_written(), false).await?;
        }
        if held.buf.is_empty() && !held.done {
            refill_held_page(app, job, conv.id, from_ts, to_ts_exclusive, &mut held).await?;
            ctrl.checkpoint(zip.bytes_written(), false).await?;
        }

        // Merge live and preserved streams in ascending `(created_at, seq)` order, placing live
        // rows ahead of preserved snapshots that share the same `(created_at, seq)`.
        let take_live = match (live.buf.front(), held.buf.front()) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((l, _)), Some((h, _, _))) => (l.created_at.to_jiff(), l.seq) <= (h.message_created_at.to_jiff(), h.seq),
        };

        let (day, message_json) = if take_live {
            let Some((row, extra)) = live.buf.pop_front() else { continue };
            let day = utc_date(row.created_at.to_jiff());
            let json = format_live_message(conv, &row, &extra, fmt_ctx, job.include_files, written_files, &mut pending_day_files);
            (day, json)
        } else {
            let Some((row, pfiles, parent)) = held.buf.pop_front() else { continue };
            let rev = held_revisions.entry(row.message_id).and_modify(|n| *n = n.saturating_add(1)).or_insert(1);
            let day = utc_date(row.message_created_at.to_jiff());
            let json = format_held_message(
                conv,
                &row,
                *rev,
                &pfiles,
                parent.as_ref(),
                fmt_ctx,
                job.include_files,
                written_files,
                &mut pending_day_files,
            );
            (day, json)
        };

        if current_day != Some(day) {
            if current_day.is_some() {
                zip.write_entry_bytes(b"\n]\n").await?;
                zip.finish_entry().await?;
                flush_pending_files(app, zip, ctrl, &mut pending_day_files).await?;
            }
            let entry_path = format!("{}/{day}.json", conv.folder);
            zip.start_entry(&entry_path, job.snapshot_at, Method::Deflate).await?;
            zip.write_entry_bytes(b"[\n").await?;
            current_day = Some(day);
            first_in_day = true;
        }

        if !first_in_day {
            zip.write_entry_bytes(b",\n").await?;
        }
        first_in_day = false;

        let encoded = serde_json::to_vec(&message_json).map_err(|e| ExportStop::Internal(e.into()))?;
        zip.write_entry_bytes(&encoded).await?;
        ctrl.progress.messages_written += 1;
    }

    if current_day.is_some() {
        zip.write_entry_bytes(b"\n]\n").await?;
        zip.finish_entry().await?;
        flush_pending_files(app, zip, ctrl, &mut pending_day_files).await?;
    }
    Ok(())
}

/// Fetches the next page of live messages and their batched reactions, files, thread links, and pins.
async fn refill_live_page(
    app: &App,
    job: &ExportJob,
    channel_id: ChannelId,
    from_ts: Option<Timestamp>,
    to_ts_exclusive: Option<Timestamp>,
    cursor: &mut LiveCursor,
) -> Result<(), ExportStop> {
    let snapshot_sql = jiff_sqlx::Timestamp::from(job.snapshot_at);
    let rows: Vec<LiveMessageRow> = sqlx::query_as(
        "select m.id, m.seq, m.author_id, m.kind, m.text, m.thread_id, m.broadcast,
                m.reply_count, m.created_at, m.edited_at, m.deleted_at is not null as deleted,
                m.forwarded_message_id, m.forwarded_channel_id, m.forwarded_author_id,
                m.forwarded_created_at, m.forwarded_text
           from messages m
          where m.workspace_id = $1
            and m.channel_id = $2
            and m.seq <= $3
            and ($4::timestamptz is null or m.created_at >= $4)
            and ($5::timestamptz is null or m.created_at < $5)
            and (m.deleted_at is null or m.reply_count > 0)
            and ($6::timestamptz is null or (m.created_at, m.seq, m.id) > ($6, $7, $8))
          order by m.created_at asc, m.seq asc, m.id asc
          limit $9",
    )
    .bind(job.workspace)
    .bind(channel_id)
    .bind(job.snapshot_seq)
    .bind(from_ts.map(jiff_sqlx::Timestamp::from))
    .bind(to_ts_exclusive.map(jiff_sqlx::Timestamp::from))
    .bind(cursor.last.map(|(t, _, _)| t))
    .bind(cursor.last.map(|(_, s, _)| s))
    .bind(cursor.last.map(|(_, _, id)| id))
    .bind(MESSAGE_PAGE)
    .fetch_all(&app.db)
    .await?;

    if rows.len() < usize::try_from(MESSAGE_PAGE).unwrap_or(200) {
        cursor.done = true;
    }
    if let Some(last) = rows.last() {
        cursor.last = Some((last.created_at, last.seq, last.id));
    }
    if rows.is_empty() {
        return Ok(());
    }

    let msg_ids: Vec<MessageId> = rows.iter().map(|r| r.id).collect();
    let parent_ids: Vec<MessageId> = rows.iter().filter_map(|r| r.thread_id).collect::<HashSet<_>>().into_iter().collect();
    let root_ids: Vec<MessageId> = rows.iter().filter(|r| r.thread_id.is_none() && r.reply_count > 0).map(|r| r.id).collect();

    let reaction_rows: Vec<ReactionRow> = sqlx::query_as(
        "select message_id, emoji, member_id
           from reactions
          where message_id = any($1) and created_at <= $2
          order by message_id asc, created_at asc, member_id asc",
    )
    .bind(&msg_ids)
    .bind(snapshot_sql)
    .fetch_all(&app.db)
    .await?;

    let direct_files: Vec<ExportFileRow> = sqlx::query_as(
        "select message_id, id as file_id, uploaded_by, name, size, media_type,
                width, height, storage_key, created_at
           from files
          where workspace_id = $1 and message_id = any($2)
          order by message_id asc, position asc, id asc",
    )
    .bind(job.workspace)
    .bind(&msg_ids)
    .fetch_all(&app.db)
    .await?;

    let fwd_files: Vec<ExportFileRow> = sqlx::query_as(
        "select ff.message_id, f.id as file_id, f.uploaded_by, ff.name, f.size, f.media_type,
                f.width, f.height, f.storage_key, f.created_at
           from forwarded_files ff
           join files f on f.id = ff.file_id
          where ff.workspace_id = $1 and ff.message_id = any($2)
          order by ff.message_id asc, ff.position asc, ff.file_id asc",
    )
    .bind(job.workspace)
    .bind(&msg_ids)
    .fetch_all(&app.db)
    .await?;

    let parent_map: HashMap<MessageId, (MemberId, String)> = if parent_ids.is_empty() {
        HashMap::new()
    } else {
        let parents: Vec<ParentMetaRow> = sqlx::query_as("select id, author_id, created_at, seq from messages where id = any($1)")
            .bind(&parent_ids)
            .fetch_all(&app.db)
            .await?;
        parents.into_iter().map(|p| (p.id, (p.author_id, message_ts(p.created_at.to_jiff(), p.seq)))).collect()
    };

    let mut replies_map: HashMap<MessageId, Vec<(MemberId, String)>> = HashMap::new();
    if !root_ids.is_empty() {
        let replies: Vec<ReplySummaryRow> = sqlx::query_as(
            "select thread_id, author_id, created_at, seq
               from messages
              where thread_id = any($1)
                and deleted_at is null
                and seq <= $2
              order by thread_id asc, created_at asc, seq asc, id asc",
        )
        .bind(&root_ids)
        .bind(job.snapshot_seq)
        .fetch_all(&app.db)
        .await?;
        for rep in replies {
            replies_map.entry(rep.thread_id).or_default().push((rep.author_id, message_ts(rep.created_at.to_jiff(), rep.seq)));
        }
    }

    let pin_rows: Vec<MessagePinRow> = sqlx::query_as(
        "select message_id, pinned_by, pinned_at
           from pins
          where message_id = any($1) and seq <= $2",
    )
    .bind(&msg_ids)
    .bind(job.snapshot_seq)
    .fetch_all(&app.db)
    .await?;

    let mut extras: HashMap<MessageId, LivePageExtra> = HashMap::with_capacity(rows.len());
    for r in reaction_rows {
        let entry = extras.entry(r.message_id).or_default();
        if let Some((_, users)) = entry.reactions.iter_mut().find(|(emoji, _)| *emoji == r.emoji) {
            users.push(r.member_id);
        } else {
            entry.reactions.push((r.emoji, vec![r.member_id]));
        }
    }
    for f in direct_files {
        extras.entry(f.message_id).or_default().files.push(f);
    }
    for f in fwd_files {
        extras.entry(f.message_id).or_default().forwarded_files.push(f);
    }
    for p in pin_rows {
        extras.entry(p.message_id).or_default().pin = Some((p.pinned_by, p.pinned_at.to_jiff()));
    }

    for row in rows {
        let mut extra = extras.remove(&row.id).unwrap_or_default();
        if let Some(tid) = row.thread_id {
            extra.parent = parent_map.get(&tid).cloned();
        }
        if let Some(reps) = replies_map.remove(&row.id) {
            extra.replies = reps;
        }
        cursor.buf.push_back((row, extra));
    }
    Ok(())
}

/// Fetches the next page of active-hold `preserved_messages` and their preserved files.
async fn refill_held_page(
    app: &App,
    job: &ExportJob,
    channel_id: ChannelId,
    from_ts: Option<Timestamp>,
    to_ts_exclusive: Option<Timestamp>,
    cursor: &mut HeldCursor,
) -> Result<(), ExportStop> {
    let snapshot_sql = jiff_sqlx::Timestamp::from(job.snapshot_at);
    let rows: Vec<PreservedExportRow> = sqlx::query_as(
        "select pm.id, pm.message_id, pm.author_id, pm.seq, pm.kind, pm.text, pm.thread_id, pm.broadcast,
                pm.forwarded_message_id, pm.forwarded_channel_id, pm.forwarded_author_id,
                pm.forwarded_created_at, pm.forwarded_text,
                pm.message_created_at, pm.message_edited_at, pm.reason, pm.captured_at
           from preserved_messages pm
          where pm.workspace_id = $1
            and pm.channel_id = $2
            and pm.captured_at <= $3
            and ($4::timestamptz is null or pm.message_created_at >= $4)
            and ($5::timestamptz is null or pm.message_created_at < $5)
            and ($6::timestamptz is null or (pm.message_created_at, pm.seq, pm.captured_at, pm.id) > ($6, $7, $8, $9))
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = pm.workspace_id
                   and h.released_at is null
                   and ((h.target_kind = 'channel' and h.target_id = pm.channel_id)
                     or (h.target_kind = 'member' and h.target_id = pm.author_id))
            )
          order by pm.message_created_at asc, pm.seq asc, pm.captured_at asc, pm.id asc
          limit $10",
    )
    .bind(job.workspace)
    .bind(channel_id)
    .bind(snapshot_sql)
    .bind(from_ts.map(jiff_sqlx::Timestamp::from))
    .bind(to_ts_exclusive.map(jiff_sqlx::Timestamp::from))
    .bind(cursor.last.map(|(t, _, _, _)| t))
    .bind(cursor.last.map(|(_, s, _, _)| s))
    .bind(cursor.last.map(|(_, _, c, _)| c))
    .bind(cursor.last.map(|(_, _, _, id)| id))
    .bind(MESSAGE_PAGE)
    .fetch_all(&app.db)
    .await?;

    if rows.len() < usize::try_from(MESSAGE_PAGE).unwrap_or(200) {
        cursor.done = true;
    }
    if let Some(last) = rows.last() {
        cursor.last = Some((last.message_created_at, last.seq, last.captured_at, last.id));
    }
    if rows.is_empty() {
        return Ok(());
    }

    let msg_ids: Vec<MessageId> = rows.iter().map(|r| r.message_id).collect::<HashSet<_>>().into_iter().collect();
    let pfiles: Vec<ExportFileRow> = sqlx::query_as(
        "select distinct on (pf.message_id, pf.file_id)
                pf.message_id, pf.file_id, pf.uploaded_by, pf.name, pf.size, pf.media_type,
                pf.width, pf.height, pf.storage_key, pf.file_created_at as created_at
           from preserved_files pf
          where pf.workspace_id = $1
            and pf.message_id = any($2)
            and pf.captured_at <= $3
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = pf.workspace_id
                   and h.released_at is null
                   and ((h.target_kind = 'channel' and pf.channel_id is not null and h.target_id = pf.channel_id)
                     or (h.target_kind = 'member'
                         and (h.target_id = pf.uploaded_by or (pf.author_id is not null and h.target_id = pf.author_id))))
            )
          order by pf.message_id asc, pf.file_id asc, pf.id desc",
    )
    .bind(job.workspace)
    .bind(&msg_ids)
    .bind(snapshot_sql)
    .fetch_all(&app.db)
    .await?;

    let mut files_by_msg: HashMap<MessageId, Vec<ExportFileRow>> = HashMap::new();
    for f in pfiles {
        files_by_msg.entry(f.message_id).or_default().push(f);
    }

    let parent_ids: Vec<MessageId> = rows.iter().filter_map(|r| r.thread_id).collect::<HashSet<_>>().into_iter().collect();
    let mut parent_map: HashMap<MessageId, (MemberId, String)> = HashMap::new();
    if !parent_ids.is_empty() {
        let live_parents: Vec<ParentMetaRow> = sqlx::query_as("select id, author_id, created_at, seq from messages where id = any($1)")
            .bind(&parent_ids)
            .fetch_all(&app.db)
            .await?;
        for p in live_parents {
            parent_map.insert(p.id, (p.author_id, message_ts(p.created_at.to_jiff(), p.seq)));
        }
        let missing: Vec<MessageId> = parent_ids.into_iter().filter(|id| !parent_map.contains_key(id)).collect();
        if !missing.is_empty() {
            let held_parents: Vec<ParentMetaRow> = sqlx::query_as(
                "select distinct on (message_id)
                        message_id as id, author_id, message_created_at as created_at, seq
                   from preserved_messages
                  where workspace_id = $1 and message_id = any($2)
                  order by message_id asc, id desc",
            )
            .bind(job.workspace)
            .bind(&missing)
            .fetch_all(&app.db)
            .await?;
            for p in held_parents {
                parent_map.insert(p.id, (p.author_id, message_ts(p.created_at.to_jiff(), p.seq)));
            }
        }
    }

    for row in rows {
        let pfiles = files_by_msg.get(&row.message_id).cloned().unwrap_or_default();
        let parent = row.thread_id.and_then(|tid| parent_map.get(&tid).cloned());
        cursor.buf.push_back((row, pfiles, parent));
    }
    Ok(())
}

/// Streams all files queued for the just-closed day JSON into `files/<file_id>/<safe_name>`.
async fn flush_pending_files(
    app: &App,
    zip: &mut StreamingZip,
    ctrl: &mut JobControl<'_>,
    pending: &mut Vec<PendingFile>,
) -> Result<(), ExportStop> {
    for file in pending.drain(..) {
        ctrl.checkpoint(zip.bytes_written(), false).await?;
        let Some(mut stream) = app.storage.get_stream(&file.storage_key, None).await.map_err(ExportStop::Internal)? else {
            // A file deleted concurrently while the export ran (and not under hold) may already be gone.
            continue;
        };
        let method = if is_already_compressed(&file.media_type) { Method::Store } else { Method::Deflate };
        zip.start_entry(&file.archive_path, file.created_at, method).await?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ExportStop::Internal(e.into()))?;
            zip.write_entry_bytes(&chunk).await?;
            ctrl.checkpoint(zip.bytes_written(), false).await?;
        }
        zip.finish_entry().await?;
        ctrl.progress.files_written += 1;
    }
    Ok(())
}

/// Formats one live message row into Slack's export JSON object.
fn format_live_message(
    conv: &AssignedConversation,
    row: &LiveMessageRow,
    extra: &LivePageExtra,
    fmt_ctx: &FormatContext<'_>,
    include_files: bool,
    written_files: &mut HashSet<FileId>,
    pending_files: &mut Vec<PendingFile>,
) -> Value {
    let ts = message_ts(row.created_at.to_jiff(), row.seq);
    let mut obj = Map::new();
    obj.insert("type".into(), json!("message"));
    obj.insert("user".into(), json!(row.author_id.to_string()));
    obj.insert("ts".into(), json!(ts));

    let is_private = conv.kind == ChannelKind::Private;
    if row.deleted {
        obj.insert("subtype".into(), json!("tombstone"));
        obj.insert("text".into(), json!("This message was deleted."));
        obj.insert("hidden".into(), json!(true));
    } else {
        apply_body_and_subtype(&mut obj, row.kind, row.author_id, &row.text, is_private, row.broadcast, fmt_ctx);
    }

    if !row.deleted && fmt_ctx.bot_members.contains(&row.author_id) && row.kind == MessageKind::Text {
        obj.insert("bot_id".into(), json!(row.author_id.to_string()));
    }

    // Thread reply link or thread root summary.
    if let Some((parent_author, parent_ts)) = &extra.parent {
        obj.insert("thread_ts".into(), json!(parent_ts));
        obj.insert("parent_user_id".into(), json!(parent_author.to_string()));
    } else if !extra.replies.is_empty() {
        obj.insert("thread_ts".into(), json!(ts));
        obj.insert("reply_count".into(), json!(extra.replies.len()));
        let mut distinct = HashSet::new();
        let mut reply_users = Vec::new();
        for (author, _) in extra.replies.iter().rev() {
            if distinct.insert(*author) && reply_users.len() < MAX_REPLY_USERS {
                reply_users.push(author.to_string());
            }
        }
        obj.insert("reply_users_count".into(), json!(distinct.len()));
        if let Some((_, latest)) = extra.replies.last() {
            obj.insert("latest_reply".into(), json!(latest));
        }
        obj.insert("reply_users".into(), json!(reply_users));
        let replies: Vec<Value> = extra.replies.iter().map(|(u, rts)| json!({ "user": u.to_string(), "ts": rts })).collect();
        obj.insert("replies".into(), Value::Array(replies));
    }

    if !row.deleted
        && let Some(edited_at) = row.edited_at
    {
        obj.insert(
            "edited".into(),
            json!({
                "user": row.author_id.to_string(),
                "ts": edited_ts(edited_at.to_jiff()),
            }),
        );
    }

    if !row.deleted && !extra.reactions.is_empty() {
        let reactions: Vec<Value> = extra
            .reactions
            .iter()
            .map(|(emoji, users)| {
                let ids: Vec<String> = users.iter().map(ToString::to_string).collect();
                json!({ "name": emoji, "users": ids, "count": ids.len() })
            })
            .collect();
        obj.insert("reactions".into(), Value::Array(reactions));
    }

    if !row.deleted && !extra.files.is_empty() {
        let files = format_files(&extra.files, include_files, false, written_files, pending_files);
        obj.insert("files".into(), Value::Array(files));
    }

    if !row.deleted
        && let Some((pinned_by, pinned_at)) = extra.pin
    {
        let ch_id = conv.id.to_string();
        obj.insert("pinned_to".into(), json!([ch_id]));
        let mut info = Map::new();
        info.insert(ch_id, json!({ "pinned_by": pinned_by.to_string(), "pinned_ts": pinned_at.as_second().max(0) }));
        obj.insert("pinned_info".into(), Value::Object(info));
    }

    if !row.deleted
        && let (Some(_), Some(fwd_channel), Some(fwd_author), Some(fwd_created), Some(fwd_text)) = (
            row.forwarded_message_id,
            row.forwarded_channel_id,
            row.forwarded_author_id,
            row.forwarded_created_at,
            row.forwarded_text.as_deref(),
        )
    {
        let formatted_fwd = format_slack_mrkdwn(fwd_text, fmt_ctx.visible_channel_names, fmt_ctx.group_handles);
        let mut attachment = Map::new();
        attachment.insert("is_share".into(), json!(true));
        attachment.insert("author_id".into(), json!(fwd_author.to_string()));
        attachment.insert("channel_id".into(), json!(fwd_channel.to_string()));
        attachment.insert("ts".into(), json!(format!("{}.000000", fwd_created.to_jiff().as_second())));
        attachment.insert("text".into(), json!(formatted_fwd));
        attachment.insert("fallback".into(), json!(formatted_fwd));
        if !extra.forwarded_files.is_empty() {
            let files = format_files(&extra.forwarded_files, include_files, false, written_files, pending_files);
            attachment.insert("files".into(), Value::Array(files));
        }
        obj.insert("attachments".into(), Value::Array(vec![Value::Object(attachment)]));
    }

    Value::Object(obj)
}

/// Formats one preserved legal-hold snapshot into Slack's JSON shape with a clear `rivet_held`
/// marker.
#[expect(clippy::too_many_arguments, reason = "keeps formatting pure without duplicating context structs")]
fn format_held_message(
    conv: &AssignedConversation,
    row: &PreservedExportRow,
    revision: u32,
    pfiles: &[ExportFileRow],
    parent: Option<&(MemberId, String)>,
    fmt_ctx: &FormatContext<'_>,
    include_files: bool,
    written_files: &mut HashSet<FileId>,
    pending_files: &mut Vec<PendingFile>,
) -> Value {
    let orig_ts = message_ts(row.message_created_at.to_jiff(), row.seq);
    let ts = held_message_ts(row.message_created_at.to_jiff(), row.seq, revision);
    let mut obj = Map::new();
    obj.insert("type".into(), json!("message"));
    obj.insert("user".into(), json!(row.author_id.to_string()));
    obj.insert("ts".into(), json!(ts));

    let is_private = conv.kind == ChannelKind::Private;
    apply_body_and_subtype(&mut obj, row.kind, row.author_id, &row.text, is_private, row.broadcast, fmt_ctx);

    if let Some((parent_author, parent_ts)) = parent {
        obj.insert("thread_ts".into(), json!(parent_ts));
        obj.insert("parent_user_id".into(), json!(parent_author.to_string()));
    }
    if let Some(edited_at) = row.message_edited_at {
        obj.insert(
            "edited".into(),
            json!({
                "user": row.author_id.to_string(),
                "ts": edited_ts(edited_at.to_jiff()),
            }),
        );
    }
    if !pfiles.is_empty() {
        let files = format_files(pfiles, include_files, true, written_files, pending_files);
        obj.insert("files".into(), Value::Array(files));
    }
    if let (Some(_), Some(fwd_channel), Some(fwd_author), Some(fwd_created), Some(fwd_text)) = (
        row.forwarded_message_id,
        row.forwarded_channel_id,
        row.forwarded_author_id,
        row.forwarded_created_at,
        row.forwarded_text.as_deref(),
    ) {
        let formatted_fwd = format_slack_mrkdwn(fwd_text, fmt_ctx.visible_channel_names, fmt_ctx.group_handles);
        obj.insert(
            "attachments".into(),
            json!([{
                "is_share": true,
                "author_id": fwd_author.to_string(),
                "channel_id": fwd_channel.to_string(),
                "ts": format!("{}.000000", fwd_created.to_jiff().as_second()),
                "text": formatted_fwd,
                "fallback": formatted_fwd,
            }]),
        );
    }

    obj.insert(
        "rivet_held".into(),
        json!({
            "id": row.id.to_string(),
            "message_id": row.message_id.to_string(),
            "original_ts": orig_ts,
            "reason": row.reason,
            "captured_at": row.captured_at.to_jiff(),
        }),
    );
    Value::Object(obj)
}

/// Writes `text`, optional `subtype`, and notice-specific Slack fields into `obj`.
fn apply_body_and_subtype(
    obj: &mut Map<String, Value>,
    kind: MessageKind,
    author: MemberId,
    raw_text: &str,
    is_private: bool,
    broadcast: bool,
    fmt_ctx: &FormatContext<'_>,
) {
    let prefix = if is_private { "group" } else { "channel" };
    match kind {
        MessageKind::Text => {
            obj.insert("text".into(), json!(format_slack_mrkdwn(raw_text, fmt_ctx.visible_channel_names, fmt_ctx.group_handles)));
            if broadcast {
                obj.insert("subtype".into(), json!("thread_broadcast"));
            }
        }
        MessageKind::Joined => {
            obj.insert("subtype".into(), json!(format!("{prefix}_join")));
            obj.insert("text".into(), json!(format!("<@{author}> has joined the channel")));
        }
        MessageKind::Left => {
            obj.insert("subtype".into(), json!(format!("{prefix}_leave")));
            obj.insert("text".into(), json!(format!("<@{author}> has left the channel")));
        }
        MessageKind::Notice => {
            if let Some(topic) = raw_text.strip_prefix("set the channel topic: ") {
                obj.insert("subtype".into(), json!(format!("{prefix}_topic")));
                obj.insert("topic".into(), json!(markup::unescape(topic)));
                obj.insert("text".into(), json!(format!("<@{author}> set the channel topic: {topic}")));
            } else if raw_text == "cleared the channel topic." {
                obj.insert("subtype".into(), json!(format!("{prefix}_topic")));
                obj.insert("topic".into(), json!(""));
                obj.insert("text".into(), json!(format!("<@{author}> cleared the channel topic")));
            } else if let Some(purpose) = raw_text.strip_prefix("set the channel purpose: ") {
                obj.insert("subtype".into(), json!(format!("{prefix}_purpose")));
                obj.insert("purpose".into(), json!(markup::unescape(purpose)));
                obj.insert("text".into(), json!(format!("<@{author}> set the channel purpose: {purpose}")));
            } else if raw_text == "cleared the channel purpose." {
                obj.insert("subtype".into(), json!(format!("{prefix}_purpose")));
                obj.insert("purpose".into(), json!(""));
                obj.insert("text".into(), json!(format!("<@{author}> cleared the channel purpose")));
            } else if let Some((old_name, new_name)) = parse_rename_notice(raw_text) {
                obj.insert("subtype".into(), json!(format!("{prefix}_name")));
                obj.insert("old_name".into(), json!(old_name));
                obj.insert("name".into(), json!(new_name));
                obj.insert("text".into(), json!(format!("<@{author}> has renamed the channel from \"{old_name}\" to \"{new_name}\"")));
            } else if raw_text == "archived the channel." {
                obj.insert("subtype".into(), json!(format!("{prefix}_archive")));
                obj.insert("text".into(), json!(format!("<@{author}> archived the channel")));
            } else if raw_text == "unarchived the channel." {
                obj.insert("subtype".into(), json!(format!("{prefix}_unarchive")));
                obj.insert("text".into(), json!(format!("<@{author}> un-archived the channel")));
            } else if raw_text == "made the channel private." {
                obj.insert("subtype".into(), json!("channel_convert_to_private"));
                obj.insert("text".into(), json!(format!("<@{author}> made the channel private")));
            } else if raw_text == "pinned a message." {
                obj.insert("subtype".into(), json!("pinned_item"));
                obj.insert("text".into(), json!(format!("<@{author}> pinned a message to this channel.")));
            } else {
                obj.insert("subtype".into(), json!(format!("{prefix}_notice")));
                let body = format_slack_mrkdwn(raw_text, fmt_ctx.visible_channel_names, fmt_ctx.group_handles);
                obj.insert("text".into(), json!(format!("<@{author}> {body}")));
            }
        }
    }
}

/// Parses Rivet's `"renamed the channel from #old to #new."` notice into `(old, new)`.
fn parse_rename_notice(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("renamed the channel from #")?.strip_suffix('.')?;
    rest.split_once(" to #")
}

/// Formats file metadata entries without any download tokens or unauthenticated URLs, queuing
/// unique files for ZIP streaming when `include_files` is enabled.
fn format_files(
    files: &[ExportFileRow],
    include_files: bool,
    held: bool,
    written_files: &mut HashSet<FileId>,
    pending_files: &mut Vec<PendingFile>,
) -> Vec<Value> {
    files
        .iter()
        .map(|f| {
            let safe_name = safe_file_name(&f.name);
            let archive_path = format!("files/{}/{safe_name}", f.file_id);
            if include_files && written_files.insert(f.file_id) {
                pending_files.push(PendingFile {
                    storage_key: f.storage_key.clone(),
                    archive_path: archive_path.clone(),
                    media_type: f.media_type.clone(),
                    created_at: f.created_at.to_jiff(),
                });
            }
            let created = f.created_at.to_jiff().as_second().max(0);
            let mut obj = Map::new();
            obj.insert("id".into(), json!(f.file_id.to_string()));
            obj.insert("created".into(), json!(created));
            obj.insert("timestamp".into(), json!(created));
            obj.insert("name".into(), json!(f.name));
            obj.insert("title".into(), json!(f.name));
            obj.insert("mimetype".into(), json!(f.media_type));
            obj.insert("filetype".into(), json!(file_type_label(&f.name, &f.media_type)));
            obj.insert("size".into(), json!(f.size));
            obj.insert("user".into(), json!(f.uploaded_by.to_string()));
            if let Some(w) = f.width {
                obj.insert("original_w".into(), json!(w));
            }
            if let Some(h) = f.height {
                obj.insert("original_h".into(), json!(h));
            }
            if include_files {
                obj.insert("export_path".into(), json!(archive_path));
            }
            if held {
                obj.insert("rivet_held".into(), json!(true));
            }
            Value::Object(obj)
        })
        .collect()
}

// -------------------------------------------------------------------------------------------------
// Pure formatting helpers: timestamps, Slack mrkdwn, safe path sanitization
// -------------------------------------------------------------------------------------------------

/// Stable, channel-unique Slack `ts` derived purely from a message's UTC second and workspace
/// `EventSeq` (`"<unix_seconds>.<6-digit-seq>"`).
#[must_use]
pub(crate) fn message_ts(created_at: Timestamp, seq: EventSeq) -> String {
    let sec = created_at.as_second();
    let frac = seq.0.rem_euclid(1_000_000);
    format!("{sec}.{frac:06}")
}

/// Stable, channel-unique Slack `ts` for a preserved legal-hold snapshot that sorts directly after
/// its original live message without colliding with any live message or sibling snapshot.
#[must_use]
fn held_message_ts(created_at: Timestamp, seq: EventSeq, revision: u32) -> String {
    let sec = created_at.as_second();
    let frac = seq.0.rem_euclid(1_000_000);
    format!("{sec}.{frac:06}{revision:03}")
}

/// Formats an edit timestamp as `"<unix_seconds>.<microseconds>"`.
#[must_use]
fn edited_ts(ts: Timestamp) -> String {
    let sec = ts.as_second();
    let usec = ts.subsec_nanosecond().div_euclid(1_000);
    format!("{sec}.{usec:06}")
}

/// Returns the UTC calendar date of `ts` used to bucket messages into `YYYY-MM-DD.json`.
#[must_use]
fn utc_date(ts: Timestamp) -> Date {
    TimeZone::UTC.to_datetime(ts).date()
}

/// Normalizes Rivet `mrkdwn` into Slack export `mrkdwn`, enriching `<#channel_id>` and
/// `<!subteam^group_id>` with display labels when visible, wrapping bare URLs in `<url>`, and
/// leaving fenced code blocks and inline code spans untouched.
#[must_use]
pub(crate) fn format_slack_mrkdwn(
    text: &str,
    visible_channels: &HashMap<ChannelId, String>,
    group_handles: &HashMap<GroupId, String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if markup::advance_fence(line, &mut in_fence) {
            out.push_str(line);
            continue;
        }
        format_mrkdwn_line(line, visible_channels, group_handles, &mut out);
    }
    out
}

/// Formats one non-fenced line of `mrkdwn` into `out`.
fn format_mrkdwn_line(
    line: &str,
    visible_channels: &HashMap<ChannelId, String>,
    group_handles: &HashMap<GroupId, String>,
    out: &mut String,
) {
    let mut at = 0;
    while at < line.len() {
        let rest = &line[at..];
        let Some(c) = rest.chars().next() else { break };
        if c == '`'
            && let Some(len) = markup::inline_code_len(rest)
        {
            out.push_str(&rest[..len]);
            at += len;
            continue;
        }
        if c == '<'
            && let Some((len, formatted)) = format_entity(rest, visible_channels, group_handles)
        {
            out.push_str(&formatted);
            at += len;
            continue;
        }
        let boundary = line[..at].chars().next_back().is_none_or(|b| !b.is_alphanumeric());
        if c == 'h'
            && boundary
            && let Some(len) = markup::bare_url_len(rest)
        {
            out.push('<');
            out.push_str(&rest[..len]);
            out.push('>');
            at += len;
            continue;
        }
        out.push(c);
        at += c.len_utf8();
    }
}

/// Formats one `<...>` entity starting at index 0 of `rest` into Slack export syntax.
fn format_entity(
    rest: &str,
    visible_channels: &HashMap<ChannelId, String>,
    group_handles: &HashMap<GroupId, String>,
) -> Option<(usize, String)> {
    let end = rest[1..].find(['>', '<', '\n'])? + 1;
    if !rest[end..].starts_with('>') {
        return None;
    }
    let inside = rest[1..end].trim();
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));
    if let Some(id_str) = target.strip_prefix('@')
        && let Ok(member_id) = id_str.parse::<MemberId>()
    {
        return Some((end + 1, format!("<@{member_id}>")));
    }
    if let Some(id_str) = target.strip_prefix('#')
        && let Ok(channel_id) = id_str.parse::<ChannelId>()
    {
        let formatted = match visible_channels.get(&channel_id).filter(|n| !n.is_empty()) {
            Some(name) => format!("<#{channel_id}|{name}>"),
            None => format!("<#{channel_id}>"),
        };
        return Some((end + 1, formatted));
    }
    if let Some(id_str) = target.strip_prefix("!subteam^")
        && let Ok(group_id) = id_str.parse::<GroupId>()
    {
        let formatted = match group_handles.get(&group_id).filter(|h| !h.is_empty()) {
            Some(handle) => format!("<!subteam^{group_id}|@{handle}>"),
            None => match label {
                Some(existing) if !existing.is_empty() => format!("<!subteam^{group_id}|{existing}>"),
                _ => format!("<!subteam^{group_id}>"),
            },
        };
        return Some((end + 1, formatted));
    }
    if matches!(target, "!here" | "!channel" | "!everyone")
        || target.starts_with("https://")
        || target.starts_with("http://")
        || target.starts_with("mailto:")
    {
        return Some((end + 1, rest[..=end].to_owned()));
    }
    None
}

/// Assigns a safe, collision-free folder name for a live conversation and registers it in `used`.
fn assign_conversation_folder(kind: ChannelKind, id: ChannelId, raw_name: &str, used: &mut HashSet<String>) -> String {
    let base = match kind {
        ChannelKind::Dm => id.to_string(),
        ChannelKind::Group => format!("mpdm-{id}"),
        ChannelKind::Public | ChannelKind::Private => sanitize_path_segment(raw_name, "channel"),
    };
    reserve_unique_folder(base, id, used)
}

/// Assigns a safe, collision-free folder name for a deleted channel kept under legal hold.
fn assign_deleted_channel_folder(id: ChannelId, used: &mut HashSet<String>) -> String {
    reserve_unique_folder(format!("deleted-channel-{id}"), id, used)
}

/// Ensures `base` is unique (case-insensitively) across `used`, appending a short or full UUID
/// suffix when a reserved name or another channel already claims it.
fn reserve_unique_folder(base: String, id: ChannelId, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_lowercase()) {
        return base;
    }
    let hex = id.0.simple().to_string();
    let short = format!("{base}-{}", &hex[..8]);
    if used.insert(short.to_lowercase()) {
        return short;
    }
    let full = format!("{base}-{hex}");
    used.insert(full.to_lowercase());
    full
}

/// Sanitizes one path segment (folder name or filename) so it can never escape its directory or
/// fail on Linux, macOS, or Windows filesystems.
#[must_use]
pub(crate) fn sanitize_path_segment(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_bidi_control(c))
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let mut segment: String = if trimmed.is_empty() { fallback.to_owned() } else { trimmed.chars().take(MAX_PATH_SEGMENT_CHARS).collect() };
    // Trim trailing dots/spaces again in case truncation landed on one.
    while segment.ends_with(['.', ' ']) {
        segment.pop();
    }
    if segment.is_empty() || segment == "." || segment == ".." {
        segment = fallback.to_owned();
    }
    let stem = segment.split('.').next().unwrap_or(&segment).to_ascii_lowercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        segment.insert(0, '_');
    }
    segment
}

/// Sanitizes a filename for `files/<file_id>/<safe_name>`, preserving a short safe extension when
/// truncating long names.
#[must_use]
pub(crate) fn safe_file_name(raw: &str) -> String {
    // Take only the last path component if the stored display name somehow contains slashes.
    let base = raw.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(raw);
    let sanitized = sanitize_path_segment(base, "file");
    if base.chars().count() <= MAX_PATH_SEGMENT_CHARS {
        return sanitized;
    }
    if let Some((stem, ext)) = base.rsplit_once('.') {
        let clean_ext: String = ext.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
        if !clean_ext.is_empty() {
            let max_stem = MAX_PATH_SEGMENT_CHARS.saturating_sub(clean_ext.len() + 1);
            let clean_stem = sanitize_path_segment(stem, "file");
            let truncated: String = clean_stem.chars().take(max_stem).collect();
            let truncated = truncated.trim_end_matches(['.', ' ']);
            let stem_final = if truncated.is_empty() { "file" } else { truncated };
            return format!("{stem_final}.{clean_ext}");
        }
    }
    sanitized
}

/// Whether `c` is a Unicode bidirectional override/isolate control character.
const fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Derives a short Slack `filetype` token from the filename extension or sniffed MIME type.
fn file_type_label(name: &str, media_type: &str) -> String {
    if let Some((_, ext)) = name.rsplit_once('.') {
        let clean: String = ext.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
        if !clean.is_empty() {
            return clean.to_ascii_lowercase();
        }
    }
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "text/plain" => "text",
        _ => "binary",
    }
    .to_owned()
}

/// Whether `media_type` is already compressed so ZIP STORE avoids wasted CPU.
fn is_already_compressed(media_type: &str) -> bool {
    matches!(
        media_type,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "application/zip"
            | "application/gzip"
            | "application/zstd"
            | "application/pdf"
    ) || media_type.starts_with("video/")
        || media_type.starts_with("audio/")
}

#[cfg(test)]
mod tests {
    //! Unit tests for Slack `ts`, `mrkdwn` normalization, and path sanitization edge cases.

    use super::*;

    /// Verifies `message_ts` is unique even for identical timestamps and `held_message_ts` sorts
    /// directly after its original message without colliding.
    #[test]
    fn timestamps_are_unique_and_stable() {
        let ts = Timestamp::from_second(1_766_100_000).unwrap();
        let a = message_ts(ts, EventSeq(10));
        let b = message_ts(ts, EventSeq(11));
        let h1 = held_message_ts(ts, EventSeq(10), 1);
        let h2 = held_message_ts(ts, EventSeq(10), 2);
        assert_eq!(a, "1766100000.000010");
        assert_eq!(b, "1766100000.000011");
        assert_eq!(h1, "1766100000.000010001");
        assert_eq!(h2, "1766100000.000010002");
        assert!(a < h1 && h1 < h2 && h2 < b);
    }

    /// Verifies Slack mrkdwn normalization resolves visible channels/groups, wraps bare URLs,
    /// hides non-visible private channel names, and keeps code blocks untouched.
    #[test]
    fn mrkdwn_formats_mentions_links_and_preserves_code() {
        let user = MemberId::new();
        let public_ch = ChannelId::new();
        let private_ch = ChannelId::new();
        let group = GroupId::new();
        let mut channels = HashMap::new();
        channels.insert(public_ch, "general".to_owned());
        let mut groups = HashMap::new();
        groups.insert(group, "design".to_owned());

        let input = format!(
            "Hi <@{user}> in <#{public_ch}> and <#{private_ch}> <!subteam^{group}> <!here> see https://example.com/a &amp; `https://code.example` <https://x.test|docs>\n```\nhttps://fenced.example <#{public_ch}>\n```"
        );
        let formatted = format_slack_mrkdwn(&input, &channels, &groups);
        assert!(formatted.contains(&format!("<@{user}>")), "{formatted}");
        assert!(formatted.contains(&format!("<#{public_ch}|general>")), "{formatted}");
        // Private channel not in `visible_channels` must not leak a name.
        assert!(formatted.contains(&format!("<#{private_ch}>")), "{formatted}");
        assert!(formatted.contains(&format!("<!subteam^{group}|@design>")), "{formatted}");
        assert!(formatted.contains("<https://example.com/a>"), "{formatted}");
        assert!(formatted.contains("&amp;"), "{formatted}");
        assert!(formatted.contains("`https://code.example`"), "{formatted}");
        assert!(formatted.contains("<https://x.test|docs>"), "{formatted}");
        assert!(formatted.contains(&format!("```\nhttps://fenced.example <#{public_ch}>\n```")), "{formatted}");
    }

    /// Verifies path sanitization neutralizes traversal, separators, Windows reserved names, and collisions.
    #[test]
    fn path_sanitization_neutralizes_hostile_names() {
        for raw in ["..", ".", "../etc/passwd", "a\\b/c", "con", "NUL.txt", "  ...  ", "a:b*c?d"] {
            let clean = sanitize_path_segment(raw, "fallback");
            assert!(!clean.is_empty(), "raw={raw:?}");
            assert!(!clean.contains('/') && !clean.contains('\\') && clean != "." && clean != "..", "raw={raw:?} -> {clean:?}");
        }
        assert_eq!(sanitize_path_segment("CON", "channel"), "_CON");
        assert_eq!(sanitize_path_segment("nul.txt", "file"), "_nul.txt");
        assert_eq!(safe_file_name("../../secret/report.pdf"), "report.pdf");

        let mut used: HashSet<String> = RESERVED_ROOT_NAMES.iter().map(|s| (*s).to_owned()).collect();
        let f1 = assign_conversation_folder(ChannelKind::Public, ChannelId::new(), "files", &mut used);
        assert_ne!(f1.to_lowercase(), "files");
        assert!(f1.starts_with("files-"));
    }
}
