//! Slack archive dry-run checker, markup converter, and resumable batch importer.
//!
//! Reads uploaded ZIP archives through [`crate::imports::zip::ArchiveIndex`] in bounded memory,
//! converts Slack users, channels, DMs, MPIMs, daily messages, threads, edits, reactions, pins,
//! and files into Rivet rows in short [`Change`] batches, records every Slack-to-Rivet ID mapping
//! in `import_mappings` for duplicate-free reruns, and logs at most one
//! [`rivet_core::Event::WorkspaceImported`] when finishing so open clients reload without flooding
//! the event log or sending notifications.

use std::collections::{HashMap, HashSet};

use futures_util::StreamExt as _;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_core::account::Secret;
use rivet_core::channel::{ChannelKind, MAX_NAME, MAX_PURPOSE, MAX_TOPIC};
use rivet_core::file::{FileKind, MAX_PER_MESSAGE, clean_name};
use rivet_core::imports::{
    ChannelClash, ClashResolution, ImportCheck, ImportIssue, ImportIssueKind, ImportPhase, ImportProgress, ImportReport,
    MAX_CHECK_CHANNEL_CLASHES, MAX_CHECK_MATCHED_USERS, MAX_REPORT_ISSUES, MatchedUser, UnverifiedUserMatch,
};
use rivet_core::member::{MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_TITLE};
use rivet_core::message::{MAX_TEXT, MessageKind};
use rivet_core::pins::MAX_PINS;
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, Event, EventSeq, FileId, GroupId, ImportId, MemberId, MessageId, WorkspaceId, markup};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use tokio::task;
use uuid::Uuid;

use crate::App;
use crate::accounts::tidy_email;
use crate::change::{Audience, Change};
use crate::files::{self, MAX_THUMBNAIL_INPUT, Thumbnail};
use crate::imports::fetch::{SlackDownloadConfig, download_slack_file};
use crate::imports::zip::{ArchiveIndex, ArchiveLimits, UnpackBudget, ZipReadError, json_depth_within};
use crate::reminders::pg_timestamp;
use crate::storage::Storage;

/// Base negative [`EventSeq`] offset for imported messages (`-4.2 * 10^15`), keeping all imported
/// sequence numbers strictly negative through the year 2103 and safely within IEEE-754's exact
/// integer range (`±(2^53 - 1)`) for JSON/JavaScript clients.
const IMPORT_SEQ_BASE: i64 = -4_200_000_000_000_000;
/// Largest magnitude representable without precision loss in JSON / IEEE-754 double (`2^53 - 1`).
const MAX_SAFE_JSON_INT: i64 = (1_i64 << 53) - 1;
/// Maximum distinct emoji reactions allowed on one imported message (matches `messages::MAX_REACTIONS`).
const MAX_REACTIONS_PER_MESSAGE: usize = 50;
/// Earliest supported Unix timestamp (1970-01-01T00:00:00Z).
const MIN_UNIX_SECS: i64 = 0;
/// Latest supported Unix timestamp (2103-02-02T03:33:19Z) so `IMPORT_SEQ_BASE + ts_us <= -1`.
const MAX_UNIX_SECS: i64 = 4_199_999_999;

/// Persistent resumable cursor stored as JSONB in `workspace_imports.cursor_state`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ImportCursor {
    /// Current phase of the import pipeline.
    #[serde(default)]
    pub phase: ImportPhase,
    /// Resolved Slack team identifier used for `import_mappings`.
    #[serde(default)]
    pub slack_team_id: String,
    /// Next entry index inside `users.json`.
    #[serde(default)]
    pub user_index: usize,
    /// Next entry index across the combined conversation manifests.
    #[serde(default)]
    pub channel_index: usize,
    /// Next daily message file index inside the deterministic sorted day-file list.
    #[serde(default)]
    pub day_file_index: usize,
    /// Next message index inside the current daily message JSON file.
    #[serde(default)]
    pub message_index: usize,
    /// Next manifest pin index inside the combined manifest pin list.
    #[serde(default)]
    pub pin_index: usize,
    /// Whether a committed batch changed workspace data since the last reload.
    #[serde(default)]
    pub wrote_anything: bool,
}

/// Claimed import job specification passed from the worker to [`run_import`].
#[derive(Clone, Debug)]
pub(crate) struct ImportJob {
    /// Import job ID.
    pub id: ImportId,
    /// Target workspace ID.
    pub workspace: WorkspaceId,
    /// Object-storage key of the uploaded ZIP archive.
    pub storage_key: String,
    /// Compressed archive size in bytes.
    pub archive_size: u64,
    /// Optional operator-supplied Slack team ID override (empty to auto-detect from `users.json`).
    pub slack_team_id: String,
    /// Whether to download remote Slack files when bytes are not in the archive.
    pub download_files: bool,
    /// Leave Slack users whose email matches an unverified workspace member out of email matching.
    pub skip_unverified_matches: bool,
    /// Optional decrypted Slack Bearer token held only in memory for this run.
    pub slack_token: Option<Secret>,
    /// Worker lease token verified inside every commit batch.
    pub lease_token: Uuid,
    /// Server timestamp when this worker attempt began.
    pub attempt_started_at: Timestamp,
    /// Saved cursor loaded from Postgres when claiming the job.
    pub cursor: ImportCursor,
    /// Saved progress counters loaded from Postgres when claiming the job.
    pub progress: ImportProgress,
    /// Saved cumulative report loaded from Postgres when claiming the job.
    pub report: ImportReport,
}

/// Outcome of one [`run_import`] invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportRunOutcome {
    /// Entire archive finished and the job row was marked `completed`.
    Completed,
    /// Test helper stopped after the requested batch limit while keeping the lease active.
    Stepped,
}

/// Non-fatal or terminal reason why running an import stopped before finishing.
#[derive(Debug)]
pub(crate) enum ImportStop {
    /// Server entered graceful drain; return job to `pending` preserving saved cursor.
    Draining,
    /// Owner called `imports.stop` or another server took over an expired lease.
    StoppedOrLost,
    /// Archive failed structural or safety validation (path escape, ZIP bomb, etc.).
    InvalidArchive(String),
    /// Import attempt exceeded the configured duration cap.
    TimeLimitExceeded,
    /// Unexpected database or storage error (never exposed verbatim to callers).
    Internal(anyhow::Error),
}

impl From<sqlx::Error> for ImportStop {
    fn from(err: sqlx::Error) -> Self {
        Self::Internal(err.into())
    }
}

impl From<crate::Error> for ImportStop {
    fn from(err: crate::Error) -> Self {
        Self::Internal(anyhow::anyhow!("{err}"))
    }
}

// -------------------------------------------------------------------------------------------------
// Tolerant Slack JSON input structures
// -------------------------------------------------------------------------------------------------

/// Tolerant deserialization of one entry in `users.json`.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackUser {
    /// Slack user ID (such as `U01234567` or a Rivet UUID on round-trip).
    #[serde(default)]
    id: String,
    /// Slack team ID.
    #[serde(default)]
    team_id: String,
    /// Slack username handle.
    #[serde(default)]
    name: String,
    /// Whether the user is deactivated/deleted in Slack.
    #[serde(default)]
    deleted: bool,
    /// Full name.
    #[serde(default)]
    real_name: String,
    /// IANA time zone name.
    #[serde(default)]
    tz: Option<String>,
    /// Whether the user is a multi-channel guest.
    #[serde(default)]
    is_restricted: bool,
    /// Whether the user is a single-channel guest.
    #[serde(default)]
    is_ultra_restricted: bool,
    /// Whether the user is a bot.
    #[serde(default)]
    is_bot: bool,
    /// Nested profile attributes.
    #[serde(default)]
    profile: SlackUserProfile,
}

/// Tolerant deserialization of `users.json` `profile` object.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackUserProfile {
    /// Job title.
    #[serde(default)]
    title: String,
    /// Phone number.
    #[serde(default)]
    phone: String,
    /// Pronouns.
    #[serde(default)]
    pronouns: String,
    /// Real name.
    #[serde(default)]
    real_name: String,
    /// Normalized real name.
    #[serde(default)]
    real_name_normalized: String,
    /// Display name.
    #[serde(default)]
    display_name: String,
    /// Normalized display name.
    #[serde(default)]
    display_name_normalized: String,
    /// Email address, when present.
    #[serde(default)]
    email: Option<String>,
    /// Associated Slack bot ID, when this user is a bot.
    #[serde(default)]
    bot_id: Option<String>,
}

/// Topic or purpose sub-object in Slack channel manifests.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackTextField {
    /// Current topic or purpose value.
    #[serde(default)]
    value: String,
}

/// Pin entry in a Slack conversation manifest (`channels.json`, etc.).
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackManifestPin {
    /// Slack message `ts` of the pinned message.
    #[serde(default)]
    id: String,
    /// Unix second when the pin was created.
    #[serde(default)]
    created: i64,
    /// Slack user ID who created the pin.
    #[serde(default)]
    user: String,
}

/// Tolerant deserialization of one entry in `channels.json`, `groups.json`, `dms.json`, or `mpims.json`.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackChannelEntry {
    /// Slack channel/conversation ID.
    #[serde(default)]
    id: String,
    /// Channel name / archive folder name (empty for DMs).
    #[serde(default)]
    name: String,
    /// Original un-sanitized Rivet channel name emitted on collision by Rivet exports.
    #[serde(default)]
    rivet_original_name: Option<String>,
    /// Unix creation second.
    #[serde(default)]
    created: i64,
    /// Creator Slack user ID.
    #[serde(default)]
    creator: String,
    /// Whether the conversation is archived.
    #[serde(default)]
    is_archived: bool,
    /// Member Slack user IDs.
    #[serde(default)]
    members: Vec<String>,
    /// Channel topic.
    #[serde(default)]
    topic: SlackTextField,
    /// Channel purpose.
    #[serde(default)]
    purpose: SlackTextField,
    /// Pinned messages recorded in the manifest.
    #[serde(default)]
    pins: Vec<SlackManifestPin>,
}

/// One manifest conversation normalized with its target [`ChannelKind`] and archive folder.
#[derive(Clone, Debug)]
struct ManifestConv {
    /// Target Rivet channel kind.
    kind: ChannelKind,
    /// Slack channel ID.
    slack_id: String,
    /// Folder name inside the ZIP where daily JSON files live.
    folder: String,
    /// Raw channel name (empty for DMs/MPIMs).
    raw_name: String,
    /// Channel topic text.
    topic: String,
    /// Channel purpose text.
    purpose: String,
    /// Creator Slack user ID.
    creator: String,
    /// Creation timestamp (Unix seconds).
    created: i64,
    /// Whether archived.
    archived: bool,
    /// Member Slack user IDs.
    members: Vec<String>,
    /// Manifest pin entries.
    pins: Vec<SlackManifestPin>,
}

/// One pin item queued for Phase `Pins`.
#[derive(Clone, Debug)]
struct ManifestPinItem {
    /// Owning Slack channel ID.
    slack_channel_id: String,
    /// Target Slack message `ts`.
    message_ts: String,
    /// Pin creator Slack user ID.
    pinned_by: String,
    /// Unix second when pinned.
    pinned_at: i64,
}

/// One daily JSON file matched to a manifest conversation.
#[derive(Clone, Debug)]
struct DayFileTarget {
    /// Logical ZIP entry path (`<folder>/YYYY-MM-DD.json`).
    path: String,
    /// Owning Slack channel ID.
    slack_channel_id: String,
}

/// Edit metadata on a Slack message.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackEdited {
    /// Slack timestamp string of the edit.
    #[serde(default)]
    ts: String,
}

/// Reaction group on a Slack message.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackReaction {
    /// Emoji short name (may include `::skin-tone-N` or custom emoji names).
    #[serde(default)]
    name: String,
    /// Slack user IDs who added this reaction.
    #[serde(default)]
    users: Vec<String>,
}

/// Nested `bot_profile` object on Slack bot messages.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackBotProfile {
    /// Bot identifier.
    #[serde(default)]
    id: String,
    /// Display name shown for the bot.
    #[serde(default)]
    name: String,
}

/// File reference on a Slack message (either bundled in archive or linked remotely).
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackFile {
    /// Slack file ID.
    #[serde(default)]
    id: String,
    /// Original filename.
    #[serde(default)]
    name: Option<String>,
    /// Fallback title when `name` is absent.
    #[serde(default)]
    title: Option<String>,
    /// Creation Unix second.
    #[serde(default)]
    created: i64,
    /// Alternative timestamp Unix second.
    #[serde(default)]
    timestamp: i64,
    /// Uploader Slack user ID.
    #[serde(default)]
    user: Option<String>,
    /// Archive-local relative path written by Rivet exports (`files/<id>/<name>`).
    #[serde(default)]
    export_path: Option<String>,
    /// Slack private download URL.
    #[serde(default)]
    url_private_download: Option<String>,
    /// Slack private file URL fallback.
    #[serde(default)]
    url_private: Option<String>,
}

/// Per-channel pin metadata inside `pinned_info`.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackPinnedInfoEntry {
    /// Slack user ID who pinned the message.
    #[serde(default)]
    pinned_by: String,
    /// Unix second when pinned.
    #[serde(default)]
    pinned_ts: i64,
}

/// Tolerant deserialization of one Slack message inside a daily JSON array.
#[derive(Clone, Debug, Default, Deserialize)]
struct SlackMessage {
    /// Record type (`"message"`).
    #[serde(rename = "type", default)]
    kind: String,
    /// Optional Slack subtype (`channel_join`, `bot_message`, `thread_broadcast`, `tombstone`, etc.).
    #[serde(default)]
    subtype: Option<String>,
    /// Slack timestamp string (`"<secs>.<frac>"`).
    #[serde(default)]
    ts: String,
    /// Author Slack user ID, if present.
    #[serde(default)]
    user: Option<String>,
    /// Bot ID on bot messages.
    #[serde(default)]
    bot_id: Option<String>,
    /// Shown bot display name on bot messages or webhook posts.
    #[serde(default)]
    username: Option<String>,
    /// Nested bot profile metadata.
    #[serde(default)]
    bot_profile: Option<SlackBotProfile>,
    /// Message `mrkdwn` text.
    #[serde(default)]
    text: String,
    /// Thread root timestamp when part of a thread.
    #[serde(default)]
    thread_ts: Option<String>,
    /// Edit timestamp metadata, if edited.
    #[serde(default)]
    edited: Option<SlackEdited>,
    /// Reactions array.
    #[serde(default)]
    reactions: Vec<SlackReaction>,
    /// Attached files array.
    #[serde(default)]
    files: Vec<SlackFile>,
    /// Single legacy `file` object used by older Slack `file_share` messages.
    #[serde(default)]
    file: Option<SlackFile>,
    /// Topic value on `channel_topic` / `group_topic` subtypes.
    #[serde(default)]
    topic: Option<String>,
    /// Purpose value on `channel_purpose` / `group_purpose` subtypes.
    #[serde(default)]
    purpose: Option<String>,
    /// Old channel name on `channel_name` / `group_name` subtypes.
    #[serde(default)]
    old_name: Option<String>,
    /// New channel name on `channel_name` / `group_name` subtypes.
    #[serde(default)]
    name: Option<String>,
    /// Channels this message is pinned to.
    #[serde(default)]
    pinned_to: Vec<String>,
    /// Per-channel pin attribution map.
    #[serde(default)]
    pinned_info: HashMap<String, SlackPinnedInfoEntry>,
    /// Optional Block Kit array (presence noted in `imports.check`).
    #[serde(default)]
    blocks: Option<Value>,
    /// Legal-hold marker emitted by Rivet exports; always skipped during live import.
    #[serde(default)]
    rivet_held: Option<Value>,
}

// -------------------------------------------------------------------------------------------------
// Dry-run archive check (`imports.check`)
// -------------------------------------------------------------------------------------------------

