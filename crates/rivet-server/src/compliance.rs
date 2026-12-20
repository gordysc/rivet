//! Message retention, legal holds, and event log trimming.
//!
//! This module implements three compliance mechanisms that cooperate without holding workspace
//! locks for long:
//!
//! 1. **Retention**: each workspace has a default [`RetentionPolicy`] and each channel can set an
//!    override that replaces it. A background worker removes expired messages in small batches
//!    inside [`Change::try_begin`], deleting text, reactions, pins, saved items, previews, search
//!    entries, and unshared files (with their stored bytes), while tombstoning an expired thread
//!    root whose newer replies are still kept until all replies expire too.
//! 2. **Legal holds**: workspace owners can place named holds on members or channels. While any
//!    active hold covers a message or file, edits save the prior text and deletes/retention/channel
//!    deletes copy the content and file metadata into `preserved_messages` and `preserved_files`,
//!    keeping object-storage bytes alive where only owners can inspect them via the hold. Members
//!    receive no events about holds. Once the last hold covering a preserved item is released, it
//!    is removed together with any unshared bytes.
//! 3. **Event log trimming and scrubbing**: removing a message scrubs all prior message-bearing
//!    events for that message in place (`{"type":"redacted"}`) so removed text never lingers in
//!    `events` and sequence numbers stay contiguous. Separately, a background trimmer deletes a
//!    strict prefix of events older than [`ComplianceOptions::event_log_ttl`] (30 days by default)
//!    under a per-workspace advisory lock so reconnecting clients from before the cutoff always
//!    receive `ServerFrame::Reload` and never miss an event silently.

use std::collections::HashSet;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use rivet_core::blocks::Block;
use rivet_core::channel::{Channel, ChannelKind, Membership};
use rivet_core::compliance::{
    CreateHold, DEFAULT_HOLD_ITEMS_PAGE, HoldItemsPage, HoldTarget, LegalHold, ListHoldItems, ListHolds, ListHoldsOutput,
    MAX_HOLD_ITEMS_PAGE, MAX_HOLD_NAME, MAX_HOLD_REASON, PreservationReason, PreservedFile, PreservedForwarded, PreservedMessage,
    ReleaseHold, RetentionPolicy, SetChannelRetention, UpdateHold,
};
use rivet_core::file::FileKind;
use rivet_core::message::{Message, MessageKind};
use rivet_core::notify::{ChannelLevel, ChannelOverride};
use rivet_core::reminders::Reminder;
use rivet_core::thread::ThreadState;
use rivet_core::workspace::Role;
use rivet_core::{
    ApiError, ChannelId, Event, EventSeq, FileId, LegalHoldId, MemberId, MessageId, PreservedFileId, PreservedMessageId, ReminderId,
    ScheduledMessageId, WorkspaceId,
};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use sqlx::types::Json;
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::admin::record_audit;
use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{access, announce};
use crate::metrics::Worker;
use crate::reminders::{WorkspaceBackoff, pg_timestamp};
use crate::rpc::Rpc;
use crate::{App, Result, activity, channels, files, links, messages, threads};

/// Default number of days to keep gateway events in Postgres before trimming them.
pub const DEFAULT_EVENT_LOG_DAYS: u32 = 30;

/// How often the background retention and released-hold cleanup worker runs by default.
const DEFAULT_RETENTION_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How often the background event log trimmer runs by default.
const DEFAULT_EVENT_TRIM_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Maximum channels considered in one retention discovery query.
const RETENTION_CHANNELS: i64 = 50;

/// Maximum expired messages removed inside one workspace [`Change`] transaction.
const RETENTION_BATCH: i64 = 100;

/// Maximum uncovered preserved messages or files purged inside one transaction.
const HOLD_PURGE_BATCH: i64 = 200;

/// Maximum workspaces inspected in one event-trim pass.
const EVENT_TRIM_WORKSPACES: i64 = 50;

/// Maximum old event rows removed in one transaction per workspace.
const EVENT_TRIM_BATCH: i64 = 500;

/// Fixed 32-bit advisory-lock namespace (`"RVET"`) isolating event-log trimming locks per workspace.
const TRIM_LOCK_NAMESPACE: i32 = 0x5256_4554;

/// Nil UUID used as `audience_id` on scrubbed event rows so no member matches them during replay.
const NOBODY_ID: Uuid = Uuid::nil();

/// Timing and TTL settings for message retention, released-hold cleanup, and event log trimming.
#[derive(Clone, Copy, Debug)]
pub struct ComplianceOptions {
    /// How long gateway events stay in the `events` table before the background trimmer removes them.
    pub event_log_ttl: Duration,
    /// How often the retention and released-hold cleanup worker wakes up.
    pub retention_interval: Duration,
    /// How often the event log trimmer wakes up.
    pub event_trim_interval: Duration,
}

impl Default for ComplianceOptions {
    fn default() -> Self {
        Self {
            event_log_ttl: Duration::from_secs(u64::from(DEFAULT_EVENT_LOG_DAYS) * 24 * 60 * 60),
            retention_interval: DEFAULT_RETENTION_INTERVAL,
            event_trim_interval: DEFAULT_EVENT_TRIM_INTERVAL,
        }
    }
}

/// Summary of one [`enforce_retention_once`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Messages permanently deleted from `messages`.
    pub purged_messages: u64,
    /// Expired thread roots emptied in place while newer replies remain.
    pub tombstoned_roots: u64,
    /// Message snapshots preserved in `preserved_messages` because an active legal hold covered them.
    pub preserved_messages: u64,
    /// Unshared storage keys removed from object storage after commit.
    pub purged_objects: u64,
}

/// Summary of one [`purge_released_holds_once`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HoldPurgeReport {
    /// Preserved message snapshots deleted after their last covering hold was released.
    pub purged_messages: u64,
    /// Preserved file records deleted after their last covering hold was released.
    pub purged_files: u64,
    /// Unshared storage objects removed after commit.
    pub purged_objects: u64,
}

/// Summary of one [`trim_events_once`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrimReport {
    /// Event rows removed from the `events` table.
    pub trimmed_events: u64,
}

/// Registers the RPC methods of [`rivet_core::compliance`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(set_channel_retention).on(create_hold).on(update_hold).on(release_hold).on(list_holds).on(list_hold_items)
}

/// Registers owners-only HTTP routes for downloading files covered by an active legal hold.
pub fn http_routes() -> Router<App> {
    Router::new()
        .route("/holds/{hold}/files/{file}", get(download_hold_file))
        .route("/holds/{hold}/files/{file}/thumbnail", get(download_hold_thumbnail))
}

/// One row from the `legal_holds` table.
#[derive(Debug, sqlx::FromRow)]
struct LegalHoldRow {
    /// Hold identifier.
    id: LegalHoldId,
    /// Human-readable hold name.
    name: String,
    /// Reason recorded by the owner.
    reason: String,
    /// Target kind (`"member"` or `"channel"`).
    target_kind: String,
    /// Target member or channel UUID.
    target_id: Uuid,
    /// Owner who created the hold.
    created_by: MemberId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
    /// Owner who released the hold, if any.
    released_by: Option<MemberId>,
    /// Release timestamp, if released.
    released_at: Option<jiff_sqlx::Timestamp>,
}

impl LegalHoldRow {
    /// Converts this database row into the API [`LegalHold`] representation.
    fn into_hold(self) -> Result<LegalHold> {
        let target = HoldTarget::from_db(&self.target_kind, self.target_id)
            .ok_or_else(|| anyhow::anyhow!("unknown legal hold target kind {}", self.target_kind))?;
        Ok(LegalHold {
            id: self.id,
            name: self.name,
            reason: self.reason,
            target,
            created_by: self.created_by,
            created_at: self.created_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
            released_by: self.released_by,
            released_at: self.released_at.map(|t| t.to_jiff()),
        })
    }
}

/// One row from `preserved_messages`.
#[derive(Debug, sqlx::FromRow)]
struct PreservedMessageRow {
    /// Snapshot ID.
    id: PreservedMessageId,
    /// Original message ID.
    message_id: MessageId,
    /// Channel where the message was posted.
    channel_id: ChannelId,
    /// Author of the message.
    author_id: MemberId,
    /// Original workspace sequence number.
    seq: EventSeq,
    /// Message kind, including actions and channel notices.
    kind: MessageKind,
    /// Preserved body text.
    text: String,
    /// Preserved interactive blocks.
    blocks: Json<Vec<Block>>,
    /// Thread root ID when the message was a reply.
    thread_id: Option<MessageId>,
    /// Whether a reply also showed in the channel timeline.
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
    /// Forwarded original interactive blocks, if any.
    forwarded_blocks: Option<Json<Vec<Block>>>,
    /// Original message creation timestamp.
    message_created_at: jiff_sqlx::Timestamp,
    /// Original message edit timestamp before this snapshot, if any.
    message_edited_at: Option<jiff_sqlx::Timestamp>,
    /// Why this snapshot was preserved.
    reason: PreservationReason,
    /// When the snapshot was recorded.
    captured_at: jiff_sqlx::Timestamp,
}

impl From<PreservedMessageRow> for PreservedMessage {
    fn from(row: PreservedMessageRow) -> Self {
        let forwarded = match (
            row.forwarded_message_id,
            row.forwarded_channel_id,
            row.forwarded_author_id,
            row.forwarded_created_at,
            row.forwarded_text,
        ) {
            (Some(message), Some(channel), Some(author), Some(created_at), Some(text)) => Some(PreservedForwarded {
                message,
                channel,
                author,
                created_at: created_at.to_jiff(),
                text,
                blocks: row.forwarded_blocks.map_or_else(Vec::new, |b| b.0),
            }),
            _ => None,
        };
        Self {
            id: row.id,
            message: row.message_id,
            channel: row.channel_id,
            author: row.author_id,
            seq: row.seq,
            kind: row.kind,
            text: row.text,
            blocks: row.blocks.0,
            thread: row.thread_id,
            broadcast: row.broadcast,
            forwarded,
            message_created_at: row.message_created_at.to_jiff(),
            message_edited_at: row.message_edited_at.map(|t| t.to_jiff()),
            reason: row.reason,
            captured_at: row.captured_at.to_jiff(),
        }
    }
}

/// One row from `preserved_files`.
#[derive(Debug, sqlx::FromRow)]
struct PreservedFileRow {
    /// Snapshot ID.
    id: PreservedFileId,
    /// Original file ID.
    file_id: FileId,
    /// Owning message ID, if any.
    message_id: Option<MessageId>,
    /// Channel where the file was shared, if any.
    channel_id: Option<ChannelId>,
    /// Author of the message carrying the file, if any.
    author_id: Option<MemberId>,
    /// Member who uploaded the file.
    uploaded_by: MemberId,
    /// Display filename.
    name: String,
    /// File size in bytes.
    size: i64,
    /// Sniffed MIME type.
    media_type: String,
    /// Coarse file category.
    kind: FileKind,
    /// Image width in pixels, if known.
    width: Option<i32>,
    /// Image height in pixels, if known.
    height: Option<i32>,
    /// Whether a thumbnail is preserved alongside the original bytes.
    has_thumbnail: bool,
    /// Original upload timestamp.
    file_created_at: jiff_sqlx::Timestamp,
    /// Why this file was preserved.
    reason: PreservationReason,
    /// When the preservation record was created.
    captured_at: jiff_sqlx::Timestamp,
}

impl From<PreservedFileRow> for PreservedFile {
    fn from(row: PreservedFileRow) -> Self {
        Self {
            id: row.id,
            file: row.file_id,
            message: row.message_id,
            channel: row.channel_id,
            author: row.author_id,
            uploaded_by: row.uploaded_by,
            name: row.name,
            size: row.size,
            media_type: row.media_type,
            kind: row.kind,
            width: row.width,
            height: row.height,
            has_thumbnail: row.has_thumbnail,
            file_created_at: row.file_created_at.to_jiff(),
            reason: row.reason,
            captured_at: row.captured_at.to_jiff(),
        }
    }
}

