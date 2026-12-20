//! Message retention policies, legal holds, and workspace data exports.
//!
//! Retention removes messages once they are older than a workspace default or a channel-specific
//! override. Legal holds let workspace owners preserve messages and files for a member or channel
//! even when edited, deleted, or expired by retention, until the last covering hold is released.
//! Workspace exports package conversations and optional files into a Slack-compatible ZIP archive.

use jiff::Timestamp;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::blocks::Block;
use crate::channel::Channel;
use crate::file::FileKind;
use crate::message::MessageKind;
use crate::{
    ApiError, ChannelId, Empty, EventSeq, ExportId, FileId, LegalHoldId, MemberId, MessageId, PreservedFileId, PreservedMessageId, method,
};

/// Shortest retention window allowed, in days.
pub const MIN_RETENTION_DAYS: u32 = 1;

/// Longest retention window allowed, in days (100 years).
pub const MAX_RETENTION_DAYS: u32 = 36_500;

/// Longest legal hold name allowed, in characters.
pub const MAX_HOLD_NAME: usize = 120;

/// Longest legal hold reason allowed, in characters.
pub const MAX_HOLD_REASON: usize = 2000;

/// Default number of preserved items returned on one page of `holds.items`.
pub const DEFAULT_HOLD_ITEMS_PAGE: u16 = 50;

/// Maximum number of preserved items returned on one page of `holds.items`.
pub const MAX_HOLD_ITEMS_PAGE: u16 = 100;

/// Default number of workspace exports returned on one page of `exports.list`.
pub const DEFAULT_EXPORTS_PAGE: u16 = 50;

/// Maximum number of workspace exports returned on one page of `exports.list`.
pub const MAX_EXPORTS_PAGE: u16 = 100;

/// Maximum explicit channel IDs accepted in one `exports.start` request.
pub const MAX_EXPORT_CHANNELS: usize = 500;

/// How long messages are kept before automatic removal.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "days", rename_all = "snake_case")]
pub enum RetentionPolicy {
    /// Keep messages forever unless deleted manually.
    #[default]
    Forever,
    /// Remove messages older than this many days (between [`MIN_RETENTION_DAYS`] and
    /// [`MAX_RETENTION_DAYS`]).
    Days(u32),
}

impl RetentionPolicy {
    /// Validates that a day-based retention policy falls inside the allowed bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `Days` is
    /// smaller than [`MIN_RETENTION_DAYS`] or larger than [`MAX_RETENTION_DAYS`].
    pub fn validate(self) -> Result<Self, ApiError> {
        if let Self::Days(days) = self
            && !(MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(&days)
        {
            return Err(ApiError::invalid(format!(
                "Choose a retention period between {MIN_RETENTION_DAYS} and {MAX_RETENTION_DAYS} days."
            )));
        }
        Ok(self)
    }

    /// Resolves the effective policy for a channel by preferring `channel_override` over
    /// `workspace_default`.
    #[must_use]
    pub const fn effective(workspace_default: Self, channel_override: Option<Self>) -> Self {
        match channel_override {
            Some(policy) => policy,
            None => workspace_default,
        }
    }

    /// Decodes a workspace column value (`None` = forever, `Some(n)` = `n` days).
    #[must_use]
    pub fn from_workspace_db(days: Option<i32>) -> Self {
        match days {
            Some(n) if n > 0 => Self::Days(u32::try_from(n).unwrap_or(MIN_RETENTION_DAYS)),
            _ => Self::Forever,
        }
    }

    /// Encodes a workspace default policy for Postgres storage (`None` = forever, `Some(n)` = `n` days).
    #[must_use]
    pub fn to_workspace_db(self) -> Option<i32> {
        match self {
            Self::Forever => None,
            Self::Days(days) => Some(i32::try_from(days).unwrap_or(i32::MAX)),
        }
    }

    /// Decodes a channel override column value (`None` = inherit workspace default, `Some(0)` = keep
    /// forever, `Some(n)` = `n` days).
    #[must_use]
    pub fn from_channel_db(days: Option<i32>) -> Option<Self> {
        match days {
            None => None,
            Some(n) if n <= 0 => Some(Self::Forever),
            Some(n) => Some(Self::Days(u32::try_from(n).unwrap_or(MIN_RETENTION_DAYS))),
        }
    }

    /// Encodes an optional channel override for Postgres storage (`None` = inherit, `Some(Forever)` =
    /// `Some(0)`, `Some(Days(n))` = `Some(n)`).
    #[must_use]
    pub fn to_channel_db(policy: Option<Self>) -> Option<i32> {
        match policy {
            None => None,
            Some(Self::Forever) => Some(0),
            Some(Self::Days(days)) => Some(i32::try_from(days).unwrap_or(i32::MAX)),
        }
    }
}

/// Sets or clears a channel's message retention override. Admins and owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetChannelRetention {
    /// The channel whose retention rule should change.
    pub channel: ChannelId,
    /// Channel-specific retention rule, or `None` to inherit the workspace default.
    #[serde(default)]
    pub retention: Option<RetentionPolicy>,
}
method!(SetChannelRetention, "channels.setRetention" => Channel);