/// Inspects an uploaded Slack ZIP archive in streaming constant memory without writing any
/// workspace data, returning counts, email-matched existing members, channel name clashes,
/// unsupported items, and non-fatal JSON issues.
///
/// # Errors
///
/// Returns [`ZipReadError`] if the archive is malformed or violates hard safety limits (escaping
/// paths, ZIP bombs, excessive entries), or [`crate::Error`] on database failure.
pub(crate) async fn check_archive(
    app: &App,
    workspace: WorkspaceId,
    storage_key: &str,
    archive_size: u64,
    limits: ArchiveLimits,
) -> Result<ImportCheck, CheckError> {
    let index = ArchiveIndex::open(&app.storage, storage_key, archive_size, limits).await.map_err(CheckError::Archive)?;
    let mut budget = UnpackBudget::default();
    let mut check = ImportCheck::default();
    let mut not_imported_set: HashSet<String> = HashSet::new();

    // Load existing workspace emails (distinguishing verified/unclaimed from unverified) and
    // channel names in one repeatable-read snapshot (no lock).
    let mut tx = app.snapshot().await.map_err(CheckError::Server)?;
    let existing_emails: HashMap<String, (MemberId, String, bool)> = {
        let rows: Vec<(String, MemberId, String, bool)> = sqlx::query_as(
            "select lower(coalesce(a.email::text, m.import_email::text)) as email,
                    m.id,
                    m.display_name,
                    (m.imported_unclaimed or a.email_verified_at is not null) as verified
               from members m
               left join accounts a on a.id = m.account_id
              where m.workspace_id = $1
                and not m.is_bot
                and coalesce(a.email::text, m.import_email::text) is not null
              order by (m.imported_unclaimed or a.email_verified_at is not null) desc, m.id asc",
        )
        .bind(workspace)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| CheckError::Server(e.into()))?;
        let mut map = HashMap::new();
        for (email, id, display_name, verified) in rows {
            map.entry(email).or_insert((id, display_name, verified));
        }
        map
    };
    let existing_channels: HashMap<String, (ChannelId, ChannelKind)> = {
        let rows: Vec<(String, ChannelId, ChannelKind)> =
            sqlx::query_as("select name, id, kind from channels where workspace_id = $1 and kind in ('public', 'private')")
                .bind(workspace)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| CheckError::Server(e.into()))?;
        rows.into_iter().map(|(name, id, kind)| (name, (id, kind))).collect()
    };
    tx.commit().await.map_err(|e| CheckError::Server(e.into()))?;

    // 1. Parse `users.json`.
    let users = read_optional_json_array::<SlackUser>(
        &index,
        &app.storage,
        "users.json",
        limits,
        &mut budget,
        &mut check.issues,
        &mut check.issues_truncated,
    )
    .await?;
    let team_id = detect_team_id(&users);
    check.slack_team_id = team_id;
    let mut seen_matched_emails: HashSet<String> = HashSet::new();
    let mut seen_unverified_emails: HashSet<String> = HashSet::new();
    for u in &users {
        if u.is_bot || u.id.eq_ignore_ascii_case("USLACKBOT") {
            check.counts.bots += 1;
            continue;
        }
        check.counts.users += 1;
        if u.deleted {
            check.counts.deleted_users += 1;
        }
        if let Some(raw_email) = u.profile.email.as_deref()
            && let Ok(email) = tidy_email(raw_email)
            && let Some((member_id, display_name, verified)) = existing_emails.get(&email)
        {
            if *verified {
                if seen_matched_emails.insert(email.clone()) {
                    check.matched_users_total += 1;
                    if check.matched_users.len() < MAX_CHECK_MATCHED_USERS {
                        check.matched_users.push(MatchedUser { slack_id: u.id.clone(), email, member_id: *member_id });
                    }
                }
            } else if seen_unverified_emails.insert(email) {
                check.unverified_matches_total += 1;
                if check.unverified_matches.len() < MAX_CHECK_MATCHED_USERS {
                    check.unverified_matches.push(UnverifiedUserMatch {
                        slack_id: u.id.clone(),
                        member_id: *member_id,
                        display_name: display_name.clone(),
                    });
                }
                push_issue(
                    &mut check.issues,
                    &mut check.issues_truncated,
                    ImportIssueKind::UnverifiedEmailMatch,
                    format!("user:{}", u.id),
                    "Existing member has not verified this email address. Ask these members to verify their email first, or start the import with skip_unverified_matches enabled.".to_owned(),
                );
            }
        }
    }

    // 2. Parse conversation manifests (`channels.json`, `groups.json`, `dms.json`, `mpims.json`).
    let convs = load_manifests(&index, &app.storage, limits, &mut budget, &mut check.issues, &mut check.issues_truncated).await?;
    let mut folder_to_conv: HashMap<String, &ManifestConv> = HashMap::new();
    let mut claimed_names: HashSet<String> = existing_channels.keys().cloned().collect();

    for conv in &convs {
        match conv.kind {
            ChannelKind::Public => check.counts.public_channels += 1,
            ChannelKind::Private => check.counts.private_channels += 1,
            ChannelKind::Dm => check.counts.dms += 1,
            ChannelKind::Group => check.counts.mpims += 1,
        }
        if !conv.folder.is_empty() {
            folder_to_conv.insert(conv.folder.clone(), conv);
        }
        if matches!(conv.kind, ChannelKind::Public | ChannelKind::Private) {
            let norm = sanitize_channel_name(&conv.raw_name, &conv.slack_id);
            if let Some(&(existing_id, existing_kind)) = existing_channels.get(&norm) {
                // Only merge public with public by name. Private channels never merge by name so
                // separate groups never gain access to each other's history.
                let (resolution, resolved_name) = if conv.kind == ChannelKind::Public && existing_kind == ChannelKind::Public {
                    (ClashResolution::Merge, norm.clone())
                } else {
                    let renamed = pick_disambiguated_name(&norm, &mut claimed_names);
                    (ClashResolution::Rename, renamed)
                };
                check.channel_clashes_total += 1;
                if check.channel_clashes.len() < MAX_CHECK_CHANNEL_CLASHES {
                    check.channel_clashes.push(ChannelClash {
                        slack_id: conv.slack_id.clone(),
                        slack_name: norm,
                        slack_kind: conv.kind,
                        existing_channel: existing_id,
                        existing_kind,
                        resolution,
                        resolved_name,
                    });
                }
            } else {
                claimed_names.insert(norm);
            }
        }
    }

    // Build an index of archive-bundled file entries (`files/<slack_file_id>/...`).
    let archive_files = build_archive_file_map(&index);

    // 3. Scan daily JSON files and note unsupported entries.
    let mut saw_blocks = false;
    let mut saw_held = false;
    let mut orphan_folders: HashSet<String> = HashSet::new();

    for entry in index.entries() {
        let path = entry.path.as_str();
        if is_manifest_path(path) || path.starts_with("files/") {
            continue;
        }
        if let Some(note) = unsupported_slack_note(path) {
            not_imported_set.insert(note.to_owned());
            continue;
        }
        let Some((folder, _day)) = parse_day_file_path(path) else {
            not_imported_set.insert(format!("Unsupported archive file: {path}"));
            continue;
        };
        if !folder_to_conv.contains_key(folder) {
            if orphan_folders.insert(folder.to_owned()) {
                push_issue(
                    &mut check.issues,
                    &mut check.issues_truncated,
                    ImportIssueKind::OrphanChannel,
                    folder.to_owned(),
                    "Folder does not match any channel in the archive manifests and will be skipped.".to_owned(),
                );
            }
            continue;
        }

        check.counts.day_files += 1;
        let messages = match read_json_array_entry::<SlackMessage>(
            &index,
            &app.storage,
            entry,
            limits,
            &mut budget,
            &mut check.issues,
            &mut check.issues_truncated,
        )
        .await
        {
            Ok(msgs) => msgs,
            Err(err) => return Err(CheckError::Archive(err)),
        };
        for msg in messages {
            if msg.rivet_held.is_some() {
                saw_held = true;
                continue;
            }
            if !msg.kind.is_empty() && msg.kind != "message" {
                continue;
            }
            if msg.blocks.is_some() {
                saw_blocks = true;
            }
            check.counts.messages += 1;
            for f in message_files(&msg) {
                if resolve_archive_file(&index, &archive_files, f).is_some() {
                    check.counts.files_in_archive += 1;
                } else if f.url_private_download.is_some() || f.url_private.is_some() {
                    check.counts.files_remote += 1;
                }
            }
        }
    }

    if check.counts.files_remote > 0 {
        not_imported_set.insert("Remote Slack file links are skipped unless download_files is enabled with a Slack token.".to_owned());
    }
    if saw_blocks {
        not_imported_set.insert("Slack Block Kit layouts are imported as mrkdwn text.".to_owned());
    }
    if saw_held {
        not_imported_set.insert("Legal-hold snapshots from Rivet exports are skipped during import.".to_owned());
    }

    let mut not_imported: Vec<String> = not_imported_set.into_iter().collect();
    not_imported.sort();
    check.not_imported = not_imported;
    Ok(check)
}