/// Storage details for downloading a file through an active legal hold.
#[derive(Debug, sqlx::FromRow)]
struct HoldDownloadRow {
    /// File ID used for ETag derivation.
    file_id: FileId,
    /// Display filename for `Content-Disposition`.
    name: String,
    /// Original object size in bytes.
    size: i64,
    /// Original MIME type.
    media_type: String,
    /// Object-storage key for the original bytes.
    storage_key: String,
    /// Object-storage key for the thumbnail, if any.
    thumbnail_key: Option<String>,
    /// MIME type of the thumbnail, if any.
    thumbnail_media_type: Option<String>,
    /// Size in bytes of the thumbnail, if any.
    thumbnail_size: Option<i64>,
}

/// Validates and trims a legal hold name.
fn check_hold_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_HOLD_NAME {
        return Err(ApiError::invalid(format!("Give the legal hold a name, in up to {MAX_HOLD_NAME} characters.")).into());
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("Legal hold names must be one line.").into());
    }
    Ok(name.to_owned())
}

/// Validates and trims a legal hold reason.
fn check_hold_reason(raw: &str) -> Result<String> {
    let reason = raw.trim();
    if reason.is_empty() || reason.chars().count() > MAX_HOLD_REASON {
        return Err(ApiError::invalid(format!("Give a reason for the legal hold, in up to {MAX_HOLD_REASON} characters.")).into());
    }
    Ok(reason.to_owned())
}

/// Handles `channels.setRetention`: sets or clears a channel's retention override.
///
/// Admins and owners may change retention on any channel they can access. The change is written to
/// the audit log and announced to everyone who may see the channel.
async fn set_channel_retention(app: App, actor: Actor, req: SetChannelRetention) -> Result<Channel> {
    let retention = req.retention.map(RetentionPolicy::validate).transpose()?;
    let now = app.now();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    // Check channel visibility first so private channels the caller cannot see answer "not found".
    let before = access(change.db(), &actor, req.channel).await?.channel;
    actor.require(Role::Admin, "change channel retention")?;

    if before.retention == retention {
        return Ok(before);
    }

    sqlx::query("update channels set retention_days = $2 where id = $1")
        .bind(before.id)
        .bind(RetentionPolicy::to_channel_db(retention))
        .execute(change.db())
        .await?;

    let updated = channels::fetch(change.db(), before.id).await?;
    announce(&mut change, updated.clone()).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "channel.retention_updated",
        "channel",
        Some(before.id.0),
        json!({ "from": before.retention, "to": updated.retention }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `holds.create`: places a new active legal hold on a member or channel. Owners only.
async fn create_hold(app: App, actor: Actor, req: CreateHold) -> Result<LegalHold> {
    let name = check_hold_name(&req.name)?;
    let reason = check_hold_reason(&req.reason)?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Owner, "create legal holds")?;

    match req.target {
        HoldTarget::Member(member_id) => {
            let exists: bool = sqlx::query_scalar("select exists(select from members where id = $1 and workspace_id = $2)")
                .bind(member_id)
                .bind(actor.workspace)
                .fetch_one(change.db())
                .await?;
            if !exists {
                return Err(ApiError::not_found("That member doesn't exist.").into());
            }
        }
        HoldTarget::Channel(channel_id) => {
            let exists: bool = sqlx::query_scalar("select exists(select from channels where id = $1 and workspace_id = $2)")
                .bind(channel_id)
                .bind(actor.workspace)
                .fetch_one(change.db())
                .await?;
            if !exists {
                return Err(ApiError::not_found("That channel doesn't exist.").into());
            }
        }
    }

    let (target_kind, target_id) = req.target.as_db();
    let row: LegalHoldRow = sqlx::query_as(
        "insert into legal_holds (id, workspace_id, name, reason, target_kind, target_id, created_by, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         returning id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at",
    )
    .bind(LegalHoldId::new())
    .bind(actor.workspace)
    .bind(&name)
    .bind(&reason)
    .bind(target_kind)
    .bind(target_id)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let hold = row.into_hold()?;
    // Legal holds are never announced over the gateway; only the owners-only audit log records them.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "legal_hold.created",
        "legal_hold",
        Some(hold.id.0),
        json!({ "name": hold.name, "reason": hold.reason, "target": hold.target }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(hold)
}

/// Handles `holds.update`: changes the name or reason of an active legal hold. Owners only.
async fn update_hold(app: App, actor: Actor, req: UpdateHold) -> Result<LegalHold> {
    let name = req.name.as_deref().map(check_hold_name).transpose()?;
    let reason = req.reason.as_deref().map(check_hold_reason).transpose()?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Owner, "change legal holds")?;

    let before: Option<LegalHoldRow> = sqlx::query_as(
        "select id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at
           from legal_holds
          where id = $1 and workspace_id = $2
          for update",
    )
    .bind(req.hold)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(before) = before else {
        return Err(ApiError::not_found("That legal hold doesn't exist.").into());
    };
    if before.released_at.is_some() {
        return Err(ApiError::conflict("That legal hold has already been released.").into());
    }

    let next_name = name.unwrap_or_else(|| before.name.clone());
    let next_reason = reason.unwrap_or_else(|| before.reason.clone());
    let mut details = Map::new();
    if next_name != before.name {
        details.insert("name".into(), json!({ "from": before.name, "to": next_name }));
    }
    if next_reason != before.reason {
        details.insert("reason".into(), json!({ "from": before.reason, "to": next_reason }));
    }
    if details.is_empty() {
        return before.into_hold();
    }

    let updated: LegalHoldRow = sqlx::query_as(
        "update legal_holds set name = $2, reason = $3, updated_at = $4
          where id = $1
         returning id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at",
    )
    .bind(before.id)
    .bind(&next_name)
    .bind(&next_reason)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let hold = updated.into_hold()?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "legal_hold.updated",
        "legal_hold",
        Some(hold.id.0),
        Value::Object(details),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(hold)
}

/// Handles `holds.release`: releases an active legal hold and purges preserved content that no
/// other active hold still covers. Owners only.
async fn release_hold(app: App, actor: Actor, req: ReleaseHold) -> Result<LegalHold> {
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Owner, "release legal holds")?;

    let before: Option<LegalHoldRow> = sqlx::query_as(
        "select id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at
           from legal_holds
          where id = $1 and workspace_id = $2
          for update",
    )
    .bind(req.hold)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(before) = before else {
        return Err(ApiError::not_found("That legal hold doesn't exist.").into());
    };
    if before.released_at.is_some() {
        return before.into_hold();
    }

    let updated: LegalHoldRow = sqlx::query_as(
        "update legal_holds
            set released_by = $2, released_at = $3, updated_at = $3
          where id = $1
         returning id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at",
    )
    .bind(before.id)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let hold = updated.into_hold()?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "legal_hold.released",
        "legal_hold",
        Some(hold.id.0),
        json!({ "name": hold.name, "target": hold.target }),
        now,
    )
    .await?;

    // Immediately remove one bounded batch of preserved rows no longer covered by any active hold;
    // any remaining backlog on very large holds is drained by `purge_released_holds_once`.
    let (_, keys) = purge_uncovered_in_change(&mut change, actor.workspace).await?;
    change.commit().await?;
    files::purge_keys(&app, keys).await;
    Ok(hold)
}

/// Handles `holds.list`: returns active (or all) legal holds in the workspace. Owners only.
async fn list_holds(app: App, actor: Actor, req: ListHolds) -> Result<ListHoldsOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Owner, "view legal holds")?;

    let rows: Vec<LegalHoldRow> = sqlx::query_as(
        "select id, name, reason, target_kind, target_id, created_by, created_at, updated_at, released_by, released_at
           from legal_holds
          where workspace_id = $1
            and ($2 or released_at is null)
          order by id desc",
    )
    .bind(actor.workspace)
    .bind(req.include_released)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let holds = rows.into_iter().map(LegalHoldRow::into_hold).collect::<Result<Vec<_>>>()?;
    Ok(ListHoldsOutput { holds })
}