/// Which member or channel a legal hold covers.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum HoldTarget {
    /// Preserves every message authored by this member and every file they upload or share.
    Member(MemberId),
    /// Preserves every message posted in this channel and every file attached to messages in it.
    Channel(ChannelId),
}

impl HoldTarget {
    /// Database tag string (`"member"` or `"channel"`) paired with the target UUID.
    #[must_use]
    pub const fn as_db(self) -> (&'static str, uuid::Uuid) {
        match self {
            Self::Member(id) => ("member", id.0),
            Self::Channel(id) => ("channel", id.0),
        }
    }

    /// Decodes a target from its stored database tag and UUID.
    #[must_use]
    pub fn from_db(kind: &str, id: uuid::Uuid) -> Option<Self> {
        match kind {
            "member" => Some(Self::Member(MemberId(id))),
            "channel" => Some(Self::Channel(ChannelId(id))),
            _ => None,
        }
    }
}

/// A legal hold preserving content for a member or channel. Visible only to workspace owners.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegalHold {
    /// Its ID.
    pub id: LegalHoldId,
    /// Short human-readable name for the hold.
    pub name: String,
    /// Why the hold was placed.
    pub reason: String,
    /// Member or channel covered by this hold.
    pub target: HoldTarget,
    /// Owner who created the hold.
    pub created_by: MemberId,
    /// When the hold was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the hold was last updated or released.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
    /// Owner who released the hold, if released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_by: Option<MemberId>,
    /// When the hold was released, or `None` while active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub released_at: Option<Timestamp>,
}

impl LegalHold {
    /// Whether this hold is still active and preserving content.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.released_at.is_none()
    }
}

/// Creates a new active legal hold on a member or channel. Owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateHold {
    /// Short name for the hold (1 to [`MAX_HOLD_NAME`] characters, single line).
    pub name: String,
    /// Reason for placing the hold (1 to [`MAX_HOLD_REASON`] characters).
    pub reason: String,
    /// Member or channel to place under hold.
    pub target: HoldTarget,
}
method!(CreateHold, "holds.create" => LegalHold);

/// Updates the name or reason of an active legal hold. Owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateHold {
    /// The active legal hold to update.
    pub hold: LegalHoldId,
    /// New name when `Some`; omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New reason when `Some`; omit to leave unchanged.
    #[serde(default)]
    pub reason: Option<String>,
}
method!(UpdateHold, "holds.update" => LegalHold);

/// Releases an active legal hold. Owners only.
///
/// Any preserved messages or files that no other active hold covers are removed once released.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseHold {
    /// The active legal hold to release.
    pub hold: LegalHoldId,
}
method!(ReleaseHold, "holds.release" => LegalHold);

/// Lists legal holds in the workspace, newest first. Owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListHolds {
    /// Include already-released holds when `true`; defaults to active holds only.
    #[serde(default)]
    pub include_released: bool,
}
method!(ListHolds, "holds.list" => ListHoldsOutput);

/// Response from [`ListHolds`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListHoldsOutput {
    /// Matching legal holds, newest first.
    pub holds: Vec<LegalHold>,
}

/// Why a message or file snapshot was preserved under a legal hold.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum PreservationReason {
    /// Captured before an edit replaced the message's text.
    Edited,
    /// Captured before a member or admin deleted the message or file.
    Deleted,
    /// Captured before message retention or unshared-file cleanup removed the row.
    Expired,
    /// Captured before an admin deleted the channel containing the message or file.
    ChannelDeleted,
}