/// Counts how many non-bot users in `users.json` match an existing unverified account in
/// `workspace` (ignoring already-mapped Slack users and verified/unclaimed members).
///
/// Returns `Ok(0)` when the archive itself cannot be opened so hostile or corrupt archives still
/// flow through the worker and record a clear `failed` status.
pub(crate) async fn count_unverified_email_matches(
    app: &App,
    workspace: WorkspaceId,
    storage_key: &str,
    archive_size: u64,
    limits: ArchiveLimits,
) -> crate::Result<u64> {
    let Ok(index) = ArchiveIndex::open(&app.storage, storage_key, archive_size, limits).await else {
        return Ok(0);
    };
    let mut budget = UnpackBudget::default();
    let mut issues = Vec::new();
    let mut trunc = 0u64;
    let Ok(users) =
        read_optional_json_array::<SlackUser>(&index, &app.storage, "users.json", limits, &mut budget, &mut issues, &mut trunc).await
    else {
        return Ok(0);
    };
    if users.is_empty() {
        return Ok(0);
    }

    let mut tx = app.snapshot().await?;
    let unverified_emails: HashSet<String> = sqlx::query_scalar(
        "select lower(a.email::text)
           from members m
           join accounts a on a.id = m.account_id
          where m.workspace_id = $1
            and not m.is_bot
            and a.email_verified_at is null
            and not exists (
                select from members m2
                left join accounts a2 on a2.id = m2.account_id
               where m2.workspace_id = $1
                 and not m2.is_bot
                 and ((a2.email = a.email and a2.email_verified_at is not null)
                      or (m2.imported_unclaimed and m2.import_email = a.email))
            )",
    )
    .bind(workspace)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    tx.commit().await?;

    if unverified_emails.is_empty() {
        return Ok(0);
    }
    let mut count = 0u64;
    for u in &users {
        if u.is_bot || u.id.eq_ignore_ascii_case("USLACKBOT") {
            continue;
        }
        if let Some(raw_email) = u.profile.email.as_deref()
            && let Ok(email) = tidy_email(raw_email)
            && unverified_emails.contains(&email)
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Error returned by [`check_archive`], distinguishing hostile/invalid archives from server errors.
#[derive(Debug)]
pub(crate) enum CheckError {
    /// Archive failed safety or structural ZIP checks.
    Archive(ZipReadError),
    /// Database or internal error.
    Server(crate::Error),
}

// -------------------------------------------------------------------------------------------------
// Resumable batch importer (`run_import`)
// -------------------------------------------------------------------------------------------------

/// Runs or resumes `job` in short [`Change`] batches, saving its cursor atomically on every batch.
///
/// Pass `max_batches = Some(n)` in tests to pause cleanly after `n` batches and inspect mid-flight
/// progress, stop/continue, or crash takeover.
pub(crate) async fn run_import(app: &App, job: &ImportJob, max_batches: Option<usize>) -> Result<ImportRunOutcome, ImportStop> {
    let limits = app.imports.options.archive_limits(app.max_file_bytes);
    let index = ArchiveIndex::open(&app.storage, &job.storage_key, job.archive_size, limits)
        .await
        .map_err(|e| ImportStop::InvalidArchive(e.to_string()))?;

    let mut state = RunState {
        cursor: job.cursor.clone(),
        progress: job.progress,
        report: job.report.clone(),
        budget: UnpackBudget::default(),
        batches_done: 0,
        max_batches,
    };

    // Parse top-level manifests once per worker attempt (bounded by `max_json_bytes` & `max_json_depth`).
    let mut temp_issues = Vec::new();
    let mut temp_trunc = 0u64;
    let users = read_optional_json_array::<SlackUser>(
        &index,
        &app.storage,
        "users.json",
        limits,
        &mut state.budget,
        &mut temp_issues,
        &mut temp_trunc,
    )
    .await
    .map_err(map_check_err)?;
    let convs =
        load_manifests(&index, &app.storage, limits, &mut state.budget, &mut temp_issues, &mut temp_trunc).await.map_err(map_check_err)?;

    // Record top-level manifest JSON issues only on the first pass (index 0 in Users) so resuming
    // does not duplicate the same manifest warning.
    if state.cursor.phase == ImportPhase::Users && state.cursor.user_index == 0 {
        for issue in temp_issues {
            push_issue(&mut state.report.issues, &mut state.report.issues_truncated, issue.kind, issue.location, issue.reason);
            state.report.entries_skipped += 1;
        }
    }

    if state.cursor.slack_team_id.is_empty() {
        state.cursor.slack_team_id = if !job.slack_team_id.is_empty() { job.slack_team_id.clone() } else { detect_team_id(&users) };
    }

    // Build deterministic folder -> conversation lookup, day-file list, and manifest pin list.
    let mut folder_to_slack_channel: HashMap<String, String> = HashMap::new();
    let mut manifest_pins: Vec<ManifestPinItem> = Vec::new();
    for conv in &convs {
        if !conv.folder.is_empty() {
            folder_to_slack_channel.insert(conv.folder.clone(), conv.slack_id.clone());
        }
        for pin in &conv.pins {
            if !pin.id.is_empty() {
                manifest_pins.push(ManifestPinItem {
                    slack_channel_id: conv.slack_id.clone(),
                    message_ts: pin.id.clone(),
                    pinned_by: pin.user.clone(),
                    pinned_at: pin.created,
                });
            }
        }
    }

    let mut day_files: Vec<DayFileTarget> = Vec::new();
    let mut orphan_folders: HashSet<String> = HashSet::new();
    for entry in index.entries() {
        let path = entry.path.as_str();
        if is_manifest_path(path) || path.starts_with("files/") {
            continue;
        }
        if let Some((folder, _)) = parse_day_file_path(path) {
            if let Some(slack_channel_id) = folder_to_slack_channel.get(folder) {
                day_files.push(DayFileTarget { path: path.to_owned(), slack_channel_id: slack_channel_id.clone() });
            } else if state.cursor.phase == ImportPhase::Users && state.cursor.user_index == 0 && orphan_folders.insert(folder.to_owned()) {
                state.report.entries_skipped += 1;
                push_issue(
                    &mut state.report.issues,
                    &mut state.report.issues_truncated,
                    ImportIssueKind::OrphanChannel,
                    folder.to_owned(),
                    "Skipped folder that does not match any channel in the archive manifests.".to_owned(),
                );
            }
        } else if state.cursor.phase == ImportPhase::Users && state.cursor.user_index == 0 {
            state.report.entries_skipped += 1;
            let reason = unsupported_slack_note(path).unwrap_or("Skipped unsupported file in the archive.").to_owned();
            push_issue(
                &mut state.report.issues,
                &mut state.report.issues_truncated,
                ImportIssueKind::UnsupportedEntry,
                path.to_owned(),
                reason,
            );
        }
    }

    state.progress.users_total = users.len() as u64;
    state.progress.channels_total = convs.len() as u64;
    state.progress.day_files_total = day_files.len() as u64;

    let archive_files = build_archive_file_map(&index);

    // Load existing ID mappings for this `(workspace, slack_team_id)` so lookups stay fast.
    let mut maps = load_workspace_maps(app, job.workspace, &state.cursor.slack_team_id).await?;

    // Phase 1: Users.
    if state.cursor.phase == ImportPhase::Users && run_users_phase(app, job, &users, &mut state, &mut maps).await? {
        return Ok(ImportRunOutcome::Stepped);
    }

    // Phase 2: Channels.
    if state.cursor.phase == ImportPhase::Channels && run_channels_phase(app, job, &convs, &mut state, &mut maps).await? {
        return Ok(ImportRunOutcome::Stepped);
    }

    // Phase 3: Messages, threads, reactions, inline pins, and files.
    if state.cursor.phase == ImportPhase::Messages
        && run_messages_phase(app, job, &index, &archive_files, &day_files, limits, &mut state, &mut maps).await?
    {
        return Ok(ImportRunOutcome::Stepped);
    }

    // Phase 4: Manifest pins.
    if state.cursor.phase == ImportPhase::Pins && run_pins_phase(app, job, &manifest_pins, &mut state, &maps).await? {
        return Ok(ImportRunOutcome::Stepped);
    }

    // Phase 5: Finalize & emit one reload event if anything was written.
    finalize_import(app, job, &mut state).await?;
    Ok(ImportRunOutcome::Completed)
}

/// Mutable state carried across phases and batches of one [`run_import`] attempt.
struct RunState {
    /// Current resumable cursor.
    cursor: ImportCursor,
    /// Cumulative progress counters.
    progress: ImportProgress,
    /// Cumulative final report.
    report: ImportReport,
    /// Cumulative decompressed byte budget for this run.
    budget: UnpackBudget,
    /// Number of committed batches executed in this invocation (used by `max_batches`).
    batches_done: usize,
    /// Optional test cap on batches per invocation.
    max_batches: Option<usize>,
}

impl RunState {
    /// Checks drain and duration limits before starting the next batch.
    fn check_limits(&self, app: &App, job: &ImportJob) -> Result<(), ImportStop> {
        if app.drain.is_stopping() {
            return Err(ImportStop::Draining);
        }
        let now = pg_timestamp(app.now()).map_err(|e| ImportStop::Internal(anyhow::anyhow!("{e}")))?;
        let max_dur = SignedDuration::try_from(app.imports.options.max_duration).unwrap_or(SignedDuration::from_secs(7200));
        if now.duration_since(job.attempt_started_at) >= max_dur {
            return Err(ImportStop::TimeLimitExceeded);
        }
        Ok(())
    }

    /// Marks one committed batch and reports whether `max_batches` has been reached.
    fn record_batch(&mut self) -> bool {
        self.batches_done += 1;
        self.max_batches.is_some_and(|cap| self.batches_done >= cap)
    }
}

/// Cached Slack-to-Rivet ID maps for the active `(workspace, slack_team_id)`.
struct WorkspaceMaps {
    /// Slack user ID -> Rivet `MemberId`.
    users: HashMap<String, MemberId>,
    /// Slack bot key -> Rivet `MemberId`.
    bots: HashMap<String, MemberId>,
    /// Slack channel ID -> Rivet `ChannelId`.
    channels: HashMap<String, ChannelId>,
    /// Existing workspace user group IDs (for round-tripping `<!subteam^uuid>`).
    groups: HashSet<GroupId>,
}

/// Loads existing `import_mappings` for users, bots, and channels plus active workspace group IDs.
async fn load_workspace_maps(app: &App, workspace: WorkspaceId, slack_team_id: &str) -> Result<WorkspaceMaps, ImportStop> {
    let rows: Vec<(String, String, Uuid)> = sqlx::query_as(
        "select entity_kind, slack_id, rivet_id
           from import_mappings
          where workspace_id = $1
            and slack_team_id = $2
            and entity_kind in ('user', 'bot', 'channel')",
    )
    .bind(workspace)
    .bind(slack_team_id)
    .fetch_all(&app.db)
    .await?;

    let mut users = HashMap::new();
    let mut bots = HashMap::new();
    let mut channels = HashMap::new();
    for (kind, slack_id, rivet_id) in rows {
        match kind.as_str() {
            "user" => {
                users.insert(slack_id, MemberId(rivet_id));
            }
            "bot" => {
                bots.insert(slack_id, MemberId(rivet_id));
            }
            "channel" => {
                channels.insert(slack_id, ChannelId(rivet_id));
            }
            _ => {}
        }
    }
    let groups: HashSet<GroupId> = sqlx::query_scalar("select id from user_groups where workspace_id = $1")
        .bind(workspace)
        .fetch_all(&app.db)
        .await?
        .into_iter()
        .collect();
    Ok(WorkspaceMaps { users, bots, channels, groups })
}

// -------------------------------------------------------------------------------------------------
// Phase 1: Users
// -------------------------------------------------------------------------------------------------

/// Imports `users.json` in short workspace-locked batches. Returns `true` if `max_batches` paused it.
async fn run_users_phase(
    app: &App,
    job: &ImportJob,
    users: &[SlackUser],
    state: &mut RunState,
    maps: &mut WorkspaceMaps,
) -> Result<bool, ImportStop> {
    let batch_size = app.imports.options.batch_size.max(1);
    loop {
        state.check_limits(app, job)?;
        let start = state.cursor.user_index.min(users.len());
        let end = (start + batch_size).min(users.len());
        let slice = &users[start..end];
        let done_phase = end >= users.len();

        let now = pg_timestamp(app.now())?;
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let mut change = Change::begin_background(app, job.workspace).await?;
        if !verify_running_lease(change.db(), app, job).await? {
            change.rollback().await;
            return Err(ImportStop::StoppedOrLost);
        }

        let mut new_users = Vec::new();
        let mut new_bots = Vec::new();
        for user in slice {
            if user.id.is_empty() {
                continue;
            }
            // Skip if already mapped and member still exists in this workspace.
            if let Some(&existing_id) = maps.users.get(&user.id) {
                let exists: bool = sqlx::query_scalar("select exists(select from members where workspace_id = $1 and id = $2)")
                    .bind(job.workspace)
                    .bind(existing_id)
                    .fetch_one(change.db())
                    .await?;
                if exists {
                    continue;
                }
            }

            let is_bot = user.is_bot || user.id.eq_ignore_ascii_case("USLACKBOT");
            let email = if is_bot { None } else { user.profile.email.as_deref().and_then(|raw| tidy_email(raw).ok()) };

            // Match existing human member ONLY when the account's email is verified, or when an
            // existing unclaimed imported row already owns that `import_email`. Never grant Slack
            // channels or direct messages to an unproven email address.
            let mut insert_email = email.clone();
            if let Some(ref clean_email) = email {
                let matched: Option<MemberId> = sqlx::query_scalar(
                    "select m.id
                       from members m
                       left join accounts a on a.id = m.account_id
                      where m.workspace_id = $1
                        and not m.is_bot
                        and ((a.email = $2::citext and a.email_verified_at is not null)
                             or (m.imported_unclaimed and m.import_email = $2::citext))
                      limit 1",
                )
                .bind(job.workspace)
                .bind(clean_email)
                .fetch_optional(change.db())
                .await?;
                if let Some(member_id) = matched {
                    upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "user", &user.id, member_id.0).await?;
                    new_users.push((user.id.clone(), member_id));
                    state.report.users_matched += 1;
                    continue;
                }

                let has_unverified: bool = sqlx::query_scalar(
                    "select exists(
                         select from members m
                         join accounts a on a.id = m.account_id
                        where m.workspace_id = $1
                          and not m.is_bot
                          and a.email = $2::citext
                          and a.email_verified_at is null
                     )",
                )
                .bind(job.workspace)
                .bind(clean_email)
                .fetch_one(change.db())
                .await?;
                if has_unverified {
                    if !job.skip_unverified_matches {
                        change.rollback().await;
                        return Err(ImportStop::InvalidArchive(
                            "Some workspace members match Slack users by an unverified email address. Ask these members to verify their email first, or start the import with skip_unverified_matches enabled.".to_owned(),
                        ));
                    }
                    // Owner opted to leave unverified members out of email matching: create a
                    // separate unlinked placeholder member (`import_email = null`) so the
                    // unverified account never gains access to imported channels or messages.
                    insert_email = None;
                    push_issue(
                        &mut state.report.issues,
                        &mut state.report.issues_truncated,
                        ImportIssueKind::UnverifiedEmailMatch,
                        format!("user:{}", user.id),
                        "Left out of email matching because an existing member has not verified this email. Imported as an unlinked placeholder member.".to_owned(),
                    );
                }
            }

            let member_id = MemberId::new();
            let (display_name, full_name) = derive_slack_user_names(user);
            let title = clean_profile_line(&user.profile.title, MAX_TITLE);
            let pronouns = clean_profile_line(&user.profile.pronouns, MAX_PRONOUNS);
            let phone = clean_profile_line(&user.profile.phone, MAX_PHONE);
            let time_zone = user.tz.as_deref().and_then(valid_time_zone);
            let deactivated_at = user.deleted.then_some(now_sql);

            if is_bot {
                sqlx::query(
                    "insert into members (
                         id, workspace_id, account_id, role, display_name, full_name,
                         title, pronouns, phone, time_zone, is_bot, imported_unclaimed, import_email,
                         deactivated_at, joined_at
                     )
                     values ($1, $2, null, 'member', $3, $4, $5, $6, $7, $8, true, false, null, $9, $10)",
                )
                .bind(member_id)
                .bind(job.workspace)
                .bind(&display_name)
                .bind(&full_name)
                .bind(&title)
                .bind(&pronouns)
                .bind(&phone)
                .bind(time_zone.as_deref())
                .bind(deactivated_at)
                .bind(now_sql)
                .execute(change.db())
                .await?;
                upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "user", &user.id, member_id.0).await?;
                new_users.push((user.id.clone(), member_id));
                if let Some(bot_id) = user.profile.bot_id.as_deref().filter(|b| !b.is_empty()) {
                    upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "bot", bot_id, member_id.0).await?;
                    new_bots.push((bot_id.to_owned(), member_id));
                }
                state.report.bots_created += 1;
            } else {
                let role = if user.is_restricted || user.is_ultra_restricted { Role::Guest } else { Role::Member };
                sqlx::query(
                    "insert into members (
                         id, workspace_id, account_id, role, display_name, full_name,
                         title, pronouns, phone, time_zone, is_bot, imported_unclaimed, import_email,
                         deactivated_at, joined_at
                     )
                     values ($1, $2, null, $3, $4, $5, $6, $7, $8, $9, false, true, $10, $11, $12)",
                )
                .bind(member_id)
                .bind(job.workspace)
                .bind(role)
                .bind(&display_name)
                .bind(&full_name)
                .bind(&title)
                .bind(&pronouns)
                .bind(&phone)
                .bind(time_zone.as_deref())
                .bind(insert_email.as_deref())
                .bind(deactivated_at)
                .bind(now_sql)
                .execute(change.db())
                .await?;
                upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "user", &user.id, member_id.0).await?;
                new_users.push((user.id.clone(), member_id));
                state.report.users_created += 1;
            }
            state.cursor.wrote_anything = true;
        }

        state.cursor.user_index = end;
        state.progress.users_done = end as u64;
        if done_phase {
            state.cursor.phase = ImportPhase::Channels;
            state.progress.phase = ImportPhase::Channels;
        }
        save_checkpoint(change.db(), app, job, state).await?;
        change.commit().await?;

        for (k, v) in new_users {
            maps.users.insert(k, v);
        }
        for (k, v) in new_bots {
            maps.bots.insert(k, v);
        }

        if done_phase {
            return Ok(state.record_batch());
        }
        if state.record_batch() {
            return Ok(true);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Phase 2: Channels, groups, DMs, and MPIMs
// -------------------------------------------------------------------------------------------------

/// Imports conversation manifests in short workspace-locked batches. Returns `true` if `max_batches`
/// paused it.
async fn run_channels_phase(
    app: &App,
    job: &ImportJob,
    convs: &[ManifestConv],
    state: &mut RunState,
    maps: &mut WorkspaceMaps,
) -> Result<bool, ImportStop> {
    let batch_size = (app.imports.options.batch_size / 2).max(1);
    loop {
        state.check_limits(app, job)?;
        let start = state.cursor.channel_index.min(convs.len());
        let end = (start + batch_size).min(convs.len());
        let slice = &convs[start..end];
        let done_phase = end >= convs.len();

        let now = pg_timestamp(app.now())?;
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let mut change = Change::begin_background(app, job.workspace).await?;
        if !verify_running_lease(change.db(), app, job).await? {
            change.rollback().await;
            return Err(ImportStop::StoppedOrLost);
        }

        let mut new_channels = Vec::new();
        for conv in slice {
            if conv.slack_id.is_empty() {
                continue;
            }
            let member_ids = resolve_member_list(&conv.members, &maps.users);

            // Already mapped on an earlier run: keep existing channel metadata untouched and add
            // only `(channel, member)` pairs that were never imported before so people who left or
            // were removed in Rivet are never added back.
            if let Some(&existing_id) = maps.channels.get(&conv.slack_id) {
                let exists: bool = sqlx::query_scalar("select exists(select from channels where workspace_id = $1 and id = $2)")
                    .bind(job.workspace)
                    .bind(existing_id)
                    .fetch_one(change.db())
                    .await?;
                if exists {
                    state.cursor.wrote_anything |= sync_imported_channel_members(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &conv.slack_id,
                        existing_id,
                        &conv.members,
                        &maps.users,
                    )
                    .await?;
                    continue;
                }
            }

            if conv.kind.is_direct() {
                if member_ids.is_empty() {
                    push_issue(
                        &mut state.report.issues,
                        &mut state.report.issues_truncated,
                        ImportIssueKind::Other,
                        conv.slack_id.clone(),
                        "Skipped direct message with no mapped members.".to_owned(),
                    );
                    continue;
                }
                let kind = if member_ids.len() > 2 { ChannelKind::Group } else { ChannelKind::Dm };
                let dm_key = member_ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
                let existing: Option<ChannelId> = sqlx::query_scalar("select id from channels where workspace_id = $1 and dm_key = $2")
                    .bind(job.workspace)
                    .bind(&dm_key)
                    .fetch_optional(change.db())
                    .await?;
                let channel_id = if let Some(id) = existing {
                    state.cursor.wrote_anything |= sync_imported_channel_members(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &conv.slack_id,
                        id,
                        &conv.members,
                        &maps.users,
                    )
                    .await?;
                    state.report.channels_merged += 1;
                    id
                } else {
                    let id = ChannelId::new();
                    let created_at = unix_or_now(conv.created, now);
                    let created_by = maps.users.get(&conv.creator).copied();
                    let archived_at = conv.archived.then_some(now_sql);
                    sqlx::query(
                        "insert into channels (
                             id, workspace_id, kind, name, topic, purpose, created_by, created_at,
                             archived_at, auto_join, member_count, last_seq, dm_key
                         )
                         values ($1, $2, $3, '', $4, $5, $6, $7, $8, false, 0, 0, $9)",
                    )
                    .bind(id)
                    .bind(job.workspace)
                    .bind(kind)
                    .bind(clean_profile_line(&conv.topic, MAX_TOPIC))
                    .bind(clean_profile_line(&conv.purpose, MAX_PURPOSE))
                    .bind(created_by)
                    .bind(jiff_sqlx::Timestamp::from(created_at))
                    .bind(archived_at)
                    .bind(&dm_key)
                    .execute(change.db())
                    .await?;
                    sync_imported_channel_members(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &conv.slack_id,
                        id,
                        &conv.members,
                        &maps.users,
                    )
                    .await?;
                    state.cursor.wrote_anything = true;
                    state.report.channels_created += 1;
                    id
                };
                upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "channel", &conv.slack_id, channel_id.0).await?;
                new_channels.push((conv.slack_id.clone(), channel_id));
                continue;
            }

            // Public or private named channel.
            let norm = sanitize_channel_name(&conv.raw_name, &conv.slack_id);
            let existing: Option<(ChannelId, ChannelKind)> =
                sqlx::query_as("select id, kind from channels where workspace_id = $1 and kind in ('public', 'private') and name = $2")
                    .bind(job.workspace)
                    .bind(&norm)
                    .fetch_optional(change.db())
                    .await?;

            let channel_id = match existing {
                Some((existing_id, existing_kind)) if conv.kind == ChannelKind::Public && existing_kind == ChannelKind::Public => {
                    // Only public merges with public by name, keeping existing topic/purpose/archived
                    // untouched and adding only never-imported `(channel, member)` pairs.
                    state.cursor.wrote_anything |= sync_imported_channel_members(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &conv.slack_id,
                        existing_id,
                        &conv.members,
                        &maps.users,
                    )
                    .await?;
                    state.report.channels_merged += 1;
                    existing_id
                }
                clash => {
                    state.cursor.wrote_anything = true;
                    let final_name = if clash.is_some() {
                        let existing_names: Vec<String> =
                            sqlx::query_scalar("select name from channels where workspace_id = $1 and kind in ('public', 'private')")
                                .bind(job.workspace)
                                .fetch_all(change.db())
                                .await?;
                        let mut used: HashSet<String> = existing_names.into_iter().collect();
                        let renamed = pick_disambiguated_name(&norm, &mut used);
                        state.report.channels_renamed += 1;
                        push_issue(
                            &mut state.report.issues,
                            &mut state.report.issues_truncated,
                            ImportIssueKind::ChannelRenamed,
                            format!("channel:{}", conv.slack_id),
                            "Created a separate renamed channel because private channels never merge by name.".to_owned(),
                        );
                        renamed
                    } else {
                        state.report.channels_created += 1;
                        norm
                    };
                    let id = ChannelId::new();
                    let created_at = unix_or_now(conv.created, now);
                    let created_by = maps.users.get(&conv.creator).copied();
                    let archived_at = conv.archived.then_some(now_sql);
                    sqlx::query(
                        "insert into channels (
                             id, workspace_id, kind, name, topic, purpose, created_by, created_at,
                             archived_at, auto_join, member_count, last_seq, dm_key
                         )
                         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, false, 0, 0, null)",
                    )
                    .bind(id)
                    .bind(job.workspace)
                    .bind(conv.kind)
                    .bind(&final_name)
                    .bind(clean_profile_line(&conv.topic, MAX_TOPIC))
                    .bind(clean_profile_line(&conv.purpose, MAX_PURPOSE))
                    .bind(created_by)
                    .bind(jiff_sqlx::Timestamp::from(created_at))
                    .bind(archived_at)
                    .execute(change.db())
                    .await?;
                    sync_imported_channel_members(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &conv.slack_id,
                        id,
                        &conv.members,
                        &maps.users,
                    )
                    .await?;
                    id
                }
            };
            upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "channel", &conv.slack_id, channel_id.0).await?;
            new_channels.push((conv.slack_id.clone(), channel_id));
        }

        state.cursor.channel_index = end;
        state.progress.channels_done = end as u64;
        if done_phase {
            state.cursor.phase = ImportPhase::Messages;
            state.progress.phase = ImportPhase::Messages;
        }
        save_checkpoint(change.db(), app, job, state).await?;
        change.commit().await?;

        for (k, v) in new_channels {
            maps.channels.insert(k, v);
        }

        if done_phase {
            return Ok(state.record_batch());
        }
        if state.record_batch() {
            return Ok(true);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Phase 3: Messages, threads, edits, reactions, inline pins, and files
// -------------------------------------------------------------------------------------------------

/// Prepared file stored in object storage outside the workspace lock, ready to attach inside a
/// short [`Change`] batch.
#[derive(Clone, Debug)]
struct PreparedFile {
    /// Slack file ID (empty if none).
    slack_file_id: String,
    /// Timestamped UUIDv7 file ID.
    file_id: FileId,
    /// Display filename cleaned with `rivet_core::file::clean_name`.
    name: String,
    /// Stored byte length.
    size: i64,
    /// Magic-byte sniffed MIME type.
    media_type: String,
    /// Coarse [`FileKind`].
    kind: FileKind,
    /// Original image width if thumbnailed.
    width: Option<i32>,
    /// Original image height if thumbnailed.
    height: Option<i32>,
    /// Object-storage key for the main bytes (claimed in `storage_deletions`).
    storage_key: String,
    /// Optional thumbnail key (claimed in `storage_deletions`).
    thumbnail_key: Option<String>,
    /// Optional thumbnail MIME type.
    thumbnail_media_type: Option<String>,
    /// Optional thumbnail byte size.
    thumbnail_size: Option<i64>,
    /// Uploader Slack user ID (resolved inside the batch).
    uploader_slack_id: Option<String>,
    /// Original upload timestamp.
    created_at: Timestamp,
}

/// Imports daily message files in deterministic order and short workspace-locked batches.
/// Returns `true` if `max_batches` paused execution.
#[expect(clippy::too_many_arguments, reason = "explicit import context avoids duplicating runtime handles")]
async fn run_messages_phase(
    app: &App,
    job: &ImportJob,
    index: &ArchiveIndex,
    archive_files: &HashMap<String, String>,
    day_files: &[DayFileTarget],
    limits: ArchiveLimits,
    state: &mut RunState,
    maps: &mut WorkspaceMaps,
) -> Result<bool, ImportStop> {
    let batch_size = app.imports.options.batch_size.max(1);
    while state.cursor.day_file_index < day_files.len() {
        state.check_limits(app, job)?;
        let target = &day_files[state.cursor.day_file_index];
        let Some(channel_id) = maps.channels.get(&target.slack_channel_id).copied() else {
            state.cursor.day_file_index += 1;
            state.cursor.message_index = 0;
            state.progress.day_files_done = state.cursor.day_file_index as u64;
            continue;
        };
        let Some(entry) = index.get(&target.path) else {
            state.cursor.day_file_index += 1;
            state.cursor.message_index = 0;
            state.progress.day_files_done = state.cursor.day_file_index as u64;
            continue;
        };

        // Read and parse one day file outside any workspace lock.
        let mut parse_issues = Vec::new();
        let mut parse_trunc = 0u64;
        let mut day_msgs = read_json_array_entry::<SlackMessage>(
            index,
            &app.storage,
            entry,
            limits,
            &mut state.budget,
            &mut parse_issues,
            &mut parse_trunc,
        )
        .await
        .map_err(|e| ImportStop::InvalidArchive(e.to_string()))?;

        if !parse_issues.is_empty() {
            // Broken JSON or nesting/length violation in this single day file: record clearly and
            // move on without crashing or holding back other channels.
            let mut change = Change::begin_background(app, job.workspace).await?;
            if !verify_running_lease(change.db(), app, job).await? {
                change.rollback().await;
                return Err(ImportStop::StoppedOrLost);
            }
            for issue in parse_issues {
                push_issue(&mut state.report.issues, &mut state.report.issues_truncated, issue.kind, issue.location, issue.reason);
                state.report.entries_skipped += 1;
            }
            state.cursor.day_file_index += 1;
            state.cursor.message_index = 0;
            state.progress.day_files_done = state.cursor.day_file_index as u64;
            if state.cursor.day_file_index >= day_files.len() {
                state.cursor.phase = ImportPhase::Pins;
                state.progress.phase = ImportPhase::Pins;
            }
            save_checkpoint(change.db(), app, job, state).await?;
            change.commit().await?;
            if state.record_batch() {
                return Ok(true);
            }
            continue;
        }

        // Sort messages chronologically by parsed Slack `ts` so roots precede replies on the same day.
        day_msgs.sort_by_key(|m| parse_slack_ts(&m.ts).unwrap_or((0, 0)));

        if day_msgs.is_empty() {
            let mut change = Change::begin_background(app, job.workspace).await?;
            if !verify_running_lease(change.db(), app, job).await? {
                change.rollback().await;
                return Err(ImportStop::StoppedOrLost);
            }
            state.cursor.day_file_index += 1;
            state.cursor.message_index = 0;
            state.progress.day_files_done = state.cursor.day_file_index as u64;
            if state.cursor.day_file_index >= day_files.len() {
                state.cursor.phase = ImportPhase::Pins;
                state.progress.phase = ImportPhase::Pins;
            }
            save_checkpoint(change.db(), app, job, state).await?;
            change.commit().await?;
            if state.record_batch() {
                return Ok(true);
            }
            continue;
        }

        while state.cursor.message_index < day_msgs.len() {
            state.check_limits(app, job)?;
            let start = state.cursor.message_index;
            let end = (start + batch_size).min(day_msgs.len());
            let slice = &day_msgs[start..end];
            let finished_day = end >= day_msgs.len();

            // Pre-check which Slack message keys in this batch are already mapped so we skip file
            // unpacking/downloading for duplicates outside the workspace lock.
            let batch_keys: Vec<String> =
                slice.iter().filter(|m| !m.ts.is_empty()).map(|m| message_mapping_key(&target.slack_channel_id, &m.ts)).collect();
            let already_mapped: HashSet<String> = if batch_keys.is_empty() {
                HashSet::new()
            } else {
                sqlx::query_scalar(
                    "select slack_id from import_mappings
                      where workspace_id = $1 and slack_team_id = $2 and entity_kind = 'message' and slack_id = any($3)",
                )
                .bind(job.workspace)
                .bind(&state.cursor.slack_team_id)
                .bind(&batch_keys)
                .fetch_all(&app.db)
                .await?
                .into_iter()
                .collect()
            };

            // Stage 1 (outside workspace lock): unpack, copy, or download files for new messages.
            let now = pg_timestamp(app.now())?;
            let mut prepared_by_msg: Vec<Vec<PreparedFile>> = Vec::with_capacity(slice.len());
            let mut batch_prepared: HashMap<String, PreparedFile> = HashMap::new();
            let mut all_claimed_keys: Vec<String> = Vec::new();
            let mut file_issues: Vec<ImportIssue> = Vec::new();
            let mut batch_files_failed = 0u64;
            let mut batch_files_skipped = 0u64;

            for msg in slice {
                let mut msg_prepared = Vec::new();
                let key = message_mapping_key(&target.slack_channel_id, &msg.ts);
                let skip_msg = msg.ts.is_empty()
                    || msg.rivet_held.is_some()
                    || (!msg.kind.is_empty() && msg.kind != "message")
                    || already_mapped.contains(&key);
                if !skip_msg {
                    let files_list = message_files(msg);
                    for (idx, sf) in files_list.into_iter().enumerate() {
                        if idx >= MAX_PER_MESSAGE {
                            batch_files_skipped += 1;
                            file_issues.push(ImportIssue {
                                kind: ImportIssueKind::FileSkipped,
                                location: format!("file:{}", file_label_id(sf)),
                                reason: format!("Skipped extra file beyond Rivet's {MAX_PER_MESSAGE}-file per-message limit."),
                            });
                            continue;
                        }

                        let preparation = async {
                            // Each message needs its own attachment, even when Slack reuses a file.
                            if !sf.id.is_empty() {
                                if let Some(prior) = batch_prepared.get(&sf.id) {
                                    return Ok(copy_prepared_file(app, prior, sf, now).await);
                                }
                                let mapped_file: Option<FileId> = sqlx::query_scalar(
                                    "select rivet_id
                                       from import_mappings
                                      where workspace_id = $1 and slack_team_id = $2 and entity_kind = 'file' and slack_id = $3",
                                )
                                .bind(job.workspace)
                                .bind(&state.cursor.slack_team_id)
                                .bind(&sf.id)
                                .fetch_optional(&app.db)
                                .await?;
                                if let Some(id) = mapped_file
                                    && let Some(copy) = copy_existing_db_file(app, job.workspace, id, sf, now).await?
                                {
                                    return Ok(copy);
                                }
                            }
                            Ok(prepare_one_file(app, job, index, archive_files, sf, limits, &mut state.budget, now).await)
                        };
                        let resolved = match prepare_with_lease(app, job, preparation).await {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                release_all_keys(app, &all_claimed_keys).await;
                                return Err(error);
                            }
                        };
                        match resolved {
                            FilePrepOutcome::Prepared(pf) => {
                                all_claimed_keys.push(pf.storage_key.clone());
                                if let Some(ref tk) = pf.thumbnail_key {
                                    all_claimed_keys.push(tk.clone());
                                }
                                if !pf.slack_file_id.is_empty() {
                                    batch_prepared.entry(pf.slack_file_id.clone()).or_insert_with(|| pf.clone());
                                }
                                msg_prepared.push(pf);
                            }
                            FilePrepOutcome::Skipped(issue) => {
                                batch_files_skipped += 1;
                                if let Some(issue) = issue {
                                    file_issues.push(issue);
                                }
                            }
                            FilePrepOutcome::Failed(issue) => {
                                batch_files_failed += 1;
                                file_issues.push(issue);
                            }
                        }
                    }
                }
                prepared_by_msg.push(msg_prepared);
            }

            // Stage 2 (short workspace lock): insert messages, reactions, mentions, files, and pins.
            let mut change = match Change::begin_background(app, job.workspace).await {
                Ok(change) => change,
                Err(err) => {
                    release_all_keys(app, &all_claimed_keys).await;
                    return Err(err.into());
                }
            };
            if !verify_running_lease(change.db(), app, job).await? {
                change.rollback().await;
                release_all_keys(app, &all_claimed_keys).await;
                return Err(ImportStop::StoppedOrLost);
            }

            let mut kept_keys: HashSet<String> = HashSet::new();
            let mut touched_roots: HashSet<MessageId> = HashSet::new();
            let mut new_users = Vec::new();
            let mut new_bots = Vec::new();

            for (msg, prepared_files) in slice.iter().zip(prepared_by_msg) {
                if msg.ts.is_empty() || msg.rivet_held.is_some() || (!msg.kind.is_empty() && msg.kind != "message") {
                    state.report.messages_skipped += 1;
                    state.progress.messages_skipped += 1;
                    continue;
                }
                let map_key = message_mapping_key(&target.slack_channel_id, &msg.ts);
                let exists_now: Option<Uuid> = sqlx::query_scalar(
                    "select rivet_id from import_mappings
                      where workspace_id = $1 and slack_team_id = $2 and entity_kind = 'message' and slack_id = $3",
                )
                .bind(job.workspace)
                .bind(&state.cursor.slack_team_id)
                .bind(&map_key)
                .fetch_optional(change.db())
                .await?;
                if exists_now.is_some() {
                    state.report.messages_skipped += 1;
                    state.progress.messages_skipped += 1;
                    continue;
                }

                let Some((ts_secs, ts_usec)) = parse_slack_ts(&msg.ts) else {
                    state.report.messages_skipped += 1;
                    state.progress.messages_skipped += 1;
                    push_issue(
                        &mut state.report.issues,
                        &mut state.report.issues_truncated,
                        ImportIssueKind::Other,
                        target.path.clone(),
                        "Skipped a message with an invalid Slack timestamp.".to_owned(),
                    );
                    continue;
                };
                let created_at = timestamp_from_secs_usec(ts_secs, ts_usec, now);
                let edited_at =
                    msg.edited.as_ref().and_then(|e| parse_slack_ts(&e.ts)).map(|(s, u)| timestamp_from_secs_usec(s, u, created_at));

                let (kind, mut text, deleted_at, broadcast) = convert_message_body(msg, maps);
                if text.chars().count() > MAX_TEXT {
                    text = text.chars().take(MAX_TEXT).collect();
                    push_issue(
                        &mut state.report.issues,
                        &mut state.report.issues_truncated,
                        ImportIssueKind::MessageTruncated,
                        format!("{}:{}", target.slack_channel_id, msg.ts),
                        format!("Message exceeded {MAX_TEXT} characters and was truncated."),
                    );
                }
                // Never drop an empty message silently: record why it was skipped in the report.
                if kind.is_user() && text.trim().is_empty() && deleted_at.is_none() && prepared_files.is_empty() {
                    state.report.messages_skipped += 1;
                    state.progress.messages_skipped += 1;
                    push_issue(
                        &mut state.report.issues,
                        &mut state.report.issues_truncated,
                        ImportIssueKind::Other,
                        format!("{}:{}", target.slack_channel_id, msg.ts),
                        "Skipped an empty message with no text or imported files.".to_owned(),
                    );
                    continue;
                }

                // A skipped message must not create a placeholder author that clients never learn about.
                let author_id = resolve_message_author(
                    change.db(),
                    job.workspace,
                    &state.cursor.slack_team_id,
                    msg,
                    maps,
                    &mut new_users,
                    &mut new_bots,
                    &mut state.report,
                    now,
                )
                .await?;

                // Resolve thread root if this is a reply (`thread_ts` present and distinct from `ts`).
                let thread_id = if let Some(ref tts) = msg.thread_ts
                    && !tts.is_empty()
                    && tts != &msg.ts
                {
                    let root_key = message_mapping_key(&target.slack_channel_id, tts);
                    let root_uuid: Option<Uuid> = sqlx::query_scalar(
                        "select im.rivet_id
                           from import_mappings im
                           join messages m on m.id = im.rivet_id
                          where im.workspace_id = $1
                            and im.slack_team_id = $2
                            and im.entity_kind = 'message'
                            and im.slack_id = $3
                            and m.channel_id = $4
                            and m.thread_id is null",
                    )
                    .bind(job.workspace)
                    .bind(&state.cursor.slack_team_id)
                    .bind(&root_key)
                    .bind(channel_id)
                    .fetch_optional(change.db())
                    .await?;
                    if root_uuid.is_none() {
                        state.report.orphan_replies += 1;
                        push_issue(
                            &mut state.report.issues,
                            &mut state.report.issues_truncated,
                            ImportIssueKind::OrphanThreadReply,
                            format!("{}:{}", target.slack_channel_id, msg.ts),
                            "Imported thread reply as a channel message because its parent message was not found.".to_owned(),
                        );
                    }
                    root_uuid.map(MessageId)
                } else {
                    None
                };
                let effective_broadcast = thread_id.is_some() && broadcast;

                let seq = allocate_unique_import_seq(change.db(), channel_id, ts_secs, ts_usec).await?;
                let msg_id = MessageId(timestamped_uuid_v7(created_at));
                let mentions =
                    if kind.is_user() && deleted_at.is_none() { markup::mentions(&text) } else { rivet_core::event::Mentions::default() };
                let has_link = kind.is_user() && deleted_at.is_none() && markup::has_link(&text);

                sqlx::query(
                    "insert into messages (
                         id, workspace_id, channel_id, seq, author_id, kind, text, thread_id,
                         broadcast, mentions_everyone, has_link, nonce, created_at, edited_at, deleted_at
                     )
                     values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
                )
                .bind(msg_id)
                .bind(job.workspace)
                .bind(channel_id)
                .bind(seq)
                .bind(author_id)
                .bind(kind)
                .bind(&text)
                .bind(thread_id)
                .bind(effective_broadcast)
                .bind(mentions.everyone)
                .bind(has_link)
                .bind(Uuid::now_v7())
                .bind(jiff_sqlx::Timestamp::from(created_at))
                .bind(edited_at.map(jiff_sqlx::Timestamp::from))
                .bind(deleted_at.map(jiff_sqlx::Timestamp::from))
                .execute(change.db())
                .await?;

                upsert_mapping(change.db(), job.workspace, &state.cursor.slack_team_id, "message", &map_key, msg_id.0).await?;

                if let Some(root) = thread_id {
                    touched_roots.insert(root);
                }

                // Insert mention rows (negative `seq` guarantees zero unread mention counts).
                if !mentions.members.is_empty() {
                    sqlx::query(
                        "insert into mentions (member_id, channel_id, seq, message_id, thread_id)
                         select m.id, $3, $4, $5, $6
                           from members m
                          where m.workspace_id = $1
                            and m.id = any($2)
                            and m.id <> $7
                         on conflict do nothing",
                    )
                    .bind(job.workspace)
                    .bind(&mentions.members)
                    .bind(channel_id)
                    .bind(seq)
                    .bind(msg_id)
                    .bind(thread_id)
                    .bind(author_id)
                    .execute(change.db())
                    .await?;
                }

                // Insert reactions (preserving skin tones and custom short names).
                if deleted_at.is_none() && !msg.reactions.is_empty() {
                    let mut distinct_emoji = 0usize;
                    for reaction in &msg.reactions {
                        let Some(emoji_name) = normalize_reaction_name(&reaction.name) else {
                            state.report.reactions_skipped += reaction.users.len() as u64;
                            continue;
                        };
                        if distinct_emoji >= MAX_REACTIONS_PER_MESSAGE {
                            state.report.reactions_skipped += reaction.users.len() as u64;
                            continue;
                        }
                        let mut added_any = false;
                        for slack_uid in &reaction.users {
                            let Some(&member_id) = maps.users.get(slack_uid) else {
                                state.report.reactions_skipped += 1;
                                continue;
                            };
                            let inserted = sqlx::query(
                                "insert into reactions (message_id, member_id, emoji, created_at)
                                 values ($1, $2, $3, $4)
                                 on conflict do nothing",
                            )
                            .bind(msg_id)
                            .bind(member_id)
                            .bind(&emoji_name)
                            .bind(jiff_sqlx::Timestamp::from(created_at))
                            .execute(change.db())
                            .await?;
                            if inserted.rows_affected() > 0 {
                                state.report.reactions_imported += 1;
                                state.progress.reactions_imported += 1;
                                added_any = true;
                            }
                        }
                        if added_any {
                            distinct_emoji += 1;
                        }
                    }
                }

                // Attach prepared files to this message.
                for (position, pf) in prepared_files.into_iter().enumerate() {
                    let uploader = pf.uploader_slack_id.as_deref().and_then(|uid| maps.users.get(uid).copied()).unwrap_or(author_id);
                    if !files::keep_key(change.db(), &pf.storage_key).await? {
                        state.report.files_failed += 1;
                        state.progress.files_failed += 1;
                        continue;
                    }
                    kept_keys.insert(pf.storage_key.clone());
                    let (thumb_key, thumb_mime, thumb_size) = if let Some(ref tk) = pf.thumbnail_key {
                        if files::keep_key(change.db(), tk).await? {
                            kept_keys.insert(tk.clone());
                            (Some(tk.clone()), pf.thumbnail_media_type.clone(), pf.thumbnail_size)
                        } else {
                            (None, None, None)
                        }
                    } else {
                        (None, None, None)
                    };
                    let pos = i16::try_from(position).unwrap_or(i16::MAX);
                    sqlx::query(
                        "insert into files (
                             id, workspace_id, uploaded_by, message_id, channel_id, position,
                             name, size, media_type, kind, width, height,
                             storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size, created_at
                         )
                         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
                    )
                    .bind(pf.file_id)
                    .bind(job.workspace)
                    .bind(uploader)
                    .bind(msg_id)
                    .bind(channel_id)
                    .bind(pos)
                    .bind(&pf.name)
                    .bind(pf.size)
                    .bind(&pf.media_type)
                    .bind(pf.kind)
                    .bind(pf.width)
                    .bind(pf.height)
                    .bind(&pf.storage_key)
                    .bind(thumb_key)
                    .bind(thumb_mime)
                    .bind(thumb_size)
                    .bind(jiff_sqlx::Timestamp::from(pf.created_at))
                    .execute(change.db())
                    .await?;
                    if !pf.slack_file_id.is_empty() {
                        insert_mapping_if_absent(
                            change.db(),
                            job.workspace,
                            &state.cursor.slack_team_id,
                            "file",
                            &pf.slack_file_id,
                            pf.file_id.0,
                        )
                        .await?;
                    }
                    state.report.files_imported += 1;
                    state.progress.files_imported += 1;
                }

                // Inline message pins (`pinned_to` / `pinned_info`).
                if kind.is_user() && deleted_at.is_none() && msg.pinned_to.iter().any(|ch| ch == &target.slack_channel_id) {
                    let info = msg.pinned_info.get(&target.slack_channel_id);
                    let pinned_by = info.and_then(|i| maps.users.get(&i.pinned_by).copied()).unwrap_or(author_id);
                    let pinned_at = info.filter(|i| i.pinned_ts > 0).map_or(created_at, |i| unix_or_now(i.pinned_ts, created_at));
                    let pinned = insert_pin_if_new(
                        change.db(),
                        job.workspace,
                        &state.cursor.slack_team_id,
                        &target.slack_channel_id,
                        &msg.ts,
                        channel_id,
                        msg_id,
                        pinned_by,
                        seq,
                        pinned_at,
                    )
                    .await?;
                    if pinned {
                        state.report.pins_imported += 1;
                        state.progress.pins_imported += 1;
                    }
                }

                state.report.messages_imported += 1;
                state.progress.messages_imported += 1;
                state.cursor.wrote_anything = true;
            }

            // Recompute thread summaries for every thread root touched in this batch.
            for root in touched_roots {
                sqlx::query(
                    "update messages
                        set (reply_count, last_reply_seq, last_reply_at) = (
                            select count(*), max(seq), max(created_at)
                              from messages
                             where thread_id = $1 and deleted_at is null
                        )
                      where id = $1",
                )
                .bind(root)
                .execute(change.db())
                .await?;
            }

            state.report.files_failed += batch_files_failed;
            state.progress.files_failed += batch_files_failed;
            state.report.files_skipped += batch_files_skipped;
            for issue in file_issues {
                push_issue(&mut state.report.issues, &mut state.report.issues_truncated, issue.kind, issue.location, issue.reason);
            }

            if finished_day {
                state.cursor.day_file_index += 1;
                state.cursor.message_index = 0;
                state.progress.day_files_done = state.cursor.day_file_index as u64;
                if state.cursor.day_file_index >= day_files.len() {
                    state.cursor.phase = ImportPhase::Pins;
                    state.progress.phase = ImportPhase::Pins;
                }
            } else {
                state.cursor.message_index = end;
            }

            if let Err(error) = save_checkpoint(change.db(), app, job, state).await {
                change.rollback().await;
                release_all_keys(app, &all_claimed_keys).await;
                return Err(error);
            }
            let commit_res = change.commit().await;
            if let Err(err) = commit_res {
                release_all_keys(app, &all_claimed_keys).await;
                return Err(err.into());
            }

            // Release any prepared keys that were not kept (e.g., race with duplicate).
            let unused: Vec<String> = all_claimed_keys.into_iter().filter(|k| !kept_keys.contains(k)).collect();
            release_all_keys(app, &unused).await;

            for (k, v) in new_users {
                maps.users.insert(k, v);
            }
            for (k, v) in new_bots {
                maps.bots.insert(k, v);
            }

            if state.record_batch() {
                return Ok(true);
            }
            if finished_day {
                break;
            }
        }
    }

    if state.cursor.phase == ImportPhase::Messages {
        state.cursor.phase = ImportPhase::Pins;
        state.progress.phase = ImportPhase::Pins;
    }
    Ok(false)
}