/// Handles `holds.items`: returns one page of preserved messages and preserved files covered by a
/// legal hold. Owners only.
async fn list_hold_items(app: App, actor: Actor, req: ListHoldItems) -> Result<HoldItemsPage> {
    let limit = req.limit.unwrap_or(DEFAULT_HOLD_ITEMS_PAGE).clamp(1, MAX_HOLD_ITEMS_PAGE);
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Owner, "view held content")?;

    let target: Option<(String, Uuid)> =
        sqlx::query_as("select target_kind, target_id from legal_holds where id = $1 and workspace_id = $2")
            .bind(req.hold)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((target_kind, target_id)) = target else {
        return Err(ApiError::not_found("That legal hold doesn't exist.").into());
    };
    let target =
        HoldTarget::from_db(&target_kind, target_id).ok_or_else(|| anyhow::anyhow!("unknown legal hold target kind {target_kind}"))?;

    let fetch_limit = i64::from(limit) + 1;
    let mut msg_rows: Vec<PreservedMessageRow> = match target {
        HoldTarget::Channel(channel_id) => {
            sqlx::query_as(
                "select id, message_id, channel_id, author_id, seq, kind, text, blocks, thread_id, broadcast,
                        forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks,
                        message_created_at, message_edited_at, reason, captured_at
                   from preserved_messages
                  where workspace_id = $1
                    and channel_id = $2
                    and ($3::uuid is null or id < $3)
                  order by id desc
                  limit $4",
            )
            .bind(actor.workspace)
            .bind(channel_id)
            .bind(req.after_message)
            .bind(fetch_limit)
            .fetch_all(&mut *tx)
            .await?
        }
        HoldTarget::Member(member_id) => {
            sqlx::query_as(
                "select id, message_id, channel_id, author_id, seq, kind, text, blocks, thread_id, broadcast,
                        forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks,
                        message_created_at, message_edited_at, reason, captured_at
                   from preserved_messages
                  where workspace_id = $1
                    and author_id = $2
                    and ($3::uuid is null or id < $3)
                  order by id desc
                  limit $4",
            )
            .bind(actor.workspace)
            .bind(member_id)
            .bind(req.after_message)
            .bind(fetch_limit)
            .fetch_all(&mut *tx)
            .await?
        }
    };

    let mut file_rows: Vec<PreservedFileRow> = match target {
        HoldTarget::Channel(channel_id) => {
            sqlx::query_as(
                "select id, file_id, message_id, channel_id, author_id, uploaded_by, name, size, media_type, kind,
                        width, height, thumbnail_key is not null as has_thumbnail, file_created_at, reason, captured_at
                   from preserved_files
                  where workspace_id = $1
                    and channel_id = $2
                    and ($3::uuid is null or id < $3)
                  order by id desc
                  limit $4",
            )
            .bind(actor.workspace)
            .bind(channel_id)
            .bind(req.after_file)
            .bind(fetch_limit)
            .fetch_all(&mut *tx)
            .await?
        }
        HoldTarget::Member(member_id) => {
            sqlx::query_as(
                "select id, file_id, message_id, channel_id, author_id, uploaded_by, name, size, media_type, kind,
                        width, height, thumbnail_key is not null as has_thumbnail, file_created_at, reason, captured_at
                   from preserved_files
                  where workspace_id = $1
                    and (uploaded_by = $2 or author_id = $2)
                    and ($3::uuid is null or id < $3)
                  order by id desc
                  limit $4",
            )
            .bind(actor.workspace)
            .bind(member_id)
            .bind(req.after_file)
            .bind(fetch_limit)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;

    let wanted = usize::from(limit);
    let more_messages = msg_rows.len() > wanted;
    msg_rows.truncate(wanted);
    let next_message = msg_rows.last().filter(|_| more_messages).map(|r| r.id);

    let more_files = file_rows.len() > wanted;
    file_rows.truncate(wanted);
    let next_file = file_rows.last().filter(|_| more_files).map(|r| r.id);

    Ok(HoldItemsPage {
        messages: msg_rows.into_iter().map(Into::into).collect(),
        files: file_rows.into_iter().map(Into::into).collect(),
        next_message,
        next_file,
    })
}

/// `GET /holds/{hold}/files/{file}`: streams a file covered by an active legal hold to a workspace owner.
async fn download_hold_file(
    State(app): State<App>,
    actor: Actor,
    Path((hold_id, file_id)): Path<(LegalHoldId, FileId)>,
    headers: HeaderMap,
) -> Result<Response> {
    let file = load_hold_file(&app, &actor, hold_id, file_id).await?;
    let size = u64::try_from(file.size).unwrap_or_default();
    let inline = files::is_inline_safe(&file.media_type);
    let disposition = files::content_disposition(&file.name, inline);
    let etag = files::file_etag(file.file_id, &file.name, false);
    files::serve_object(&app.storage, &file.storage_key, size, &file.media_type, &disposition, &etag, &headers).await
}

/// `GET /holds/{hold}/files/{file}/thumbnail`: streams a held file's thumbnail to a workspace owner.
async fn download_hold_thumbnail(
    State(app): State<App>,
    actor: Actor,
    Path((hold_id, file_id)): Path<(LegalHoldId, FileId)>,
    headers: HeaderMap,
) -> Result<Response> {
    let file = load_hold_file(&app, &actor, hold_id, file_id).await?;
    let (Some(key), Some(media_type), Some(size)) = (file.thumbnail_key, file.thumbnail_media_type, file.thumbnail_size) else {
        return Err(ApiError::not_found("That file has no thumbnail.").into());
    };
    let size = u64::try_from(size).unwrap_or_default();
    let disposition = files::content_disposition(&file.name, true);
    let etag = files::file_etag(file.file_id, &file.name, true);
    files::serve_object(&app.storage, &key, size, &media_type, &disposition, &etag, &headers).await
}

/// Loads storage metadata for `file_id` under an active `hold_id` in one repeatable-read snapshot.
///
/// Checks `preserved_files` first (for files deleted or expired while under hold), then falls back
/// to live `files` covered by the same hold.
async fn load_hold_file(app: &App, actor: &Actor, hold_id: LegalHoldId, file_id: FileId) -> Result<HoldDownloadRow> {
    actor.require_human("download files under legal hold")?;
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Owner, "download files under legal hold")?;

    let hold: Option<(String, Uuid)> =
        sqlx::query_as("select target_kind, target_id from legal_holds where id = $1 and workspace_id = $2 and released_at is null")
            .bind(hold_id)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((target_kind, target_id)) = hold else {
        return Err(ApiError::not_found("That legal hold doesn't exist, or has been released.").into());
    };
    let target =
        HoldTarget::from_db(&target_kind, target_id).ok_or_else(|| anyhow::anyhow!("unknown legal hold target kind {target_kind}"))?;

    let preserved: Option<HoldDownloadRow> = match target {
        HoldTarget::Channel(channel_id) => {
            sqlx::query_as(
                "select file_id, name, size, media_type, storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size
                   from preserved_files
                  where workspace_id = $1 and file_id = $2 and channel_id = $3
                  order by id desc limit 1",
            )
            .bind(actor.workspace)
            .bind(file_id)
            .bind(channel_id)
            .fetch_optional(&mut *tx)
            .await?
        }
        HoldTarget::Member(member_id) => {
            sqlx::query_as(
                "select file_id, name, size, media_type, storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size
                   from preserved_files
                  where workspace_id = $1 and file_id = $2 and (uploaded_by = $3 or author_id = $3)
                  order by id desc limit 1",
            )
            .bind(actor.workspace)
            .bind(file_id)
            .bind(member_id)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    if let Some(row) = preserved {
        tx.commit().await?;
        return Ok(row);
    }

    let live: Option<HoldDownloadRow> = match target {
        HoldTarget::Channel(channel_id) => {
            sqlx::query_as(
                "select f.id as file_id, f.name, f.size, f.media_type, f.storage_key,
                        f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size
                   from files f
                  where f.workspace_id = $1
                    and f.id = $2
                    and (f.channel_id = $3
                         or exists(select 1 from forwarded_files ff where ff.file_id = f.id and ff.channel_id = $3)
                         or exists(select from message_block_files where file_id = f.id and channel_id = $3))",
            )
            .bind(actor.workspace)
            .bind(file_id)
            .bind(channel_id)
            .fetch_optional(&mut *tx)
            .await?
        }
        HoldTarget::Member(member_id) => {
            sqlx::query_as(
                "select f.id as file_id, f.name, f.size, f.media_type, f.storage_key,
                        f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size
                   from files f
                  where f.workspace_id = $1
                    and f.id = $2
                    and (f.uploaded_by = $3
                         or exists(select 1 from messages m where m.id = f.message_id and m.author_id = $3)
                         or exists(select from message_block_files l join messages m on m.id = l.message_id
                                    where l.file_id = f.id and m.author_id = $3)
                         or exists(
                             select 1 from forwarded_files ff
                               join messages m on m.id = ff.message_id
                              where ff.file_id = f.id and m.author_id = $3
                         ))",
            )
            .bind(actor.workspace)
            .bind(file_id)
            .bind(member_id)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;
    live.ok_or_else(|| ApiError::not_found("That file isn't covered by this legal hold.").into())
}

// -------------------------------------------------------------------------------------------------
// Preservation hooks called inside write transactions (`messages`, `files`, `channels`, retention)
// -------------------------------------------------------------------------------------------------

/// Reports whether an active legal hold covers a message in `channel` written by `author`.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn message_under_hold(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    channel: ChannelId,
    author: MemberId,
) -> Result<bool> {
    let held: bool = sqlx::query_scalar(
        "select exists(
             select 1 from legal_holds
              where workspace_id = $1
                and released_at is null
                and ((target_kind = 'channel' and target_id = $2)
                  or (target_kind = 'member' and target_id = $3))
         )",
    )
    .bind(workspace)
    .bind(channel)
    .bind(author)
    .fetch_one(db)
    .await?;
    Ok(held)
}

/// Inserts one [`Message`] snapshot into `preserved_messages`.
async fn insert_preserved_message(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    msg: &Message,
    reason: PreservationReason,
    now: Timestamp,
) -> Result<()> {
    let fwd = msg.forwarded.as_deref();
    sqlx::query(
        "insert into preserved_messages (
             id, workspace_id, message_id, channel_id, author_id, seq, kind, text, blocks, thread_id, broadcast,
             forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks,
             message_created_at, message_edited_at, reason, captured_at
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21)",
    )
    .bind(PreservedMessageId::new())
    .bind(workspace)
    .bind(msg.id)
    .bind(msg.channel)
    .bind(msg.author)
    .bind(msg.seq)
    .bind(msg.kind)
    .bind(&msg.text)
    .bind(Json(&msg.blocks))
    .bind(msg.thread)
    .bind(msg.broadcast)
    .bind(fwd.map(|f| f.message))
    .bind(fwd.map(|f| f.channel))
    .bind(fwd.map(|f| f.author))
    .bind(fwd.map(|f| jiff_sqlx::Timestamp::from(f.created_at)))
    .bind(fwd.map(|f| f.text.as_str()))
    .bind(fwd.map(|f| Json(&f.blocks)))
    .bind(jiff_sqlx::Timestamp::from(msg.created_at))
    .bind(msg.edited_at.map(jiff_sqlx::Timestamp::from))
    .bind(reason)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(db)
    .await?;
    Ok(())
}

/// Preserves the pre-edit version of `before` when an active legal hold covers it.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn preserve_message_on_edit(change: &mut Change, before: &Message, now: Timestamp) -> Result<()> {
    let workspace = change.workspace();
    if message_under_hold(change.db(), workspace, before.channel, before.author).await? {
        insert_preserved_message(change.db(), workspace, before, PreservationReason::Edited, now).await?;
    }
    Ok(())
}

/// Preserves `before` and its attached or forwarded files before `messages.delete` clears them,
/// whenever an active legal hold covers the message or any of its files.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn preserve_message_on_delete(change: &mut Change, before: &Message, now: Timestamp) -> Result<()> {
    let workspace = change.workspace();
    let held = message_under_hold(change.db(), workspace, before.channel, before.author).await?;
    if held {
        insert_preserved_message(change.db(), workspace, before, PreservationReason::Deleted, now).await?;
    }

    // Preserve directly attached files when either the message or the file's uploader is held.
    let direct_ids: Vec<FileId> = sqlx::query_scalar(
        "select f.id from files f
          where f.message_id = $1
            and ($2 or exists(
                select 1 from legal_holds h
                 where h.workspace_id = $3 and h.released_at is null
                   and h.target_kind = 'member' and h.target_id = f.uploaded_by
            ))",
    )
    .bind(before.id)
    .bind(held)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    if !direct_ids.is_empty() {
        let snapshot_ids: Vec<PreservedFileId> = (0..direct_ids.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, $3, $4, $5, f.uploaded_by,
                    f.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'deleted', $6
               from unnest($1::uuid[], $2::uuid[]) as batch(file_id, snapshot_id)
               join files f on f.id = batch.file_id",
        )
        .bind(&direct_ids)
        .bind(&snapshot_ids)
        .bind(before.id)
        .bind(before.channel)
        .bind(before.author)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    }

    // Also preserve files referenced via `forwarded_files` on this message when held.
    let fwd_ids: Vec<FileId> = sqlx::query_scalar(
        "select ff.file_id
           from forwarded_files ff
           join files f on f.id = ff.file_id
          where ff.message_id = $1
            and ($2 or exists(
                select 1 from legal_holds h
                 where h.workspace_id = $3 and h.released_at is null
                   and h.target_kind = 'member' and h.target_id = f.uploaded_by
            ))",
    )
    .bind(before.id)
    .bind(held)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    if !fwd_ids.is_empty() {
        let snapshot_ids: Vec<PreservedFileId> = (0..fwd_ids.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, $3, $4, $5, f.uploaded_by,
                    ff.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'deleted', $6
               from unnest($1::uuid[], $2::uuid[]) as batch(file_id, snapshot_id)
               join forwarded_files ff on ff.message_id = $3 and ff.file_id = batch.file_id
               join files f on f.id = ff.file_id",
        )
        .bind(&fwd_ids)
        .bind(&snapshot_ids)
        .bind(before.id)
        .bind(before.channel)
        .bind(before.author)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    }
    Ok(())
}

