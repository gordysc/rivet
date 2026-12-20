//! Encrypted on-disk workspace cache for Rivet.
//!
//! Keeps one SQLite database file per `(server, account, workspace)` encrypted row-by-row with
//! XChaCha20-Poly1305 using a random key stored in the operating system's keychain.
//!
//! - [`CacheDb`] opens, verifies, loads, and atomically updates one workspace's SQLite file.
//! - [`CacheWriter`] runs [`CacheDb`] on a dedicated background thread so UI drawing never blocks.
//! - [`CacheKey`] wraps the 256-bit random key and never reveals its bytes in `Debug` output.

mod crypto;
mod db;
mod worker;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rivet_core::links::LinkPreview;
use rivet_core::message::Message;
use rivet_core::workspace::BootOutput;
use rivet_core::{AccountId, ApiError, ChannelId, EventSeq, FileId, MemberId, MessageId, WorkspaceId};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;
use uuid::Uuid;

pub use crypto::{CacheKey, KEY_LEN};
pub use db::CacheDb;
pub use worker::{CacheWriter, DEFAULT_DEBOUNCE, flush_all_in, wipe_dir, wipe_path};

/// Default maximum confirmed messages kept per channel timeline.
pub const DEFAULT_MAX_MESSAGES_PER_CHANNEL: usize = 200;
/// Default maximum confirmed messages kept per thread timeline.
pub const DEFAULT_MAX_MESSAGES_PER_THREAD: usize = 100;
/// Default maximum total encrypted message payload bytes per workspace cache (32 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Why a cache storage operation could not complete.
///
/// Messages are plain sentences for people and never contain message text, file names, or keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    /// Reading or writing the cache file on disk failed.
    #[error("The app couldn't read or write the local cache folder.")]
    Storage,
    /// The database file was damaged on disk.
    #[error("The local cache file was damaged and had to be cleared.")]
    Corrupt,
    /// Encrypting or decrypting a cached row failed.
    #[error("The app couldn't encrypt or decrypt the local cache.")]
    Crypto,
    /// Serializing or deserializing a cached payload failed.
    #[error("The app couldn't encode data for the local cache.")]
    Encoding,
}

/// Retention bounds enforced on every write to a workspace cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheLimits {
    /// Maximum confirmed messages kept in each channel timeline (newest kept).
    pub max_messages_per_channel: usize,
    /// Maximum confirmed messages kept in each thread timeline (newest kept).
    pub max_messages_per_thread: usize,
    /// Maximum total encrypted message payload bytes across the whole workspace file.
    pub max_total_bytes: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_messages_per_channel: DEFAULT_MAX_MESSAGES_PER_CHANNEL,
            max_messages_per_thread: DEFAULT_MAX_MESSAGES_PER_THREAD,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

/// One cached channel timeline loaded from disk.
#[derive(Clone, PartialEq, Eq)]
pub struct CachedTimeline {
    /// The last bookmark list, if the reader opened this channel with bookmark support.
    pub bookmarks: Option<rivet_core::bookmarks::ListOutput>,
    /// The channel this timeline belongs to.
    pub channel: ChannelId,
    /// Confirmed messages ordered oldest first by [`EventSeq`].
    pub messages: Vec<Message>,
    /// Whether older messages exist on the server before the first cached message.
    pub more_before: bool,
    /// Highest workspace event sequence covered at the newest end of this timeline.
    pub tail_seq: EventSeq,
}

// Custom `Debug` omits message bodies so message text and file names never appear in logs.
impl fmt::Debug for CachedTimeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedTimeline")
            .field("channel", &self.channel)
            .field("messages", &self.messages.len())
            .field("more_before", &self.more_before)
            .field("tail_seq", &self.tail_seq)
            .finish()
    }
}

/// One cached thread timeline loaded from disk.
#[derive(Clone, PartialEq, Eq)]
pub struct CachedThread {
    /// The channel holding this thread.
    pub channel: ChannelId,
    /// The root message that began the thread.
    pub root: MessageId,
    /// Confirmed thread messages ordered oldest first by [`EventSeq`].
    pub messages: Vec<Message>,
    /// Whether older replies exist on the server before the first cached message.
    pub more_before: bool,
    /// Highest workspace event sequence covered at the newest end of this thread.
    pub tail_seq: EventSeq,
}