// -------------------------------------------------------------------------------------------------
// Phase 4: Manifest pins
// -------------------------------------------------------------------------------------------------

/// Applies pins listed in `channels.json`/`groups.json`/`dms.json`/`mpims.json` in batches.
async fn run_pins_phase(
    app: &App,
    job: &ImportJob,
    pins: &[ManifestPinItem],
    state: &mut RunState,
    maps: &WorkspaceMaps,
) -> Result<bool, ImportStop> {
    let batch_size = app.imports.options.batch_size.max(1);
    loop {
        state.check_limits(app, job)?;
        let start = state.cursor.pin_index.min(pins.len());
        let end = (start + batch_size).min(pins.len());
        let slice = &pins[start..end];
        let done_phase = end >= pins.len();

        let now = pg_timestamp(app.now())?;
        let mut change = Change::begin_background(app, job.workspace).await?;
        if !verify_running_lease(change.db(), app, job).await? {
            change.rollback().await;
            return Err(ImportStop::StoppedOrLost);
        }

        for pin in slice {
            let Some(&channel_id) = maps.channels.get(&pin.slack_channel_id) else {
                state.report.pins_skipped += 1;
                continue;
            };
            let msg_key = message_mapping_key(&pin.slack_channel_id, &pin.message_ts);
            let msg_row: Option<(MessageId, EventSeq, MemberId, MessageKind, bool)> = sqlx::query_as(
                "select m.id, m.seq, m.author_id, m.kind, m.deleted_at is not null
                   from import_mappings im
                   join messages m on m.id = im.rivet_id
                  where im.workspace_id = $1
                    and im.slack_team_id = $2
                    and im.entity_kind = 'message'
                    and im.slack_id = $3
                    and m.channel_id = $4",
            )
            .bind(job.workspace)
            .bind(&state.cursor.slack_team_id)
            .bind(&msg_key)
            .bind(channel_id)
            .fetch_optional(change.db())
            .await?;
            let Some((msg_id, msg_seq, msg_author, msg_kind, deleted)) = msg_row else {
                state.report.pins_skipped += 1;
                continue;
            };
            if deleted || !msg_kind.is_user() {
                state.report.pins_skipped += 1;
                continue;
            }
            let pinned_by = maps.users.get(&pin.pinned_by).copied().unwrap_or(msg_author);
            let pinned_at = unix_or_now(pin.pinned_at, now);
            let inserted = insert_pin_if_new(
                change.db(),
                job.workspace,
                &state.cursor.slack_team_id,
                &pin.slack_channel_id,
                &pin.message_ts,
                channel_id,
                msg_id,
                pinned_by,
                msg_seq,
                pinned_at,
            )
            .await?;
            if inserted {
                state.report.pins_imported += 1;
                state.progress.pins_imported += 1;
                state.cursor.wrote_anything = true;
            } else {
                state.report.pins_skipped += 1;
            }
        }

        state.cursor.pin_index = end;
        if done_phase {
            state.cursor.phase = ImportPhase::Finalize;
            state.progress.phase = ImportPhase::Finalize;
        }
        save_checkpoint(change.db(), app, job, state).await?;
        change.commit().await?;

        if done_phase {
            return Ok(state.record_batch());
        }
        if state.record_batch() {
            return Ok(true);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Phase 5: Finalize & notify open clients once
// -------------------------------------------------------------------------------------------------

/// Finalizes a completed import inside one short [`Change`]: emits one [`Event::WorkspaceImported`]
/// when new workspace data was written, marks `completed`, and wipes `encrypted_slack_token`.
async fn finalize_import(app: &App, job: &ImportJob, state: &mut RunState) -> Result<(), ImportStop> {
    let mut change = Change::begin_background(app, job.workspace).await?;
    let cursor_json = serde_json::to_value(&state.cursor).map_err(|e| ImportStop::Internal(e.into()))?;
    let progress_json = serde_json::to_value(state.progress).map_err(|e| ImportStop::Internal(e.into()))?;
    let report_json = serde_json::to_value(&state.report).map_err(|e| ImportStop::Internal(e.into()))?;

    let now_sql = jiff_sqlx::Timestamp::from(pg_timestamp(app.now())?);
    let updated = sqlx::query(
        "update workspace_imports
            set status = 'completed',
                slack_team_id = $3,
                cursor_state = $4,
                progress_state = $5,
                report_state = $6,
                encrypted_slack_token = null,
                lease_token = null,
                lease_expires_at = null,
                finished_at = $7,
                updated_at = $7
          where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $7",
    )
    .bind(job.id)
    .bind(job.lease_token)
    .bind(&state.cursor.slack_team_id)
    .bind(cursor_json)
    .bind(progress_json)
    .bind(report_json)
    .bind(now_sql)
    .execute(change.db())
    .await?;

    // Only the worker that completed the job may publish the reload.
    if updated.rows_affected() == 0 {
        return Err(ImportStop::StoppedOrLost);
    }
    if state.cursor.wrote_anything {
        change.log(Audience::Workspace, &Event::WorkspaceImported).await?;
    }
    change.commit().await?;
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// Database & file helpers
// -------------------------------------------------------------------------------------------------

/// Checks ownership before a batch starts. Its checkpoint checks again before commit.
async fn verify_running_lease(db: &mut PgConnection, app: &App, job: &ImportJob) -> Result<bool, ImportStop> {
    let alive = sqlx::query_scalar(
        "select exists(select from workspace_imports
          where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $3)",
    )
    .bind(job.id)
    .bind(job.lease_token)
    .bind(jiff_sqlx::Timestamp::from(pg_timestamp(app.now())?))
    .fetch_one(db)
    .await?;
    Ok(alive)
}

/// Keeps the same file operation in progress while renewing the lease outside the workspace lock.
async fn prepare_with_lease(
    app: &App,
    job: &ImportJob,
    preparation: impl Future<Output = Result<FilePrepOutcome, ImportStop>>,
) -> Result<FilePrepOutcome, ImportStop> {
    let ttl = app.imports.options.lease_ttl;
    let interval = SignedDuration::try_from(ttl / 3).unwrap_or(SignedDuration::from_secs(20));
    let ttl = SignedDuration::try_from(ttl).unwrap_or(SignedDuration::from_secs(60));
    // Check before each file and every third of a lease during slow transfers.
    // Pin once so a timer tick never restarts a download. Returning early drops the upload.
    // The storage sweep can reclaim its key because only a committed batch keeps it.
    tokio::pin!(preparation);
    loop {
        let now = pg_timestamp(app.now())?;
        let renewed = sqlx::query(
            "update workspace_imports
                set lease_expires_at = $3, updated_at = $4
              where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $4",
        )
        .bind(job.id)
        .bind(job.lease_token)
        .bind(jiff_sqlx::Timestamp::from(now.checked_add(ttl).unwrap_or(now)))
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&app.db)
        .await?;
        if renewed.rows_affected() == 0 {
            return Err(ImportStop::StoppedOrLost);
        }
        tokio::select! {
            result = &mut preparation => return result,
            () = app.clock.sleep_until(now.checked_add(interval).unwrap_or(now)) => {}
        }
    }
}

/// Persists cursor, progress, report, and renewed lease expiry atomically inside a batch transaction.
async fn save_checkpoint(db: &mut PgConnection, app: &App, job: &ImportJob, state: &RunState) -> Result<(), ImportStop> {
    let cursor_json = serde_json::to_value(&state.cursor).map_err(|e| ImportStop::Internal(e.into()))?;
    let progress_json = serde_json::to_value(state.progress).map_err(|e| ImportStop::Internal(e.into()))?;
    let report_json = serde_json::to_value(&state.report).map_err(|e| ImportStop::Internal(e.into()))?;

    let now = pg_timestamp(app.now())?;
    let lease_ttl = SignedDuration::try_from(app.imports.options.lease_ttl).unwrap_or(SignedDuration::from_secs(60));
    let next_lease = now.checked_add(lease_ttl).unwrap_or(now);
    let updated = sqlx::query(
        "update workspace_imports
            set slack_team_id = $3,
                cursor_state = $4,
                progress_state = $5,
                report_state = $6,
                lease_expires_at = $7,
                updated_at = $8
          where id = $1 and status = 'running' and lease_token = $2 and lease_expires_at > $8",
    )
    .bind(job.id)
    .bind(job.lease_token)
    .bind(&state.cursor.slack_team_id)
    .bind(cursor_json)
    .bind(progress_json)
    .bind(report_json)
    .bind(jiff_sqlx::Timestamp::from(next_lease))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(db)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(ImportStop::StoppedOrLost);
    }
    Ok(())
}

/// Inserts or updates a Slack-to-Rivet ID mapping row idempotently.
async fn upsert_mapping(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    slack_team_id: &str,
    entity_kind: &str,
    slack_id: &str,
    rivet_id: Uuid,
) -> Result<(), ImportStop> {
    sqlx::query(
        "insert into import_mappings (workspace_id, slack_team_id, entity_kind, slack_id, rivet_id)
         values ($1, $2, $3, $4, $5)
         on conflict (workspace_id, slack_team_id, entity_kind, slack_id) do update
            set rivet_id = excluded.rivet_id",
    )
    .bind(workspace)
    .bind(slack_team_id)
    .bind(entity_kind)
    .bind(slack_id)
    .bind(rivet_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Inserts a Slack-to-Rivet ID mapping row only if no mapping exists yet for that key.
async fn insert_mapping_if_absent(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    slack_team_id: &str,
    entity_kind: &str,
    slack_id: &str,
    rivet_id: Uuid,
) -> Result<(), ImportStop> {
    sqlx::query(
        "insert into import_mappings (workspace_id, slack_team_id, entity_kind, slack_id, rivet_id)
         values ($1, $2, $3, $4, $5)
         on conflict (workspace_id, slack_team_id, entity_kind, slack_id) do nothing",
    )
    .bind(workspace)
    .bind(slack_team_id)
    .bind(entity_kind)
    .bind(slack_id)
    .bind(rivet_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Adds eligible members and returns whether anyone joined the channel.
/// Guests keep their current memberships. Saving each pair also prevents later imports from adding people back after they leave.
async fn sync_imported_channel_members(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    slack_team_id: &str,
    slack_channel_id: &str,
    channel_id: ChannelId,
    slack_members: &[String],
    user_map: &HashMap<String, MemberId>,
) -> Result<bool, ImportStop> {
    // Pair each mapped Slack user ID with its Rivet MemberId, deduplicating by Slack user ID.
    let mut pairs: Vec<(String, MemberId)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for uid in slack_members {
        if let Some(&member_id) = user_map.get(uid) {
            let map_key = message_mapping_key(slack_channel_id, uid);
            if seen_keys.insert(map_key.clone()) {
                pairs.push((map_key, member_id));
            }
        }
    }
    if pairs.is_empty() {
        return Ok(false);
    }

    let keys: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
    let already_imported: HashSet<String> = sqlx::query_scalar(
        "select slack_id
           from import_mappings
          where workspace_id = $1
            and slack_team_id = $2
            and entity_kind = 'channel_member'
            and slack_id = any($3)",
    )
    .bind(workspace)
    .bind(slack_team_id)
    .bind(&keys)
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .collect();

    let mut fresh_pairs: Vec<(String, MemberId)> = Vec::new();
    let mut fresh_members: Vec<MemberId> = Vec::new();
    for (map_key, member_id) in pairs {
        if !already_imported.contains(&map_key) {
            fresh_pairs.push((map_key, member_id));
            fresh_members.push(member_id);
        }
    }
    if fresh_pairs.is_empty() {
        return Ok(false);
    }

    fresh_members.sort_unstable();
    fresh_members.dedup();
    // Check the current role even for saved Slack mappings. Only an explicit invite can expand guest access.
    let added = sqlx::query(
        "insert into channel_members (channel_id, member_id, last_read, joined_seq)
         select c.id, m.id, greatest(c.last_seq, 0), w.event_seq
           from channels c
           join workspaces w on w.id = c.workspace_id
           join members m on m.workspace_id = c.workspace_id and m.id = any($2)
          where c.id = $1 and c.workspace_id = $3 and m.role <> 'guest'
         on conflict (channel_id, member_id) do nothing",
    )
    .bind(channel_id)
    .bind(&fresh_members)
    .bind(workspace)
    .execute(&mut *db)
    .await?
    .rows_affected();
    if added > 0 {
        sqlx::query("update channels set member_count = (select count(*) from channel_members where channel_id = $1) where id = $1")
            .bind(channel_id)
            .execute(&mut *db)
            .await?;
    }

    for (map_key, member_id) in fresh_pairs {
        insert_mapping_if_absent(db, workspace, slack_team_id, "channel_member", &map_key, member_id.0).await?;
    }
    Ok(added > 0)
}

/// Inserts one pin if not already recorded in `import_mappings('pin', ...)` and under [`MAX_PINS`].
#[expect(clippy::too_many_arguments, reason = "explicit SQL pin parameters avoid a temporary wrapper struct")]
async fn insert_pin_if_new(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    slack_team_id: &str,
    slack_channel_id: &str,
    slack_ts: &str,
    channel_id: ChannelId,
    message_id: MessageId,
    pinned_by: MemberId,
    seq: EventSeq,
    pinned_at: Timestamp,
) -> Result<bool, ImportStop> {
    let pin_key = message_mapping_key(slack_channel_id, slack_ts);
    let already_recorded: bool = sqlx::query_scalar(
        "select exists(
             select from import_mappings
              where workspace_id = $1 and slack_team_id = $2 and entity_kind = 'pin' and slack_id = $3
         )",
    )
    .bind(workspace)
    .bind(slack_team_id)
    .bind(&pin_key)
    .fetch_one(&mut *db)
    .await?;
    if already_recorded {
        return Ok(false);
    }

    let pin_count: i64 = sqlx::query_scalar("select count(*) from pins where channel_id = $1").bind(channel_id).fetch_one(&mut *db).await?;
    if pin_count >= i64::try_from(MAX_PINS).unwrap_or(100) {
        return Ok(false);
    }

    let inserted = sqlx::query(
        "insert into pins (workspace_id, channel_id, message_id, pinned_by, seq, pinned_at)
         values ($1, $2, $3, $4, $5, $6)
         on conflict (message_id) do nothing",
    )
    .bind(workspace)
    .bind(channel_id)
    .bind(message_id)
    .bind(pinned_by)
    .bind(seq)
    .bind(jiff_sqlx::Timestamp::from(pinned_at))
    .execute(&mut *db)
    .await?;

    upsert_mapping(db, workspace, slack_team_id, "pin", &pin_key, message_id.0).await?;
    Ok(inserted.rows_affected() > 0)
}

/// Resolves the Rivet `MemberId` for a Slack message author, creating a bot member with its shown
/// name or a deactivated placeholder human member when the author was not in `users.json`.
#[expect(clippy::too_many_arguments, reason = "explicit resolution context inside an active Change transaction")]
async fn resolve_message_author(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    slack_team_id: &str,
    msg: &SlackMessage,
    maps: &WorkspaceMaps,
    new_users: &mut Vec<(String, MemberId)>,
    new_bots: &mut Vec<(String, MemberId)>,
    report: &mut ImportReport,
    now: Timestamp,
) -> Result<MemberId, ImportStop> {
    let is_bot_msg = msg.subtype.as_deref() == Some("bot_message")
        || (msg.user.is_none() && (msg.bot_id.is_some() || msg.username.is_some() || msg.bot_profile.is_some()));

    if is_bot_msg {
        let shown_name = msg
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| msg.bot_profile.as_ref().map(|p| p.name.trim()).filter(|s| !s.is_empty()));
        let bot_id = msg
            .bot_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| msg.bot_profile.as_ref().map(|p| p.id.as_str()).filter(|s| !s.is_empty()));

        // If the message has no custom `username` override and matches an imported user or bot ID,
        // reuse that bot member directly.
        if msg.username.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none() {
            if let Some(uid) = msg.user.as_deref()
                && let Some(&mid) = maps.users.get(uid).or_else(|| new_users.iter().find(|(k, _)| k == uid).map(|(_, v)| v))
            {
                return Ok(mid);
            }
            if let Some(bid) = bot_id
                && let Some(&mid) = maps.bots.get(bid).or_else(|| new_bots.iter().find(|(k, _)| k == bid).map(|(_, v)| v))
            {
                return Ok(mid);
            }
        }

        let name = clean_profile_line(shown_name.unwrap_or("Bot"), MAX_DISPLAY_NAME);
        let name = if name.is_empty() { "Bot".to_owned() } else { name };
        let bot_key = match bot_id {
            Some(bid) => format!("{bid}:{}", name.to_lowercase()),
            None => format!("name:{}", name.to_lowercase()),
        };
        if let Some(&mid) = maps.bots.get(&bot_key).or_else(|| new_bots.iter().find(|(k, _)| k == &bot_key).map(|(_, v)| v)) {
            return Ok(mid);
        }
        let existing: Option<Uuid> = sqlx::query_scalar(
            "select rivet_id from import_mappings
              where workspace_id = $1 and slack_team_id = $2 and entity_kind = 'bot' and slack_id = $3",
        )
        .bind(workspace)
        .bind(slack_team_id)
        .bind(&bot_key)
        .fetch_optional(&mut *db)
        .await?;
        if let Some(id) = existing {
            let mid = MemberId(id);
            new_bots.push((bot_key, mid));
            return Ok(mid);
        }

        let mid = MemberId::new();
        let now_sql = jiff_sqlx::Timestamp::from(now);
        sqlx::query(
            "insert into members (
                 id, workspace_id, account_id, role, display_name, full_name,
                 is_bot, imported_unclaimed, import_email, joined_at
             )
             values ($1, $2, null, 'member', $3, $3, true, false, null, $4)",
        )
        .bind(mid)
        .bind(workspace)
        .bind(&name)
        .bind(now_sql)
        .execute(&mut *db)
        .await?;
        upsert_mapping(db, workspace, slack_team_id, "bot", &bot_key, mid.0).await?;
        new_bots.push((bot_key, mid));
        report.bots_created += 1;
        return Ok(mid);
    }

    let slack_uid = msg.user.as_deref().filter(|s| !s.is_empty()).unwrap_or("unknown");
    if let Some(&mid) = maps.users.get(slack_uid).or_else(|| new_users.iter().find(|(k, _)| k == slack_uid).map(|(_, v)| v)) {
        return Ok(mid);
    }

    // Create a deactivated placeholder unclaimed member so messages by unlisted Slack users still import.
    let mid = MemberId::new();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query(
        "insert into members (
             id, workspace_id, account_id, role, display_name, full_name,
             is_bot, imported_unclaimed, import_email, deactivated_at, joined_at
         )
         values ($1, $2, null, 'member', 'Unknown user', 'Unknown user', false, true, null, $3, $3)",
    )
    .bind(mid)
    .bind(workspace)
    .bind(now_sql)
    .execute(&mut *db)
    .await?;
    upsert_mapping(db, workspace, slack_team_id, "user", slack_uid, mid.0).await?;
    new_users.push((slack_uid.to_owned(), mid));
    report.users_created += 1;
    Ok(mid)
}