/// Preserves one file before `files.delete` removes its row when any active legal hold covers the
/// uploader, the file's channel, its owning message's author, or any forwarded message carrying it.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn preserve_file_on_delete(change: &mut Change, workspace: WorkspaceId, file_id: FileId, now: Timestamp) -> Result<()> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    // First preserve the file under its primary location if held directly (uploader, channel, author).
    let primary_held: bool = sqlx::query_scalar(
        "select exists(
             select 1 from files f
               left join messages m on m.id = f.message_id
              where f.id = $1 and f.workspace_id = $2
                and exists (
                    select 1 from legal_holds h
                     where h.workspace_id = $2 and h.released_at is null
                       and (
                           (h.target_kind = 'member' and (h.target_id = f.uploaded_by or h.target_id = m.author_id))
                           or (h.target_kind = 'channel' and f.channel_id is not null and h.target_id = f.channel_id)
                       )
                )
         )",
    )
    .bind(file_id)
    .bind(workspace)
    .fetch_one(change.db())
    .await?;
    if primary_held {
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select $1, f.workspace_id, f.id, f.message_id, f.channel_id, m.author_id, f.uploaded_by,
                    f.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'deleted', $4
               from files f
               left join messages m on m.id = f.message_id
              where f.id = $2 and f.workspace_id = $3",
        )
        .bind(PreservedFileId::new())
        .bind(file_id)
        .bind(workspace)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    // A file deletion can remove a block link without changing the message itself.
    sqlx::query(
        "insert into preserved_files (
             id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
             name, size, media_type, kind, width, height, storage_key, thumbnail_key,
             thumbnail_media_type, thumbnail_size, file_created_at, reason, captured_at
         )
         select uuidv7(), f.workspace_id, f.id, m.id, m.channel_id, m.author_id, f.uploaded_by,
                f.name, f.size, f.media_type, f.kind, f.width, f.height, f.storage_key, f.thumbnail_key,
                f.thumbnail_media_type, f.thumbnail_size, f.created_at, 'deleted', $3
           from message_block_files l join files f on f.id = l.file_id join messages m on m.id = l.message_id
          where f.id = $1 and l.workspace_id = $2
            and exists (select from legal_holds h where h.workspace_id = $2 and h.released_at is null
                         and ((h.target_kind = 'channel' and h.target_id = m.channel_id)
                           or (h.target_kind = 'member' and h.target_id = m.author_id)))",
    )
    .bind(file_id)
    .bind(workspace)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    // Also preserve for any held forwarded messages that referenced this file before deletion cascades them.
    let held_forwards: Vec<MessageId> = sqlx::query_scalar(
        "select ff.message_id
           from forwarded_files ff
           join messages m on m.id = ff.message_id
          where ff.file_id = $1 and ff.workspace_id = $2
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = $2 and h.released_at is null
                   and (
                       (h.target_kind = 'channel' and h.target_id = ff.channel_id)
                       or (h.target_kind = 'member' and h.target_id = m.author_id)
                   )
            )",
    )
    .bind(file_id)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    if !held_forwards.is_empty() {
        let snapshot_ids: Vec<PreservedFileId> = (0..held_forwards.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, ff.message_id, ff.channel_id, m.author_id, f.uploaded_by,
                    ff.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'deleted', $4
               from unnest($1::uuid[], $2::uuid[]) as batch(message_id, snapshot_id)
               join forwarded_files ff on ff.message_id = batch.message_id and ff.file_id = $3
               join messages m on m.id = ff.message_id
               join files f on f.id = ff.file_id",
        )
        .bind(&held_forwards)
        .bind(&snapshot_ids)
        .bind(file_id)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }
    Ok(())
}

/// Preserves every non-deleted message and every file in `channel` covered by an active legal hold
/// before `channels.delete` cascades the channel away.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn preserve_channel_on_delete(change: &mut Change, channel: ChannelId, now: Timestamp) -> Result<()> {
    let workspace = change.workspace();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let msg_ids: Vec<MessageId> = sqlx::query_scalar(
        "select m.id from messages m
          where m.workspace_id = $1 and m.channel_id = $2 and m.deleted_at is null
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = $1 and h.released_at is null
                   and ((h.target_kind = 'channel' and h.target_id = $2)
                     or (h.target_kind = 'member' and h.target_id = m.author_id))
            )
          order by m.seq, m.id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    if !msg_ids.is_empty() {
        let snapshot_ids: Vec<PreservedMessageId> = (0..msg_ids.len()).map(|_| PreservedMessageId::new()).collect();
        sqlx::query(
            "insert into preserved_messages (
                 id, workspace_id, message_id, channel_id, author_id, seq, kind, text, blocks, thread_id, broadcast,
                 forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks,
                 message_created_at, message_edited_at, reason, captured_at
             )
             select batch.snapshot_id, m.workspace_id, m.id, m.channel_id, m.author_id, m.seq, m.kind, m.text, m.blocks, m.thread_id, m.broadcast,
                    m.forwarded_message_id, m.forwarded_channel_id, m.forwarded_author_id, m.forwarded_created_at, m.forwarded_text, m.forwarded_blocks,
                    m.created_at, m.edited_at, 'channel_deleted', $3
               from unnest($1::uuid[], $2::uuid[]) as batch(message_id, snapshot_id)
               join messages m on m.id = batch.message_id",
        )
        .bind(&msg_ids)
        .bind(&snapshot_ids)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    let file_ids: Vec<FileId> = sqlx::query_scalar(
        "select f.id from files f
           left join messages m on m.id = f.message_id
          where f.workspace_id = $1 and f.channel_id = $2
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = $1 and h.released_at is null
                   and ((h.target_kind = 'channel' and h.target_id = $2)
                     or (h.target_kind = 'member' and (h.target_id = f.uploaded_by or h.target_id = m.author_id)))
            )
          order by f.id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    if !file_ids.is_empty() {
        let snapshot_ids: Vec<PreservedFileId> = (0..file_ids.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, f.message_id, f.channel_id, m.author_id, f.uploaded_by,
                    f.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'channel_deleted', $3
               from unnest($1::uuid[], $2::uuid[]) as batch(file_id, snapshot_id)
               join files f on f.id = batch.file_id
               left join messages m on m.id = f.message_id",
        )
        .bind(&file_ids)
        .bind(&snapshot_ids)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    let fwd_pairs: Vec<(MessageId, FileId)> = sqlx::query_as(
        "select ff.message_id, ff.file_id
           from forwarded_files ff
           join messages m on m.id = ff.message_id
           join files f on f.id = ff.file_id
          where ff.workspace_id = $1 and ff.channel_id = $2
            and exists (
                select 1 from legal_holds h
                 where h.workspace_id = $1 and h.released_at is null
                   and ((h.target_kind = 'channel' and h.target_id = $2)
                     or (h.target_kind = 'member' and (h.target_id = f.uploaded_by or h.target_id = m.author_id)))
            )
          order by ff.message_id, ff.file_id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(change.db())
    .await?;
    if !fwd_pairs.is_empty() {
        let (msg_col, file_col): (Vec<MessageId>, Vec<FileId>) = fwd_pairs.into_iter().unzip();
        let snapshot_ids: Vec<PreservedFileId> = (0..msg_col.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, ff.message_id, ff.channel_id, m.author_id, f.uploaded_by,
                    ff.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'channel_deleted', $4
               from unnest($1::uuid[], $2::uuid[], $3::uuid[]) as batch(message_id, file_id, snapshot_id)
               join forwarded_files ff on ff.message_id = batch.message_id and ff.file_id = batch.file_id
               join messages m on m.id = ff.message_id
               join files f on f.id = ff.file_id",
        )
        .bind(&msg_col)
        .bind(&file_col)
        .bind(&snapshot_ids)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }
    Ok(())
}

/// Filters out storage keys that live files, block images or preserved files still need.
///
/// Call inside the write transaction before committing so `files::purge_keys` never removes bytes
/// still needed by a live file or a legal hold.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn unheld_storage_keys(db: &mut PgConnection, keys: Vec<String>) -> Result<Vec<String>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let kept: HashSet<String> = sqlx::query_scalar(
        "select k from unnest($1::text[]) as k
          where exists (select 1 from files f where f.storage_key = k or f.thumbnail_key = k)
             or exists (select from app_block_images where storage_key = k)
             or exists (select 1 from preserved_files pf where pf.storage_key = k or pf.thumbnail_key = k)",
    )
    .bind(&keys)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let mut seen = HashSet::with_capacity(keys.len());
    Ok(keys.into_iter().filter(|k| !kept.contains(k) && seen.insert(k.clone())).collect())
}

// -------------------------------------------------------------------------------------------------
// Event scrubbing and sent scheduled message cleanup
// -------------------------------------------------------------------------------------------------

/// Overwrites every stored event carrying content for any message in `messages` with
/// `{"type":"redacted"}` and an unreachable audience so no removed text survives in `events` while
/// sequence numbers stay contiguous.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn scrub_message_events(db: &mut PgConnection, workspace: WorkspaceId, messages: &[MessageId]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "update events
            set payload = '{\"type\":\"redacted\"}'::json,
                audience = 'member',
                audience_id = $3,
                message_id = null,
                app_event_kind = null
          where workspace_id = $1
            and message_id = any($2)",
    )
    .bind(workspace)
    .bind(messages)
    .bind(NOBODY_ID)
    .execute(db)
    .await?;
    Ok(())
}

/// Scrubs every message-bearing event belonging to messages in `channel` before the channel is
/// deleted.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn scrub_channel_events(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<()> {
    sqlx::query(
        "update events
            set payload = '{\"type\":\"redacted\"}'::json,
                audience = 'member',
                audience_id = $3,
                message_id = null,
                app_event_kind = null
          where workspace_id = $1
            and message_id in (select id from messages where workspace_id = $1 and channel_id = $2)",
    )
    .bind(workspace)
    .bind(channel)
    .bind(NOBODY_ID)
    .execute(db)
    .await?;
    Ok(())
}

/// Deletes `status = 'sent'` rows in `scheduled_messages` that produced any message in `messages`
/// and scrubs their earlier `ScheduledMessageUpdated` events so sent text never survives removal.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn purge_sent_scheduled(db: &mut PgConnection, workspace: WorkspaceId, messages: &[MessageId]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let rows: Vec<(ScheduledMessageId, MemberId)> = sqlx::query_as(
        "delete from scheduled_messages
          where workspace_id = $1 and status = 'sent' and sent_message_id = any($2)
         returning id, author_id",
    )
    .bind(workspace)
    .bind(messages)
    .fetch_all(&mut *db)
    .await?;
    scrub_scheduled_events(db, workspace, &rows).await
}

/// Deletes `status = 'sent'` scheduled rows in `channel` and scrubs their earlier events before a
/// channel delete.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn purge_sent_scheduled_for_channel(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<()> {
    let rows: Vec<(ScheduledMessageId, MemberId)> = sqlx::query_as(
        "delete from scheduled_messages
          where workspace_id = $1 and channel_id = $2 and status = 'sent'
         returning id, author_id",
    )
    .bind(workspace)
    .bind(channel)
    .fetch_all(&mut *db)
    .await?;
    scrub_scheduled_events(db, workspace, &rows).await
}

/// Scrubs `ScheduledMessageUpdated` events for sent scheduled messages whose posted messages were
/// removed.
async fn scrub_scheduled_events(db: &mut PgConnection, workspace: WorkspaceId, rows: &[(ScheduledMessageId, MemberId)]) -> Result<()> {
    for &(scheduled_id, author_id) in rows {
        sqlx::query(
            "update events
                set payload = '{\"type\":\"redacted\"}'::json,
                    audience = 'member',
                    audience_id = $4,
                    message_id = null
              where workspace_id = $1
                and audience = 'member'
                and audience_id = $2
                and payload->>'type' = 'scheduled_message_updated'
                and payload->'message'->>'id' = $3",
        )
        .bind(workspace)
        .bind(author_id)
        .bind(scheduled_id.to_string())
        .bind(NOBODY_ID)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// Released legal hold cleanup
// -------------------------------------------------------------------------------------------------

/// Deletes up to [`HOLD_PURGE_BATCH`] uncovered rows from `preserved_messages` and
/// `preserved_files` inside `change`, returning counts and unreferenced storage keys to purge after
/// commit.
async fn purge_uncovered_in_change(change: &mut Change, workspace: WorkspaceId) -> Result<(HoldPurgeReport, Vec<String>)> {
    let purged_messages: i64 = sqlx::query_scalar(
        "with victim as (
             select pm.id
               from preserved_messages pm
              where pm.workspace_id = $1
                and not exists (
                    select 1 from legal_holds h
                     where h.workspace_id = pm.workspace_id
                       and h.released_at is null
                       and ((h.target_kind = 'channel' and h.target_id = pm.channel_id)
                         or (h.target_kind = 'member' and h.target_id = pm.author_id))
                )
              order by pm.id
              limit $2
         ),
         removed as (
             delete from preserved_messages where id in (select id from victim) returning 1
         )
         select count(*) from removed",
    )
    .bind(workspace)
    .bind(HOLD_PURGE_BATCH)
    .fetch_one(change.db())
    .await?;

    let removed_files: Vec<(String, Option<String>)> = sqlx::query_as(
        "with victim as (
             select pf.id
               from preserved_files pf
              where pf.workspace_id = $1
                and not exists (
                    select 1 from legal_holds h
                     where h.workspace_id = pf.workspace_id
                       and h.released_at is null
                       and ((h.target_kind = 'channel' and pf.channel_id is not null and h.target_id = pf.channel_id)
                         or (h.target_kind = 'member'
                             and (h.target_id = pf.uploaded_by
                               or (pf.author_id is not null and h.target_id = pf.author_id))))
                )
              order by pf.id
              limit $2
         )
         delete from preserved_files where id in (select id from victim)
         returning storage_key, thumbnail_key",
    )
    .bind(workspace)
    .bind(HOLD_PURGE_BATCH)
    .fetch_all(change.db())
    .await?;

    let purged_files = u64::try_from(removed_files.len()).unwrap_or_default();
    let mut keys = Vec::with_capacity(removed_files.len() * 2);
    for (storage_key, thumbnail_key) in removed_files {
        keys.push(storage_key);
        if let Some(thumb) = thumbnail_key {
            keys.push(thumb);
        }
    }
    let keys = unheld_storage_keys(change.db(), keys).await?;
    let report = HoldPurgeReport { purged_messages: u64::try_from(purged_messages).unwrap_or_default(), purged_files, purged_objects: 0 };
    Ok((report, keys))
}