/// Snapshot of a forwarded message preserved inside a [`PreservedMessage`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedForwarded {
    /// Original message's ID.
    pub message: MessageId,
    /// Original message's channel ID.
    pub channel: ChannelId,
    /// Original message's author ID.
    pub author: MemberId,
    /// When the original message was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// Text of the original message at forward time.
    pub text: String,
    /// Blocks of the original message at forward time, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
}

/// One message version preserved in the hold vault, reachable only to workspace owners.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedMessage {
    /// Snapshot ID, ordered newest first.
    pub id: PreservedMessageId,
    /// Original message ID.
    pub message: MessageId,
    /// Channel where the message was posted.
    pub channel: ChannelId,
    /// Author of the message.
    pub author: MemberId,
    /// Original event position of the message.
    pub seq: EventSeq,
    /// Whether this was user text or a system record.
    pub kind: MessageKind,
    /// Preserved message body.
    pub text: String,
    /// Preserved interactive blocks attached to the message, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// Thread root ID when this message was a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Whether a reply was also posted in the channel timeline.
    pub broadcast: bool,
    /// Preserved forwarded snapshot, if the message forwarded another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<PreservedForwarded>,
    /// When the message was originally posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub message_created_at: Timestamp,
    /// When the message was last edited before this snapshot, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub message_edited_at: Option<Timestamp>,
    /// Why this snapshot was preserved.
    pub reason: PreservationReason,
    /// When this snapshot was recorded.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub captured_at: Timestamp,
}

/// One file preserved in the hold vault, reachable only to workspace owners.
///
/// Owners download its bytes via `GET /holds/{hold}/files/{file}`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedFile {
    /// Snapshot ID, ordered newest first.
    pub id: PreservedFileId,
    /// Original file ID (also used to download bytes via `/holds/{hold}/files/{file}`).
    pub file: FileId,
    /// Message that carried the file when preserved, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageId>,
    /// Channel where the file was shared when preserved, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelId>,
    /// Author of the message carrying the file when preserved, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<MemberId>,
    /// Member who uploaded the file.
    pub uploaded_by: MemberId,
    /// Display filename at preservation time.
    pub name: String,
    /// File size in bytes.
    pub size: i64,
    /// Sniffed MIME type.
    pub media_type: String,
    /// Coarse file category.
    pub kind: FileKind,
    /// Image width in pixels, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    /// Image height in pixels, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    /// Whether a thumbnail is preserved alongside the original bytes.
    pub has_thumbnail: bool,
    /// When the file was originally uploaded.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub file_created_at: Timestamp,
    /// Why this file was preserved.
    pub reason: PreservationReason,
    /// When this preservation record was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub captured_at: Timestamp,
}

/// Lists preserved messages and files covered by a legal hold, newest first. Owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListHoldItems {
    /// Legal hold to inspect.
    pub hold: LegalHoldId,
    /// Cursor for the next page of preserved messages.
    #[serde(default)]
    pub after_message: Option<PreservedMessageId>,
    /// Cursor for the next page of preserved files.
    #[serde(default)]
    pub after_file: Option<PreservedFileId>,
    /// Maximum items per list (1 to [`MAX_HOLD_ITEMS_PAGE`], defaults to [`DEFAULT_HOLD_ITEMS_PAGE`]).
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(ListHoldItems, "holds.items" => HoldItemsPage);

/// One page of preserved messages and files covered by a legal hold.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldItemsPage {
    /// Preserved message snapshots matching the hold, newest first.
    pub messages: Vec<PreservedMessage>,
    /// Preserved file records matching the hold, newest first.
    pub files: Vec<PreservedFile>,
    /// Cursor for the next page of preserved messages, if more exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_message: Option<PreservedMessageId>,
    /// Cursor for the next page of preserved files, if more exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_file: Option<PreservedFileId>,
}

/// Builds the HTTP path for an owner to download a file covered by `hold`.
#[must_use]
pub fn hold_file_path(hold: LegalHoldId, file: FileId) -> String {
    format!("/holds/{hold}/files/{file}")
}