/// Outcome of preparing one Slack file attachment outside the workspace lock.
enum FilePrepOutcome {
    /// Stored and claimed in object storage, ready to insert into `files`.
    Prepared(PreparedFile),
    /// Intentionally skipped (for example remote downloads disabled).
    Skipped(Option<ImportIssue>),
    /// Failed without stopping the import; carries a safe diagnostic line.
    Failed(ImportIssue),
}

/// Streams a file from the ZIP archive or downloads it from Slack HTTPS into object storage,
/// sniffs its magic bytes, and generates a thumbnail for supported images.
#[expect(clippy::too_many_arguments, reason = "explicit preparation inputs kept separate from database state")]
async fn prepare_one_file(
    app: &App,
    job: &ImportJob,
    index: &ArchiveIndex,
    archive_files: &HashMap<String, String>,
    sf: &SlackFile,
    limits: ArchiveLimits,
    budget: &mut UnpackBudget,
    now: Timestamp,
) -> FilePrepOutcome {
    let raw_name = sf
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| sf.title.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or("file");
    let display_name = clean_name(raw_name).unwrap_or_else(|_| "file".to_owned());
    let created_unix = if sf.created > 0 { sf.created } else { sf.timestamp };
    let created_at = unix_or_now(created_unix, now);
    let label_id = file_label_id(sf);

    let blob_key = Storage::new_key("blobs");
    if let Err(error) = files::claim_key(app, &blob_key).await {
        tracing::warn!(%error, import = %job.id, "couldn't claim blob key for imported file");
        return FilePrepOutcome::Failed(ImportIssue {
            kind: ImportIssueKind::FileFailed,
            location: format!("file:{label_id}"),
            reason: "Could not allocate storage for this file.".to_owned(),
        });
    }

    let streamed = if let Some(entry) = resolve_archive_file(index, archive_files, sf) {
        let mut upload = match app.storage.start_upload(&blob_key) {
            Ok(u) => u,
            Err(_) => {
                files::release_key(app, &blob_key).await;
                return FilePrepOutcome::Failed(ImportIssue {
                    kind: ImportIssueKind::FileFailed,
                    location: format!("file:{label_id}"),
                    reason: "Could not start storing this archive file.".to_owned(),
                });
            }
        };
        match index.stream_entry_to_upload(&app.storage, entry, &mut upload, app.max_file_bytes, limits, budget).await {
            Ok(info) => match upload.finish().await {
                Ok(()) => Ok((info.size, info.head)),
                Err(_) => {
                    files::release_key(app, &blob_key).await;
                    Err("Could not finish storing this archive file.".to_owned())
                }
            },
            Err(err) => {
                upload.abort().await;
                files::release_key(app, &blob_key).await;
                Err(err.to_string())
            }
        }
    } else if job.download_files {
        let url = sf
            .url_private_download
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| sf.url_private.as_deref().filter(|u| !u.trim().is_empty()));
        let Some(raw_url) = url else {
            files::release_key(app, &blob_key).await;
            return FilePrepOutcome::Skipped(Some(ImportIssue {
                kind: ImportIssueKind::FileSkipped,
                location: format!("file:{label_id}"),
                reason: "Skipped file with no archive bytes and no download URL.".to_owned(),
            }));
        };
        let mut upload = match app.storage.start_upload(&blob_key) {
            Ok(u) => u,
            Err(_) => {
                files::release_key(app, &blob_key).await;
                return FilePrepOutcome::Failed(ImportIssue {
                    kind: ImportIssueKind::FileFailed,
                    location: format!("file:{label_id}"),
                    reason: "Could not start storing this downloaded file.".to_owned(),
                });
            }
        };
        let dl_cfg = SlackDownloadConfig {
            connect_timeout: app.imports.options.file_connect_timeout,
            total_timeout: app.imports.options.file_total_timeout,
            max_file_bytes: app.max_file_bytes,
            allowed_loopback_targets: app.imports.options.allowed_loopback_targets.clone(),
        };
        match download_slack_file(raw_url, job.slack_token.as_ref(), &app.imports.tls, &dl_cfg, &mut upload).await {
            Ok(dl) => match upload.finish().await {
                Ok(()) => Ok((dl.size, dl.head)),
                Err(_) => {
                    files::release_key(app, &blob_key).await;
                    Err("Could not finish storing this downloaded file.".to_owned())
                }
            },
            Err(err) => {
                upload.abort().await;
                files::release_key(app, &blob_key).await;
                Err(err.report_reason())
            }
        }
    } else {
        files::release_key(app, &blob_key).await;
        return FilePrepOutcome::Skipped(Some(ImportIssue {
            kind: ImportIssueKind::FileSkipped,
            location: format!("file:{label_id}"),
            reason: "Skipped remote Slack file because download_files was disabled.".to_owned(),
        }));
    };

    let (size_u64, head) = match streamed {
        Ok(pair) => pair,
        Err(reason) => {
            return FilePrepOutcome::Failed(ImportIssue {
                kind: ImportIssueKind::FileFailed,
                location: format!("file:{label_id}"),
                reason,
            });
        }
    };

    let Ok(size) = i64::try_from(size_u64) else {
        files::release_key(app, &blob_key).await;
        return FilePrepOutcome::Failed(ImportIssue {
            kind: ImportIssueKind::FileFailed,
            location: format!("file:{label_id}"),
            reason: "File size exceeded the supported range.".to_owned(),
        });
    };
    let (media_type, kind) = files::sniff(&head);

    // Build thumbnail outside the workspace lock for supported raster images.
    let mut width = None;
    let mut height = None;
    let mut thumbnail_key = None;
    let mut thumbnail_media_type = None;
    let mut thumbnail_size = None;
    if files::is_thumbnailable(media_type)
        && size_u64 <= MAX_THUMBNAIL_INPUT
        && let Ok(Some(bytes)) = app.storage.get_bytes(&blob_key).await
        && let Ok(Some(Thumbnail { width: w, height: h, bytes: tbytes, media_type: tmime })) =
            task::spawn_blocking(move || files::make_thumbnail(&bytes)).await
    {
        let tkey = Storage::new_key("thumbs");
        if files::claim_key(app, &tkey).await.is_ok() {
            if app.storage.put(&tkey, tbytes.clone()).await.is_ok() {
                width = Some(w);
                height = Some(h);
                thumbnail_key = Some(tkey);
                thumbnail_media_type = Some(tmime);
                thumbnail_size = i64::try_from(tbytes.len()).ok();
            } else {
                files::release_key(app, &tkey).await;
            }
        }
    }

    FilePrepOutcome::Prepared(PreparedFile {
        slack_file_id: sf.id.clone(),
        file_id: FileId(timestamped_uuid_v7(created_at)),
        name: display_name,
        size,
        media_type: media_type.to_owned(),
        kind,
        width,
        height,
        storage_key: blob_key,
        thumbnail_key,
        thumbnail_media_type: thumbnail_media_type.map(str::to_owned),
        thumbnail_size,
        uploader_slack_id: sf.user.clone(),
        created_at,
    })
}

