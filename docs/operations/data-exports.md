# Workspace data exports

Rivet exports a workspace's history as a ZIP archive in Slack's export format. Background workers stream each archive directly to object storage with bounded memory.

## Permissions and audit log

- **Public channels:** Workspace admins and owners can start, list, view, cancel, delete, and download public-channel exports.
- **Private channels, group messages, and direct messages:** Only workspace owners can set `include_private`.
- **Legal hold content:** Only workspace owners can set `include_held`.
- **Restricted visibility:** Only workspace owners can view, cancel, delete, or download an export with `include_private` or `include_held`.
- **Members, guests, and bots:** Rivet refuses every export method for guests, regular members, and bot tokens.
- **Workspace isolation:** A workspace never sees or downloads another workspace's exports.

Rivet writes an audit entry for every `exports.start`, `exports.download`, `exports.cancel`, and `exports.delete` call. Each `export.started` entry records `include_private`, `include_files`, `include_held`, date bounds, and requested channels. Rivet sends no gateway events for exports.

### Short-lived downloads

Calling `exports.download` returns a short-lived relative download path valid for 5 minutes (clamped to the export's expiry time). Rivet stores only a SHA-256 hash of the download token.

Every HTTP download request checks live state in one repeatable-read snapshot. If the requester is deactivated, demoted below the required role, or signed out, the download fails right away.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `RIVET_EXPORT_RETENTION_DAYS` | `7` | Days a finished export ZIP stays downloadable before expiry (at least 1). |
| `RIVET_EXPORT_MAX_MB` | `1024` | Maximum compressed size of one export ZIP in megabytes (at least 1). |
| `RIVET_EXPORT_MAX_DURATION_SECS` | `1800` | Maximum seconds a worker may spend building one export (at least 10). |
| `RIVET_EXPORT_MAX_CONCURRENT_SERVER` | `2` | Maximum exports one server builds at the same time (at least 1). |
| `RIVET_EXPORT_MAX_CONCURRENT_WORKSPACE` | `1` | Maximum exports running at once for one workspace across all servers (at least 1). |

If an export hits the size or time limit, the worker aborts the upload and marks the export `failed`. The `failure_reason` explains the limit in plain words without internal details.

## Consistency while an export runs

When `exports.start` runs, Rivet records the workspace's current time (`snapshot_at`) and event position (`snapshot_seq`). Workers never hold a workspace lock or one long database transaction. Instead, workers read pages of rows in short queries bounded by `(snapshot_at, snapshot_seq)`.

Here is what happens to changes made while an export runs:

- **New messages:** Messages posted after `snapshot_at` have a higher `seq` and never enter the export.
- **New channels, reactions, pins, and members:** Items added after `snapshot_at` (or `snapshot_seq` for pins) do not enter the export.
- **Edited messages:** A message posted before `snapshot_at` and edited while the export runs exports with its text when its page is read. If an active legal hold covers the message and `include_held` is enabled, the pre-edit snapshot also appears as a held entry because held snapshots filter by the original message's `seq <= snapshot_seq`.
- **Deleted messages:** A message deleted while the export runs is omitted (or written as a thread `tombstone` if replies remain). If an active legal hold covers it and `include_held` is enabled, its preserved snapshot still appears as a held entry.
- **Deleted files:** If someone deletes an unheld file before its day flushes, the worker skips the missing bytes instead of failing the archive. If an active legal hold covers a file deleted from a live message and `include_held` is enabled, the preserved file still appears on that live message marked with `rivet_held`.

## Multi-server workers, takeover, drain, and expiry

- **Single claim across servers:** Workers exclude workspaces already at `RIVET_EXPORT_MAX_CONCURRENT_WORKSPACE` before picking candidates, then claim with `FOR UPDATE SKIP LOCKED` and a per-workspace advisory lock.
- **Heartbeat, deadline, and crash takeover:** An independent heartbeat task renews `lease_expires_at` and updates progress counters every 15 seconds (with a 60-second lease) even while storage uploads are slow. A whole-build deadline wraps the entire build including final ZIP completion. Losing the lease stops the build right away so a stale attempt never overwrites another server's archive. If a server crashes, another server claims the expired lease and rebuilds the ZIP from scratch.
- **Cancellation:** Cancelling an export marks it `cancelled` right away. The active worker sees the changed state on its next checkpoint, aborts the upload, and releases its storage claim.
- **Graceful drain:** When a server enters shutdown drain, running exports abort their partial upload and return to `pending` so another server picks them up immediately.
- **Expiry:** A background sweep (`exports_sweep`) marks expired `ready` exports as `expired`, removes their download links, and clears `storage_key`. A database trigger inserts the removed key into `storage_deletions`, so the existing file sweep removes the stored ZIP bytes.

## Slack export archive layout

Each export is a standard ZIP archive with UTF-8 filenames:

- `users.json` — All workspace members (including bots and deactivated accounts) joined at or before `snapshot_at`.
- `channels.json` — Public channels in scope, with members, topic, purpose, archive state, and pins.
- `groups.json`, `dms.json`, and `mpims.json` — Included only when `include_private` is `true`.
- `<folder>/YYYY-MM-DD.json` — One JSON array per UTC calendar day that has messages in that conversation.
- `files/<file_id>/<safe_name>` — Included only when `include_files` is `true`.

Every folder and filename is sanitized to remove path separators, `..`, control characters, and Windows reserved device names. No archive entry can leave its folder.

### Messages, timestamps, files, and legal holds

- **Timestamps (`ts`):** Live messages use `<unix_seconds>.<6-digit-seq>`. Every `ts` is stable across exports and unique in its channel, even for messages posted in the same microsecond.
- **Markup (`text`):** Message text uses Slack `mrkdwn` with `<@member_id>`, `<#channel_id|name>`, `<!subteam^group_id|@handle>`, `<!here>`, `<!channel>`, `<!everyone>`, `<url>` links, and `&amp;`/`&lt;`/`&gt;` escapes. Public exports never reveal private channel names inside channel mentions.
- **Threads, edits, reactions, pins, and subtypes:** Thread roots carry `thread_ts`, `reply_count`, `reply_users_count`, `latest_reply`, `reply_users`, and `replies`. Replies carry `thread_ts` and `parent_user_id` (plus `subtype: "thread_broadcast"` when broadcast). Edits include `edited`. Reactions use emoji short names without colons. Pinned messages carry `pinned_to` and `pinned_info`. System messages map to Slack subtypes (`channel_join`, `channel_leave`, `channel_topic`, `channel_purpose`, `channel_name`, `channel_archive`, `channel_unarchive`, `channel_convert_to_private`, `pinned_item`, `tombstone`, and `group_*` equivalents for private channels).
- **Files:** When `include_files` is `false`, messages include only file metadata (`id`, `name`, `mimetype`, `filetype`, `size`, `user`, and image dimensions). When `include_files` is `true`, each file object adds `export_path` pointing to `files/<file_id>/<safe_name>`. Exports never include tokens or unauthenticated download URLs.
- **Legal hold content (`include_held`):** By default, held snapshots that members can no longer see are left out. When an owner sets `include_held`, active-hold snapshots from `preserved_messages` (edits, deletes, expired messages, and deleted channels when `include_private` is also `true`) appear in chronological order marked with a `rivet_held` object (`id`, `message_id`, `original_ts`, `reason`, and `captured_at`). Preserved files carry `"rivet_held": true`.

## Differences from Slack's own exports

Rivet's archive matches Slack's directory layout and core JSON fields so standard Slack importers can read it. Slack exports include several Slack-specific items that Rivet does not have or intentionally omits:

- **Block Kit `blocks` arrays:** Rivet stores messages as `mrkdwn` text, not Block Kit JSON.
- **Slack-specific features:** `integration_logs.json`, Canvases, Huddles, Workflows, and Slack Connect external workspace fields (`is_ext_shared`, `shared_team_ids`) do not exist in Rivet.
- **Unauthenticated media URLs:** Slack includes token-bearing `url_private`, `url_private_download`, and avatar image URLs. Rivet omits all download URLs and tokens from the archive so no credential can leak.
- **Custom emoji binaries:** Rivet exports reaction short names only and does not bundle custom emoji image files.
- **Topic and purpose history metadata:** Rivet stores only the current topic and purpose text on a channel, so `topic.creator`, `topic.last_set`, `purpose.creator`, and `purpose.last_set` use empty defaults. Topic and purpose changes still appear as timeline messages.
- **Identifier format:** Slack uses short prefixed IDs (`U…`, `C…`, `G…`, `D…`). Rivet uses its canonical UUIDv7 IDs consistently across metadata files, messages, and mentions.
- **Client deduplication IDs:** Rivet omits `client_msg_id` because message nonces are write-time deduplication keys only.
