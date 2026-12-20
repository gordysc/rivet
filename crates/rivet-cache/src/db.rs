//! Encrypted SQLite storage for one workspace's cached state.
//!
//! Uses WAL mode and single-transaction batch commits so an unexpected crash leaves either the
//! previous committed snapshot or an empty cache, never a half-written file. Every content payload
//! is encrypted with XChaCha20-Poly1305 through [`crate::crypto`].

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rivet_core::links::LinkPreview;
use rivet_core::message::{Message, Reaction};
use rivet_core::workspace::BootOutput;
use rivet_core::{ChannelId, EventSeq, MemberId, MessageId, WorkspaceId};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::crypto::{CacheKey, aad_boot, aad_header, aad_message, aad_pending, aad_thread, aad_timeline};
use crate::worker::{PathLease, SharedQueue};
use crate::{CacheError, CacheLimits, CacheOp, CachedPendingSend, CachedThread, CachedTimeline, CachedWorkspace, remove_cache_files};

/// Current SQLite schema format version stored in `PRAGMA user_version`.
///
/// Opening a cache file with any other version deletes and rebuilds it cleanly.
pub(crate) const SCHEMA_VERSION: u32 = 1;
/// Fixed plaintext stored inside the encrypted `meta.header` canary row.
const HEADER_MAGIC: &[u8] = b"rivet-cache-v1";
/// Sentinel `thread_id` stored in `messages` for main channel timelines (not a thread reply list).
const CHANNEL_THREAD_KEY: [u8; 16] = [0u8; 16];
/// SQLite busy timeout in milliseconds to ride out brief overlaps on shutdown or reopen.
const BUSY_TIMEOUT_MS: u32 = 2_000;

/// Encrypted payload stored in `meta` under key `'boot'`.
#[derive(Serialize, Deserialize)]
struct StoredBoot {
    /// Last known workspace boot snapshot at `boot.seq`.
    boot: BootOutput,
    /// Wall-clock time when the server last confirmed this cached copy.
    saved_at: Timestamp,
}

/// Encrypted metadata stored for one channel or thread timeline.
#[derive(Serialize, Deserialize)]
struct StoredTimelineMeta {
    /// Threads and older cache files omit the channel bookmark list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bookmarks: Option<rivet_core::bookmarks::ListOutput>,
    /// Whether older messages exist on the server before the oldest cached message.
    more_before: bool,
    /// Highest event sequence covered by the newest end of this timeline.
    tail_seq: EventSeq,
}

/// Outcome of trying to open and verify an existing SQLite cache file.
enum ExistingStatus {
    /// Existing file passed version, integrity, and key checks.
    Valid(Connection),
    /// Existing file is missing, damaged, uses another format version, or has the wrong key.
    Rebuild,
}

/// Handle to one encrypted SQLite cache file on disk.
///
/// Synchronous by design: [`crate::CacheWriter`] owns it on a dedicated background thread so UI
/// drawing never waits on disk IO.
pub struct CacheDb {
    /// Path to the `.sqlite` file on disk.
    path: PathBuf,
    /// Workspace whose data lives in this file, bound into every row's AEAD associated data.
    workspace: WorkspaceId,
    /// Symmetric key from the OS keychain used to encrypt and authenticate every row.
    key: CacheKey,
    /// Retention caps enforced on every write transaction.
    limits: CacheLimits,
    /// Live SQLite connection in WAL mode. Declared before `_lease` so SQLite closes first.
    conn: Connection,
    /// Exclusive per-path lease held until `conn` has closed (and files are removed on wipe).
    _lease: PathLease,
}

impl CacheDb {
    /// Opens the cache at `path` for `workspace`, verifying its format version and `key`.
    ///
    /// Waits for any previous [`CacheDb`] or detached [`crate::CacheWriter`] on `path` to finish
    /// and close SQLite before opening, so rapid workspace switches never overlap two writers on
    /// one file.
    ///
    /// If the file does not exist, uses another format version, was encrypted with another key, or
    /// is damaged, this deletes the old file (and any `-wal`/`-shm` sidecars) and creates a clean
    /// empty cache without returning an error to the caller.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] only when the parent directory or new SQLite file cannot be created
    /// on disk (for example, read-only storage or permission denied).
    pub fn open(path: PathBuf, workspace: WorkspaceId, key: CacheKey, limits: CacheLimits) -> Result<Self, CacheError> {
        let lease = PathLease::acquire(path.clone());
        let conn = match try_open_existing(&path, workspace, &key) {
            ExistingStatus::Valid(conn) => conn,
            ExistingStatus::Rebuild => create_fresh(&path, workspace, &key)?,
        };
        Ok(Self { path, workspace, key, limits, conn, _lease: lease })
    }

    /// Registers a [`crate::CacheWriter`]'s queue on this database's per-path lease.
    pub(crate) fn attach_writer(&self, writer: SharedQueue) {
        self._lease.attach_writer(writer);
    }

    /// Reads and decrypts the cached workspace state, timelines, threads, and queued offline sends.
    ///
    /// If any stored row fails decryption or decoding (for example due to partial file damage or
    /// tampering), this deletes and rebuilds an empty cache and returns an empty
    /// [`CachedWorkspace`] instead of failing startup.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] only if rebuilding a damaged cache file on disk fails.
    pub fn load(&mut self) -> Result<CachedWorkspace, CacheError> {
        match self.try_load() {
            Ok(loaded) => Ok(loaded),
            Err(reason) => {
                tracing::warn!(%reason, "cached workspace could not be read; starting with an empty cache");
                self.rebuild()?;
                Ok(CachedWorkspace::default())
            }
        }
    }

    /// Applies every operation in `ops` inside one atomic SQLite transaction and enforces
    /// [`CacheLimits`].
    ///
    /// If SQLite reports file corruption mid-write, the cache is rebuilt empty so the app keeps
    /// working smoothly.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError`] if the database transaction cannot be committed.
    pub fn apply_batch(&mut self, ops: &[CacheOp]) -> Result<(), CacheError> {
        if ops.is_empty() {
            return Ok(());
        }
        match self.try_apply_batch(ops) {
            Ok(()) => Ok(()),
            Err(error) if is_corruption(&error) => {
                tracing::warn!("cache file appears damaged during write; rebuilding empty cache");
                self.rebuild()
            }
            Err(error) => Err(error),
        }
    }