/// Streams an existing object-storage key into a brand-new claimed destination key in constant
/// memory, releasing the destination key if copying fails.
async fn copy_storage_object(app: &App, source_key: &str, dest_prefix: &str) -> Option<String> {
    let dest_key = Storage::new_key(dest_prefix);
    if files::claim_key(app, &dest_key).await.is_err() {
        return None;
    }
    let Ok(Some(mut stream)) = app.storage.get_stream(source_key, None).await else {
        files::release_key(app, &dest_key).await;
        return None;
    };
    let Ok(mut upload) = app.storage.start_upload(&dest_key) else {
        files::release_key(app, &dest_key).await;
        return None;
    };
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            upload.abort().await;
            files::release_key(app, &dest_key).await;
            return None;
        };
        if upload.write(bytes).await.is_err() {
            upload.abort().await;
            files::release_key(app, &dest_key).await;
            return None;
        }
    }
    if upload.finish().await.is_err() {
        files::release_key(app, &dest_key).await;
        return None;
    }
    Some(dest_key)
}

/// Copies a file already prepared earlier in the same batch into fresh storage keys so a second
/// message referencing the same Slack file keeps its own independent attachment.
async fn copy_prepared_file(app: &App, prior: &PreparedFile, sf: &SlackFile, now: Timestamp) -> FilePrepOutcome {
    let label_id = file_label_id(sf);
    let Some(blob_key) = copy_storage_object(app, &prior.storage_key, "blobs").await else {
        return FilePrepOutcome::Failed(ImportIssue {
            kind: ImportIssueKind::FileFailed,
            location: format!("file:{label_id}"),
            reason: "Could not copy shared file bytes for this message.".to_owned(),
        });
    };
    let (thumbnail_key, thumbnail_media_type, thumbnail_size) = if let Some(ref src_thumb) = prior.thumbnail_key {
        match copy_storage_object(app, src_thumb, "thumbs").await {
            Some(tk) => (Some(tk), prior.thumbnail_media_type.clone(), prior.thumbnail_size),
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let created_unix = if sf.created > 0 { sf.created } else { sf.timestamp };
    let created_at = unix_or_now(created_unix, now);
    FilePrepOutcome::Prepared(PreparedFile {
        slack_file_id: sf.id.clone(),
        file_id: FileId(timestamped_uuid_v7(created_at)),
        name: prior.name.clone(),
        size: prior.size,
        media_type: prior.media_type.clone(),
        kind: prior.kind,
        width: prior.width,
        height: prior.height,
        storage_key: blob_key,
        thumbnail_key,
        thumbnail_media_type,
        thumbnail_size,
        uploader_slack_id: sf.user.clone().or_else(|| prior.uploader_slack_id.clone()),
        created_at,
    })
}

/// Row loaded from `files` when copying an already-imported Slack file for a second message.
#[derive(sqlx::FromRow)]
struct ExistingFileRow {
    /// Display filename.
    name: String,
    /// Byte size.
    size: i64,
    /// Sniffed MIME type.
    media_type: String,
    /// Coarse file kind.
    kind: FileKind,
    /// Optional image width.
    width: Option<i32>,
    /// Optional image height.
    height: Option<i32>,
    /// Existing object-storage key for file bytes.
    storage_key: String,
    /// Optional existing thumbnail storage key.
    thumbnail_key: Option<String>,
    /// Optional existing thumbnail MIME type.
    thumbnail_media_type: Option<String>,
    /// Optional existing thumbnail byte size.
    thumbnail_size: Option<i64>,
    /// Original file creation timestamp.
    created_at: jiff_sqlx::Timestamp,
}

/// Copies an already-imported `files` row into fresh object-storage keys when a second message
/// shares the same Slack file ID. Returns `Ok(None)` if the original row no longer exists so the
/// caller falls back to reading from the archive or downloading from Slack.
async fn copy_existing_db_file(
    app: &App,
    workspace: WorkspaceId,
    existing_file_id: FileId,
    sf: &SlackFile,
    now: Timestamp,
) -> Result<Option<FilePrepOutcome>, ImportStop> {
    let row: Option<ExistingFileRow> = sqlx::query_as(
        "select name, size, media_type, kind, width, height,
                storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size, created_at
           from files
          where id = $1 and workspace_id = $2",
    )
    .bind(existing_file_id)
    .bind(workspace)
    .fetch_optional(&app.db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(blob_key) = copy_storage_object(app, &row.storage_key, "blobs").await else {
        return Ok(None);
    };
    let (thumbnail_key, thumbnail_media_type, thumbnail_size) = if let Some(ref src_thumb) = row.thumbnail_key {
        match copy_storage_object(app, src_thumb, "thumbs").await {
            Some(tk) => (Some(tk), row.thumbnail_media_type, row.thumbnail_size),
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let created_unix = if sf.created > 0 { sf.created } else { sf.timestamp };
    let created_at = if created_unix > 0 { unix_or_now(created_unix, now) } else { row.created_at.to_jiff() };
    Ok(Some(FilePrepOutcome::Prepared(PreparedFile {
        slack_file_id: sf.id.clone(),
        file_id: FileId(timestamped_uuid_v7(created_at)),
        name: row.name,
        size: row.size,
        media_type: row.media_type,
        kind: row.kind,
        width: row.width,
        height: row.height,
        storage_key: blob_key,
        thumbnail_key,
        thumbnail_media_type,
        thumbnail_size,
        uploader_slack_id: sf.user.clone(),
        created_at,
    })))
}

/// Releases every storage key in `keys` back to the background sweep.
async fn release_all_keys(app: &App, keys: &[String]) {
    for key in keys {
        files::release_key(app, key).await;
    }
}

// -------------------------------------------------------------------------------------------------
// Pure helpers: JSON reading, Slack markup conversion, timestamps, naming
// -------------------------------------------------------------------------------------------------

/// Reads an optional top-level JSON array (`users.json`, `channels.json`, etc.), recording a safe
/// issue if the file is broken or too deeply nested instead of crashing.
async fn read_optional_json_array<T: serde::de::DeserializeOwned>(
    index: &ArchiveIndex,
    storage: &Storage,
    path: &str,
    limits: ArchiveLimits,
    budget: &mut UnpackBudget,
    issues: &mut Vec<ImportIssue>,
    issues_truncated: &mut u64,
) -> Result<Vec<T>, CheckError> {
    let Some(entry) = index.get(path) else {
        return Ok(Vec::new());
    };
    read_json_array_entry(index, storage, entry, limits, budget, issues, issues_truncated).await.map_err(CheckError::Archive)
}

/// Reads and parses one JSON array ZIP entry with strict size and nesting limits.
///
/// Structural archive threats (ZIP bombs, CRC failures) propagate as `Err(ZipReadError)`. Broken
/// JSON syntax, oversized JSON, or excessive nesting records an [`ImportIssue`] and returns `Ok(vec![])`.
async fn read_json_array_entry<T: serde::de::DeserializeOwned>(
    index: &ArchiveIndex,
    storage: &Storage,
    entry: &crate::imports::zip::ZipEntryMeta,
    limits: ArchiveLimits,
    budget: &mut UnpackBudget,
    issues: &mut Vec<ImportIssue>,
    issues_truncated: &mut u64,
) -> Result<Vec<T>, ZipReadError> {
    if entry.uncompressed_size > limits.max_json_bytes {
        push_issue(
            issues,
            issues_truncated,
            ImportIssueKind::BrokenJson,
            entry.path.clone(),
            "Skipped JSON entry because it exceeded the maximum JSON size limit.".to_owned(),
        );
        return Ok(Vec::new());
    }
    let bytes = match index.read_entry_bytes(storage, entry, limits.max_json_bytes, limits, budget).await {
        Ok(b) => b,
        Err(ZipReadError::EntryTooLarge) => {
            push_issue(
                issues,
                issues_truncated,
                ImportIssueKind::BrokenJson,
                entry.path.clone(),
                "Skipped JSON entry because it exceeded the maximum JSON size limit.".to_owned(),
            );
            return Ok(Vec::new());
        }
        Err(err) => return Err(err),
    };
    if !json_depth_within(&bytes, limits.max_json_depth) {
        push_issue(
            issues,
            issues_truncated,
            ImportIssueKind::BrokenJson,
            entry.path.clone(),
            "Skipped JSON entry because its nesting depth exceeded the safety limit.".to_owned(),
        );
        return Ok(Vec::new());
    }
    match serde_json::from_slice::<Vec<T>>(&bytes) {
        Ok(items) => Ok(items),
        Err(_) => {
            push_issue(
                issues,
                issues_truncated,
                ImportIssueKind::BrokenJson,
                entry.path.clone(),
                "Skipped entry because it did not contain a valid JSON array.".to_owned(),
            );
            Ok(Vec::new())
        }
    }
}

/// Loads `channels.json`, `groups.json`, `dms.json`, and `mpims.json` in deterministic order.
async fn load_manifests(
    index: &ArchiveIndex,
    storage: &Storage,
    limits: ArchiveLimits,
    budget: &mut UnpackBudget,
    issues: &mut Vec<ImportIssue>,
    issues_truncated: &mut u64,
) -> Result<Vec<ManifestConv>, CheckError> {
    let sources = [
        ("channels.json", ChannelKind::Public),
        ("groups.json", ChannelKind::Private),
        ("dms.json", ChannelKind::Dm),
        ("mpims.json", ChannelKind::Group),
    ];
    let mut out = Vec::new();
    for (file, kind) in sources {
        let entries = read_optional_json_array::<SlackChannelEntry>(index, storage, file, limits, budget, issues, issues_truncated).await?;
        for entry in entries {
            if entry.id.is_empty() {
                continue;
            }
            let folder = if kind == ChannelKind::Dm {
                entry.id.clone()
            } else if !entry.name.is_empty() {
                entry.name.clone()
            } else {
                entry.id.clone()
            };
            let raw_name = entry.rivet_original_name.unwrap_or(entry.name);
            out.push(ManifestConv {
                kind,
                slack_id: entry.id,
                folder,
                raw_name,
                topic: entry.topic.value,
                purpose: entry.purpose.value,
                creator: entry.creator,
                created: entry.created,
                archived: entry.is_archived,
                members: entry.members,
                pins: entry.pins,
            });
        }
    }
    Ok(out)
}

/// Converts a [`CheckError`] during manifest loading inside [`run_import`] into [`ImportStop`].
fn map_check_err(err: CheckError) -> ImportStop {
    match err {
        CheckError::Archive(e) => ImportStop::InvalidArchive(e.to_string()),
        CheckError::Server(e) => e.into(),
    }
}

/// Converts a Slack message's subtype and body into `(MessageKind, rivet_mrkdwn, deleted_at, broadcast)`.
fn convert_message_body(msg: &SlackMessage, maps: &WorkspaceMaps) -> (MessageKind, String, Option<Timestamp>, bool) {
    let converted = convert_slack_mrkdwn(&msg.text, maps);
    match msg.subtype.as_deref() {
        Some("channel_join" | "group_join") => (MessageKind::Joined, String::new(), None, false),
        Some("channel_leave" | "group_leave") => (MessageKind::Left, String::new(), None, false),
        Some("channel_topic" | "group_topic") => {
            let body = match msg.topic.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(topic) => format!("set the channel topic: {}", markup::escape(topic)),
                None => "cleared the channel topic.".to_owned(),
            };
            (MessageKind::Notice, body, None, false)
        }
        Some("channel_purpose" | "group_purpose") => {
            let body = match msg.purpose.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                Some(purpose) => format!("set the channel purpose: {}", markup::escape(purpose)),
                None => "cleared the channel purpose.".to_owned(),
            };
            (MessageKind::Notice, body, None, false)
        }
        Some("channel_name" | "group_name") => {
            let body = match (msg.old_name.as_deref(), msg.name.as_deref()) {
                (Some(old), Some(new)) if !old.is_empty() && !new.is_empty() => format!("renamed the channel from #{old} to #{new}."),
                _ => strip_leading_author_mention(&converted),
            };
            (MessageKind::Notice, body, None, false)
        }
        Some("channel_archive" | "group_archive") => (MessageKind::Notice, "archived the channel.".to_owned(), None, false),
        Some("channel_unarchive" | "group_unarchive") => (MessageKind::Notice, "unarchived the channel.".to_owned(), None, false),
        Some("channel_convert_to_private") => (MessageKind::Notice, "made the channel private.".to_owned(), None, false),
        Some("pinned_item") => (MessageKind::Notice, "pinned a message.".to_owned(), None, false),
        Some("unpinned_item") => (MessageKind::Notice, "unpinned a message.".to_owned(), None, false),
        Some("tombstone") => {
            let del = parse_slack_ts(&msg.ts).map_or(Timestamp::UNIX_EPOCH, |(s, u)| timestamp_from_secs_usec(s, u, Timestamp::UNIX_EPOCH));
            (MessageKind::Text, String::new(), Some(del), false)
        }
        Some("thread_broadcast") => (MessageKind::Text, converted, None, true),
        Some("me_message") => (MessageKind::Action, converted.trim().to_owned(), None, false),
        Some("channel_notice" | "group_notice") => (MessageKind::Notice, strip_leading_author_mention(&converted), None, false),
        Some("bot_message" | "file_share" | "slackbot_response") | None => (MessageKind::Text, converted, None, false),
        Some(_) => {
            let cleaned = strip_leading_author_mention(&converted);
            if cleaned.is_empty() { (MessageKind::Text, String::new(), None, false) } else { (MessageKind::Notice, cleaned, None, false) }
        }
    }
}

/// Strips a leading `<@member_id> ` prefix from Slack notice text since Rivet renders the author
/// alongside `MessageKind::Notice`.
fn strip_leading_author_mention(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("<@")
        && let Some(end) = rest.find('>')
    {
        return rest[end + 1..].trim_start().to_owned();
    }
    trimmed.to_owned()
}

/// Converts Slack export `mrkdwn` into Rivet `mrkdwn`, rewriting `<@U...>`, `<#C...|name>`,
/// `<!here|here>`, `<!subteam^...>`, `<!date^...>`, and `<url|label>` while leaving fenced code
/// blocks and inline code spans untouched.
fn convert_slack_mrkdwn(text: &str, maps: &WorkspaceMaps) -> String {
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
        convert_mrkdwn_line(line, maps, &mut out);
    }
    out
}

/// Converts one non-fenced line of Slack `mrkdwn` into `out`.
fn convert_mrkdwn_line(line: &str, maps: &WorkspaceMaps, out: &mut String) {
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
            && let Some((len, replacement)) = convert_slack_entity(rest, maps)
        {
            out.push_str(&replacement);
            at += len;
            continue;
        }
        out.push(c);
        at += c.len_utf8();
    }
}

/// Rewrites one `<...>` Slack entity starting at index 0 of `rest` into Rivet `mrkdwn`.
fn convert_slack_entity(rest: &str, maps: &WorkspaceMaps) -> Option<(usize, String)> {
    let end = rest[1..].find(['>', '<', '\n'])? + 1;
    if !rest[end..].starts_with('>') {
        return None;
    }
    let inside = rest[1..end].trim();
    if inside.is_empty() {
        return None;
    }
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));

    if let Some(slack_uid) = target.strip_prefix('@') {
        let formatted = if let Some(&member_id) = maps.users.get(slack_uid) {
            format!("<@{member_id}>")
        } else if let Some(lbl) = label.filter(|l| !l.is_empty()) {
            format!("@{}", markup::escape(lbl.trim_start_matches('@')))
        } else {
            "@unknown".to_owned()
        };
        return Some((end + 1, formatted));
    }

    if let Some(slack_cid) = target.strip_prefix('#') {
        let formatted = if let Some(&channel_id) = maps.channels.get(slack_cid) {
            format!("<#{channel_id}>")
        } else if let Some(lbl) = label.filter(|l| !l.is_empty()) {
            format!("#{}", markup::escape(lbl.trim_start_matches('#')))
        } else {
            "#unknown".to_owned()
        };
        return Some((end + 1, formatted));
    }

    if let Some(special) = target.strip_prefix('!') {
        if matches!(special, "here" | "channel" | "everyone") {
            return Some((end + 1, format!("<!{special}>")));
        }
        if let Some(group_ref) = special.strip_prefix("subteam^") {
            if let Ok(gid) = group_ref.parse::<GroupId>()
                && maps.groups.contains(&gid)
            {
                return Some((end + 1, format!("<!subteam^{gid}>")));
            }
            let fallback = label.filter(|l| !l.is_empty()).unwrap_or("@group");
            return Some((end + 1, markup::escape(fallback)));
        }
        if let Some(date_spec) = special.strip_prefix("date^") {
            if let Some(fallback) = label.filter(|l| !l.is_empty()) {
                return Some((end + 1, markup::escape(fallback)));
            }
            if let Some(secs_str) = date_spec.split('^').next()
                && let Ok(secs) = secs_str.parse::<i64>()
                && let Ok(ts) = Timestamp::from_second(secs)
            {
                return Some((end + 1, ts.to_string()));
            }
            return Some((end + 1, String::new()));
        }
        if let Some(lbl) = label.filter(|l| !l.is_empty()) {
            return Some((end + 1, markup::escape(lbl)));
        }
        return Some((end + 1, format!("@{special}")));
    }

    if target.starts_with("https://") || target.starts_with("http://") || target.starts_with("mailto:") {
        let formatted = match label.filter(|l| !l.is_empty() && *l != target) {
            Some(lbl) => format!("<{target}|{lbl}>"),
            None => format!("<{target}>"),
        };
        return Some((end + 1, formatted));
    }

    // Disallowed scheme inside `<...>` (such as `javascript:`): strip angle brackets and keep plain text.
    if target.contains(':') {
        let safe = label.filter(|l| !l.is_empty()).unwrap_or(target);
        return Some((end + 1, markup::escape(safe)));
    }

    None
}

