# Slack workspace import

Rivet imports a Slack workspace export ZIP archive into an existing Rivet workspace. Background workers process the archive in small batches and save their position so you can stop, continue, and repeat an import without duplicates.

## Get the export archive from Slack

1. Open your Slack workspace in a browser as a Workspace Owner or Admin.
2. Open **Workspace settings** and select **Import/Export Data**.
3. Open the **Export** tab and choose the date range.
4. Select **Start Export**.
5. Download the ZIP archive when Slack finishes the export.

Standard Slack exports include public channels, users, and messages. Slack Business+ and Enterprise plans can also export private channels, direct messages, and group messages.

Rivet also imports ZIP archives that Rivet itself creates with `exports.start`. You can use this to move a workspace between Rivet servers.

## Permissions and audit log

- **Owners only:** Only workspace owners can upload, check, start, list, view, stop, continue, or delete an import.
- **No bots:** Rivet refuses every import method for bot tokens.
- **Workspace isolation:** A workspace never sees or modifies imports that belong to another workspace.

Rivet writes an audit entry for each `import.uploaded`, `import.checked`, `import.started`, `import.stopped`, `import.continued`, and `import.deleted` action. Audit entries never contain Slack tokens, passwords, emails, or message text.

## Import steps

### 1. Upload the archive

Send a `POST /imports?name=slack-export.zip` request with the raw ZIP bytes as the body. Include the owner's `Authorization: Bearer` header and `X-Rivet-Workspace` header.

Rivet streams the archive directly to object storage and enforces `RIVET_IMPORT_MAX_ARCHIVE_MB`. The response returns an import ID in the `uploaded` state.

### 2. Check the archive before import

Call `imports.check` with the import ID. Rivet reads the archive as a stream and writes no workspace data.

The response reports:

- Counts of users, bots, deleted accounts, public channels, private channels, direct messages, group messages, daily files, messages, and files.
- Existing verified workspace members whose email matches a user in `users.json`.
- Existing workspace members whose unverified email matches a user in `users.json`.
- Channel names that clash with existing Rivet channels, and whether Rivet will merge or rename each one.
- Archive items and Slack features that Rivet will not import.
- Non-fatal JSON problems found in individual archive entries.

### 3. Start the import

Call `imports.start` with the import ID.

- To import files bundled in the archive, leave `download_files` set to `false`.
- To download remote Slack file links, set `download_files` to `true` and pass a `slack_token`.
- If `imports.check` reports unverified email matches, ask those members to verify their email first. Alternatively, set `skip_unverified_matches` to `true` to leave those members out of email matching.

> **Caution:** Configure `RIVET_SECRET_KEY` on the server before you pass `slack_token`. Rivet refuses to store a Slack token in clear text.

Rivet encrypts `slack_token` with `RIVET_SECRET_KEY`, never logs or returns it, and clears it when the import ends. Remote file downloads connect only to Slack HTTPS file hosts (`slack.com`, `slack-files.com`, `slack-edge.com`, and `slack-imgs.com`) on port 443. Rivet checks every redirect hop. If one file fails to download, Rivet records a clear note in the report and continues the import.

### 4. Monitor, stop, or continue the import

- Call `imports.get` to read the current status, phase, progress counters, and report.
- Call `imports.list` to view recent workspace imports.
- Call `imports.stop` to pause a `pending` or `running` import cleanly at its saved position.
- Call `imports.continue` to resume a `stopped` or `failed` import from its saved position without duplicates.

### 5. Repeat with a newer archive

To bring over newer Slack activity, upload the newer ZIP archive and run `imports.start`. Rivet keeps a mapping table from each Slack team, user, bot, channel, channel-member pair, message `ts`, pin, and file to its Rivet ID.

A second run imports only new items and never overwrites messages, profiles, channels, or pins that people changed in Rivet. Rivet also remembers every imported channel-member pair, so a repeat run never adds back a person who left or was removed from a channel.

### 6. Delete the archive

After the import finishes, call `imports.delete` to remove the import record and queue the uploaded ZIP for deletion from object storage. When you delete an import, Rivet keeps the ID mapping table intact so later imports still skip already-imported items.

## Imported people and sign-in security

- **Matched by verified email:** Rivet matches a Slack user to an existing member only when that member's account email is verified. Rivet leaves their existing profile unchanged.
- **Unverified existing members:** If a Slack user's email matches an existing member whose email is not verified, `imports.check` reports the match and `imports.start` refuses to run. Ask those members to verify their email first, or start the import with `skip_unverified_matches` set to `true`. When you skip unverified matches, Rivet imports each affected Slack user as a separate unlinked placeholder member with no import email so the unverified account never gains access to their channels or direct messages.
- **New people:** If no verified member matches, Rivet creates an unclaimed member without a login account or password. Rivet sends no email and no invite.
- **Claim an account:** An unclaimed member cannot sign in until an admin invites them or single sign-on or SCIM matches their verified email. To claim an unclaimed member, the joining account must have a verified email, or an admin must send an email invite directly to that exact address. Otherwise Rivet refuses the invite before using it and never creates a second member beside the unclaimed one.
- **Guest access.** Imports never add guests to channels, direct messages, or group messages. Guests keep their current access, even when a newer archive lists them in more conversations.
- **Guest claims:** If an imported non-guest member claims an account through a guest invite, Rivet removes their other channels, direct messages, and group messages. The guest keeps only the channels named in the invite.
- **Deleted users and bots:** Deleted Slack users import as deactivated members. Slack bots and bot messages import as bot members with their shown name.