    /// Closes the SQLite connection and deletes the cache file along with its WAL/SHM sidecars.
    pub fn wipe(self) {
        let path = self.path;
        let lease = self._lease;
        // Drop the connection before deleting files so Windows does not reject unlinking open handles.
        drop(self.conn);
        remove_cache_files(&path);
        // Release the per-path lease only after every file on disk is gone.
        drop(lease);
    }

    /// Closes the current connection, removes damaged files, and opens a fresh empty database.
    fn rebuild(&mut self) -> Result<(), CacheError> {
        // Replace `self.conn` with an in-memory dummy first so the OS file handle closes before unlink.
        let dummy = Connection::open_in_memory().map_err(|_| CacheError::Storage)?;
        let old = std::mem::replace(&mut self.conn, dummy);
        drop(old);
        self.conn = create_fresh(&self.path, self.workspace, &self.key)?;
        Ok(())
    }

    /// Inner fallible read path for [`Self::load`]; any error triggers a clean rebuild.
    fn try_load(&mut self) -> Result<CachedWorkspace, &'static str> {
        let tx = self.conn.transaction().map_err(|_| "transaction")?;

        let boot_blob: Option<Vec<u8>> =
            tx.query_row("SELECT payload FROM meta WHERE key = 'boot'", [], |row| row.get(0)).optional().map_err(|_| "query_boot")?;
        let Some(boot_blob) = boot_blob else {
            return Ok(CachedWorkspace::default());
        };
        let boot_plain = self.key.decrypt(&aad_boot(self.workspace), &boot_blob).ok_or("decrypt_boot")?;
        let stored_boot: StoredBoot = serde_json::from_slice(&boot_plain).map_err(|_| "decode_boot")?;
        if stored_boot.boot.workspace.id != self.workspace {
            return Err("workspace_mismatch");
        }
        let valid_channels: HashSet<ChannelId> = stored_boot.boot.channels.iter().map(|entry| entry.channel.id).collect();

        let mut timelines = load_timelines(&tx, self.workspace, &self.key, &valid_channels)?;
        let mut threads = load_threads(&tx, self.workspace, &self.key, &valid_channels)?;

        // Load every encrypted message row once and route it to its channel or thread bucket.
        let mut stmt = tx
            .prepare(
                "SELECT channel_id, thread_id, message_id, payload \
                 FROM messages ORDER BY seq ASC, message_id ASC",
            )
            .map_err(|_| "prepare_messages")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, Vec<u8>>(2)?, row.get::<_, Vec<u8>>(3)?))
            })
            .map_err(|_| "query_messages")?;
        for row in rows {
            let (ch_bytes, th_bytes, msg_bytes, payload) = row.map_err(|_| "read_message_row")?;
            let channel = ChannelId(bytes_to_uuid(&ch_bytes).ok_or("bad_channel_id")?);
            let thread_raw: [u8; 16] = th_bytes.try_into().map_err(|_| "bad_thread_id")?;
            let msg_id = MessageId(bytes_to_uuid(&msg_bytes).ok_or("bad_message_id")?);
            if !valid_channels.contains(&channel) {
                continue;
            }
            let aad = aad_message(self.workspace, channel, &thread_raw, msg_id);
            let plain = self.key.decrypt(&aad, &payload).ok_or("decrypt_message")?;
            let message: Message = serde_json::from_slice(&plain).map_err(|_| "decode_message")?;
            if thread_raw == CHANNEL_THREAD_KEY {
                if let Some(tl) = timelines.get_mut(&channel) {
                    tl.messages.push(message);
                }
            } else {
                let root = MessageId(Uuid::from_bytes(thread_raw));
                if let Some(th) = threads.get_mut(&root) {
                    th.messages.push(message);
                }
            }
        }
        drop(stmt);

        let pending_sends = load_pending(&tx, self.workspace, &self.key, &valid_channels)?;
        Ok(CachedWorkspace {
            boot: Some(stored_boot.boot),
            saved_at: Some(stored_boot.saved_at),
            timelines: timelines.into_values().collect(),
            threads: threads.into_values().collect(),
            pending_sends,
        })
    }

    /// Executes one batch of [`CacheOp`]s inside an immediate transaction and enforces limits.
    fn try_apply_batch(&mut self, ops: &[CacheOp]) -> Result<(), CacheError> {
        // `TransactionBehavior::Immediate` acquires the write lock up front so concurrent writers
        // wait cleanly via `busy_timeout` instead of failing mid-transaction with `SQLITE_BUSY`.
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(map_sql_err)?;
        let mut touched_messages = false;
        for op in ops {
            match op {
                CacheOp::SaveBoot { boot, saved_at, clear_timelines } => {
                    write_boot(&tx, self.workspace, &self.key, boot, *saved_at, *clear_timelines)?;
                }
                CacheOp::SaveBookmarks { channel, snapshot } => {
                    // A late event must not recreate an evicted channel or change its eviction priority.
                    if let Some(mut meta) = read_timeline_meta(&tx, self.workspace, &self.key, *channel)? {
                        meta.bookmarks = Some(snapshot.clone());
                        let payload = encrypt_timeline(self.workspace, &self.key, *channel, &meta)?;
                        tx.execute(
                            "UPDATE timelines SET payload = ?1 WHERE channel_id = ?2",
                            params![payload, channel.0.as_bytes().as_slice()],
                        )
                        .map_err(map_sql_err)?;
                    }
                }
                CacheOp::SaveTimeline { channel, messages, more_before, tail_seq, touched_at } => {
                    write_timeline(
                        &tx,
                        self.workspace,
                        &self.key,
                        *channel,
                        messages,
                        *more_before,
                        *tail_seq,
                        *touched_at,
                        self.limits.max_messages_per_channel,
                    )?;
                    touched_messages = true;
                }
                CacheOp::SaveThread { channel, root, messages, more_before, tail_seq, touched_at } => {
                    write_thread(
                        &tx,
                        self.workspace,
                        &self.key,
                        *channel,
                        *root,
                        messages,
                        *more_before,
                        *tail_seq,
                        *touched_at,
                        self.limits.max_messages_per_thread,
                    )?;
                    touched_messages = true;
                }
                CacheOp::UpsertMessage { channel, thread, message, touched_at } => {
                    upsert_message(&tx, self.workspace, &self.key, *channel, *thread, message, *touched_at, self.limits)?;
                    touched_messages = true;
                }
                CacheOp::ApplyMessageUpdated { message, seq, touched_at } => {
                    apply_message_updated(&tx, self.workspace, &self.key, message, *seq, *touched_at)?;
                    touched_messages = true;
                }
                CacheOp::ApplyReaction { channel, message, emoji, member, on, seq, touched_at } => {
                    apply_reaction_update(&tx, self.workspace, &self.key, *channel, *message, emoji, *member, *on, *seq, *touched_at)?;
                    touched_messages = true;
                }
                CacheOp::ApplyLinkPreviews { channel, message, previews, seq, touched_at } => {
                    apply_link_previews_update(&tx, self.workspace, &self.key, *channel, *message, previews, *seq, *touched_at)?;
                    touched_messages = true;
                }
                CacheOp::RemoveMessage { channel, thread, message } => {
                    let thread_bytes = thread.map_or(CHANNEL_THREAD_KEY, |root| *root.0.as_bytes());
                    tx.execute(
                        "DELETE FROM messages WHERE channel_id = ?1 AND thread_id = ?2 AND message_id = ?3",
                        params![channel.0.as_bytes().as_slice(), thread_bytes.as_slice(), message.0.as_bytes().as_slice()],
                    )
                    .map_err(map_sql_err)?;
                }
                CacheOp::PurgeMessages { channel, messages, seq, touched_at } => {
                    purge_messages(&tx, self.workspace, &self.key, *channel, messages, *seq, *touched_at)?;
                }
                CacheOp::RemoveChannel { channel } => {
                    delete_channel_rows(&tx, *channel)?;
                }
                CacheOp::SavePending { send } => {
                    write_pending(&tx, self.workspace, &self.key, send)?;
                }
                CacheOp::RemovePending { nonce } => {
                    tx.execute("DELETE FROM pending_sends WHERE nonce = ?1", params![nonce.as_bytes().as_slice()]).map_err(map_sql_err)?;
                }
            }
        }
        if touched_messages {
            enforce_total_size(&tx, self.workspace, &self.key, self.limits.max_total_bytes)?;
        }
        tx.commit().map_err(map_sql_err)
    }
}