/// Normalizes a Slack reaction name (keeping skin-tone suffixes and custom names) and validates it
/// against [`markup::is_emoji_name`].
fn normalize_reaction_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(':').to_ascii_lowercase();
    markup::is_emoji_name(&trimmed).then_some(trimmed)
}

/// Parses a Slack timestamp string (`"<unix_secs>.<frac>"` or `"<unix_secs>"`) into `(secs, usec)`.
pub(crate) fn parse_slack_ts(raw: &str) -> Option<(i64, i32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (sec_str, frac_str) = trimmed.split_once('.').map_or((trimmed, ""), |(s, f)| (s, f));
    let secs: i64 = sec_str.parse().ok()?;
    if !(MIN_UNIX_SECS..=MAX_UNIX_SECS).contains(&secs) {
        return None;
    }
    let mut usec: i32 = 0;
    let mut scale: i32 = 100_000;
    for byte in frac_str.bytes().take(6) {
        if !byte.is_ascii_digit() {
            return None;
        }
        usec += i32::from(byte - b'0') * scale;
        scale /= 10;
    }
    Some((secs, usec))
}

/// Computes a strictly negative, timestamp-ordered [`EventSeq`] for an imported message using
/// microsecond resolution without a stride so every sequence number fits safely inside JSON /
/// IEEE-754's exact integer range (`-(2^53 - 1)..=-1`).
pub(crate) fn import_seq_for(secs: i64, usec: i32) -> EventSeq {
    let clamped_secs = secs.clamp(MIN_UNIX_SECS, MAX_UNIX_SECS);
    let clamped_usec = i64::from(usec.clamp(0, 999_999));
    let ts_us = clamped_secs.saturating_mul(1_000_000).saturating_add(clamped_usec);
    let raw = IMPORT_SEQ_BASE.saturating_add(ts_us);
    EventSeq(raw.clamp(-MAX_SAFE_JSON_INT, -1))
}