/// Removes preserved messages and files across all workspaces that are no longer covered by any
/// active legal hold, in small batches per workspace. Safe to run on several servers at once, and
/// stops cleanly between batches while the server is draining.
///
/// # Errors
///
/// When Postgres fails.
pub async fn purge_released_holds_once(app: &App) -> Result<HoldPurgeReport> {
    let mut total = HoldPurgeReport::default();
    let mut skipped: HashSet<WorkspaceId> = HashSet::new();
    loop {
        if app.drain.is_stopping() {
            break;
        }
        let skipped_vec: Vec<WorkspaceId> = skipped.iter().copied().collect();
        let workspaces: Vec<WorkspaceId> = sqlx::query_scalar(
            "select workspace_id from (
                 select distinct pm.workspace_id
                   from preserved_messages pm
                  where not (pm.workspace_id = any($1))
                    and not exists (
                        select 1 from legal_holds h
                         where h.workspace_id = pm.workspace_id
                           and h.released_at is null
                           and ((h.target_kind = 'channel' and h.target_id = pm.channel_id)
                             or (h.target_kind = 'member' and h.target_id = pm.author_id))
                    )
                 union
                 select distinct pf.workspace_id
                   from preserved_files pf
                  where not (pf.workspace_id = any($1))
                    and not exists (
                        select 1 from legal_holds h
                         where h.workspace_id = pf.workspace_id
                           and h.released_at is null
                           and ((h.target_kind = 'channel' and pf.channel_id is not null and h.target_id = pf.channel_id)
                             or (h.target_kind = 'member'
                                 and (h.target_id = pf.uploaded_by
                                   or (pf.author_id is not null and h.target_id = pf.author_id))))
                    )
             ) pending
             order by workspace_id
             limit $2",
        )
        .bind(&skipped_vec)
        .bind(RETENTION_CHANNELS)
        .fetch_all(&app.db)
        .await?;
        if workspaces.is_empty() {
            break;
        }
        let mut progressed = false;
        for workspace in workspaces {
            if app.drain.is_stopping() {
                return Ok(total);
            }
            let Some(mut change) = Change::try_begin(app, workspace).await? else {
                skipped.insert(workspace);
                continue;
            };
            match purge_uncovered_in_change(&mut change, workspace).await {
                Ok((batch, keys)) => {
                    if batch.purged_messages == 0 && batch.purged_files == 0 {
                        change.rollback().await;
                        skipped.insert(workspace);
                        continue;
                    }
                    change.commit().await?;
                    let key_count = u64::try_from(keys.len()).unwrap_or_default();
                    files::purge_keys(app, keys).await;
                    total.purged_messages += batch.purged_messages;
                    total.purged_files += batch.purged_files;
                    total.purged_objects += key_count;
                    progressed = true;
                }
                Err(error) => {
                    change.rollback().await;
                    return Err(error);
                }
            }
        }
        if !progressed {
            break;
        }
    }
    Ok(total)
}

// -------------------------------------------------------------------------------------------------
// Message retention enforcement worker
// -------------------------------------------------------------------------------------------------

/// Candidate expired message row fetched inside a retention batch.
#[derive(Debug, sqlx::FromRow)]
struct ExpiredMessageRow {
    /// Message ID.
    id: MessageId,
    /// Workspace sequence position.
    seq: EventSeq,
    /// Author member ID.
    author_id: MemberId,
    /// Message kind.
    kind: MessageKind,
    /// Message body text.
    text: String,
    /// Interactive blocks attached to the message.
    blocks: Json<Vec<Block>>,
    /// Thread root ID if this is a reply.
    thread_id: Option<MessageId>,
    /// Whether a reply also showed in the channel timeline.
    broadcast: bool,
    /// Whether this message mentioned everyone.
    mentions_everyone: bool,
    /// When the message was posted.
    created_at: jiff_sqlx::Timestamp,
    /// When the message was edited, if ever.
    edited_at: Option<jiff_sqlx::Timestamp>,
    /// When the message was already soft-deleted, if it was.
    deleted_at: Option<jiff_sqlx::Timestamp>,
    /// Forwarded original message ID, if any.
    forwarded_message_id: Option<MessageId>,
    /// Forwarded original channel ID, if any.
    forwarded_channel_id: Option<ChannelId>,
    /// Forwarded original author ID, if any.
    forwarded_author_id: Option<MemberId>,
    /// Forwarded original creation time, if any.
    forwarded_created_at: Option<jiff_sqlx::Timestamp>,
    /// Forwarded original text, if any.
    forwarded_text: Option<String>,
    /// Forwarded original blocks, if any.
    forwarded_blocks: Option<Json<Vec<Block>>>,
    /// Whether this top-level root still has at least one non-deleted reply newer than the cutoff.
    has_live_newer_reply: bool,
}

/// Follower row collected before a hard-deleted thread root cascades `thread_follows`.
#[derive(Debug, sqlx::FromRow)]
struct PurgedThreadFollower {
    /// Member following the thread.
    member_id: MemberId,
    /// Thread root ID being removed.
    thread_id: MessageId,
    /// Follower's previous read cursor.
    last_read: EventSeq,
    /// Follower's workspace role, used to compute `unread_threads`.
    role: Role,
}

/// Updated reminder row together with its owner for private notification.
#[derive(Debug, sqlx::FromRow)]
struct ClearedReminderRow {
    /// Reminder ID.
    id: ReminderId,
    /// Reminder body text.
    text: String,
    /// When this reminder becomes due.
    due_at: jiff_sqlx::Timestamp,
    /// When the due event fired, if it has.
    fired_at: Option<jiff_sqlx::Timestamp>,
    /// When the member completed it, if they have.
    completed_at: Option<jiff_sqlx::Timestamp>,
    /// When it was created.
    created_at: jiff_sqlx::Timestamp,
    /// When it last changed.
    updated_at: jiff_sqlx::Timestamp,
    /// Owner of the reminder.
    member_id: MemberId,
}

/// Member channel membership refreshed after retention removes unread messages or mentions.
#[derive(Debug, sqlx::FromRow)]
struct RefreshedMembershipRow {
    /// Affected member ID.
    member_id: MemberId,
    /// Member's read cursor in the channel.
    last_read: EventSeq,
    /// Fresh unread mention count after purging expired rows.
    mentions: i64,
    /// Whether the member muted the channel.
    muted: bool,
    /// Whether the member starred the channel.
    starred: bool,
    /// Per-channel notification level override.
    notify_level: ChannelLevel,
    /// Whether `@channel`/`@here`/`@everyone` notify this member here.
    notify_everyone: bool,
}

/// Runs message retention across all workspaces with active retention rules, in small batches per
/// channel so no workspace lock is held for long. Safe to run on several servers at once, and
/// stops cleanly between batches while the server is draining.
///
/// # Errors
///
/// When Postgres fails.
pub async fn enforce_retention_once(app: &App) -> Result<RetentionReport> {
    let mut backoff = WorkspaceBackoff::default();
    let (report, _) = enforce_retention_pass(app, &mut backoff).await?;
    Ok(report)
}