/// Tries to open and validate an existing cache file against `SCHEMA_VERSION` and `key`.
fn try_open_existing(path: &Path, workspace: WorkspaceId, key: &CacheKey) -> ExistingStatus {
    if !path.exists() {
        return ExistingStatus::Rebuild;
    }
    let Ok(conn) = Connection::open(path) else {
        return ExistingStatus::Rebuild;
    };
    if configure_connection(&conn).is_err() {
        return ExistingStatus::Rebuild;
    }
    let version: u32 = match conn.query_row("PRAGMA user_version", [], |row| row.get(0)) {
        Ok(version) => version,
        Err(_) => return ExistingStatus::Rebuild,
    };
    if version != SCHEMA_VERSION {
        return ExistingStatus::Rebuild;
    }
    let check: String = match conn.query_row("PRAGMA quick_check", [], |row| row.get(0)) {
        Ok(status) => status,
        Err(_) => return ExistingStatus::Rebuild,
    };
    if check != "ok" {
        return ExistingStatus::Rebuild;
    }
    let header_blob: Option<Vec<u8>> =
        match conn.query_row("SELECT payload FROM meta WHERE key = 'header'", [], |row| row.get(0)).optional() {
            Ok(blob) => blob,
            Err(_) => return ExistingStatus::Rebuild,
        };
    let Some(header_blob) = header_blob else {
        return ExistingStatus::Rebuild;
    };
    let Some(plain) = key.decrypt(&aad_header(workspace), &header_blob) else {
        return ExistingStatus::Rebuild;
    };
    if plain != HEADER_MAGIC {
        return ExistingStatus::Rebuild;
    }
    ExistingStatus::Valid(conn)
}

/// Deletes any previous cache files at `path` and initializes a fresh, empty encrypted database.
fn create_fresh(path: &Path, workspace: WorkspaceId, key: &CacheKey) -> Result<Connection, CacheError> {
    remove_cache_files(path);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|_| CacheError::Storage)?;
        restrict_dir_permissions(dir);
    }
    let mut conn = Connection::open(path).map_err(map_sql_err)?;
    restrict_file_permissions(path);
    configure_connection(&conn)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(map_sql_err)?;
    tx.execute_batch(
        "CREATE TABLE meta (
            key TEXT PRIMARY KEY NOT NULL,
            payload BLOB NOT NULL
        );
        CREATE TABLE timelines (
            channel_id BLOB PRIMARY KEY NOT NULL,
            touched_at INTEGER NOT NULL,
            payload BLOB NOT NULL
        );
        CREATE TABLE threads (
            root_id BLOB PRIMARY KEY NOT NULL,
            channel_id BLOB NOT NULL,
            touched_at INTEGER NOT NULL,
            payload BLOB NOT NULL
        );
        CREATE INDEX idx_threads_channel ON threads(channel_id);
        CREATE TABLE messages (
            channel_id BLOB NOT NULL,
            thread_id BLOB NOT NULL,
            message_id BLOB NOT NULL,
            seq INTEGER NOT NULL,
            byte_size INTEGER NOT NULL,
            payload BLOB NOT NULL,
            PRIMARY KEY (channel_id, thread_id, message_id)
        );
        CREATE INDEX idx_messages_place_seq ON messages(channel_id, thread_id, seq);
        CREATE TABLE pending_sends (
            nonce BLOB PRIMARY KEY NOT NULL,
            channel_id BLOB NOT NULL,
            sort_order INTEGER NOT NULL,
            payload BLOB NOT NULL
        );
        CREATE INDEX idx_pending_order ON pending_sends(sort_order);",
    )
    .map_err(map_sql_err)?;
    let header = key.encrypt(&aad_header(workspace), HEADER_MAGIC).ok_or(CacheError::Crypto)?;
    tx.execute("INSERT INTO meta (key, payload) VALUES ('header', ?1)", params![header.as_slice()]).map_err(map_sql_err)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION).map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(conn)
}

/// Applies crash-safety and security pragmas to a newly opened SQLite connection.
fn configure_connection(conn: &Connection) -> Result<(), CacheError> {
    conn.pragma_update(None, "journal_mode", "WAL").map_err(map_sql_err)?;
    conn.pragma_update(None, "synchronous", "NORMAL").map_err(map_sql_err)?;
    conn.pragma_update(None, "foreign_keys", "ON").map_err(map_sql_err)?;
    // Zero freed pages on delete so removed channels and messages leave no residual bytes on disk.
    conn.pragma_update(None, "secure_delete", "ON").map_err(map_sql_err)?;
    conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS).map_err(map_sql_err)?;
    Ok(())
}

/// Restricts a cache directory to owner-only access (`0o700`) on Unix systems.
#[cfg(unix)]
fn restrict_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

