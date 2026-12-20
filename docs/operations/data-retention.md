# Data retention and legal holds

Rivet lets workspace administrators remove old messages on a schedule. Workspace owners can also place legal holds to preserve records during a legal matter. For Slack-format workspace archives, see [Workspace data exports](data-exports.md).

## Message retention

Every workspace starts with a default policy that keeps messages forever. An admin or owner can set a default retention period in days through `workspaces.updateSettings`.

Each channel can set a separate policy through `channels.setRetention`. A channel policy replaces the workspace default for that channel. A channel can keep messages forever even if the workspace default uses a day limit.

Every day-based policy uses at least 1 day and at most 36,500 days. Any member who can read a channel sees the workspace default and the channel policy. Rivet writes every retention change to the audit log.

### What Rivet removes

A background worker removes expired messages in small batches in each workspace. Small batches keep each database transaction short and let live traffic proceed without long waits.

For each expired message, the worker removes these items:

- The message text and any forwarded message snapshot.
- Every reaction, mention, pin, saved item, and link preview on that message.
- The search index entry for that message.
- Any sent `scheduled_messages` record that created the message.
- Every attached file that no other kept message shares, together with its stored bytes and thumbnail.

If another kept message forwards the same file, Rivet keeps the file and its stored bytes. Rivet removes the file bytes only after the last message that shares the file expires or after someone deletes it.

When a message expires, Rivet removes the message link from personal reminders but keeps the reminder text and due time. Rivet also updates `channels.last_seq` and unread mention counts so open clients drop the removed messages and clear stale unread indicators.

### Threads with an old root and newer replies

A thread root can expire while newer replies remain within the retention period. When that happens, Rivet clears the root content right away: it removes the root text, forwarded snapshot, reactions, pins, saved items, link previews, search entry, and unshared files.

The empty root row stays in place as a tombstone while at least one newer reply remains. After the last reply expires, the worker removes both the replies and the tombstone row from Postgres.

## Legal holds

Only a workspace owner can create, change, list, inspect, or release a legal hold. Guests, regular members, and admins receive a forbidden error on every legal hold endpoint.

A legal hold targets one member or one channel and carries a name and a reason. Rivet writes hold creation, updates, and releases to the owners-only audit log. Rivet sends no gateway events about holds, so members cannot tell that a hold exists.

### How a hold preserves content

While an active hold covers a message, Rivet preserves the content before any change removes it:

- **Edits** preserve the earlier text, blocks, and block images before Rivet writes the changes.
- **Deletes:** A member or admin delete hides the message from everyone as usual, and Rivet copies the message and its files into `preserved_messages` and `preserved_files`.
- **Retention:** Expired messages leave the live channel on schedule, and Rivet copies the message and its files into the hold vault first.
- **Channel deletes:** Before an admin deletes a channel, Rivet copies every covered message and file into the hold vault.
- **File deletes:** A file delete hides a covered file from normal downloads, and Rivet keeps the stored bytes in object storage.

Owners inspect preserved messages and files through `holds.items` and download held file bytes through `/holds/{hold}/files/{file}`. Normal endpoints never return held copies.

The file list includes uploaded and proxied images from message blocks and forwarded blocks.
For a proxied image, the file ID matches the ID in `/apps/images/{id}`.
Releasing a hold keeps bytes that a live message or forward still needs.

### Release of a hold

Several holds can cover the same message or file, such as a hold on a channel and a hold on a member. If an owner releases one hold, the content stays in the hold vault while another active hold still covers it.

When an owner releases the last active hold that covers a preserved message or file, Rivet deletes the preserved rows. Rivet then removes any unshared file bytes from object storage.

## Event log trimming and scrubbing

Rivet stores workspace events in the `events` table so desktop clients can reconnect without a full reload.

### Immediate text scrubbing

Every message-bearing event (`message_posted`, `message_updated`, `pin_added`, and `link_previews_updated`) stores the message ID in `events.message_id`. When retention, a member, an admin, or a channel delete removes a message, Rivet overwrites those event payloads with `{"type":"redacted"}` inside the same database transaction.

This scrub removes the message text from `events` right away, even if the event log keeps rows longer than the channel retention period. Sequence numbers stay contiguous, so online clients continue without a reload.

### Prefix trim

A background worker trims events older than `RIVET_EVENT_LOG_DAYS` (default 30 days) in small batches per workspace. Each batch runs under a per-workspace advisory lock and deletes only a contiguous prefix of sequence numbers older than the earliest kept event.

If a client reconnects from a sequence number before the trimmed prefix, the gateway detects the gap and sends `Reload`. The client then calls `workspaces.boot` and loads current state cleanly without a silent gap.

## Backups

> [!CAUTION]
> Database dumps and object-storage backups still hold messages and files that Rivet removed after you took the backup.

Rivet deletes data only from the live Postgres database and live file storage. Retention and hold releases do not modify old backup archives, snapshots, or point-in-time recovery logs.

Set a backup retention schedule that matches your data retention policy:

1. Expire old Postgres dumps and WAL archives after your chosen backup window.
2. Expire old file-storage snapshots and S3 object versions on the same schedule.
3. Keep separate copies of legal hold exports if a legal matter lasts longer than your backup window.

If you restore a database backup, messages and files from that backup time return. After a restore, the retention worker removes messages that are older than the active retention settings on its next pass.
