//! Slack workspace import: upload, dry-run check, resumable execution, stop/continue, and reports.
//!
//! All import methods are restricted to workspace owners and closed to bots. A Slack download
//! token, when supplied, is wrapped in [`Secret`] and never returned in any response.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::channel::ChannelKind;
use crate::{ChannelId, Empty, ImportId, MemberId, method};

/// Default page size for [`ListImports`].
pub const DEFAULT_IMPORTS_PAGE: u16 = 25;
/// Maximum page size for [`ListImports`].
pub const MAX_IMPORTS_PAGE: u16 = 100;
/// Maximum number of detailed issue lines stored in one [`ImportReport`] or [`ImportCheck`].
pub const MAX_REPORT_ISSUES: usize = 200;
/// Maximum number of email-matched users listed verbatim in [`ImportCheck::matched_users`].
pub const MAX_CHECK_MATCHED_USERS: usize = 500;
/// Maximum number of channel name clashes listed verbatim in [`ImportCheck::channel_clashes`].
pub const MAX_CHECK_CHANNEL_CLASHES: usize = 500;

/// Lifecycle state of a workspace Slack import job.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ImportStatus {
    /// Archive uploaded to object storage and ready to check or start.
    Uploaded,
    /// Dry-run check finished; see [`WorkspaceImport::check`].
    Checked,
    /// Queued for a background worker to claim and run (or continue).
    Pending,
    /// Actively being imported by a background worker.
    Running,
    /// Stopped cleanly by a workspace owner; call `imports.continue` to resume from its saved position.
    Stopped,
    /// Finished importing the archive; see [`WorkspaceImport::report`].
    Completed,
    /// Stopped because of a hard limit, invalid archive, or repeated crash; see `failure_reason`.
    Failed,
}

impl ImportStatus {
    /// Whether this import is currently queued or running on a worker.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// Current stage of a running or paused workspace import.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPhase {
    /// Importing members and bots from `users.json`.
    #[default]
    Users,
    /// Importing public channels, private channels, direct messages, and group messages.
    Channels,
    /// Importing daily message JSON files, threads, reactions, and attached files.
    Messages,
    /// Applying channel pins listed in the conversation manifests.
    Pins,
    /// Recording completion and asking open clients to reload.
    Finalize,
}

/// Live progress counters reported while an import runs, is stopped, or completes.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProgress {
    /// Stage the worker is currently executing or stopped at.
    #[serde(default)]
    pub phase: ImportPhase,
    /// Entries processed from `users.json` so far.
    #[serde(default)]
    pub users_done: u64,
    /// Total entries found in `users.json`.
    #[serde(default)]
    pub users_total: u64,
    /// Conversations processed across manifests so far.
    #[serde(default)]
    pub channels_done: u64,
    /// Total conversations found across manifests.
    #[serde(default)]
    pub channels_total: u64,
    /// Daily message JSON files completely processed so far.
    #[serde(default)]
    pub day_files_done: u64,
    /// Total daily message JSON files discovered in the archive.
    #[serde(default)]
    pub day_files_total: u64,
    /// New messages inserted so far.
    #[serde(default)]
    pub messages_imported: u64,
    /// Messages skipped (duplicates from an earlier run or unsupported records).
    #[serde(default)]
    pub messages_skipped: u64,
    /// Reactions inserted so far.
    #[serde(default)]
    pub reactions_imported: u64,
    /// Channel pins inserted so far.
    #[serde(default)]
    pub pins_imported: u64,
    /// Files stored and attached so far.
    #[serde(default)]
    pub files_imported: u64,
    /// Files that could not be extracted or downloaded.
    #[serde(default)]
    pub files_failed: u64,
}

/// Category of a non-fatal warning or skipped item recorded during an import check or run.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportIssueKind {
    /// An entry contained broken, overlong, or overly nested JSON and was skipped.
    BrokenJson,
    /// An archive entry or Slack feature is not supported by Rivet and was skipped.
    UnsupportedEntry,
    /// A file link was skipped (for example because remote downloads were disabled).
    FileSkipped,
    /// A file could not be read from the archive or downloaded from Slack.
    FileFailed,
    /// A message body exceeded Rivet's length limit and was truncated cleanly.
    MessageTruncated,
    /// A user entry had a duplicate email or missing fields and was adjusted.
    UserAdjusted,
    /// A Slack user's email matched an existing workspace member whose email is not verified.
    UnverifiedEmailMatch,
    /// A private Slack channel was renamed so it never merges with an existing channel.
    ChannelRenamed,
    /// A thread reply's parent message was missing, so it was kept as a normal channel message.
    OrphanThreadReply,
    /// A channel folder did not match any conversation manifest entry.
    OrphanChannel,
    /// Another non-fatal problem noted without stopping the import.
    Other,
}