/// No-op on non-Unix platforms where user profile directories inherit per-user OS ACLs.
#[cfg(not(unix))]
fn restrict_dir_permissions(_path: &Path) {}

/// Restricts a cache file to owner-only read/write (`0o600`) on Unix systems.
#[cfg(unix)]
fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

/// No-op on non-Unix platforms where user profile directories inherit per-user OS ACLs.
#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) {}

/// Reads and decrypts all channel timeline metadata rows for channels in `valid_channels`.
fn load_timelines(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    valid_channels: &HashSet<ChannelId>,
) -> Result<HashMap<ChannelId, CachedTimeline>, &'static str> {
    let mut stmt = tx.prepare("SELECT channel_id, payload FROM timelines").map_err(|_| "prepare_timelines")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))).map_err(|_| "query_timelines")?;
    let mut out = HashMap::new();
    for row in rows {
        let (ch_bytes, payload) = row.map_err(|_| "read_timeline")?;
        let channel = ChannelId(bytes_to_uuid(&ch_bytes).ok_or("bad_timeline_channel")?);
        if !valid_channels.contains(&channel) {
            continue;
        }
        let plain = key.decrypt(&aad_timeline(workspace, channel), &payload).ok_or("decrypt_timeline")?;
        let meta: StoredTimelineMeta = serde_json::from_slice(&plain).map_err(|_| "decode_timeline")?;
        out.insert(
            channel,
            CachedTimeline {
                channel,
                bookmarks: meta.bookmarks,
                messages: Vec::new(),
                more_before: meta.more_before,
                tail_seq: meta.tail_seq,
            },
        );
    }
    Ok(out)
}

/// Reads and decrypts all thread timeline metadata rows for channels in `valid_channels`.
fn load_threads(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    valid_channels: &HashSet<ChannelId>,
) -> Result<HashMap<MessageId, CachedThread>, &'static str> {
    let mut stmt = tx.prepare("SELECT root_id, channel_id, payload FROM threads").map_err(|_| "prepare_threads")?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, Vec<u8>>(2)?)))
        .map_err(|_| "query_threads")?;
    let mut out = HashMap::new();
    for row in rows {
        let (root_bytes, ch_bytes, payload) = row.map_err(|_| "read_thread")?;
        let root = MessageId(bytes_to_uuid(&root_bytes).ok_or("bad_thread_root")?);
        let channel = ChannelId(bytes_to_uuid(&ch_bytes).ok_or("bad_thread_channel")?);
        if !valid_channels.contains(&channel) {
            continue;
        }
        let plain = key.decrypt(&aad_thread(workspace, channel, root), &payload).ok_or("decrypt_thread")?;
        let meta: StoredTimelineMeta = serde_json::from_slice(&plain).map_err(|_| "decode_thread")?;
        out.insert(root, CachedThread { channel, root, messages: Vec::new(), more_before: meta.more_before, tail_seq: meta.tail_seq });
    }
    Ok(out)
}

/// Reads and decrypts queued offline messages in send order, filtering out lost channels.
fn load_pending(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    valid_channels: &HashSet<ChannelId>,
) -> Result<Vec<CachedPendingSend>, &'static str> {
    let mut stmt =
        tx.prepare("SELECT nonce, channel_id, payload FROM pending_sends ORDER BY sort_order ASC").map_err(|_| "prepare_pending")?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, Vec<u8>>(2)?)))
        .map_err(|_| "query_pending")?;
    let mut out = Vec::new();
    for row in rows {
        let (nonce_bytes, ch_bytes, payload) = row.map_err(|_| "read_pending")?;
        let nonce = bytes_to_uuid(&nonce_bytes).ok_or("bad_pending_nonce")?;
        let channel = ChannelId(bytes_to_uuid(&ch_bytes).ok_or("bad_pending_channel")?);
        if !valid_channels.contains(&channel) {
            continue;
        }
        let plain = key.decrypt(&aad_pending(workspace, nonce), &payload).ok_or("decrypt_pending")?;
        let send: CachedPendingSend = serde_json::from_slice(&plain).map_err(|_| "decode_pending")?;
        if send.nonce != nonce || send.channel != channel {
            return Err("pending_key_mismatch");
        }
        out.push(send);
    }
    Ok(out)
}

/// Writes the encrypted boot snapshot and prunes any cached rows for channels no longer present.
fn write_boot(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    boot: &BootOutput,
    saved_at: Timestamp,
    clear_timelines: bool,
) -> Result<(), CacheError> {
    let stored = StoredBoot { boot: boot.clone(), saved_at };
    let plain = serde_json::to_vec(&stored).map_err(|_| CacheError::Encoding)?;
    let encrypted = key.encrypt(&aad_boot(workspace), &plain).ok_or(CacheError::Crypto)?;
    tx.execute("INSERT OR REPLACE INTO meta (key, payload) VALUES ('boot', ?1)", params![encrypted.as_slice()]).map_err(map_sql_err)?;

    if clear_timelines {
        tx.execute("DELETE FROM messages", []).map_err(map_sql_err)?;
        tx.execute("DELETE FROM threads", []).map_err(map_sql_err)?;
        tx.execute("DELETE FROM timelines", []).map_err(map_sql_err)?;
    }

    // Access rules: remove every cached message, timeline, thread, and queued send for any channel
    // that the server no longer includes in the caller's boot snapshot.
    let kept: HashSet<ChannelId> = boot.channels.iter().map(|entry| entry.channel.id).collect();
    let existing = list_stored_channels(tx)?;
    for channel in existing {
        if !kept.contains(&channel) {
            delete_channel_rows(tx, channel)?;
        }
    }
    Ok(())
}

/// Writes one channel's confirmed messages and metadata, trimming to `max_messages`.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving timeline fields directly")]
fn write_timeline(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    messages: &[Message],
    mut more_before: bool,
    tail_seq: EventSeq,
    touched_at: Timestamp,
    max_messages: usize,
) -> Result<(), CacheError> {
    let mut sorted: Vec<&Message> = messages.iter().collect();
    sorted.sort_by_key(|msg| (msg.seq, msg.id));
    if sorted.len() > max_messages {
        let drop_count = sorted.len() - max_messages;
        sorted.drain(..drop_count);
        more_before = true;
    }

    tx.execute(
        "DELETE FROM messages WHERE channel_id = ?1 AND thread_id = ?2",
        params![channel.0.as_bytes().as_slice(), CHANNEL_THREAD_KEY.as_slice()],
    )
    .map_err(map_sql_err)?;

    for message in sorted {
        insert_message_row(tx, workspace, key, channel, &CHANNEL_THREAD_KEY, message)?;
    }

    let bookmarks = read_timeline_meta(tx, workspace, key, channel)?.and_then(|meta| meta.bookmarks);
    write_timeline_meta(tx, workspace, key, channel, &StoredTimelineMeta { more_before, tail_seq, bookmarks }, touched_at)
}