/// Lifecycle state of a workspace data export job.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ExportStatus {
    /// Queued and waiting for a server worker to claim it.
    Pending,
    /// Currently being generated and streamed to object storage.
    Running,
    /// Completed and available for short-lived download until `expires_at`.
    Ready,
    /// Stopped because of a limit or server error; see `failure_reason`.
    Failed,
    /// Stopped by an administrator or owner before completion.
    Cancelled,
    /// Retention period elapsed and the stored archive was queued for removal.
    Expired,
}

impl ExportStatus {
    /// Whether the export is still waiting or actively running.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// Live progress counters reported while an export runs and once it completes.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportProgress {
    /// Conversations completely written to the archive so far.
    pub channels_done: u64,
    /// Total conversations selected for this export (zero until the worker resolves them).
    pub channels_total: u64,
    /// Message entries written to day JSON files so far.
    pub messages_written: u64,
    /// File byte payloads streamed into the archive so far.
    pub files_written: u64,
    /// Compressed ZIP bytes written to storage so far.
    pub bytes_written: u64,
}

/// Metadata and status for one workspace data export job.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceExport {
    /// Its ID, ordered newest first.
    pub id: ExportId,
    /// Admin or owner who requested the export.
    pub requested_by: MemberId,
    /// Current lifecycle state.
    pub status: ExportStatus,
    /// Inclusive UTC start date filter (`YYYY-MM-DD`), if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub from: Option<Date>,
    /// Inclusive UTC end date filter (`YYYY-MM-DD`), if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub to: Option<Date>,
    /// Specific channels selected, or empty when all eligible channels are included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<ChannelId>,
    /// Whether private channels, group messages, and direct messages are included (owners only).
    pub include_private: bool,
    /// Whether uploaded file bytes are bundled inside the ZIP instead of metadata alone.
    pub include_files: bool,
    /// Whether messages and files preserved under active legal holds are included (owners only).
    pub include_held: bool,
    /// Consistent workspace cutoff moment recorded when the export was requested.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub snapshot_at: Timestamp,
    /// Progress counters for client display.
    pub progress: ExportProgress,
    /// Final ZIP archive size in bytes once [`ExportStatus::Ready`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Plain, actionable reason when [`ExportStatus::Failed`]; never contains internal details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// When the export was requested.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the export record last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
    /// When a worker first began generating the archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub started_at: Option<Timestamp>,
    /// When the export finished, failed, or was cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub finished_at: Option<Timestamp>,
    /// Member who cancelled the export, if cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_by: Option<MemberId>,
    /// When the export was cancelled, if cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub cancelled_at: Option<Timestamp>,
    /// When a finished archive expires and becomes unavailable for download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub expires_at: Option<Timestamp>,
}

/// Starts a background Slack-format ZIP export of workspace data.
///
/// Admins and owners may export public channels. Setting [`include_private`](Self::include_private)
/// or [`include_held`](Self::include_held) requires workspace owner privileges and is recorded in
/// the audit log.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StartExport {
    /// Inclusive UTC start date (`YYYY-MM-DD`). Omit for no lower bound.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub from: Option<Date>,
    /// Inclusive UTC end date (`YYYY-MM-DD`). Omit for no upper bound.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub to: Option<Date>,
    /// Optional explicit list of channels (up to [`MAX_EXPORT_CHANNELS`]). Empty exports all
    /// eligible channels.
    #[serde(default)]
    pub channels: Vec<ChannelId>,
    /// Include private channels, group messages, and direct messages. Owners only.
    #[serde(default)]
    pub include_private: bool,
    /// Bundle file bytes inside `files/` in the ZIP. When `false`, exports only file metadata.
    #[serde(default)]
    pub include_files: bool,
    /// Include messages and files preserved under active legal holds that members can no longer
    /// see, marked clearly in the JSON. Owners only.
    #[serde(default)]
    pub include_held: bool,
}
method!(StartExport, "exports.start" => WorkspaceExport);