/// One safe diagnostic line in an [`ImportCheck`] or [`ImportReport`].
///
/// Never carries message text, emails, or secret tokens.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportIssue {
    /// Coarse category of the warning or skip.
    pub kind: ImportIssueKind,
    /// Safe archive path or Slack identifier where the issue occurred (never message text).
    pub location: String,
    /// Plain-language explanation of what was skipped and why.
    pub reason: String,
}

/// How an import resolves a Slack channel whose normalized name clashes with an existing channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClashResolution {
    /// Both channels are public, so history merges into the existing channel without changing its
    /// topic, purpose, or archive state.
    Merge,
    /// At least one channel is private, so the import creates a new channel with a disambiguated
    /// name and never merges private history by name.
    Rename,
}

/// A Slack user whose email matches an existing verified member of this workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedUser {
    /// Slack user identifier from `users.json`.
    pub slack_id: String,
    /// Lowercase email address that matched.
    pub email: String,
    /// Existing Rivet member ID that will own this user's imported history.
    pub member_id: MemberId,
}

/// An existing workspace member whose unverified account email matches a Slack user in `users.json`.
///
/// Rivet never grants Slack channels or direct messages to an account with an unverified email.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnverifiedUserMatch {
    /// Slack user identifier from `users.json`.
    pub slack_id: String,
    /// Existing Rivet member ID whose account email is not verified.
    pub member_id: MemberId,
    /// Display name of the existing Rivet member.
    pub display_name: String,
}

/// A Slack channel whose name clashes with an existing channel in this workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelClash {
    /// Slack channel identifier from `channels.json` or `groups.json`.
    pub slack_id: String,
    /// Normalized channel name requested by the Slack archive.
    pub slack_name: String,
    /// Visibility of the channel in Slack (`public` or `private`).
    pub slack_kind: ChannelKind,
    /// Existing Rivet channel that already holds `slack_name`.
    pub existing_channel: ChannelId,
    /// Visibility of the existing Rivet channel.
    pub existing_kind: ChannelKind,
    /// Whether the import will merge into `existing_channel` or create a renamed channel.
    pub resolution: ClashResolution,
    /// Final Rivet channel name that will be used.
    pub resolved_name: String,
}

/// Summary counts discovered during a dry-run [`CheckImport`] scan.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCheckCounts {
    /// Non-bot users in `users.json`.
    #[serde(default)]
    pub users: u64,
    /// Bot entries in `users.json`.
    #[serde(default)]
    pub bots: u64,
    /// Deactivated or deleted users in `users.json`.
    #[serde(default)]
    pub deleted_users: u64,
    /// Public channels in `channels.json`.
    #[serde(default)]
    pub public_channels: u64,
    /// Private channels in `groups.json`.
    #[serde(default)]
    pub private_channels: u64,
    /// Direct message conversations in `dms.json`.
    #[serde(default)]
    pub dms: u64,
    /// Multi-person direct messages in `mpims.json`.
    #[serde(default)]
    pub mpims: u64,
    /// Daily message JSON files belonging to known conversations.
    #[serde(default)]
    pub day_files: u64,
    /// Importable message objects scanned across daily files.
    #[serde(default)]
    pub messages: u64,
    /// Message file references whose bytes are bundled inside the archive.
    #[serde(default)]
    pub files_in_archive: u64,
    /// Message file references that only carry remote Slack URLs.
    #[serde(default)]
    pub files_remote: u64,
}