/// Writes one thread's confirmed messages and metadata, trimming to `max_messages`.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving thread fields directly")]
fn write_thread(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    root: MessageId,
    messages: &[Message],
    mut more_before: bool,
    tail_seq: EventSeq,
    touched_at: Timestamp,
    max_messages: usize,
) -> Result<(), CacheError> {
    let mut sorted: Vec<&Message> = messages.iter().collect();
    sorted.sort_by_key(|msg| (msg.seq, msg.id));
    if sorted.len() > max_messages {
        let drop_count = sorted.len() - max_messages;
        sorted.drain(..drop_count);
        more_before = true;
    }

    let thread_bytes = *root.0.as_bytes();
    tx.execute(
        "DELETE FROM messages WHERE channel_id = ?1 AND thread_id = ?2",
        params![channel.0.as_bytes().as_slice(), thread_bytes.as_slice()],
    )
    .map_err(map_sql_err)?;

    for message in sorted {
        insert_message_row(tx, workspace, key, channel, &thread_bytes, message)?;
    }

    write_thread_meta(tx, workspace, key, channel, root, more_before, tail_seq, touched_at)
}

/// Upserts one live message into an already-cached channel or thread timeline and enforces its
/// per-place message count cap.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving message upsert fields directly")]
fn upsert_message(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    thread: Option<MessageId>,
    message: &Message,
    touched_at: Timestamp,
    limits: CacheLimits,
) -> Result<(), CacheError> {
    match thread {
        None => {
            let Some(mut meta) = read_timeline_meta(tx, workspace, key, channel)? else {
                // Do not start a partial timeline with a single live event when no page was cached.
                return Ok(());
            };
            insert_message_row(tx, workspace, key, channel, &CHANNEL_THREAD_KEY, message)?;
            let trimmed = trim_place_count(tx, channel, &CHANNEL_THREAD_KEY, limits.max_messages_per_channel)?;
            if trimmed {
                meta.more_before = true;
            }
            meta.tail_seq = meta.tail_seq.max(message.seq);
            write_timeline_meta(tx, workspace, key, channel, &meta, touched_at)
        }
        Some(root) => {
            let Some(mut meta) = read_thread_meta(tx, workspace, key, channel, root)? else {
                return Ok(());
            };
            let thread_bytes = *root.0.as_bytes();
            insert_message_row(tx, workspace, key, channel, &thread_bytes, message)?;
            let trimmed = trim_place_count(tx, channel, &thread_bytes, limits.max_messages_per_thread)?;
            if trimmed {
                meta.more_before = true;
            }
            meta.tail_seq = meta.tail_seq.max(message.seq);
            write_thread_meta(tx, workspace, key, channel, root, meta.more_before, meta.tail_seq, touched_at)
        }
    }
}

/// Applies `Event::MessageUpdated` directly to every cached row for `message` (in the channel
/// timeline and any thread timeline), even when the UI is currently viewing an older jumped page.
///
/// Follows the same retention rules as `Store`: a deleted message without replies is removed from
/// the channel timeline, a deleted reply is removed from its thread timeline, and a deleted thread
/// root stays as a tombstone in its thread (and in the channel when it still has replies).
fn apply_message_updated(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    message: &Message,
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let channel = message.channel;
    let id = message.id;
    let keep_in_channel = !message.deleted || message.replies.as_ref().is_some_and(|r| r.count > 0);

    let stored_threads = find_message_threads(tx, channel, id)?;
    for thread_bytes in stored_threads {
        if thread_bytes == CHANNEL_THREAD_KEY {
            if keep_in_channel {
                insert_message_row(tx, workspace, key, channel, &CHANNEL_THREAD_KEY, message)?;
            } else {
                delete_message_row(tx, channel, &CHANNEL_THREAD_KEY, id)?;
            }
        } else {
            let root = MessageId(Uuid::from_bytes(thread_bytes));
            let keep_in_thread = !message.deleted || id == root;
            if keep_in_thread {
                insert_message_row(tx, workspace, key, channel, &thread_bytes, message)?;
            } else {
                delete_message_row(tx, channel, &thread_bytes, id)?;
            }
        }
    }

    advance_timeline_tail(tx, workspace, key, channel, seq, touched_at)?;
    if let Some(root) = message.thread {
        advance_thread_tail(tx, workspace, key, channel, root, seq, touched_at)?;
    } else {
        advance_thread_tail(tx, workspace, key, channel, id, seq, touched_at)?;
    }
    Ok(())
}

/// Applies `Event::ReactionUpdated` directly to every cached row for `(channel, message)`.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving reaction event fields directly")]
fn apply_reaction_update(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    message_id: MessageId,
    emoji: &str,
    member: MemberId,
    on: bool,
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let rows = read_message_rows(tx, channel, message_id)?;
    for (thread_bytes, blob) in rows {
        let aad = aad_message(workspace, channel, &thread_bytes, message_id);
        let plain = key.decrypt(&aad, &blob).ok_or(CacheError::Crypto)?;
        let mut msg: Message = serde_json::from_slice(&plain).map_err(|_| CacheError::Encoding)?;
        if toggle_reaction(&mut msg.reactions, emoji, member, on) {
            insert_message_row(tx, workspace, key, channel, &thread_bytes, &msg)?;
        }
        if thread_bytes != CHANNEL_THREAD_KEY {
            let root = MessageId(Uuid::from_bytes(thread_bytes));
            advance_thread_tail(tx, workspace, key, channel, root, seq, touched_at)?;
        }
    }
    advance_timeline_tail(tx, workspace, key, channel, seq, touched_at)
}