## Channel name clashes

- **Public with public:** If a Slack public channel matches an existing Rivet public channel (such as `#general`), Rivet merges imported history into the existing channel and leaves its topic, purpose, and archive state unchanged.
- **Private channels never merge by name:** Rivet never merges a Slack private channel into an existing Rivet channel by name, even if the existing channel is also private. On any name clash, Rivet creates a separate private channel with a `-imported` suffix so separate groups never read each other's history.

## Order, unread counts, search, compliance, and open clients

- **Original times and order:** Imported messages keep their original Slack creation and edit timestamps. Rivet assigns each imported message a strictly negative sequence number ordered by its Slack timestamp, ahead of live Rivet messages.
- **No unread flood:** Because member read cursors start at zero or higher, imported messages never mark channels or threads unread and never create unread mention badges. Existing live unread counts remain intact.
- **Search, retention, and legal holds:** Imported messages and files index into full-text search immediately, follow workspace and channel retention rules by their original timestamp, and work with legal holds.
- **No notifications or app events:** Import batches write directly without individual message events, so Rivet sends no notifications and no outgoing app events.
- **Open clients reload once.** When an import completes, stops, or fails, Rivet logs one `workspace_imported` event if the run changed workspace data. Open and reconnecting clients receive `ServerFrame::Reload` and call `workspaces.boot`. A resumed import triggers another reload only if it makes further changes.

## Configuration and safety limits

Rivet treats every uploaded archive as hostile input. The server rejects unsafe paths (such as `..`, absolute paths, or Windows separators), encrypted archives, excess entry counts, compression-ratio bombs, and excess unpacked sizes. Broken JSON in one daily file records a clear issue in the report without message text and never crashes the worker.

| Variable | Default | Description |
| --- | --- | --- |
| `RIVET_IMPORT_MAX_ARCHIVE_MB` | `1024` | Maximum compressed size of one uploaded ZIP archive in megabytes (at least 1). |
| `RIVET_IMPORT_MAX_UNPACKED_MB` | `4096` | Maximum total unpacked size across all archive entries in megabytes (at least 1). |
| `RIVET_IMPORT_MAX_ENTRIES` | `100000` | Maximum number of entries allowed inside one ZIP archive (at least 1). |
| `RIVET_IMPORT_MAX_COMPRESSION_RATIO` | `100` | Maximum unpacked-to-compressed ratio allowed for entries over 64 KB (at least 1). |
| `RIVET_IMPORT_MAX_JSON_MB` | `16` | Maximum unpacked size of a single JSON entry in megabytes (at least 1). |
| `RIVET_IMPORT_MAX_JSON_DEPTH` | `64` | Maximum JSON container nesting depth allowed (at least 8). |
| `RIVET_IMPORT_MAX_DURATION_SECS` | `7200` | Maximum seconds a worker may spend on one run attempt (at least 10). |
| `RIVET_IMPORT_MAX_CONCURRENT_SERVER` | `1` | Maximum imports one server runs at the same time (at least 1). |
| `RIVET_IMPORT_MAX_CONCURRENT_WORKSPACE` | `1` | Maximum imports running at once for one workspace across all servers (at least 1). |

## Multi-server workers, crash takeover, and drain

Workers claim pending and stale-leased imports across servers with `FOR UPDATE SKIP LOCKED` and a per-workspace advisory lock. Each short batch commits its database writes, cursor position, progress, report, and renewed 60-second lease atomically.

If a server crashes while an import runs, another server takes over after the lease expires and continues from the last committed batch. During graceful shutdown drain, the worker stops between batches and returns the import to `pending` so another server picks it up right away.

## What does not come over from Slack

- **Passwords and sessions:** Slack does not export credentials, and Rivet creates unclaimed members until an admin invites them or single sign-on matches them.
- **Slack-only features:** Canvases, Huddles, Lists, Workflows, `integration_logs.json`, and Slack Connect external workspace links do not import.
- **Block Kit layouts:** Rivet imports the message's `mrkdwn` text and does not import raw Block Kit JSON blocks.
- **Custom emoji image files:** Slack exports do not bundle custom emoji binaries. Rivet keeps custom reaction short names and skin-tone modifiers on imported messages.
- **User groups (`<!subteam^...>`):** Slack exports do not include a user-group manifest, so group mentions render as their fallback `@handle` text unless the group ID already exists in Rivet.
- **Remote files without download enabled:** Slack file links do not import bytes unless `download_files` is `true` with a valid Slack token.
- **Legal-hold snapshots in Rivet exports:** Preserved `rivet_held` edit and delete snapshots inside a Rivet export are skipped during live import.