/// Allocates a channel-unique negative [`EventSeq`] for `(secs, usec)`, picking the nearest free
/// negative integer in `channel_id` within `-(2^53 - 1)..=-1` on a timestamp tie.
async fn allocate_unique_import_seq(db: &mut PgConnection, channel_id: ChannelId, secs: i64, usec: i32) -> Result<EventSeq, ImportStop> {
    const WINDOW: i64 = 1024;
    let base = import_seq_for(secs, usec).0;
    let lo = base.saturating_sub(WINDOW).max(-MAX_SAFE_JSON_INT);
    let hi = base.saturating_add(WINDOW).min(-1);
    let used: HashSet<EventSeq> = sqlx::query_scalar("select seq from messages where channel_id = $1 and seq >= $2 and seq <= $3")
        .bind(channel_id)
        .bind(EventSeq(lo))
        .bind(EventSeq(hi))
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();
    if let Some(found) = nearest_free_seq(base, &used, WINDOW) {
        return Ok(found);
    }
    // Fallback if >2048 messages shared the exact same microsecond: probe outward staying within
    // the safe negative JSON integer range.
    let mut delta = WINDOW + 1;
    while base - delta >= -MAX_SAFE_JSON_INT || base + delta <= -1 {
        for candidate in [base.saturating_add(delta), base.saturating_sub(delta)] {
            if (-MAX_SAFE_JSON_INT..=-1).contains(&candidate) {
                let taken: bool = sqlx::query_scalar("select exists(select from messages where channel_id = $1 and seq = $2)")
                    .bind(channel_id)
                    .bind(EventSeq(candidate))
                    .fetch_one(&mut *db)
                    .await?;
                if !taken {
                    return Ok(EventSeq(candidate));
                }
            }
        }
        delta = delta.saturating_add(1);
    }
    Ok(EventSeq(-MAX_SAFE_JSON_INT))
}

/// Returns the nearest negative [`EventSeq`] to `base` within `±window` and `-(2^53 - 1)..=-1`
/// that is not present in `used`.
fn nearest_free_seq(base: i64, used: &HashSet<EventSeq>, window: i64) -> Option<EventSeq> {
    if !used.contains(&EventSeq(base)) {
        return Some(EventSeq(base));
    }
    for delta in 1..=window {
        let up = base.saturating_add(delta);
        if (-MAX_SAFE_JSON_INT..=-1).contains(&up) && !used.contains(&EventSeq(up)) {
            return Some(EventSeq(up));
        }
        let down = base.saturating_sub(delta);
        if (-MAX_SAFE_JSON_INT..=-1).contains(&down) && !used.contains(&EventSeq(down)) {
            return Some(EventSeq(down));
        }
    }
    None
}

/// Converts `(secs, usec)` into a [`Timestamp`], falling back to `fallback` if out of range.
fn timestamp_from_secs_usec(secs: i64, usec: i32, fallback: Timestamp) -> Timestamp {
    Timestamp::new(secs, usec.saturating_mul(1_000)).unwrap_or(fallback)
}

/// Converts a positive Unix second into a [`Timestamp`], falling back to `fallback`.
fn unix_or_now(secs: i64, fallback: Timestamp) -> Timestamp {
    if secs > 0 { Timestamp::from_second(secs).unwrap_or(fallback) } else { fallback }
}

/// Builds a UUIDv7 stamped with `ts`'s millisecond time so imported messages and files sort
/// chronologically by their original Slack timestamp.
fn timestamped_uuid_v7(ts: Timestamp) -> Uuid {
    let secs = u64::try_from(ts.as_second().max(0)).unwrap_or(0);
    let nanos = u32::try_from(ts.subsec_nanosecond().max(0)).unwrap_or(0);
    let uuid_ts = uuid::Timestamp::from_unix(uuid::NoContext, secs, nanos);
    Uuid::new_v7(uuid_ts)
}

/// Builds the per-channel message mapping key (`"<slack_channel_id>:<ts>"`).
fn message_mapping_key(slack_channel_id: &str, ts: &str) -> String {
    format!("{slack_channel_id}:{ts}")
}

/// Extracts `slack_team_id` from the first `users.json` entry with a non-empty `team_id`.
fn detect_team_id(users: &[SlackUser]) -> String {
    users
        .iter()
        .find_map(|u| {
            let trimmed = u.team_id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .unwrap_or_else(|| "default".to_owned())
}

/// Derives valid `(display_name, full_name)` from a `users.json` entry.
fn derive_slack_user_names(user: &SlackUser) -> (String, String) {
    let raw_full = first_non_empty(&[
        &user.profile.real_name_normalized,
        &user.profile.real_name,
        &user.real_name,
        &user.profile.display_name_normalized,
        &user.profile.display_name,
        &user.name,
    ])
    .unwrap_or("Imported user");
    let raw_display = first_non_empty(&[&user.profile.display_name_normalized, &user.profile.display_name, &user.name, raw_full])
        .unwrap_or("Imported user");
    let full = clean_profile_line(raw_full, MAX_FULL_NAME);
    let display = clean_profile_line(raw_display, MAX_DISPLAY_NAME);
    (if display.is_empty() { "Imported user".to_owned() } else { display }, if full.is_empty() { "Imported user".to_owned() } else { full })
}

/// Returns the first non-empty trimmed slice from `candidates`.
fn first_non_empty<'a>(candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().map(|s| s.trim()).find(|s| !s.is_empty())
}

/// Strips control characters and truncates `raw` cleanly to `max_chars`.
fn clean_profile_line(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    cleaned.trim().chars().take(max_chars).collect()
}

/// Validates and canonicalizes an IANA time zone name via `jiff`.
fn valid_time_zone(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    TimeZone::get(trimmed).ok()?.iana_name().map(str::to_owned)
}

/// Sanitizes a Slack channel name to Rivet's `[a-z0-9_-]` rules (up to [`MAX_NAME`] chars).
pub(crate) fn sanitize_channel_name(raw: &str, slack_id: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_NAME));
    for c in raw.trim().trim_start_matches('#').chars() {
        if out.len() >= MAX_NAME {
            break;
        }
        let lower = c.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' || lower == '_' {
            out.push(lower);
        } else if (c.is_whitespace() || c == '.' || c == '/') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if !trimmed.is_empty() {
        return trimmed;
    }
    let id_part: String = slack_id.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).take(24).collect();
    if id_part.is_empty() { "imported-channel".to_owned() } else { format!("channel-{id_part}") }
}

/// Picks a unique disambiguated channel name (`<base>-imported`, `<base>-imported-2`, ...) not in `used`.
fn pick_disambiguated_name(base: &str, used: &mut HashSet<String>) -> String {
    let stem: String = base.chars().take(MAX_NAME.saturating_sub(14)).collect();
    let stem = stem.trim_end_matches('-');
    let stem = if stem.is_empty() { "channel" } else { stem };
    let first = format!("{stem}-imported");
    if used.insert(first.clone()) {
        return first;
    }
    for n in 2..10_000 {
        let candidate = format!("{stem}-imported-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    let fallback = format!("ch-{}", &Uuid::now_v7().simple().to_string()[..12]);
    used.insert(fallback.clone());
    fallback
}

/// Maps Slack user IDs to sorted, deduplicated Rivet `MemberId`s.
fn resolve_member_list(slack_ids: &[String], user_map: &HashMap<String, MemberId>) -> Vec<MemberId> {
    let mut ids: Vec<MemberId> = slack_ids.iter().filter_map(|id| user_map.get(id).copied()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Returns all files referenced on `msg` (`files` array plus legacy single `file`).
fn message_files(msg: &SlackMessage) -> Vec<&SlackFile> {
    let mut out: Vec<&SlackFile> = msg.files.iter().collect();
    if let Some(ref single) = msg.file
        && !out.iter().any(|f| !single.id.is_empty() && f.id == single.id)
    {
        out.push(single);
    }
    out
}

/// Builds a map from Slack file ID to logical archive path for `files/<id>/<name>` entries.
fn build_archive_file_map(index: &ArchiveIndex) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in index.entries() {
        if let Some(rest) = entry.path.strip_prefix("files/")
            && let Some((file_id, _)) = rest.split_once('/')
            && !file_id.is_empty()
        {
            map.entry(file_id.to_owned()).or_insert_with(|| entry.path.clone());
        }
    }
    map
}

/// Finds an archive-bundled file entry matching `sf` via `export_path` or `files/<id>/...`.
fn resolve_archive_file<'a>(
    index: &'a ArchiveIndex,
    archive_files: &HashMap<String, String>,
    sf: &SlackFile,
) -> Option<&'a crate::imports::zip::ZipEntryMeta> {
    if let Some(ref ep) = sf.export_path
        && let Some(entry) = index.get(ep)
    {
        return Some(entry);
    }
    if !sf.id.is_empty()
        && let Some(path) = archive_files.get(&sf.id)
        && let Some(entry) = index.get(path)
    {
        return Some(entry);
    }
    None
}

/// Safe non-secret identifier label for a file inside report issues.
fn file_label_id(sf: &SlackFile) -> &str {
    if !sf.id.is_empty() { sf.id.as_str() } else { "unknown" }
}

/// Whether `path` is one of the top-level Slack manifest JSON files.
fn is_manifest_path(path: &str) -> bool {
    matches!(path, "users.json" | "channels.json" | "groups.json" | "dms.json" | "mpims.json")
}

/// Returns a clear user-facing note for known unsupported Slack export files, or `None`.
fn unsupported_slack_note(path: &str) -> Option<&'static str> {
    if path == "integration_logs.json" {
        Some("integration_logs.json (Slack integration logs are not imported).")
    } else if path.starts_with("canvases/") || path == "canvases.json" {
        Some("Slack Canvases are not imported.")
    } else if path.starts_with("lists/") || path == "lists.json" {
        Some("Slack Lists are not imported.")
    } else if path.starts_with("workflows/") || path == "workflows.json" {
        Some("Slack Workflows are not imported.")
    } else if path.starts_with("huddles/") || path == "huddles.json" {
        Some("Slack Huddles are not imported.")
    } else {
        None
    }
}

/// Parses `<folder>/YYYY-MM-DD.json` into `(folder, date_str)` when the path matches Slack's daily
/// message file layout.
fn parse_day_file_path(path: &str) -> Option<(&str, &str)> {
    let (folder, file) = path.split_once('/')?;
    if folder.is_empty() || file.contains('/') {
        return None;
    }
    let stem = file.strip_suffix(".json")?;
    let bytes = stem.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        Some((folder, stem))
    } else {
        None
    }
}

/// Appends one diagnostic issue up to [`MAX_REPORT_ISSUES`], counting overflow in `truncated`.
fn push_issue(issues: &mut Vec<ImportIssue>, truncated: &mut u64, kind: ImportIssueKind, location: String, reason: String) {
    if issues.len() < MAX_REPORT_ISSUES {
        issues.push(ImportIssue { kind, location, reason });
    } else {
        *truncated = truncated.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for Slack timestamp sequence ordering, mrkdwn conversion, reactions, and channel naming.

    use super::*;

    /// Confirms imported negative sequence numbers preserve chronological order, stay strictly
    /// negative, fit within IEEE-754's exact 53-bit integer range, and pick the nearest free slot
    /// on timestamp ties.
    #[test]
    fn import_seq_orders_chronologically_and_fits_in_2_pow_53() {
        let max_safe = (1_i64 << 53) - 1;
        let (s1, u1) = parse_slack_ts("1600000000.000100").unwrap();
        let (s2, u2) = parse_slack_ts("1600000000.000200").unwrap();
        let (s3, u3) = parse_slack_ts("1750000000.000000").unwrap();
        let q_min = import_seq_for(MIN_UNIX_SECS, 0);
        let q1 = import_seq_for(s1, u1);
        let q2 = import_seq_for(s2, u2);
        let q3 = import_seq_for(s3, u3);
        let q_max = import_seq_for(MAX_UNIX_SECS, 999_999);

        assert!(q_min < q1 && q1 < q2 && q2 < q3 && q3 < q_max);
        for q in [q_min, q1, q2, q3, q_max] {
            assert!(q.0 < 0, "imported seq must be negative: {}", q.0);
            assert!(q.0.abs() <= max_safe, "imported seq {} exceeds 2^53 - 1", q.0);
        }

        // Tie resolution picks the nearest free negative integer within ±2^53.
        let mut used = HashSet::from([q1]);
        let tie1 = nearest_free_seq(q1.0, &used, 16).unwrap();
        assert_eq!(tie1, EventSeq(q1.0 + 1));
        assert!(tie1.0.abs() <= max_safe);
        used.insert(tie1);
        let tie2 = nearest_free_seq(q1.0, &used, 16).unwrap();
        assert_eq!(tie2, EventSeq(q1.0 - 1));
        assert!(tie2.0.abs() <= max_safe);

        // Tie at the top boundary (-1) steps downward to -2 so seq stays negative.
        let top_used = HashSet::from([EventSeq(-1)]);
        assert_eq!(nearest_free_seq(-1, &top_used, 16), Some(EventSeq(-2)));
    }

    /// Confirms Slack mentions, channel links, broadcast tags, dates, links, and code blocks convert cleanly.
    #[test]
    fn converts_slack_mrkdwn_to_rivet_mrkdwn() {
        let ada = MemberId::new();
        let general = ChannelId::new();
        let group = GroupId::new();
        let mut users = HashMap::new();
        users.insert("U1".to_owned(), ada);
        let mut channels = HashMap::new();
        channels.insert("C1".to_owned(), general);
        let mut groups = HashSet::new();
        groups.insert(group);
        let maps = WorkspaceMaps { users, bots: HashMap::new(), channels, groups };

        let input = format!(
            "Hi <@U1|ada> & <@U99|bob> in <#C1|general> <#C99|old> <!here|here> <!subteam^{group}|@eng> <!subteam^S123|@ops> <!date^1700000000^{{date}}|Nov 14> <https://example.com|Docs> <javascript:alert(1)|click> `<@U1>`\n```\n<@U1> <#C1>\n```"
        );
        let out = convert_slack_mrkdwn(&input, &maps);
        assert!(out.contains(&format!("<@{ada}>")), "{out}");
        assert!(out.contains("@bob"), "{out}");
        assert!(out.contains(&format!("<#{general}>")), "{out}");
        assert!(out.contains("#old"), "{out}");
        assert!(out.contains("<!here>"), "{out}");
        assert!(out.contains(&format!("<!subteam^{group}>")), "{out}");
        assert!(out.contains("@ops"), "{out}");
        assert!(out.contains("Nov 14"), "{out}");
        assert!(out.contains("<https://example.com|Docs>"), "{out}");
        assert!(!out.contains("javascript:"), "{out}");
        assert!(out.contains("`<@U1>`"), "{out}");
        assert!(out.contains("```\n<@U1> <#C1>\n```"), "{out}");
    }

    /// Confirms reaction names preserve skin tones and custom names while rejecting invalid input.
    #[test]
    fn normalizes_skin_tone_and_custom_reactions() {
        assert_eq!(normalize_reaction_name("thumbsup::skin-tone-3").as_deref(), Some("thumbsup::skin-tone-3"));
        assert_eq!(normalize_reaction_name(":Party_Parrot:").as_deref(), Some("party_parrot"));
        assert_eq!(normalize_reaction_name("+1").as_deref(), Some("+1"));
        assert_eq!(normalize_reaction_name("bad emoji!"), None);
    }

    /// Confirms Slack channel names sanitize into valid Rivet slugs.
    #[test]
    fn sanitizes_channel_names() {
        assert_eq!(sanitize_channel_name("Eng Core!", "C1"), "eng-core");
        assert_eq!(sanitize_channel_name("!!!", "C123"), "channel-c123");
    }
}