/// Applies `Event::LinkPreviewsUpdated` directly to every cached row for `(channel, message)`.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving preview event fields directly")]
fn apply_link_previews_update(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    message_id: MessageId,
    previews: &[LinkPreview],
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let rows = read_message_rows(tx, channel, message_id)?;
    for (thread_bytes, blob) in rows {
        let aad = aad_message(workspace, channel, &thread_bytes, message_id);
        let plain = key.decrypt(&aad, &blob).ok_or(CacheError::Crypto)?;
        let mut msg: Message = serde_json::from_slice(&plain).map_err(|_| CacheError::Encoding)?;
        if msg.previews != previews {
            msg.previews = previews.to_vec();
            insert_message_row(tx, workspace, key, channel, &thread_bytes, &msg)?;
        }
        if thread_bytes != CHANNEL_THREAD_KEY {
            let root = MessageId(Uuid::from_bytes(thread_bytes));
            advance_thread_tail(tx, workspace, key, channel, root, seq, touched_at)?;
        }
    }
    advance_timeline_tail(tx, workspace, key, channel, seq, touched_at)
}

/// Toggles `member`'s `emoji` reaction on `reactions`, returning `true` if `reactions` changed.
fn toggle_reaction(reactions: &mut Vec<Reaction>, emoji: &str, member: MemberId, on: bool) -> bool {
    if on {
        if let Some(existing) = reactions.iter_mut().find(|r| r.emoji == emoji) {
            if existing.members.contains(&member) {
                return false;
            }
            existing.members.push(member);
            return true;
        }
        reactions.push(Reaction { emoji: emoji.to_owned(), members: vec![member] });
        true
    } else {
        let Some(pos) = reactions.iter().position(|r| r.emoji == emoji) else {
            return false;
        };
        let before = reactions[pos].members.len();
        reactions[pos].members.retain(|&m| m != member);
        if reactions[pos].members.len() == before {
            return false;
        }
        if reactions[pos].members.is_empty() {
            reactions.remove(pos);
        }
        true
    }
}

/// Lists every `thread_id` bucket (`CHANNEL_THREAD_KEY` or thread root) currently storing
/// `(channel, message_id)`.
fn find_message_threads(tx: &Transaction<'_>, channel: ChannelId, message_id: MessageId) -> Result<Vec<[u8; 16]>, CacheError> {
    let mut stmt = tx.prepare("SELECT thread_id FROM messages WHERE channel_id = ?1 AND message_id = ?2").map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![channel.0.as_bytes().as_slice(), message_id.0.as_bytes().as_slice()], |row| row.get::<_, Vec<u8>>(0))
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        let bytes = row.map_err(map_sql_err)?;
        let fixed: [u8; 16] = bytes.try_into().map_err(|_| CacheError::Corrupt)?;
        out.push(fixed);
    }
    Ok(out)
}

/// Reads `(thread_id, encrypted_payload)` for every cached row matching `(channel, message_id)`.
fn read_message_rows(tx: &Transaction<'_>, channel: ChannelId, message_id: MessageId) -> Result<Vec<([u8; 16], Vec<u8>)>, CacheError> {
    let mut stmt = tx.prepare("SELECT thread_id, payload FROM messages WHERE channel_id = ?1 AND message_id = ?2").map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![channel.0.as_bytes().as_slice(), message_id.0.as_bytes().as_slice()], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        let (bytes, payload) = row.map_err(map_sql_err)?;
        let fixed: [u8; 16] = bytes.try_into().map_err(|_| CacheError::Corrupt)?;
        out.push((fixed, payload));
    }
    Ok(out)
}