/// Lists workspace exports visible to the caller, newest first.
///
/// Admins see public-only exports; owners see all workspace exports including private and held ones.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListExports {
    /// Cursor from the previous page's `next` field.
    #[serde(default)]
    pub after: Option<ExportId>,
    /// Maximum exports to return (1 to [`MAX_EXPORTS_PAGE`], defaults to [`DEFAULT_EXPORTS_PAGE`]).
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(ListExports, "exports.list" => ListExportsOutput);

/// One page of workspace exports.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListExportsOutput {
    /// Matching exports, newest first.
    pub exports: Vec<WorkspaceExport>,
    /// Cursor for the next (older) page, if more exports exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<ExportId>,
}

/// Fetches the current status and progress of one workspace export.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetExport {
    /// The export to inspect.
    pub export: ExportId,
}
method!(GetExport, "exports.get" => WorkspaceExport);

/// Cancels a pending or running workspace export.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelExport {
    /// The export to cancel.
    pub export: ExportId,
}
method!(CancelExport, "exports.cancel" => WorkspaceExport);

/// Permanently deletes a finished, failed, cancelled, or expired export and removes its stored ZIP.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteExport {
    /// The export to delete.
    pub export: ExportId,
}
method!(DeleteExport, "exports.delete" => Empty);

/// Creates a short-lived download link for a [`ExportStatus::Ready`] workspace export.
///
/// The returned path stays valid only until [`ExportDownload::expires_at`] and immediately stops
/// working if the requesting member is deactivated, loses the required role, or signs out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadExport {
    /// The ready export to download.
    pub export: ExportId,
}
method!(DownloadExport, "exports.download" => ExportDownload);

/// Short-lived download details returned by [`DownloadExport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDownload {
    /// Relative HTTP path (carrying a short-lived token) to `GET` on this server.
    pub path: Secret,
    /// When this download link stops working.
    pub expires_at: Timestamp,
    /// ZIP archive size in bytes.
    pub size_bytes: u64,
    /// Suggested download filename, such as `acme-export-2026-12-19.zip`.
    pub file_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Checks retention validation bounds, workspace/channel DB encoding, and effective resolution.
    #[test]
    fn retention_policy_validates_and_round_trips() {
        assert_eq!(RetentionPolicy::Forever.validate(), Ok(RetentionPolicy::Forever));
        assert_eq!(RetentionPolicy::Days(MIN_RETENTION_DAYS).validate(), Ok(RetentionPolicy::Days(1)));
        assert_eq!(RetentionPolicy::Days(MAX_RETENTION_DAYS).validate(), Ok(RetentionPolicy::Days(MAX_RETENTION_DAYS)));
        assert_eq!(RetentionPolicy::Days(0).validate().unwrap_err().code, ErrorCode::Invalid);
        assert_eq!(RetentionPolicy::Days(MAX_RETENTION_DAYS + 1).validate().unwrap_err().code, ErrorCode::Invalid);

        assert_eq!(RetentionPolicy::from_workspace_db(RetentionPolicy::Forever.to_workspace_db()), RetentionPolicy::Forever);
        assert_eq!(RetentionPolicy::from_workspace_db(RetentionPolicy::Days(30).to_workspace_db()), RetentionPolicy::Days(30));

        for opt in [None, Some(RetentionPolicy::Forever), Some(RetentionPolicy::Days(7))] {
            assert_eq!(RetentionPolicy::from_channel_db(RetentionPolicy::to_channel_db(opt)), opt);
        }

        assert_eq!(RetentionPolicy::effective(RetentionPolicy::Days(30), None), RetentionPolicy::Days(30));
        assert_eq!(RetentionPolicy::effective(RetentionPolicy::Days(30), Some(RetentionPolicy::Forever)), RetentionPolicy::Forever);
        assert_eq!(RetentionPolicy::effective(RetentionPolicy::Forever, Some(RetentionPolicy::Days(7))), RetentionPolicy::Days(7));
    }

    /// Confirms the sample workspace export and `ExportStatus::is_active` serialize cleanly.
    #[cfg(feature = "samples")]
    #[test]
    fn workspace_export_sample_round_trips() {
        let sample = WorkspaceExport { status: ExportStatus::Running, ..crate::samples::workspace_export() };
        assert!(sample.status.is_active());
        assert!(!ExportStatus::Ready.is_active());
        let json = serde_json::to_string(&sample).unwrap();
        let back: WorkspaceExport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, sample);
    }
}