/// Inner implementation of [`enforce_retention_once`] that shares `backoff` across worker ticks
/// and reports whether any workspace failed during the pass so metrics record failures accurately.
async fn enforce_retention_pass(app: &App, backoff: &mut WorkspaceBackoff) -> Result<(RetentionReport, bool)> {
    let mut total = RetentionReport::default();
    let mut busy_workspaces: HashSet<WorkspaceId> = HashSet::new();
    let mut had_failure = false;

    loop {
        if app.drain.is_stopping() {
            break;
        }
        let now = pg_timestamp(app.now())?;
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let mut skipped: Vec<WorkspaceId> = backoff.skipped(now);
        skipped.extend(busy_workspaces.iter().copied());

        let candidates: Vec<(WorkspaceId, ChannelId)> = sqlx::query_as(
            "select c.workspace_id, c.id
               from channels c
               join workspaces w on w.id = c.workspace_id
              where (c.retention_days > 0 or (c.retention_days is null and w.message_retention_days is not null))
                and not (c.workspace_id = any($1))
                and exists (
                    select 1 from messages m
                     where m.channel_id = c.id
                       and m.created_at <= $2 - make_interval(
                               days => case when c.retention_days > 0 then c.retention_days else w.message_retention_days end
                           )
                       and (
                           m.thread_id is not null
                           or m.deleted_at is null
                           or not exists (
                               select 1 from messages r
                                where r.thread_id = m.id
                                  and r.deleted_at is null
                                  and r.created_at > $2 - make_interval(
                                          days => case when c.retention_days > 0 then c.retention_days else w.message_retention_days end
                                      )
                           )
                       )
                )
              order by c.workspace_id, c.id
              limit $3",
        )
        .bind(&skipped)
        .bind(now_sql)
        .bind(RETENTION_CHANNELS)
        .fetch_all(&app.db)
        .await?;

        if candidates.is_empty() {
            break;
        }

        let mut progressed = false;
        for (workspace, channel_id) in candidates {
            if app.drain.is_stopping() {
                return Ok((total, had_failure));
            }
            if busy_workspaces.contains(&workspace) {
                continue;
            }
            match enforce_retention_channel(app, workspace, channel_id, now).await {
                Ok(ChannelRetentionOutcome::Busy) => {
                    busy_workspaces.insert(workspace);
                }
                Ok(ChannelRetentionOutcome::Empty) => {
                    backoff.record_success(workspace);
                }
                Ok(ChannelRetentionOutcome::Processed(batch)) => {
                    backoff.record_success(workspace);
                    total.purged_messages += batch.purged_messages;
                    total.tombstoned_roots += batch.tombstoned_roots;
                    total.preserved_messages += batch.preserved_messages;
                    total.purged_objects += batch.purged_objects;
                    progressed = true;
                }
                Err(error) => {
                    if app.db.is_closed() {
                        return Err(error);
                    }
                    tracing::warn!(%workspace, %channel_id, %error, "couldn't enforce message retention");
                    backoff.record_failure(workspace, app.now());
                    had_failure = true;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    Ok((total, had_failure))
}

/// Outcome of attempting one retention batch on a channel.
enum ChannelRetentionOutcome {
    /// Another transaction held the workspace lock.
    Busy,
    /// No expired messages remained when the lock was acquired.
    Empty,
    /// A batch of expired messages was processed and committed.
    Processed(RetentionReport),
}

/// Acquires `workspace` without blocking and removes up to [`RETENTION_BATCH`] expired messages in
/// `channel_id`.
async fn enforce_retention_channel(
    app: &App,
    workspace: WorkspaceId,
    channel_id: ChannelId,
    now: Timestamp,
) -> Result<ChannelRetentionOutcome> {
    let Some(mut change) = Change::try_begin(app, workspace).await? else {
        return Ok(ChannelRetentionOutcome::Busy);
    };
    match enforce_retention_in_change(&mut change, workspace, channel_id, now).await {
        Ok(None) => {
            change.rollback().await;
            Ok(ChannelRetentionOutcome::Empty)
        }
        Ok(Some((mut report, keys))) => {
            change.commit().await?;
            let count = u64::try_from(keys.len()).unwrap_or_default();
            files::purge_keys(app, keys).await;
            report.purged_objects = count;
            Ok(ChannelRetentionOutcome::Processed(report))
        }
        Err(error) => {
            change.rollback().await;
            Err(error)
        }
    }
}

/// Processes one bounded batch of expired messages in `channel_id` inside `change`.
#[expect(clippy::too_many_lines, reason = "keeps the atomic retention transaction steps linear and easy to audit")]
async fn enforce_retention_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    channel_id: ChannelId,
    now: Timestamp,
) -> Result<Option<(RetentionReport, Vec<String>)>> {
    // Re-read the channel's effective retention and kind under the workspace lock.
    let policy_row: Option<(ChannelKind, EventSeq, Option<i32>)> = sqlx::query_as(
        "select c.kind, c.last_seq,
                case
                    when c.retention_days = 0 then null
                    when c.retention_days is not null then c.retention_days
                    else w.message_retention_days
                end
           from channels c
           join workspaces w on w.id = c.workspace_id
          where c.id = $1 and c.workspace_id = $2",
    )
    .bind(channel_id)
    .bind(workspace)
    .fetch_optional(change.db())
    .await?;
    let Some((channel_kind, old_last_seq, Some(days))) = policy_row else {
        return Ok(None);
    };
    if days <= 0 {
        return Ok(None);
    }

    let cutoff = now
        .checked_sub(SignedDuration::from_hours(i64::from(days) * 24))
        .map_err(|_| anyhow::anyhow!("retention cutoff overflowed for {days} days"))?;
    let cutoff_sql = jiff_sqlx::Timestamp::from(cutoff);
    let now_sql = jiff_sqlx::Timestamp::from(now);

    // Order replies before roots so expired replies are removed before their parent root, avoiding
    // unnecessary tombstoning when an entire thread has expired.
    let candidates: Vec<ExpiredMessageRow> = sqlx::query_as(
        "select m.id, m.seq, m.author_id, m.kind, m.text, m.blocks, m.thread_id, m.broadcast, m.mentions_everyone,
                m.created_at, m.edited_at, m.deleted_at,
                m.forwarded_message_id, m.forwarded_channel_id, m.forwarded_author_id, m.forwarded_created_at, m.forwarded_text, m.forwarded_blocks,
                (m.thread_id is null and exists (
                    select 1 from messages r
                     where r.thread_id = m.id
                       and r.deleted_at is null
                       and r.created_at > $2
                )) as has_live_newer_reply
           from messages m
          where m.channel_id = $1
            and m.created_at <= $2
            and (
                m.thread_id is not null
                or m.deleted_at is null
                or not exists (
                    select 1 from messages r
                     where r.thread_id = m.id
                       and r.deleted_at is null
                       and r.created_at > $2
                )
            )
          order by (m.thread_id is null) asc, m.created_at asc, m.id asc
          limit $3",
    )
    .bind(channel_id)
    .bind(cutoff_sql)
    .bind(RETENTION_BATCH)
    .fetch_all(change.db())
    .await?;
    if candidates.is_empty() {
        return Ok(None);
    }

    let mut hard_delete: Vec<&ExpiredMessageRow> = Vec::new();
    let mut tombstone: Vec<&ExpiredMessageRow> = Vec::new();
    for row in &candidates {
        if row.has_live_newer_reply {
            if row.deleted_at.is_none() {
                tombstone.push(row);
            }
        } else {
            hard_delete.push(row);
        }
    }

    // Never hard-delete a thread root if any child reply is NOT in `hard_delete` (for example,
    // when a very large thread spans multiple batches); keep it as a tombstone until its replies go.
    let initial_hard_ids: Vec<MessageId> = hard_delete.iter().map(|r| r.id).collect();
    let roots_with_remaining_children: HashSet<MessageId> = if initial_hard_ids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar(
            "select distinct r.thread_id
               from messages r
              where r.thread_id = any($1)
                and not (r.id = any($1))",
        )
        .bind(&initial_hard_ids)
        .fetch_all(change.db())
        .await?
        .into_iter()
        .collect()
    };
    if !roots_with_remaining_children.is_empty() {
        let mut kept_hard = Vec::with_capacity(hard_delete.len());
        for row in hard_delete {
            if row.thread_id.is_none() && roots_with_remaining_children.contains(&row.id) {
                if row.deleted_at.is_none() {
                    tombstone.push(row);
                }
            } else {
                kept_hard.push(row);
            }
        }
        hard_delete = kept_hard;
    }

    if hard_delete.is_empty() && tombstone.is_empty() {
        return Ok(None);
    }

    let hard_ids: Vec<MessageId> = hard_delete.iter().map(|r| r.id).collect();
    let tombstone_ids: Vec<MessageId> = tombstone.iter().map(|r| r.id).collect();
    let mut all_ids: Vec<MessageId> = Vec::with_capacity(hard_ids.len() + tombstone_ids.len());
    all_ids.extend_from_slice(&hard_ids);
    all_ids.extend_from_slice(&tombstone_ids);

    // 1. Legal hold preservation before modifying or deleting any content or files.
    let channel_held: bool = sqlx::query_scalar(
        "select exists(
             select 1 from legal_holds
              where workspace_id = $1 and released_at is null and target_kind = 'channel' and target_id = $2
         )",
    )
    .bind(workspace)
    .bind(channel_id)
    .fetch_one(change.db())
    .await?;
    let held_members: HashSet<MemberId> = if channel_held {
        HashSet::new()
    } else {
        sqlx::query_scalar(
            "select target_id from legal_holds
              where workspace_id = $1 and released_at is null and target_kind = 'member'",
        )
        .bind(workspace)
        .fetch_all(change.db())
        .await?
        .into_iter()
        .collect()
    };

    let mut preserved_msg_count = 0u64;
    let mut held_msg_ids: Vec<MessageId> = Vec::new();
    for row in hard_delete.iter().chain(tombstone.iter()) {
        let is_held = channel_held || held_members.contains(&row.author_id);
        if is_held {
            held_msg_ids.push(row.id);
        }
        if is_held && row.deleted_at.is_none() {
            sqlx::query(
                "insert into preserved_messages (
                     id, workspace_id, message_id, channel_id, author_id, seq, kind, text, blocks, thread_id, broadcast,
                     forwarded_message_id, forwarded_channel_id, forwarded_author_id, forwarded_created_at, forwarded_text, forwarded_blocks,
                     message_created_at, message_edited_at, reason, captured_at
                 )
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, 'expired', $20)",
            )
            .bind(PreservedMessageId::new())
            .bind(workspace)
            .bind(row.id)
            .bind(channel_id)
            .bind(row.author_id)
            .bind(row.seq)
            .bind(row.kind)
            .bind(&row.text)
            .bind(Json(&row.blocks.0))
            .bind(row.thread_id)
            .bind(row.broadcast)
            .bind(row.forwarded_message_id)
            .bind(row.forwarded_channel_id)
            .bind(row.forwarded_author_id)
            .bind(row.forwarded_created_at)
            .bind(row.forwarded_text.as_deref())
            .bind(row.forwarded_blocks.as_ref().map(|b| Json(&b.0)))
            .bind(row.created_at)
            .bind(row.edited_at)
            .bind(now_sql)
            .execute(change.db())
            .await?;
            preserved_msg_count += 1;
        }
    }

    // Preserve directly attached files covered by a hold (channel, message author, or uploader)
    // before touching `files`, so `files_queue_deletions` keeps their bytes alive.
    let direct_held_files: Vec<FileId> = sqlx::query_scalar(
        "select f.id
           from files f
          where f.message_id = any($1)
            and ($2 or f.message_id = any($3) or f.uploaded_by = any($4))",
    )
    .bind(&all_ids)
    .bind(channel_held)
    .bind(&held_msg_ids)
    .bind(held_members.iter().copied().collect::<Vec<_>>())
    .fetch_all(change.db())
    .await?;
    if !direct_held_files.is_empty() {
        let snapshot_ids: Vec<PreservedFileId> = (0..direct_held_files.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, f.message_id, $3, m.author_id, f.uploaded_by,
                    f.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'expired', $4
               from unnest($1::uuid[], $2::uuid[]) as batch(file_id, snapshot_id)
               join files f on f.id = batch.file_id
               left join messages m on m.id = f.message_id",
        )
        .bind(&direct_held_files)
        .bind(&snapshot_ids)
        .bind(channel_id)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    let fwd_held_pairs: Vec<(MessageId, FileId)> = sqlx::query_as(
        "select ff.message_id, ff.file_id
           from forwarded_files ff
           join files f on f.id = ff.file_id
          where ff.message_id = any($1)
            and ($2 or ff.message_id = any($3) or f.uploaded_by = any($4))",
    )
    .bind(&all_ids)
    .bind(channel_held)
    .bind(&held_msg_ids)
    .bind(held_members.iter().copied().collect::<Vec<_>>())
    .fetch_all(change.db())
    .await?;
    if !fwd_held_pairs.is_empty() {
        let (msg_col, file_col): (Vec<MessageId>, Vec<FileId>) = fwd_held_pairs.into_iter().unzip();
        let snapshot_ids: Vec<PreservedFileId> = (0..msg_col.len()).map(|_| PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, ff.message_id, $4, m.author_id, f.uploaded_by,
                    ff.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'expired', $5
               from unnest($1::uuid[], $2::uuid[], $3::uuid[]) as batch(message_id, file_id, snapshot_id)
               join forwarded_files ff on ff.message_id = batch.message_id and ff.file_id = batch.file_id
               join messages m on m.id = ff.message_id
               join files f on f.id = ff.file_id",
        )
        .bind(&msg_col)
        .bind(&file_col)
        .bind(&snapshot_ids)
        .bind(channel_id)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }

    // Canvas edits can grant file access outside the workspace lock. Lock the files first, so the
    // statements below see each grant before they remove any bytes.
    sqlx::query(
        "select id from files
          where message_id = any($1)
             or id in (select file_id from forwarded_files where message_id = any($1))
             or id in (select file_id from message_block_files where message_id = any($1))
          order by id for update",
    )
    .bind(&all_ids)
    .execute(change.db())
    .await?;

    // 2. Files, block images & forwarded files: remove forward and block links first so files
    //    shared only inside this batch are deleted, while files still referenced by another kept
    //    message stay intact.
    let mut released_forwards: Vec<FileId> = sqlx::query_scalar("delete from forwarded_files where message_id = any($1) returning file_id")
        .bind(&all_ids)
        .fetch_all(change.db())
        .await?;
    released_forwards.extend(crate::apps::blocks::clear_for_messages(change.db(), &all_ids).await?);

    sqlx::query(
        "update files f
            set message_id = null, channel_id = null, position = null
          where f.message_id = any($1)
            and (
                exists (select 1 from forwarded_files ff where ff.file_id = f.id)
                or exists (select 1 from list_item_values v where v.file_id = f.id)
                or exists (select 1 from canvas_files cf where cf.file_id = f.id)
                or exists (select 1 from message_block_files mbf where mbf.file_id = f.id)
                or exists (select 1 from scheduled_message_files smf where smf.file_id = f.id)
                or exists (select 1 from workspaces w where w.icon_file_id = f.id)
            )",
    )
    .bind(&all_ids)
    .execute(change.db())
    .await?;

    let mut removed_files: Vec<(String, Option<String>)> =
        sqlx::query_as("delete from files where message_id = any($1) returning storage_key, thumbnail_key")
            .bind(&all_ids)
            .fetch_all(change.db())
            .await?;

    if !released_forwards.is_empty() {
        let orphaned: Vec<(String, Option<String>)> = sqlx::query_as(
            "delete from files f
              where f.id = any($1)
                and f.message_id is null
                and not exists (select 1 from forwarded_files ff where ff.file_id = f.id)
                and not exists (select 1 from list_item_values v where v.file_id = f.id)
                and not exists (select 1 from canvas_files cf where cf.file_id = f.id)
                and not exists (select 1 from message_block_files mbf where mbf.file_id = f.id)
                and not exists (select 1 from scheduled_message_files smf where smf.file_id = f.id)
                and not exists (select 1 from workspaces w where w.icon_file_id = f.id)
             returning storage_key, thumbnail_key",
        )
        .bind(&released_forwards)
        .fetch_all(change.db())
        .await?;
        removed_files.extend(orphaned);
    }

    let mut keys = Vec::with_capacity(removed_files.len() * 2);
    for (storage_key, thumb_key) in removed_files {
        keys.push(storage_key);
        if let Some(thumb) = thumb_key {
            keys.push(thumb);
        }
    }
    let keys = unheld_storage_keys(change.db(), keys).await?;

    // 3. Collect affected mentions and thread followers before deleting rows.
    let mentioned_members: Vec<MemberId> =
        sqlx::query_scalar("select distinct member_id from mentions where message_id = any($1) order by member_id")
            .bind(&all_ids)
            .fetch_all(change.db())
            .await?;
    let had_everyone = hard_delete.iter().chain(tombstone.iter()).any(|r| r.mentions_everyone);
    let max_purged_seq = hard_delete.iter().chain(tombstone.iter()).map(|r| r.seq).max().unwrap_or(EventSeq::ZERO);

    let hard_set: HashSet<MessageId> = hard_ids.iter().copied().collect();
    let hard_root_ids: Vec<MessageId> = hard_delete.iter().filter(|r| r.thread_id.is_none()).map(|r| r.id).collect();
    let purged_root_followers: Vec<PurgedThreadFollower> = if hard_root_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "select tf.member_id, tf.thread_id, tf.last_read, m.role
               from thread_follows tf
               join members m on m.id = tf.member_id
               join channels c on c.id = tf.channel_id
              where tf.thread_id = any($1)
                and tf.following
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $2)
                and (
                    (c.kind = 'public' and m.role <> 'guest' and not m.is_bot)
                    or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                )
              order by tf.member_id, tf.thread_id",
        )
        .bind(&hard_root_ids)
        .bind(now_sql)
        .fetch_all(change.db())
        .await?
    };

    let mut surviving_roots: Vec<MessageId> = hard_delete
        .iter()
        .filter_map(|r| r.thread_id)
        .filter(|root| !hard_set.contains(root))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    surviving_roots.sort_unstable();

    // 4. Remove pins, saved items, reminder links, sent scheduled messages, mentions, reactions, previews.
    let mut unpinned: Vec<MessageId> = sqlx::query_scalar("delete from pins where message_id = any($1) returning message_id")
        .bind(&all_ids)
        .fetch_all(change.db())
        .await?;
    unpinned.sort_unstable();
    let removed_saved: Vec<(MemberId, MessageId)> =
        sqlx::query_as("delete from saved_items where workspace_id = $1 and message_id = any($2) returning member_id, message_id")
            .bind(workspace)
            .bind(&all_ids)
            .fetch_all(change.db())
            .await?;
    let cleared_reminders: Vec<ClearedReminderRow> = sqlx::query_as(
        "update reminders
            set channel_id = null, message_id = null, updated_at = $3
          where workspace_id = $1 and message_id = any($2)
         returning id, text, due_at, fired_at, completed_at, created_at, updated_at, member_id",
    )
    .bind(workspace)
    .bind(&all_ids)
    .bind(now_sql)
    .fetch_all(change.db())
    .await?;
    purge_sent_scheduled(change.db(), workspace, &all_ids).await?;

    let activity_members = activity::take_purged(change.db(), channel_id, &all_ids).await?;
    sqlx::query("delete from mentions where message_id = any($1)").bind(&all_ids).execute(change.db()).await?;
    sqlx::query("delete from reactions where message_id = any($1)").bind(&all_ids).execute(change.db()).await?;
    for &id in &all_ids {
        links::clear_on_delete(change, id).await?;
    }

    // 5. Scrub prior events for these messages BEFORE logging new removal/tombstone events.
    // Tombstoned roots keep their kept-thread placeholder on reconnect because steps 8 and 9 log a
    // fresh `MessageUpdated` carrying the empty tombstone (`deleted: true`, empty text, and the
    // reply summary); clients recreate the empty root from that update during catch-up instead of
    // forcing a full `workspaces.boot` reload across large workspaces.
    scrub_message_events(change.db(), workspace, &all_ids).await?;

    // 6. Tombstone roots with surviving newer replies; hard-delete all other expired rows.
    if !tombstone_ids.is_empty() {
        sqlx::query(
            "update messages
                set text = '',
                    blocks = '[]'::jsonb,
                    forwarded_message_id = null,
                    forwarded_channel_id = null,
                    forwarded_author_id = null,
                    forwarded_created_at = null,
                    forwarded_text = null,
                    forwarded_blocks = null,
                    mentions_everyone = false,
                    has_link = false,
                    deleted_at = $2
              where id = any($1)",
        )
        .bind(&tombstone_ids)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }
    if !hard_ids.is_empty() {
        // Delete replies before roots so self-referencing FKs never trigger redundant cascades.
        let hard_replies: Vec<MessageId> = hard_delete.iter().filter(|r| r.thread_id.is_some()).map(|r| r.id).collect();
        if !hard_replies.is_empty() {
            sqlx::query("delete from messages where id = any($1)").bind(&hard_replies).execute(change.db()).await?;
        }
        if !hard_root_ids.is_empty() {
            sqlx::query("delete from messages where id = any($1)").bind(&hard_root_ids).execute(change.db()).await?;
        }
    }

    // 7. Recompute `channels.last_seq` from remaining visible non-deleted text messages.
    // Clamp to zero so channels with only negative-seq imported messages stay non-negative.
    let new_last_seq: EventSeq = sqlx::query_scalar(
        "update channels
            set last_seq = greatest(
                coalesce(
                    (select max(seq) from messages
                      where channel_id = $1
                        and kind in ('text', 'action')
                        and deleted_at is null
                        and (thread_id is null or broadcast)),
                    0
                ),
                0
            )
          where id = $1
         returning last_seq",
    )
    .bind(channel_id)
    .fetch_one(change.db())
    .await?;

    // 8. Recompute thread summaries for surviving roots whose replies were removed.
    let mut logged_roots: HashSet<MessageId> = HashSet::new();
    for root in &surviving_roots {
        sqlx::query(
            "update messages set (reply_count, last_reply_seq, last_reply_at) =
                (select count(*), max(seq), max(created_at) from messages where thread_id = $1 and deleted_at is null)
              where id = $1",
        )
        .bind(root)
        .execute(change.db())
        .await?;
        let message = messages::fetch(change.db(), *root).await?;
        change.log(Audience::Channel(channel_id), &Event::MessageUpdated { message }).await?;
        logged_roots.insert(*root);
    }

    // 9. Emit events so open clients drop purged messages, tombstones, pins, saved items and stale unreads.
    for msg_id in unpinned {
        change.log(Audience::Channel(channel_id), &Event::PinRemoved { channel: channel_id, message: msg_id }).await?;
    }
    for (member_id, msg_id) in removed_saved {
        change.log(Audience::Member(member_id), &Event::SavedItemRemoved { message: msg_id }).await?;
    }
    for rem in cleared_reminders {
        let reminder = Reminder {
            id: rem.id,
            text: rem.text,
            channel: None,
            message: None,
            due_at: rem.due_at.to_jiff(),
            fired_at: rem.fired_at.map(|t| t.to_jiff()),
            completed_at: rem.completed_at.map(|t| t.to_jiff()),
            created_at: rem.created_at.to_jiff(),
            updated_at: rem.updated_at.to_jiff(),
        };
        change.log(Audience::Member(rem.member_id), &Event::ReminderUpdated { reminder }).await?;
    }
    for &root in &tombstone_ids {
        if logged_roots.insert(root) {
            let message = messages::fetch(change.db(), root).await?;
            change.log(Audience::Channel(channel_id), &Event::MessageUpdated { message }).await?;
        }
    }
    if !hard_ids.is_empty() {
        change
            .log(
                Audience::Channel(channel_id),
                &Event::MessagesPurged { channel: channel_id, messages: hard_ids.clone(), last_seq: new_last_seq },
            )
            .await?;
    } else if new_last_seq != old_last_seq {
        let updated_channel = channels::fetch(change.db(), channel_id).await?;
        announce(change, updated_channel).await?;
    }

    // Refresh unread mention counts for members who had not read past the removed messages.
    let refresh_all_unread = channel_kind.is_direct() || had_everyone;
    if refresh_all_unread || !mentioned_members.is_empty() {
        let rows: Vec<RefreshedMembershipRow> = if refresh_all_unread {
            sqlx::query_as(
                "select cm.member_id, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                        unread_mentions(cm.channel_id, cm.member_id, cm.last_read) as mentions
                   from channel_members cm
                  where cm.channel_id = $1 and cm.last_read < $2
                  order by cm.member_id",
            )
            .bind(channel_id)
            .bind(max_purged_seq)
            .fetch_all(change.db())
            .await?
        } else {
            sqlx::query_as(
                "select cm.member_id, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                        unread_mentions(cm.channel_id, cm.member_id, cm.last_read) as mentions
                   from channel_members cm
                  where cm.channel_id = $1 and cm.last_read < $2 and cm.member_id = any($3)
                  order by cm.member_id",
            )
            .bind(channel_id)
            .bind(max_purged_seq)
            .bind(&mentioned_members)
            .fetch_all(change.db())
            .await?
        };
        for row in rows {
            let membership = Membership {
                last_read: row.last_read,
                mentions: row.mentions,
                muted: row.muted,
                starred: row.starred,
                notifications: ChannelOverride { level: row.notify_level, mention_everyone: row.notify_everyone },
            };
            change.log(Audience::Member(row.member_id), &Event::MembershipUpdated { channel: channel_id, membership }).await?;
        }
    }

    // Refresh thread state for followers of purged roots, surviving roots with purged replies,
    // and tombstoned roots whose text was cleared while newer replies remain.
    for follower in purged_root_followers {
        let unread_threads = threads::unread_count(change.db(), workspace, follower.member_id, follower.role > Role::Guest).await?;
        let state = ThreadState { following: false, last_read: follower.last_read, unread: 0, has_mention: false };
        change
            .log(
                Audience::Member(follower.member_id),
                &Event::ThreadUpdated { channel: channel_id, thread: follower.thread_id, state, unread_threads },
            )
            .await?;
    }
    let surviving_roots_set: HashSet<MessageId> = surviving_roots.iter().copied().collect();
    let mut affected_roots: Vec<MessageId> =
        surviving_roots.iter().chain(tombstone_ids.iter()).copied().collect::<HashSet<_>>().into_iter().collect();
    affected_roots.sort_unstable();
    for root in affected_roots {
        let had_purged_replies = surviving_roots_set.contains(&root);
        // Unjoined regular followers in public channels do not receive channel-scoped
        // `MessageUpdated` or `MessagesPurged` events, so notify every one of them whenever the
        // root or any reply changed—even when nothing is unread—so their client drops expired
        // preview text immediately. Joined followers already receive the channel events and only
        // need `ThreadUpdated` when purged replies could change their unread count or mentions.
        let followers: Vec<(MemberId, EventSeq, Role)> = sqlx::query_as(
            "select tf.member_id, tf.last_read, m.role
               from thread_follows tf
               join members m on m.id = tf.member_id
               join channels c on c.id = tf.channel_id
              where tf.thread_id = $1
                and tf.following
                and m.deactivated_at is null
                and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
                and (
                    (
                        c.kind = 'public'
                        and m.role <> 'guest'
                        and not m.is_bot
                        and not exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                    )
                    or (
                        $4
                        and tf.last_read < $2
                        and exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = tf.member_id)
                    )
                )
              order by tf.member_id",
        )
        .bind(root)
        .bind(max_purged_seq)
        .bind(now_sql)
        .bind(had_purged_replies)
        .fetch_all(change.db())
        .await?;
        for (member_id, last_read, role) in followers {
            threads::log_state_change(change, workspace, channel_id, root, member_id, role, last_read).await?;
        }
    }
    activity::notify_members(change, workspace, &activity_members, now).await?;

    let report = RetentionReport {
        purged_messages: u64::try_from(hard_ids.len()).unwrap_or_default(),
        tombstoned_roots: u64::try_from(tombstone_ids.len()).unwrap_or_default(),
        preserved_messages: preserved_msg_count,
        purged_objects: 0,
    };
    Ok(Some((report, keys)))
}