// Custom `Debug` omits message bodies so message text and file names never appear in logs.
impl fmt::Debug for CachedThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedThread")
            .field("channel", &self.channel)
            .field("root", &self.root)
            .field("messages", &self.messages.len())
            .field("more_before", &self.more_before)
            .field("tail_seq", &self.tail_seq)
            .finish()
    }
}

/// One message written while offline or still waiting for server confirmation.
///
/// Uploaded [`FileId`]s are kept so messages with already-uploaded attachments (including
/// file-only messages) survive a restart and go out intact. Staged files that had not finished
/// uploading are never kept; if a send was waiting on unuploaded files when Rivet closed,
/// [`Self::missing_files`] is set alongside [`Self::failed`] so the app never sends a message
/// silently missing its attachment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPendingSend {
    /// Older queues contain only ordinary messages.
    #[serde(default)]
    pub kind: rivet_core::message::PostKind,
    /// Client-generated nonce so resending the message after reconnect is idempotent.
    pub nonce: Uuid,
    /// Channel the message is being posted to.
    pub channel: ChannelId,
    /// Thread root message when this send is a thread reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Whether a thread reply is also broadcast to the main channel timeline.
    #[serde(default)]
    pub broadcast: bool,
    /// Message text in `mrkdwn` form.
    pub text: String,
    /// Uploaded file IDs attached to this message, in tile order.
    ///
    /// Defaults to empty when reading rows written before attachment IDs were cached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileId>,
    /// `true` when one or more attached files never finished uploading, so retrying must never
    /// send this message without those files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing_files: bool,
    /// Local wall-clock time when the reader pressed Send.
    pub created_at: Timestamp,
    /// Server refusal error when the server rejected this send, or `None` while waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<ApiError>,
    /// Monotonic local creation order so queued sends go out strictly in order.
    pub order: u64,
    /// Workspace event position when sending started, for duplicate reconciliation after a reload.
    pub started_seq: EventSeq,
}

// Custom `Debug` omits `text` and failure text so message content never reaches logs.
impl fmt::Debug for CachedPendingSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedPendingSend")
            .field("nonce", &self.nonce)
            .field("channel", &self.channel)
            .field("thread", &self.thread)
            .field("broadcast", &self.broadcast)
            .field("files", &self.files.len())
            .field("missing_files", &self.missing_files)
            .field("created_at", &self.created_at)
            .field("failed", &self.failed.is_some())
            .field("order", &self.order)
            .field("started_seq", &self.started_seq)
            .finish_non_exhaustive()
    }
}

/// Everything loaded from one workspace's on-disk cache on startup or workspace switch.
#[derive(Clone, Default)]
pub struct CachedWorkspace {
    /// Last confirmed workspace boot snapshot, or `None` when the cache is empty.
    pub boot: Option<BootOutput>,
    /// When the server last confirmed the cached workspace state.
    pub saved_at: Option<Timestamp>,
    /// Cached channel timelines for channels still present in `boot`.
    pub timelines: Vec<CachedTimeline>,
    /// Cached thread timelines for channels still present in `boot`.
    pub threads: Vec<CachedThread>,
    /// Queued offline and failed text sends ordered oldest first.
    pub pending_sends: Vec<CachedPendingSend>,
}

// Custom `Debug` prints only counts and sequence metadata, never workspace or message text.
impl fmt::Debug for CachedWorkspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedWorkspace")
            .field("seq", &self.boot.as_ref().map(|b| b.seq))
            .field("saved_at", &self.saved_at)
            .field("timelines", &self.timelines.len())
            .field("threads", &self.threads.len())
            .field("pending_sends", &self.pending_sends.len())
            .finish()
    }
}

impl CachedWorkspace {
    /// Returns `true` when this cache holds a boot snapshot that can be drawn immediately.
    #[must_use]
    pub fn has_boot(&self) -> bool {
        self.boot.is_some()
    }
}