/// Deletes one cached message row from `(channel, thread_bytes, message_id)`.
fn delete_message_row(tx: &Transaction<'_>, channel: ChannelId, thread_bytes: &[u8; 16], message_id: MessageId) -> Result<(), CacheError> {
    tx.execute(
        "DELETE FROM messages WHERE channel_id = ?1 AND thread_id = ?2 AND message_id = ?3",
        params![channel.0.as_bytes().as_slice(), thread_bytes.as_slice(), message_id.0.as_bytes().as_slice()],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Applies `Event::MessagesPurged`: deletes `messages` from every cached timeline and thread in
/// `channel`, and the whole cached thread of each deleted root.
///
/// The connection sets `secure_delete`, so SQLite also overwrites the deleted bytes in the file.
fn purge_messages(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    messages: &[MessageId],
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let ch = channel.0.as_bytes();
    for &id in messages {
        // A reply also sent to the channel has two rows, so look up every place that stores it.
        for thread_bytes in find_message_threads(tx, channel, id)? {
            delete_message_row(tx, channel, &thread_bytes, id)?;
            if thread_bytes != CHANNEL_THREAD_KEY {
                let root = MessageId(Uuid::from_bytes(thread_bytes));
                advance_thread_tail(tx, workspace, key, channel, root, seq, touched_at)?;
            }
        }
        // The server deletes a root only when none of its replies survive, so its thread goes too.
        let root = id.0.as_bytes();
        tx.execute("DELETE FROM messages WHERE channel_id = ?1 AND thread_id = ?2", params![ch.as_slice(), root.as_slice()])
            .map_err(map_sql_err)?;
        tx.execute("DELETE FROM threads WHERE channel_id = ?1 AND root_id = ?2", params![ch.as_slice(), root.as_slice()])
            .map_err(map_sql_err)?;
    }
    advance_timeline_tail(tx, workspace, key, channel, seq, touched_at)
}

/// Advances `tail_seq` on `channel`'s cached timeline metadata row when present.
fn advance_timeline_tail(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let Some(mut meta) = read_timeline_meta(tx, workspace, key, channel)? else {
        return Ok(());
    };
    if seq > meta.tail_seq {
        meta.tail_seq = seq;
        write_timeline_meta(tx, workspace, key, channel, &meta, touched_at)?;
    }
    Ok(())
}

/// Advances `tail_seq` on `(channel, root)`'s cached thread metadata row when present.
fn advance_thread_tail(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    root: MessageId,
    seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let Some(mut meta) = read_thread_meta(tx, workspace, key, channel, root)? else {
        return Ok(());
    };
    if seq > meta.tail_seq {
        meta.tail_seq = seq;
        write_thread_meta(tx, workspace, key, channel, root, meta.more_before, meta.tail_seq, touched_at)?;
    }
    Ok(())
}

/// Encrypts and inserts (or replaces) a single row in `messages`.
fn insert_message_row(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    thread_bytes: &[u8; 16],
    message: &Message,
) -> Result<(), CacheError> {
    let plain = serde_json::to_vec(message).map_err(|_| CacheError::Encoding)?;
    let aad = aad_message(workspace, channel, thread_bytes, message.id);
    let encrypted = key.encrypt(&aad, &plain).ok_or(CacheError::Crypto)?;
    let byte_size = i64::try_from(encrypted.len()).unwrap_or(i64::MAX);
    tx.execute(
        "INSERT OR REPLACE INTO messages (channel_id, thread_id, message_id, seq, byte_size, payload) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            channel.0.as_bytes().as_slice(),
            thread_bytes.as_slice(),
            message.id.0.as_bytes().as_slice(),
            message.seq.0,
            byte_size,
            encrypted.as_slice(),
        ],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Deletes the oldest messages in `(channel, thread_bytes)` past `max_messages`.
///
/// Returns `true` when at least one row was removed.
fn trim_place_count(tx: &Transaction<'_>, channel: ChannelId, thread_bytes: &[u8; 16], max_messages: usize) -> Result<bool, CacheError> {
    let limit = i64::try_from(max_messages).unwrap_or(i64::MAX);
    let removed = tx
        .execute(
            "DELETE FROM messages WHERE rowid IN (
                SELECT rowid FROM messages
                WHERE channel_id = ?1 AND thread_id = ?2
                ORDER BY seq DESC, message_id DESC
                LIMIT -1 OFFSET ?3
            )",
            params![channel.0.as_bytes().as_slice(), thread_bytes.as_slice(), limit],
        )
        .map_err(map_sql_err)?;
    Ok(removed > 0)
}

/// Binds a channel's messages and bookmarks to the same workspace and channel.
fn encrypt_timeline(workspace: WorkspaceId, key: &CacheKey, channel: ChannelId, meta: &StoredTimelineMeta) -> Result<Vec<u8>, CacheError> {
    let plain = serde_json::to_vec(meta).map_err(|_| CacheError::Encoding)?;
    key.encrypt(&aad_timeline(workspace, channel), &plain).ok_or(CacheError::Crypto)
}

/// Encrypts and upserts one channel timeline metadata row.
fn write_timeline_meta(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    meta: &StoredTimelineMeta,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let encrypted = encrypt_timeline(workspace, key, channel, meta)?;
    tx.execute(
        "INSERT OR REPLACE INTO timelines (channel_id, touched_at, payload) VALUES (?1, ?2, ?3)",
        params![channel.0.as_bytes().as_slice(), timestamp_order_key(touched_at), encrypted.as_slice()],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Reads and decrypts one channel timeline metadata row, returning `None` if absent.
fn read_timeline_meta(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
) -> Result<Option<StoredTimelineMeta>, CacheError> {
    let blob: Option<Vec<u8>> = tx
        .query_row("SELECT payload FROM timelines WHERE channel_id = ?1", params![channel.0.as_bytes().as_slice()], |row| row.get(0))
        .optional()
        .map_err(map_sql_err)?;
    let Some(blob) = blob else { return Ok(None) };
    let plain = key.decrypt(&aad_timeline(workspace, channel), &blob).ok_or(CacheError::Crypto)?;
    let meta = serde_json::from_slice(&plain).map_err(|_| CacheError::Encoding)?;
    Ok(Some(meta))
}

/// Encrypts and upserts one thread timeline metadata row.
#[expect(clippy::too_many_arguments, reason = "internal transaction helper receiving thread metadata fields directly")]
fn write_thread_meta(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    root: MessageId,
    more_before: bool,
    tail_seq: EventSeq,
    touched_at: Timestamp,
) -> Result<(), CacheError> {
    let meta = StoredTimelineMeta { more_before, tail_seq, bookmarks: None };
    let plain = serde_json::to_vec(&meta).map_err(|_| CacheError::Encoding)?;
    let encrypted = key.encrypt(&aad_thread(workspace, channel, root), &plain).ok_or(CacheError::Crypto)?;
    tx.execute(
        "INSERT OR REPLACE INTO threads (root_id, channel_id, touched_at, payload) VALUES (?1, ?2, ?3, ?4)",
        params![root.0.as_bytes().as_slice(), channel.0.as_bytes().as_slice(), timestamp_order_key(touched_at), encrypted.as_slice(),],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Reads and decrypts one thread timeline metadata row, returning `None` if absent.
fn read_thread_meta(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    key: &CacheKey,
    channel: ChannelId,
    root: MessageId,
) -> Result<Option<StoredTimelineMeta>, CacheError> {
    let blob: Option<Vec<u8>> = tx
        .query_row(
            "SELECT payload FROM threads WHERE root_id = ?1 AND channel_id = ?2",
            params![root.0.as_bytes().as_slice(), channel.0.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    let Some(blob) = blob else { return Ok(None) };
    let plain = key.decrypt(&aad_thread(workspace, channel, root), &blob).ok_or(CacheError::Crypto)?;
    let meta = serde_json::from_slice(&plain).map_err(|_| CacheError::Encoding)?;
    Ok(Some(meta))
}

/// Encrypts and upserts one queued offline message row when it has text, uploaded files, or a
/// recorded failure notice.
fn write_pending(tx: &Transaction<'_>, workspace: WorkspaceId, key: &CacheKey, send: &CachedPendingSend) -> Result<(), CacheError> {
    if send.text.trim().is_empty() && send.files.is_empty() && send.failed.is_none() {
        return Ok(());
    }
    let plain = serde_json::to_vec(send).map_err(|_| CacheError::Encoding)?;
    let encrypted = key.encrypt(&aad_pending(workspace, send.nonce), &plain).ok_or(CacheError::Crypto)?;
    let sort_order = i64::try_from(send.order).unwrap_or(i64::MAX);
    tx.execute(
        "INSERT OR REPLACE INTO pending_sends (nonce, channel_id, sort_order, payload) VALUES (?1, ?2, ?3, ?4)",
        params![send.nonce.as_bytes().as_slice(), send.channel.0.as_bytes().as_slice(), sort_order, encrypted.as_slice(),],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Removes every cached message, thread, timeline, and queued send belonging to `channel`.
fn delete_channel_rows(tx: &Transaction<'_>, channel: ChannelId) -> Result<(), CacheError> {
    let ch = channel.0.as_bytes();
    tx.execute("DELETE FROM messages WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
    tx.execute("DELETE FROM threads WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
    tx.execute("DELETE FROM timelines WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
    tx.execute("DELETE FROM pending_sends WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
    Ok(())
}

/// Lists every distinct channel ID currently present in `timelines`, `threads`, `messages`, or
/// `pending_sends`.
fn list_stored_channels(tx: &Transaction<'_>) -> Result<Vec<ChannelId>, CacheError> {
    let mut stmt = tx
        .prepare(
            "SELECT DISTINCT channel_id FROM (
                SELECT channel_id FROM timelines
                UNION SELECT channel_id FROM threads
                UNION SELECT channel_id FROM messages
                UNION SELECT channel_id FROM pending_sends
            )",
        )
        .map_err(map_sql_err)?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)).map_err(map_sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        let bytes = row.map_err(map_sql_err)?;
        if let Some(id) = bytes_to_uuid(&bytes) {
            out.push(ChannelId(id));
        }
    }
    Ok(out)
}

/// Enforces `max_total_bytes` across all cached messages, evicting the oldest channels first.
///
/// When only a single channel remains and it still exceeds `max_total_bytes`, trims its oldest
/// messages one by one and sets `more_before = true` on any affected timeline or thread.
fn enforce_total_size(tx: &Transaction<'_>, workspace: WorkspaceId, key: &CacheKey, max_total_bytes: usize) -> Result<(), CacheError> {
    let limit = i64::try_from(max_total_bytes).unwrap_or(i64::MAX);
    let mut total: i64 = tx.query_row("SELECT COALESCE(SUM(byte_size), 0) FROM messages", [], |row| row.get(0)).map_err(map_sql_err)?;
    if total <= limit {
        return Ok(());
    }

    // Order channels oldest-touched first using the newest touch across their timeline and threads.
    let mut stmt = tx
        .prepare(
            "SELECT channel_id, MAX(touched_at) AS last_touch FROM (
                SELECT channel_id, touched_at FROM timelines
                UNION ALL
                SELECT channel_id, touched_at FROM threads
            )
            GROUP BY channel_id
            ORDER BY last_touch ASC, channel_id ASC",
        )
        .map_err(map_sql_err)?;
    let channels: Vec<ChannelId> = stmt
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .map_err(map_sql_err)?
        .filter_map(|row| row.ok().and_then(|bytes| bytes_to_uuid(&bytes)).map(ChannelId))
        .collect();
    drop(stmt);

    // Evict entire oldest channels first while more than one channel remains.
    let evictable = channels.len().saturating_sub(1);
    for &channel in channels.iter().take(evictable) {
        if total <= limit {
            return Ok(());
        }
        let ch = channel.0.as_bytes();
        let ch_bytes: i64 = tx
            .query_row("SELECT COALESCE(SUM(byte_size), 0) FROM messages WHERE channel_id = ?1", params![ch.as_slice()], |row| row.get(0))
            .map_err(map_sql_err)?;
        tx.execute("DELETE FROM messages WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
        tx.execute("DELETE FROM threads WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
        tx.execute("DELETE FROM timelines WHERE channel_id = ?1", params![ch.as_slice()]).map_err(map_sql_err)?;
        total = total.saturating_sub(ch_bytes);
    }

    // If the single remaining channel still exceeds `max_total_bytes`, trim its oldest messages.
    if total <= limit {
        return Ok(());
    }
    let mut stmt =
        tx.prepare("SELECT rowid, channel_id, thread_id, byte_size FROM messages ORDER BY seq ASC, message_id ASC").map_err(map_sql_err)?;
    let rows: Vec<(i64, Vec<u8>, Vec<u8>, i64)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .map_err(map_sql_err)?
        .collect::<Result<_, _>>()
        .map_err(map_sql_err)?;
    drop(stmt);

    let mut trimmed_places: HashSet<(ChannelId, [u8; 16])> = HashSet::new();
    for (rowid, ch_bytes, th_bytes, size) in rows {
        if total <= limit {
            break;
        }
        tx.execute("DELETE FROM messages WHERE rowid = ?1", params![rowid]).map_err(map_sql_err)?;
        total = total.saturating_sub(size);
        if let (Some(ch), Ok(th)) = (bytes_to_uuid(&ch_bytes), th_bytes.try_into()) {
            trimmed_places.insert((ChannelId(ch), th));
        }
    }

    // Mark every trimmed channel or thread timeline with `more_before = true` so scrolling up fetches
    // the evicted messages from the server.
    for (channel, thread_bytes) in trimmed_places {
        if thread_bytes == CHANNEL_THREAD_KEY {
            if let Some(meta) = read_timeline_meta(tx, workspace, key, channel)?
                && !meta.more_before
            {
                let touched: i64 = tx
                    .query_row("SELECT touched_at FROM timelines WHERE channel_id = ?1", params![channel.0.as_bytes().as_slice()], |row| {
                        row.get(0)
                    })
                    .map_err(map_sql_err)?;
                let updated = StoredTimelineMeta { more_before: true, ..meta };
                let encrypted = encrypt_timeline(workspace, key, channel, &updated)?;
                tx.execute(
                    "UPDATE timelines SET touched_at = ?1, payload = ?2 WHERE channel_id = ?3",
                    params![touched, encrypted.as_slice(), channel.0.as_bytes().as_slice()],
                )
                .map_err(map_sql_err)?;
            }
        } else {
            let root = MessageId(Uuid::from_bytes(thread_bytes));
            if let Some(meta) = read_thread_meta(tx, workspace, key, channel, root)?
                && !meta.more_before
            {
                let updated = StoredTimelineMeta { more_before: true, ..meta };
                let plain = serde_json::to_vec(&updated).map_err(|_| CacheError::Encoding)?;
                let encrypted = key.encrypt(&aad_thread(workspace, channel, root), &plain).ok_or(CacheError::Crypto)?;
                tx.execute(
                    "UPDATE threads SET payload = ?1 WHERE root_id = ?2 AND channel_id = ?3",
                    params![encrypted.as_slice(), root.0.as_bytes().as_slice(), channel.0.as_bytes().as_slice()],
                )
                .map_err(map_sql_err)?;
            }
        }
    }
    Ok(())
}

/// Converts a [`Timestamp`] into a sortable integer key in milliseconds since the Unix epoch.
fn timestamp_order_key(ts: Timestamp) -> i64 {
    ts.as_millisecond()
}

/// Decodes a 16-byte SQLite BLOB into a [`Uuid`].
fn bytes_to_uuid(bytes: &[u8]) -> Option<Uuid> {
    let fixed: [u8; 16] = bytes.try_into().ok()?;
    Some(Uuid::from_bytes(fixed))
}

/// Converts a `rusqlite::Error` into a [`CacheError`] without exposing database text or paths.
fn map_sql_err(error: rusqlite::Error) -> CacheError {
    if let rusqlite::Error::SqliteFailure(code, _) = error
        && matches!(code.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    {
        return CacheError::Corrupt;
    }
    CacheError::Storage
}

/// Returns `true` when `error` indicates on-disk corruption that should trigger a clean rebuild.
fn is_corruption(error: &CacheError) -> bool {
    matches!(error, CacheError::Corrupt | CacheError::Crypto)
}