/// Periodically enforces message retention and cleans up any remaining released legal hold backlog,
/// stopping cleanly between batches when the server drains.
pub(crate) async fn run_retention_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut ticks = time::interval(app.compliance.retention_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut retention_backoff = WorkspaceBackoff::default();
    // Avoid running heavy scans on the very first millisecond of server boot.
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
        let retention_span = tracing::info_span!("worker.run", worker = Worker::MessageRetention.as_str());
        match enforce_retention_pass(&app, &mut retention_backoff).instrument(retention_span).await {
            Ok((_, had_failure)) => app.metrics.record_worker_run(Worker::MessageRetention, !had_failure),
            Err(error) => {
                if app.db.is_closed() {
                    return;
                }
                app.metrics.record_worker_run(Worker::MessageRetention, false);
                tracing::warn!(%error, "message retention pass failed");
            }
        }
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        let holds_span = tracing::info_span!("worker.run", worker = Worker::ReleasedHolds.as_str());
        match purge_released_holds_once(&app).instrument(holds_span).await {
            Ok(_) => app.metrics.record_worker_run(Worker::ReleasedHolds, true),
            Err(error) => {
                if app.db.is_closed() {
                    return;
                }
                app.metrics.record_worker_run(Worker::ReleasedHolds, false);
                tracing::warn!(%error, "released legal hold cleanup failed");
            }
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Prefix-only event log trimming
// -------------------------------------------------------------------------------------------------

/// Maps a [`WorkspaceId`] into a stable 32-bit advisory lock key paired with
/// [`TRIM_LOCK_NAMESPACE`].
fn workspace_lock_key(id: WorkspaceId) -> i32 {
    let bytes = id.0.as_bytes();
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut acc = 0u32;
    for chunk in chunks {
        acc ^= u32::from_be_bytes(*chunk);
    }
    i32::from_ne_bytes(acc.to_ne_bytes())
}

/// Removes events older than [`ComplianceOptions::event_log_ttl`] in bounded batches per workspace,
/// deleting only a contiguous prefix of `seq`s strictly before the earliest kept event so no gap
/// can ever form.
///
/// Safe to run on several servers at once: each workspace transaction acquires a non-blocking
/// transaction-scoped advisory lock (`pg_try_advisory_xact_lock`) without blocking live workspace
/// [`Change`] writes, and stops cleanly between batches while the server is draining.
///
/// # Errors
///
/// When Postgres fails.
pub async fn trim_events_once(app: &App) -> Result<TrimReport> {
    let now = pg_timestamp(app.now())?;
    let ttl = SignedDuration::try_from(app.compliance.event_log_ttl).map_err(|_| anyhow::anyhow!("event_log_ttl is out of range"))?;
    let cutoff = now.checked_sub(ttl).map_err(|_| anyhow::anyhow!("event trim cutoff overflowed"))?;
    let cutoff_sql = jiff_sqlx::Timestamp::from(cutoff);
    let app_events_age =
        SignedDuration::try_from(app.app_events.max_delivery_age()).map_err(|_| anyhow::anyhow!("max_delivery_age is out of range"))?;
    let app_events_cutoff = now.checked_sub(app_events_age).map_err(|_| anyhow::anyhow!("app events trim cutoff overflowed"))?;
    let app_events_cutoff_sql = jiff_sqlx::Timestamp::from(app_events_cutoff);

    // Indexed lookup on `events_age (created_at)` measures how overdue the oldest trimmable event is
    // without adding database load to Prometheus scrapes.
    let oldest_due_secs: Option<f64> =
        sqlx::query_scalar("select extract(epoch from ($1::timestamptz - min(created_at)))::float8 from events where created_at <= $1")
            .bind(cutoff_sql)
            .fetch_one(&app.db)
            .await?;
    let due_age = oldest_due_secs.filter(|s| s.is_finite() && *s > 0.0).map(Duration::from_secs_f64).unwrap_or(Duration::ZERO);
    app.metrics.set_worker_oldest_due_age(Worker::EventLogTrim, due_age);

    let mut report = TrimReport::default();
    let mut done_workspaces: HashSet<WorkspaceId> = HashSet::new();

    loop {
        if app.drain.is_stopping() {
            break;
        }
        let done_vec: Vec<WorkspaceId> = done_workspaces.iter().copied().collect();
        let workspaces: Vec<WorkspaceId> = sqlx::query_scalar(
            "select distinct workspace_id
               from events
              where created_at <= $1
                and not (workspace_id = any($2))
              limit $3",
        )
        .bind(cutoff_sql)
        .bind(&done_vec)
        .bind(EVENT_TRIM_WORKSPACES)
        .fetch_all(&app.db)
        .await?;
        if workspaces.is_empty() {
            break;
        }

        let mut progressed = false;
        for workspace in workspaces {
            if app.drain.is_stopping() {
                return Ok(report);
            }
            let trimmed = trim_workspace_batch(app, workspace, cutoff_sql, app_events_cutoff_sql).await?;
            if trimmed == 0 {
                done_workspaces.insert(workspace);
            } else {
                report.trimmed_events += trimmed;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }

    Ok(report)
}

/// Trims up to [`EVENT_TRIM_BATCH`] oldest contiguous prefix events for one workspace.
///
/// Preserves events within `app_events_cutoff_sql` that an active (unpaused, enabled) app event
/// subscription has not yet ingested or finished delivering, while dead, paused, or disabled
/// subscriptions and events past `app_events_cutoff_sql` never block trimming.
///
/// Returns `0` when another server holds the workspace's trim lock or no prefix events are older
/// than `cutoff_sql`.
async fn trim_workspace_batch(
    app: &App,
    workspace: WorkspaceId,
    cutoff_sql: jiff_sqlx::Timestamp,
    app_events_cutoff_sql: jiff_sqlx::Timestamp,
) -> Result<u64> {
    let mut tx = app.begin_db().await?;
    let acquired: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1, $2)")
        .bind(TRIM_LOCK_NAMESPACE)
        .bind(workspace_lock_key(workspace))
        .fetch_one(&mut *tx)
        .await?;
    if !acquired {
        tx.rollback().await?;
        return Ok(0);
    }

    // Only delete events strictly before the smallest `seq` that must stay:
    // 1. Any event still inside the workspace's event-log TTL window (`created_at > cutoff_sql`).
    // 2. Any event inside the app-events max delivery age (`created_at > app_events_cutoff_sql`)
    //    that an active (unpaused, enabled) subscription has not ingested past (`seq > cursor_seq`)
    //    or still has a pending outbox row for.
    // Paused subscriptions, disabled apps, and events older than `app_events_cutoff_sql` never hold
    // back trimming. Deleting only `seq < keep_from` keeps `events` a contiguous suffix with no gaps.
    let removed: i64 = sqlx::query_scalar(
        "with ttl_boundary as (
             select min(seq) as keep_from
               from events
              where workspace_id = $1
                and created_at > $2
         ),
         active_sub_cursor as (
             select min(s.cursor_seq) as min_cursor
               from app_event_subscriptions s
               join apps a on a.id = s.app_id
              where s.workspace_id = $1
                and s.paused_at is null
                and a.disabled_at is null
         ),
         cursor_boundary as (
             select min(e.seq) as keep_from
               from events e
              where e.workspace_id = $1
                and e.created_at > $4
                and (select min_cursor from active_sub_cursor) is not null
                and e.seq > (select min_cursor from active_sub_cursor)
         ),
         delivery_boundary as (
             select min(d.event_seq) as keep_from
               from app_event_deliveries d
               join app_event_subscriptions s on s.app_id = d.app_id
               join apps a on a.id = s.app_id
              where d.workspace_id = $1
                and d.event_created_at > $4
                and s.paused_at is null
                and a.disabled_at is null
         ),
         boundary as (
             select least(
                 (select keep_from from ttl_boundary),
                 (select keep_from from cursor_boundary),
                 (select keep_from from delivery_boundary)
             ) as keep_from
         ),
         victim as (
             select workspace_id, seq
               from events
              where workspace_id = $1
                and created_at <= $2
                and ((select keep_from from boundary) is null or seq < (select keep_from from boundary))
              order by seq asc
              limit $3
         ),
         removed as (
             delete from events e
              using victim v
              where e.workspace_id = v.workspace_id and e.seq = v.seq
             returning 1
         )
         select count(*) from removed",
    )
    .bind(workspace)
    .bind(cutoff_sql)
    .bind(EVENT_TRIM_BATCH)
    .bind(app_events_cutoff_sql)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(u64::try_from(removed).unwrap_or_default())
}

/// Periodically runs [`trim_events_once`] in the background, stopping cleanly between batches on drain.
pub(crate) async fn run_event_trim_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut ticks = time::interval(app.compliance.event_trim_interval);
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
        let span = tracing::info_span!("worker.run", worker = Worker::EventLogTrim.as_str());
        match trim_events_once(&app).instrument(span).await {
            Ok(_) => app.metrics.record_worker_run(Worker::EventLogTrim, true),
            Err(error) => {
                if app.db.is_closed() {
                    return;
                }
                app.metrics.record_worker_run(Worker::EventLogTrim, false);
                tracing::warn!(%error, "event log trim pass failed");
            }
        }
    }
}

/// Internal unit checks for legal hold validation and advisory lock key derivation.
#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms hold name and reason validation trims whitespace and enforces length and single-line rules.
    #[test]
    fn hold_text_validation_checks_bounds() {
        assert_eq!(check_hold_name("  Q4 Litigation  ").unwrap(), "Q4 Litigation");
        assert!(check_hold_name("   ").is_err());
        assert!(check_hold_name("line1\nline2").is_err());
        assert!(check_hold_name(&"a".repeat(MAX_HOLD_NAME + 1)).is_err());

        assert_eq!(check_hold_reason("  Preserve records\nfor counsel  ").unwrap(), "Preserve records\nfor counsel");
        assert!(check_hold_reason("").is_err());
        assert!(check_hold_reason(&"r".repeat(MAX_HOLD_REASON + 1)).is_err());
    }

    /// Confirms `workspace_lock_key` is deterministic for the same workspace ID.
    #[test]
    fn workspace_lock_key_is_deterministic() {
        let id = WorkspaceId::new();
        assert_eq!(workspace_lock_key(id), workspace_lock_key(id));
    }
}