/// One write queued for [`CacheWriter`] to commit in a batched SQLite transaction.
pub enum CacheOp {
    /// Replaces the cached boot snapshot and prunes any channels missing from `boot`.
    ///
    /// Set `clear_timelines` to `true` after a fresh `workspaces.boot` reload that may have
    /// skipped missed events, so stale cached message pages are cleared while surviving pending
    /// sends stay intact.
    SaveBoot {
        /// Latest confirmed workspace snapshot.
        boot: Box<BootOutput>,
        /// Time when the server confirmed this snapshot.
        saved_at: Timestamp,
        /// `true` to clear cached message timelines on a fresh boot after a gap.
        clear_timelines: bool,
    },
    /// Updates only the bookmarks of a channel that still has a cached timeline.
    SaveBookmarks {
        /// The channel whose timeline owns the list.
        channel: ChannelId,
        /// The complete list and its event position.
        snapshot: rivet_core::bookmarks::ListOutput,
    },
    /// Replaces one channel's cached messages and metadata, trimmed to the per-channel cap.
    SaveTimeline {
        /// Channel whose timeline is being saved.
        channel: ChannelId,
        /// Confirmed messages in the timeline (without local optimistic overlays).
        messages: Vec<Message>,
        /// Whether older messages exist on the server before `messages`.
        more_before: bool,
        /// Highest event sequence covered at the newest end of this timeline.
        tail_seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Replaces one thread's cached messages and metadata, trimmed to the per-thread cap.
    SaveThread {
        /// Channel holding this thread.
        channel: ChannelId,
        /// Thread root message ID.
        root: MessageId,
        /// Confirmed replies (and root) in the thread timeline.
        messages: Vec<Message>,
        /// Whether older messages exist on the server before `messages`.
        more_before: bool,
        /// Highest event sequence covered at the newest end of this thread.
        tail_seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Inserts or updates a single confirmed message in an already-cached channel or thread.
    UpsertMessage {
        /// Channel holding the message.
        channel: ChannelId,
        /// Thread root message ID, or `None` for the main channel timeline.
        thread: Option<MessageId>,
        /// Confirmed message snapshot.
        message: Box<Message>,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Updates or removes any stored rows for `message` across cached channel and thread timelines
    /// when `Event::MessageUpdated` arrives, even if the UI is currently viewing an older page.
    ApplyMessageUpdated {
        /// Updated message snapshot from the server.
        message: Box<Message>,
        /// Event position of this update.
        seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Applies one `Event::ReactionUpdated` toggle directly to any stored rows for `message`
    /// across cached channel and thread timelines.
    ApplyReaction {
        /// Channel holding the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
        /// Short emoji name toggled.
        emoji: String,
        /// Member who added or removed the reaction.
        member: MemberId,
        /// `true` when added, `false` when removed.
        on: bool,
        /// Event position of this update.
        seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Replaces link previews directly on any stored rows for `message` across cached channel and
    /// thread timelines when `Event::LinkPreviewsUpdated` arrives.
    ApplyLinkPreviews {
        /// Channel holding the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
        /// Updated previews list from the server.
        previews: Vec<LinkPreview>,
        /// Event position of this update.
        seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Deletes a single message from a cached channel or thread timeline.
    RemoveMessage {
        /// Channel holding the message.
        channel: ChannelId,
        /// Thread root message ID, or `None` for the main channel timeline.
        thread: Option<MessageId>,
        /// Deleted message's ID.
        message: MessageId,
    },
    /// Deletes expired messages from every cached timeline and thread in a channel when
    /// `Event::MessagesPurged` arrives, along with the cached thread of each deleted root.
    ///
    /// The workspace's retention rules say this text must be gone, so it can't wait for the next
    /// page load to overwrite it.
    PurgeMessages {
        /// Channel that held the messages.
        channel: ChannelId,
        /// Messages the server deleted for good.
        messages: Vec<MessageId>,
        /// Event position of this purge.
        seq: EventSeq,
        /// Time used for oldest-channel-first size eviction.
        touched_at: Timestamp,
    },
    /// Deletes every cached message, timeline, thread, and queued send for a lost channel.
    RemoveChannel {
        /// Channel the member left or that was deleted.
        channel: ChannelId,
    },
    /// Inserts or updates one queued offline or failed text send.
    SavePending {
        /// Queued send record to persist.
        send: CachedPendingSend,
    },
    /// Removes a confirmed or discarded pending send by its client `nonce`.
    RemovePending {
        /// Client nonce of the settled or discarded send.
        nonce: Uuid,
    },
}

// Custom `Debug` omits all message text, file names, and boot contents so logs stay clean.
impl fmt::Debug for CacheOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SaveBoot { boot, saved_at, clear_timelines } => f
                .debug_struct("SaveBoot")
                .field("seq", &boot.seq)
                .field("saved_at", saved_at)
                .field("clear_timelines", clear_timelines)
                .finish(),
            Self::SaveBookmarks { channel, .. } => f.debug_struct("SaveBookmarks").field("channel", channel).finish_non_exhaustive(),
            Self::SaveTimeline { channel, messages, more_before, tail_seq, .. } => f
                .debug_struct("SaveTimeline")
                .field("channel", channel)
                .field("messages", &messages.len())
                .field("more_before", more_before)
                .field("tail_seq", tail_seq)
                .finish(),
            Self::SaveThread { channel, root, messages, more_before, tail_seq, .. } => f
                .debug_struct("SaveThread")
                .field("channel", channel)
                .field("root", root)
                .field("messages", &messages.len())
                .field("more_before", more_before)
                .field("tail_seq", tail_seq)
                .finish(),
            Self::UpsertMessage { channel, thread, message, .. } => f
                .debug_struct("UpsertMessage")
                .field("channel", channel)
                .field("thread", thread)
                .field("message", &message.id)
                .field("seq", &message.seq)
                .finish(),
            Self::ApplyMessageUpdated { message, seq, .. } => f
                .debug_struct("ApplyMessageUpdated")
                .field("channel", &message.channel)
                .field("message", &message.id)
                .field("deleted", &message.deleted)
                .field("seq", seq)
                .finish(),
            Self::ApplyReaction { channel, message, member, on, seq, .. } => f
                .debug_struct("ApplyReaction")
                .field("channel", channel)
                .field("message", message)
                .field("member", member)
                .field("on", on)
                .field("seq", seq)
                .finish(),
            Self::ApplyLinkPreviews { channel, message, previews, seq, .. } => f
                .debug_struct("ApplyLinkPreviews")
                .field("channel", channel)
                .field("message", message)
                .field("previews", &previews.len())
                .field("seq", seq)
                .finish(),
            Self::RemoveMessage { channel, thread, message } => {
                f.debug_struct("RemoveMessage").field("channel", channel).field("thread", thread).field("message", message).finish()
            }
            Self::PurgeMessages { channel, messages, seq, .. } => {
                f.debug_struct("PurgeMessages").field("channel", channel).field("messages", &messages.len()).field("seq", seq).finish()
            }
            Self::RemoveChannel { channel } => f.debug_struct("RemoveChannel").field("channel", channel).finish(),
            Self::SavePending { send } => f.debug_struct("SavePending").field("send", send).finish(),
            Self::RemovePending { nonce } => f.debug_struct("RemovePending").field("nonce", nonce).finish(),
        }
    }
}

/// Directory holding all workspace cache files for `(server, account)` under `cache_root`.
#[must_use]
pub fn account_cache_dir(cache_root: &Path, server: &Url, account: AccountId) -> PathBuf {
    cache_root.join(server_slug(server)).join(account.to_string())
}

/// Path to the SQLite cache file for one `(server, account, workspace)` under `cache_root`.
#[must_use]
pub fn cache_path(cache_root: &Path, server: &Url, account: AccountId, workspace: WorkspaceId) -> PathBuf {
    account_cache_dir(cache_root, server, account).join(format!("{workspace}.sqlite"))
}

/// Lists every [`WorkspaceId`] that currently has a `.sqlite` cache file on disk for
/// `(server, account)`.
#[must_use]
pub fn list_cached_workspaces(cache_root: &Path, server: &Url, account: AccountId) -> Vec<WorkspaceId> {
    let dir = account_cache_dir(cache_root, server, account);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("sqlite") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && let Ok(id) = stem.parse::<WorkspaceId>()
        {
            out.push(id);
        }
    }
    out
}

/// Deletes the SQLite file at `path` along with any `-wal` and `-shm` sidecar files.
///
/// Missing files are ignored so calling this repeatedly is always safe.
pub fn remove_cache_files(path: &Path) {
    for candidate in [path.to_path_buf(), sidecar_path(path, "-wal"), sidecar_path(path, "-shm")] {
        let _ = fs::remove_file(candidate);
    }
}

/// Deletes every cached workspace file and directory for `(server, account)`.
pub fn remove_account_caches(cache_root: &Path, server: &Url, account: AccountId) {
    let dir = account_cache_dir(cache_root, server, account);
    let _ = fs::remove_dir_all(dir);
}

/// Appends `suffix` (such as `"-wal"` or `"-shm"`) to the full OS filename of `path`.
fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Hashes `server` into a 32-character lowercase hex slug safe for every OS filesystem.
fn server_slug(server: &Url) -> String {
    let digest = Sha256::digest(server.as_str().as_bytes());
    let mut hex = String::with_capacity(32);
    // 16 bytes (128 bits) keeps paths short on Windows while making collisions infeasible.
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