/// Dry-run inspection result produced by `imports.check` before anything is written to the workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCheck {
    /// Slack team identifier detected in `users.json` (used to deduplicate reruns).
    #[serde(default)]
    pub slack_team_id: String,
    /// Counts of people, channels, days, messages, and files found in the archive.
    #[serde(default)]
    pub counts: ImportCheckCounts,
    /// Existing verified workspace members matched by email (capped at [`MAX_CHECK_MATCHED_USERS`]).
    #[serde(default)]
    pub matched_users: Vec<MatchedUser>,
    /// Total count of verified email-matched users (may exceed `matched_users.len()` when capped).
    #[serde(default)]
    pub matched_users_total: u64,
    /// Existing workspace members whose unverified email matches a Slack user (capped at
    /// [`MAX_CHECK_MATCHED_USERS`]). Ask these members to verify their email first, or start with
    /// `skip_unverified_matches: true` to leave them out of email matching.
    #[serde(default)]
    pub unverified_matches: Vec<UnverifiedUserMatch>,
    /// Total count of Slack users whose email matches an existing unverified workspace member.
    #[serde(default)]
    pub unverified_matches_total: u64,
    /// Channel names that clash with existing channels (capped at [`MAX_CHECK_CHANNEL_CLASHES`]).
    #[serde(default)]
    pub channel_clashes: Vec<ChannelClash>,
    /// Total count of channel clashes (may exceed `channel_clashes.len()` when capped).
    #[serde(default)]
    pub channel_clashes_total: u64,
    /// Clear descriptions of archive items or Slack features that will not be imported.
    #[serde(default)]
    pub not_imported: Vec<String>,
    /// Non-fatal problems detected while reading the archive (never contains message text).
    #[serde(default)]
    pub issues: Vec<ImportIssue>,
    /// Number of additional issues omitted after reaching [`MAX_REPORT_ISSUES`].
    #[serde(default)]
    pub issues_truncated: u64,
}

/// Cumulative and final summary of what an import wrote and what it skipped, without message text.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// Existing workspace members matched by email.
    #[serde(default)]
    pub users_matched: u64,
    /// New unclaimed human members created without sign-in access.
    #[serde(default)]
    pub users_created: u64,
    /// New bot members created for Slack bots or bot messages.
    #[serde(default)]
    pub bots_created: u64,
    /// New channels, DMs, or group messages created.
    #[serde(default)]
    pub channels_created: u64,
    /// Slack channels merged into existing public channels or matching direct messages.
    #[serde(default)]
    pub channels_merged: u64,
    /// Slack channels renamed because their name clashed with an existing channel (private channels
    /// never merge by name).
    #[serde(default)]
    pub channels_renamed: u64,
    /// New messages imported into Rivet.
    #[serde(default)]
    pub messages_imported: u64,
    /// Messages skipped (already imported on an earlier run, legal-hold snapshots, or unsupported).
    #[serde(default)]
    pub messages_skipped: u64,
    /// Thread replies kept as normal channel messages because their parent message was missing.
    #[serde(default)]
    pub orphan_replies: u64,
    /// Reactions imported.
    #[serde(default)]
    pub reactions_imported: u64,
    /// Reactions skipped (invalid emoji name, per-message cap, or unmapped user).
    #[serde(default)]
    pub reactions_skipped: u64,
    /// Channel pins imported.
    #[serde(default)]
    pub pins_imported: u64,
    /// Channel pins skipped (already pinned, message missing, or channel pin cap).
    #[serde(default)]
    pub pins_skipped: u64,
    /// Files extracted from the archive or downloaded from Slack and stored.
    #[serde(default)]
    pub files_imported: u64,
    /// Files skipped (remote download disabled, already imported, or per-message cap).
    #[serde(default)]
    pub files_skipped: u64,
    /// Files that failed extraction or download without stopping the import.
    #[serde(default)]
    pub files_failed: u64,
    /// Archive entries skipped (broken JSON, orphan folders, or unsupported Slack files).
    #[serde(default)]
    pub entries_skipped: u64,
    /// Detailed safe notes about skipped or failed items (capped at [`MAX_REPORT_ISSUES`]).
    #[serde(default)]
    pub issues: Vec<ImportIssue>,
    /// Number of additional issues omitted after reaching [`MAX_REPORT_ISSUES`].
    #[serde(default)]
    pub issues_truncated: u64,
}

/// Metadata, progress, check output, and final report for one workspace Slack import.
///
/// Never contains a Slack download token or message text.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceImport {
    /// Import job ID, ordered newest first.
    pub id: ImportId,
    /// Owner who uploaded the archive.
    pub requested_by: MemberId,
    /// Current lifecycle state.
    pub status: ImportStatus,
    /// Sanitized display filename of the uploaded archive.
    pub archive_name: String,
    /// Uploaded ZIP archive size in bytes.
    pub archive_size_bytes: u64,
    /// Slack team identifier used for deduplication once checked or started.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub slack_team_id: String,
    /// Whether remote Slack file downloads were enabled when started.
    pub download_files: bool,
    /// Live progress counters.
    pub progress: ImportProgress,
    /// Pre-flight check result once `imports.check` has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<ImportCheck>,
    /// Cumulative/final import report (no message text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<ImportReport>,
    /// Plain, actionable reason when [`ImportStatus::Failed`]; never contains internal details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// When the archive was uploaded.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the import record last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
    /// When a worker first began importing data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub started_at: Option<Timestamp>,
    /// When the import completed or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub finished_at: Option<Timestamp>,
    /// Owner who stopped the import, if stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<MemberId>,
    /// When the import was stopped, if stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub stopped_at: Option<Timestamp>,
}

/// Runs a dry-run check on an uploaded Slack export archive without writing workspace data.
///
/// Owners only; closed to bots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckImport {
    /// The uploaded import to inspect.
    pub import: ImportId,
}
method!(CheckImport, "imports.check" => WorkspaceImport);

/// Queues an uploaded or checked Slack archive for background import.
///
/// Owners only; closed to bots.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartImport {
    /// The uploaded or checked import to start.
    pub import: ImportId,
    /// Download files from Slack's HTTPS file hosts when bytes are not bundled inside the archive.
    #[serde(default)]
    pub download_files: bool,
    /// Optional Slack Bearer token used only for downloading files from Slack's own HTTPS hosts.
    /// Encrypted at rest with `RIVET_SECRET_KEY`, never logged, and never returned.
    #[serde(default)]
    pub slack_token: Option<Secret>,
    /// Optional override for the Slack team identifier used to deduplicate repeated runs.
    #[serde(default)]
    pub source_team: Option<String>,
    /// Leave Slack users whose email matches an unverified workspace member out of email matching
    /// instead of refusing to start. Those Slack users import as unlinked placeholder members with
    /// no import email so the unverified account never gains access to their channels or messages.
    #[serde(default)]
    pub skip_unverified_matches: bool,
}
method!(StartImport, "imports.start" => WorkspaceImport);

/// Lists workspace Slack imports newest first.
///
/// Owners only; closed to bots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListImports {
    /// Cursor from the previous page's `next` field.
    #[serde(default)]
    pub after: Option<ImportId>,
    /// Maximum imports to return (1 to [`MAX_IMPORTS_PAGE`], defaults to [`DEFAULT_IMPORTS_PAGE`]).
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(ListImports, "imports.list" => ListImportsOutput);

/// One page of workspace Slack imports.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListImportsOutput {
    /// Matching imports, newest first.
    pub imports: Vec<WorkspaceImport>,
    /// Cursor for the next (older) page, if more imports exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<ImportId>,
}

/// Fetches the current status, progress, check output, and report of one import.
///
/// Owners only; closed to bots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetImport {
    /// The import to inspect.
    pub import: ImportId,
}
method!(GetImport, "imports.get" => WorkspaceImport);

/// Stops a pending or running workspace import cleanly at its current saved position.
///
/// Owners only; closed to bots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StopImport {
    /// The import to stop.
    pub import: ImportId,
}
method!(StopImport, "imports.stop" => WorkspaceImport);

/// Resumes a stopped or failed workspace import from its saved position without duplicating work.
///
/// Owners only; closed to bots.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContinueImport {
    /// The stopped or failed import to continue.
    pub import: ImportId,
    /// Optional replacement Slack Bearer token when continuing a file-downloading import.
    #[serde(default)]
    pub slack_token: Option<Secret>,
}
method!(ContinueImport, "imports.continue" => WorkspaceImport);

/// Deletes an uploaded import archive and its import job record once it is not running.
///
/// Existing Slack-to-Rivet ID mappings are kept so later imports with newer archives still skip
/// already-imported items. Owners only; closed to bots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteImport {
    /// The inactive import to delete.
    pub import: ImportId,
}
method!(DeleteImport, "imports.delete" => Empty);
