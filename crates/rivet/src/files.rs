//! Workspace file previews, bounded image and text caches, streaming downloads, viewer state,
//! and the workspace file browser.
//!
//! All network reads, image decodes, and disk writes run off the UI thread. Thumbnails and full
//! images live in separate bounded LRU caches whose running requests are kept apart from settled
//! entries so eviction never drops an active transfer. Full-resolution images are requested only
//! inside the viewer, and text/code reads are always byte-capped.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ops::Range;
use std::path::PathBuf;

use jiff::{SignedDuration, Timestamp};
use rivet_client::download::DownloadProgress;
use rivet_client::store::Item;
use rivet_core::file::{File, FileKind, FileShare, List as ListFiles};
use rivet_core::message::Message;
use rivet_core::pins::Pin;
use rivet_core::saved::{SavedItem, SavedState};
use rivet_core::{ApiError, ChannelId, ErrorCode, Event, EventSeq, FileId, MemberId, MessageId};
use rune::{ImageLimits, Pixels, TextEdit, Tx};
use rune_kit::ImageZoom;
use rune_kit::syntax::lang_for_path;

use crate::app::{App, Home};
use crate::find::Debounce;
use crate::link::MessageLink;
use crate::pages::details;

/// Largest encoded thumbnail downloaded for message and browser tiles (5 MiB).
pub const MAX_THUMB_DOWNLOAD_BYTES: usize = 5 * 1024 * 1024;
/// Maximum decoded edge length for a message or browser thumbnail, in pixels.
pub const MAX_THUMB_SIDE: u32 = 720;
/// Maximum number of settled thumbnail entries kept in memory per workspace.
pub const MAX_THUMB_ENTRIES: usize = 64;
/// Maximum decoded RGBA byte budget for thumbnails per workspace (72 MiB).
pub const MAX_THUMB_BYTES: usize = 72 * 1024 * 1024;
/// Maximum thumbnails requested for items at or near what is currently on screen.
///
/// Strictly smaller than both [`MAX_THUMB_ENTRIES`] and the worst-case byte capacity of
/// [`MAX_THUMB_BYTES`] at [`MAX_THUMB_SIDE`], so an idle window never evicts its own working set
/// and loops requests.
pub const MAX_PREFETCH_THUMBS: usize = 16;
/// Maximum thumbnails requested while the File browser shows its grid, which fits more pictures on
/// screen than a list. Bounded by memory for the same reason as [`MAX_PREFETCH_THUMBS`].
pub const MAX_PREFETCH_GRID_THUMBS: usize = 32;
/// Maximum concurrent thumbnail fetches allowed per workspace.
pub const MAX_IN_FLIGHT_THUMBS: usize = 6;

const _: () = assert!(MAX_PREFETCH_THUMBS <= MAX_PREFETCH_GRID_THUMBS, "a grid must fetch at least as many pictures as a list");
const _: () = assert!(MAX_PREFETCH_GRID_THUMBS <= MAX_THUMB_ENTRIES, "thumbnail prefetch working set must fit in count limit");
const _: () = assert!(
    MAX_PREFETCH_GRID_THUMBS * (MAX_THUMB_SIDE as usize) * (MAX_THUMB_SIDE as usize) * 4 <= MAX_THUMB_BYTES,
    "thumbnail prefetch working set must fit in byte budget"
);

/// Largest full-resolution image downloaded for the viewer (32 MiB).
pub const MAX_FULL_IMAGE_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum decoded edge length for a full-resolution image in the viewer, in pixels.
pub const MAX_FULL_IMAGE_SIDE: u32 = 4_096;
/// Maximum number of settled full-resolution images kept in memory per workspace.
pub const MAX_FULL_IMAGE_ENTRIES: usize = 8;
/// Maximum decoded RGBA byte budget for full-resolution images per workspace (96 MiB).
pub const MAX_FULL_IMAGE_BYTES: usize = 96 * 1024 * 1024;
/// Maximum concurrent full-resolution image fetches allowed per workspace.
pub const MAX_IN_FLIGHT_FULL_IMAGES: usize = 2;

/// Maximum bytes fetched for an inline text or code snippet inside a message (16 KiB).
pub const MAX_SNIPPET_BYTES: usize = 16 * 1024;
/// Maximum bytes fetched for a text or code file inside the full viewer (512 KiB).
pub const MAX_VIEWER_TEXT_BYTES: usize = 512 * 1024;
/// Lines shown in a collapsed inline text or code preview card.
pub const SNIPPET_COLLAPSED_LINES: usize = 8;
/// Lines shown when an inline text or code preview card is expanded in place.
pub const SNIPPET_EXPANDED_LINES: usize = 28;
/// Maximum number of settled text preview entries kept in memory per workspace.
pub const MAX_TEXT_ENTRIES: usize = 64;
/// Maximum UTF-8 bytes kept in memory across cached text previews (4 MiB).
pub const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum inline text snippets requested for messages at or near what is currently on screen.
pub const MAX_PREFETCH_TEXT: usize = 12;
/// Maximum concurrent text preview fetches allowed per workspace.
pub const MAX_IN_FLIGHT_TEXT: usize = 4;

const _: () = assert!(MAX_PREFETCH_TEXT <= MAX_TEXT_ENTRIES, "text prefetch working set must fit in count limit");
const _: () = assert!(MAX_PREFETCH_TEXT * MAX_SNIPPET_BYTES <= MAX_TEXT_BYTES, "text prefetch working set must fit in byte budget");

/// Debounce delay before sending `files.list` after typing in the file browser search box.
pub const FILE_BROWSER_DEBOUNCE: SignedDuration = SignedDuration::from_millis(200);
/// Maximum deleted file IDs remembered per workspace so stale list answers never resurrect them.
const MAX_REMEMBERED_DELETED: usize = 1_024;

/// Extensions that can execute code, run macros, install software, or render active script content.
///
/// Files with any of these extensions are never offered an "Open" button.
const RUNNABLE_EXTENSIONS: &[&str] = &[
    // Windows executables, scripts, shortcuts, installers, and ActiveX/HTML helpers
    "exe",
    "dll",
    "com",
    "bat",
    "cmd",
    "msi",
    "msp",
    "mst",
    "scr",
    "pif",
    "vbs",
    "vbe",
    "js",
    "jse",
    "mjs",
    "cjs",
    "wsf",
    "wsh",
    "ps1",
    "ps1xml",
    "ps2",
    "ps2xml",
    "psc1",
    "psc2",
    "psd1",
    "psm1",
    "hta",
    "cpl",
    "msc",
    "reg",
    "inf",
    "lnk",
    "url",
    "scf",
    "gadget",
    "application",
    "appref-ms",
    "diagcab",
    "msix",
    "appx",
    "msixbundle",
    "appxbundle",
    "chm",
    "iso",
    "img",
    "vhd",
    "vhdx",
    // macOS bundles, scripts, installers, and disk images
    "app",
    "command",
    "tool",
    "action",
    "workflow",
    "pkg",
    "mpkg",
    "dmg",
    "scpt",
    "scptd",
    "applescript",
    "osa",
    "dylib",
    "bundle",
    "kext",
    "prefpane",
    "terminal",
    "webloc",
    "inetloc",
    // Linux / Unix binaries, scripts, packages, and desktop launchers
    "sh",
    "bash",
    "zsh",
    "fish",
    "csh",
    "ksh",
    "dash",
    "run",
    "bin",
    "elf",
    "so",
    "appimage",
    "desktop",
    "deb",
    "rpm",
    "flatpak",
    "flatpakref",
    "snap",
    "nix",
    // Cross-platform scripts, bytecode, web active content, and macro-enabled office documents
    "py",
    "pyw",
    "pyc",
    "pyo",
    "rb",
    "pl",
    "pm",
    "php",
    "phtml",
    "jar",
    "jnlp",
    "class",
    "war",
    "ear",
    "lua",
    "tcl",
    "awk",
    "sed",
    "perl",
    "html",
    "htm",
    "xhtml",
    "mhtml",
    "svg",
    "svgz",
    "xml",
    "xsl",
    "xslt",
    "swf",
    "wasm",
    "docm",
    "dotm",
    "xlsm",
    "xltm",
    "xlam",
    "pptm",
    "potm",
    "ppam",
    "ppsm",
    "sldm",
];

/// Extensions safe to open in a default desktop application when paired with a safe MIME type.
const SAFE_OPEN_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "avif", "tif", "tiff", "heic", "heif", "mp4", "m4v", "mov", "webm", "mkv", "avi", "ogv",
    "mp3", "m4a", "wav", "ogg", "opus", "flac", "aac", "aiff", "pdf", "txt", "csv", "tsv", "log", "md", "rtf", "docx", "xlsx", "pptx",
    "odt", "ods", "odp",
];

/// Shared static loading state returned for in-flight image fetches.
static IMAGE_LOADING: FileImageState = FileImageState::Loading;
/// Shared static loading state returned for in-flight text fetches.
static TEXT_LOADING: FileTextState = FileTextState::Loading;

/// Loading state of a cached thumbnail or full-resolution workspace image.
#[derive(Clone, Debug)]
pub enum FileImageState {
    /// Download or decode is running off the UI thread.
    Loading,
    /// Decoded RGBA bitmap ready to paint.
    Ready(Pixels),
    /// Download, access check, or decode failed.
    Failed,
}

/// Decoded, byte-capped text or source code content of a workspace file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextContent {
    /// Valid UTF-8 text (possibly truncated at the requested byte limit).
    pub text: String,
    /// Whether the file on the server has more bytes beyond [`Self::text`].
    pub truncated: bool,
    /// Byte cap used when fetching this content ([`MAX_SNIPPET_BYTES`] or [`MAX_VIEWER_TEXT_BYTES`]).
    pub limit_bytes: usize,
}

/// Loading state of a cached text or code preview.
#[derive(Clone, Debug)]
pub enum FileTextState {
    /// Bounded read is running off the UI thread.
    Loading,
    /// Valid UTF-8 content ready to display and highlight.
    Ready(TextContent),
    /// Fetch failed or bytes were not readable UTF-8 text.
    Failed(String),
}

/// Where a file was shared in the workspace, used for "Show in channel" and access-loss cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileOrigin {
    /// Channel where the file is readable.
    pub channel: ChannelId,
    /// Message carrying or forwarding the file.
    pub message: MessageId,
    /// Thread root message when shared in a thread reply, or `None` for a channel message.
    pub thread: Option<MessageId>,
    /// Workspace event sequence of [`message`](Self::message), when known.
    pub seq: Option<EventSeq>,
}

impl FileOrigin {
    /// Builds an origin from a confirmed [`Message`].
    #[must_use]
    pub fn from_message(message: &Message) -> Self {
        Self { channel: message.channel, message: message.id, thread: message.thread, seq: Some(message.seq) }
    }

    /// Builds an origin from a [`FileShare`] returned by `files.list`.
    #[must_use]
    pub fn from_share(share: &FileShare) -> Self {
        Self { channel: share.channel, message: share.message, thread: share.thread, seq: share.seq }
    }
}

/// One file shown inside the viewer overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerItem {
    /// The file metadata.
    pub file: File,
    /// Channel and message where this file was shared, if known.
    pub origin: Option<FileOrigin>,
    /// Optional media duration in seconds when known.
    pub duration_secs: Option<u32>,
}

/// One settled entry in [`BoundedImageCache`].
#[derive(Clone, Debug)]
struct ImageEntry {
    /// Settled ready or failed state (never `Loading`; running requests live in `in_flight`).
    state: FileImageState,
    /// Decoded RGBA byte footprint (`0` when failed).
    bytes: usize,
    /// Monotonic LRU stamp.
    touched: u64,
}

/// Bounded in-memory LRU cache of decoded workspace file images.
///
/// Running fetches live in a separate `in_flight` map keyed by `(FileId, token)` so cache eviction never
/// drops an active transfer and revoked/stale answers are discarded on arrival.
#[derive(Debug)]
pub struct BoundedImageCache {
    /// Maximum settled entries allowed.
    max_entries: usize,
    /// Maximum total decoded RGBA bytes allowed across settled entries.
    max_bytes: usize,
    /// Maximum concurrent fetches allowed.
    max_in_flight: usize,
    /// Settled ready or failed entries.
    entries: HashMap<FileId, ImageEntry>,
    /// Running fetches mapped to their monotonic request token.
    in_flight: HashMap<FileId, u64>,
    /// Deterministic loading placeholders seeded for demo scenes and snapshot tests.
    demo_loading: HashSet<FileId>,
    /// Total decoded RGBA bytes held by settled `Ready` entries.
    total_bytes: usize,
    /// Monotonic counter for LRU stamps and request tokens.
    clock: u64,
}

impl BoundedImageCache {
    /// Creates an empty cache with explicit entry, byte, and concurrency limits.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize, max_in_flight: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            max_in_flight,
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            demo_loading: HashSet::new(),
            total_bytes: 0,
            clock: 0,
        }
    }

    /// Current loading state for `file`, if known.
    #[must_use]
    pub fn state(&self, file: FileId) -> Option<&FileImageState> {
        if self.in_flight.contains_key(&file) || self.demo_loading.contains(&file) {
            return Some(&IMAGE_LOADING);
        }
        self.entries.get(&file).map(|entry| &entry.state)
    }

    /// Decoded pixels for `file`, if cached and ready.
    #[must_use]
    pub fn pixels(&self, file: FileId) -> Option<&Pixels> {
        match self.state(file) {
            Some(FileImageState::Ready(px)) => Some(px),
            _ => None,
        }
    }

    /// Number of settled entries stored in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no settled entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of currently running fetches.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Remaining concurrent fetch slots available right now.
    #[must_use]
    pub fn remaining_slots(&self) -> usize {
        self.max_in_flight.saturating_sub(self.in_flight.len())
    }

    /// Total decoded RGBA bytes currently held by settled ready entries.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Refreshes LRU recency for `file` if it is settled in the cache.
    pub fn touch(&mut self, file: FileId) {
        if self.entries.contains_key(&file) {
            let stamp = self.next_stamp();
            if let Some(entry) = self.entries.get_mut(&file) {
                entry.touched = stamp;
            }
        }
    }

    /// Marks `file` as in flight and returns its request token when not already tracked and
    /// concurrency allows another fetch.
    pub fn begin_load(&mut self, file: FileId) -> Option<u64> {
        if self.in_flight.len() >= self.max_in_flight {
            return None;
        }
        if self.in_flight.contains_key(&file) || self.demo_loading.contains(&file) || self.entries.contains_key(&file) {
            return None;
        }
        let token = self.next_stamp();
        self.in_flight.insert(file, token);
        Some(token)
    }

    /// Records the finished fetch `result` for `(file, token)`.
    ///
    /// Returns `false` and discards `result` when `(file, token)` is no longer active (for
    /// example, because the file was deleted or access was lost while the request was running).
    pub fn finish_load(&mut self, file: FileId, token: u64, result: Result<Pixels, ApiError>) -> bool {
        if self.in_flight.get(&file) != Some(&token) {
            return false;
        }
        self.in_flight.remove(&file);
        self.demo_loading.remove(&file);
        match result {
            Ok(pixels) => self.insert_ready(file, pixels),
            Err(_) => self.insert_failed(file),
        }
        true
    }

    /// Clears a failed entry for `file` so the user can retry once.
    pub fn clear_failed(&mut self, file: FileId) -> bool {
        if matches!(self.entries.get(&file).map(|e| &e.state), Some(FileImageState::Failed)) {
            self.remove_settled(file);
            return true;
        }
        false
    }

    /// Removes `file` from settled entries, demo placeholders, and active in-flight tracking so
    /// any late response for an earlier request is discarded.
    pub fn evict(&mut self, file: FileId) -> bool {
        let mut removed = self.remove_settled(file);
        removed |= self.in_flight.remove(&file).is_some();
        removed |= self.demo_loading.remove(&file);
        removed
    }

    /// Seeds `file` as [`FileImageState::Loading`] for deterministic demo scenes.
    pub fn seed_loading(&mut self, file: FileId) {
        self.remove_settled(file);
        self.in_flight.remove(&file);
        self.demo_loading.insert(file);
    }

    /// Seeds `file` as [`FileImageState::Ready`] with `pixels` for demo scenes and tests.
    pub fn seed_ready(&mut self, file: FileId, pixels: Pixels) {
        self.in_flight.remove(&file);
        self.demo_loading.remove(&file);
        self.insert_ready(file, pixels);
    }

    /// Seeds `file` as [`FileImageState::Failed`] for demo scenes and tests.
    pub fn seed_failed(&mut self, file: FileId) {
        self.in_flight.remove(&file);
        self.demo_loading.remove(&file);
        self.insert_failed(file);
    }

    /// Inserts a ready bitmap and evicts oldest settled entries until within bounds.
    fn insert_ready(&mut self, file: FileId, pixels: Pixels) {
        self.remove_settled(file);
        let bytes = pixel_bytes(&pixels);
        let stamp = self.next_stamp();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(file, ImageEntry { state: FileImageState::Ready(pixels), bytes, touched: stamp });
        self.evict_if_needed(Some(file));
    }

    /// Inserts a failed marker and evicts oldest settled entries until within bounds.
    fn insert_failed(&mut self, file: FileId) {
        self.remove_settled(file);
        let stamp = self.next_stamp();
        self.entries.insert(file, ImageEntry { state: FileImageState::Failed, bytes: 0, touched: stamp });
        self.evict_if_needed(Some(file));
    }

    /// Removes a settled entry and updates [`Self::total_bytes`].
    fn remove_settled(&mut self, file: FileId) -> bool {
        if let Some(prev) = self.entries.remove(&file) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            true
        } else {
            false
        }
    }

    /// Evicts least-recently-used settled entries (excluding `keep`) until within both count and
    /// byte budgets. Never touches [`Self::in_flight`].
    fn evict_if_needed(&mut self, keep: Option<FileId>) {
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let need_bytes = self.total_bytes > self.max_bytes;
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| keep.is_none_or(|k| k != **key) && (!need_bytes || entry.bytes > 0))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| *key)
                .or_else(|| {
                    self.entries
                        .iter()
                        .filter(|(key, _)| keep.is_none_or(|k| k != **key))
                        .min_by_key(|(_, entry)| entry.touched)
                        .map(|(key, _)| *key)
                });
            let Some(victim) = victim else { break };
            self.remove_settled(victim);
        }
    }

    /// Advances and returns the next monotonic stamp.
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }
}

/// One settled entry in [`TextCache`].
#[derive(Clone, Debug)]
struct TextEntry {
    /// Settled ready or failed state.
    state: FileTextState,
    /// UTF-8 byte footprint (`0` when failed).
    bytes: usize,
    /// Byte limit satisfied or failed at, preventing repeated automatic retries at the same or
    /// smaller limit while still allowing snippet-to-viewer upgrades or explicit retries.
    limit_bytes: usize,
    /// Monotonic LRU stamp.
    touched: u64,
}

/// Tracks an in-flight bounded text fetch for one file.
#[derive(Clone, Copy, Debug)]
struct InFlightText {
    /// Monotonic request token so revoked or superseded answers are ignored.
    token: u64,
    /// Byte limit requested (`MAX_SNIPPET_BYTES` or `MAX_VIEWER_TEXT_BYTES`).
    limit_bytes: usize,
}

/// Bounded in-memory LRU cache of text and code previews, supporting both small inline snippets
/// and larger viewer reads while keeping running requests apart from settled entries.
#[derive(Debug)]
pub struct TextCache {
    /// Maximum settled entries allowed.
    max_entries: usize,
    /// Maximum UTF-8 bytes allowed across settled entries.
    max_bytes: usize,
    /// Maximum concurrent text fetches allowed.
    max_in_flight: usize,
    /// Settled ready or failed text entries.
    entries: HashMap<FileId, TextEntry>,
    /// Running text fetches kept apart from settled entries.
    in_flight: HashMap<FileId, InFlightText>,
    /// Deterministic loading placeholders for demo scenes.
    demo_loading: HashSet<FileId>,
    /// Total UTF-8 bytes held by settled ready entries.
    total_bytes: usize,
    /// Monotonic counter for LRU stamps and request tokens.
    clock: u64,
}

impl TextCache {
    /// Creates an empty text cache with explicit count, byte, and concurrency limits.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize, max_in_flight: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            max_in_flight,
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            demo_loading: HashSet::new(),
            total_bytes: 0,
            clock: 0,
        }
    }

    /// Current text state for `file`.
    ///
    /// When a smaller snippet is already settled while a larger viewer fetch is in flight, returns
    /// the settled snippet for inline display while [`Self::is_loading_limit`] reports the upgrade.
    #[must_use]
    pub fn state(&self, file: FileId) -> Option<&FileTextState> {
        if let Some(entry) = self.entries.get(&file) {
            return Some(&entry.state);
        }
        if self.in_flight.contains_key(&file) || self.demo_loading.contains(&file) {
            return Some(&TEXT_LOADING);
        }
        None
    }

    /// Whether a fetch covering at least `min_limit` bytes is currently running for `file`.
    #[must_use]
    pub fn is_loading_limit(&self, file: FileId, min_limit: usize) -> bool {
        self.demo_loading.contains(&file) || self.in_flight.get(&file).is_some_and(|req| req.limit_bytes >= min_limit)
    }

    /// Number of settled entries stored in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no settled entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of currently running text fetches.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Remaining concurrent text fetch slots available right now.
    #[must_use]
    pub fn remaining_slots(&self) -> usize {
        self.max_in_flight.saturating_sub(self.in_flight.len())
    }

    /// Total UTF-8 bytes currently held by settled ready entries.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Refreshes LRU recency for `file` if settled.
    pub fn touch(&mut self, file: FileId) {
        if self.entries.contains_key(&file) {
            let stamp = self.next_stamp();
            if let Some(entry) = self.entries.get_mut(&file) {
                entry.touched = stamp;
            }
        }
    }

    /// Begins a bounded text fetch up to `limit_bytes` for `file` if not already satisfied,
    /// returning its monotonic token.
    ///
    /// If a truncated snippet (`limit_bytes < requested`) is cached and the viewer asks for
    /// [`MAX_VIEWER_TEXT_BYTES`], starts an upgrade fetch without dropping the existing snippet.
    pub fn begin_load(&mut self, file: FileId, limit_bytes: usize) -> Option<u64> {
        if self.demo_loading.contains(&file) {
            return None;
        }
        if let Some(active) = self.in_flight.get(&file) {
            if active.limit_bytes >= limit_bytes {
                return None;
            }
        } else if self.in_flight.len() >= self.max_in_flight {
            return None;
        }
        if let Some(entry) = self.entries.get(&file) {
            match &entry.state {
                FileTextState::Ready(content) if !content.truncated || content.limit_bytes >= limit_bytes => return None,
                FileTextState::Failed(_) if entry.limit_bytes >= limit_bytes => return None,
                _ => {}
            }
        }
        let token = self.next_stamp();
        self.in_flight.insert(file, InFlightText { token, limit_bytes });
        Some(token)
    }

    /// Records the finished text fetch `result` for `(file, token)`.
    ///
    /// Discards the answer and returns `false` if `(file, token)` was revoked or superseded.
    pub fn finish_load(&mut self, file: FileId, token: u64, result: Result<TextContent, String>) -> bool {
        if self.in_flight.get(&file).map(|r| r.token) != Some(token) {
            return false;
        }
        let limit_bytes = self.in_flight.remove(&file).map_or(MAX_VIEWER_TEXT_BYTES, |req| req.limit_bytes);
        self.demo_loading.remove(&file);
        match result {
            Ok(content) => self.insert_ready(file, content),
            Err(message) => self.insert_failed(file, message, limit_bytes),
        }
        true
    }

    /// Clears a failed entry for `file` so the user can retry once.
    pub fn clear_failed(&mut self, file: FileId) -> bool {
        if matches!(self.entries.get(&file).map(|e| &e.state), Some(FileTextState::Failed(_))) {
            self.remove_settled(file);
            return true;
        }
        false
    }

    /// Removes `file` from settled entries, demo placeholders, and in-flight requests so late
    /// responses are dropped.
    pub fn evict(&mut self, file: FileId) -> bool {
        let mut removed = self.remove_settled(file);
        removed |= self.in_flight.remove(&file).is_some();
        removed |= self.demo_loading.remove(&file);
        removed
    }

    /// Seeds `file` as loading for demo scenes.
    pub fn seed_loading(&mut self, file: FileId) {
        self.remove_settled(file);
        self.in_flight.remove(&file);
        self.demo_loading.insert(file);
    }

    /// Seeds `file` as ready with `content` for demo scenes and tests.
    pub fn seed_ready(&mut self, file: FileId, content: TextContent) {
        self.in_flight.remove(&file);
        self.demo_loading.remove(&file);
        self.insert_ready(file, content);
    }

    /// Seeds `file` as failed with `message` for demo scenes and tests.
    pub fn seed_failed(&mut self, file: FileId, message: impl Into<String>) {
        self.in_flight.remove(&file);
        self.demo_loading.remove(&file);
        self.insert_failed(file, message.into(), MAX_VIEWER_TEXT_BYTES);
    }

    /// Inserts ready text content and evicts oldest settled entries until within bounds.
    fn insert_ready(&mut self, file: FileId, content: TextContent) {
        self.remove_settled(file);
        let bytes = content.text.len();
        let limit_bytes = content.limit_bytes;
        let stamp = self.next_stamp();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(file, TextEntry { state: FileTextState::Ready(content), bytes, limit_bytes, touched: stamp });
        self.evict_if_needed(Some(file));
    }

    /// Inserts a failed marker and evicts oldest settled entries until within bounds.
    fn insert_failed(&mut self, file: FileId, message: String, limit_bytes: usize) {
        self.remove_settled(file);
        let stamp = self.next_stamp();
        self.entries.insert(file, TextEntry { state: FileTextState::Failed(message), bytes: 0, limit_bytes, touched: stamp });
        self.evict_if_needed(Some(file));
    }

    /// Removes a settled entry and updates [`Self::total_bytes`].
    fn remove_settled(&mut self, file: FileId) -> bool {
        if let Some(prev) = self.entries.remove(&file) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            true
        } else {
            false
        }
    }

    /// Evicts least-recently-used settled entries (excluding `keep`) until within count and byte
    /// limits. Never evicts [`Self::in_flight`].
    fn evict_if_needed(&mut self, keep: Option<FileId>) {
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let need_bytes = self.total_bytes > self.max_bytes;
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| keep.is_none_or(|k| k != **key) && (!need_bytes || entry.bytes > 0))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| *key)
                .or_else(|| {
                    self.entries
                        .iter()
                        .filter(|(key, _)| keep.is_none_or(|k| k != **key))
                        .min_by_key(|(_, entry)| entry.touched)
                        .map(|(key, _)| *key)
                });
            let Some(victim) = victim else { break };
            self.remove_settled(victim);
        }
    }

    /// Advances and returns the next monotonic stamp.
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }
}

/// Active streaming download tracked in the UI so cards and the viewer can show progress and cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveDownload {
    /// Local download ID matching [`crate::backend::Backend::download_file`].
    pub id: u64,
    /// File being downloaded.
    pub file: FileId,
    /// Bytes received so far.
    pub received: u64,
    /// Expected total bytes, if known.
    pub total: Option<u64>,
    /// Whether the file should open in the default desktop app once saved.
    pub open_after: bool,
}

impl ActiveDownload {
    /// Progress fraction in `[0.0, 1.0]`, or `None` when the total size is unknown.
    #[must_use]
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.filter(|&t| t > 0)?;
        Some((self.received.min(total) as f64 / total as f64) as f32)
    }
}

/// Full-window file viewer overlay state (images with zoom/pan, text/code, and media/document cards).
pub struct FileViewer {
    /// Ordered files the user can step through with Previous and Next.
    pub items: Vec<ViewerItem>,
    /// Zero-based index of the currently shown file in [`Self::items`].
    pub index: usize,
    /// Zoom and pan engine for image items.
    pub zoom: ImageZoom,
    /// Element key to restore focus to when the viewer closes.
    pub return_focus: Option<String>,
}

impl FileViewer {
    /// Opens a viewer on `items` starting at `index`.
    #[must_use]
    pub fn new(items: Vec<ViewerItem>, index: usize, return_focus: Option<String>) -> Option<Self> {
        if items.is_empty() {
            return None;
        }
        let clamped = index.min(items.len() - 1);
        Some(Self { items, index: clamped, zoom: ImageZoom::new(), return_focus })
    }

    /// Currently viewed item.
    #[must_use]
    pub fn current(&self) -> &ViewerItem {
        &self.items[self.index]
    }

    /// Whether there is a previous file to step to.
    #[must_use]
    pub fn can_prev(&self) -> bool {
        self.index > 0
    }

    /// Whether there is a next file to step to.
    #[must_use]
    pub fn can_next(&self) -> bool {
        self.index + 1 < self.items.len()
    }

    /// Moves to the previous (`delta < 0`) or next (`delta > 0`) file and resets zoom.
    ///
    /// Returns `true` when the active file changed.
    pub fn step(&mut self, delta: isize) -> bool {
        let next = self.index.saturating_add_signed(delta).min(self.items.len().saturating_sub(1));
        if next == self.index {
            return false;
        }
        self.index = next;
        self.zoom.reset();
        true
    }

    /// Removes `file` from the viewer list. Returns `true` if the currently viewed file was
    /// removed (so the caller should close the viewer) or if no items remain.
    pub fn remove_file(&mut self, file: FileId) -> bool {
        let current_id = self.current().file.id;
        let Some(pos) = self.items.iter().position(|item| item.file.id == file) else {
            return false;
        };
        self.items.remove(pos);
        if self.items.is_empty() || current_id == file {
            return true;
        }
        if pos < self.index {
            self.index = self.index.saturating_sub(1);
        } else if self.index >= self.items.len() {
            self.index = self.items.len() - 1;
        }
        false
    }

    /// Updates a renamed file's display metadata if present in the viewer.
    pub fn update_file(&mut self, updated: &File) {
        for item in &mut self.items {
            if item.file.id == updated.id {
                item.file = updated.clone();
            }
        }
    }
}

/// How the workspace File browser arranges files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileBrowserLayout {
    /// One line for each file, with its channel, person and time in columns.
    #[default]
    List,
    /// Large previews side by side, to find a picture by how it looks.
    Grid,
}

/// Which menu is open on the workspace File browser page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FileBrowserMenu {
    /// Channel picker dropdown.
    Channel,
    /// Person (uploader) picker dropdown.
    Person,
    /// Actions for one file.
    File {
        /// The file the actions apply to.
        file: FileId,
        /// Where a right-click landed, in window points. `None` opens the menu beside the file, for
        /// the keyboard.
        at: Option<[f32; 2]>,
    },
}

/// One row shown in the workspace File browser page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserFile {
    /// File metadata from `files.list`.
    pub file: File,
    /// Channel and message where the file was shared, if known.
    pub origin: Option<FileOrigin>,
}

/// State of the full-page workspace File browser.
#[derive(Default)]
pub struct FileBrowserState {
    /// Whether the File browser page is currently open.
    pub open: bool,
    /// Filename search input.
    pub query: TextEdit,
    /// Last query sent to `files.list`.
    pub submitted_query: String,
    /// Active type filter (`None` = All).
    pub kind: Option<FileKind>,
    /// Active channel filter (`None` = All channels).
    pub channel: Option<ChannelId>,
    /// Active uploader filter (`None` = Anyone).
    pub from: Option<MemberId>,
    /// Whether files show as a list or a grid.
    pub layout: FileBrowserLayout,
    /// Open filter or file menu, if any.
    pub menu: Option<FileBrowserMenu>,
    /// Files returned by `files.list`, newest first.
    pub items: Vec<BrowserFile>,
    /// Cursor for loading the next page, or `None` at the end.
    pub next: Option<FileId>,
    /// Whether the initial page for the active filters is loading.
    pub loading: bool,
    /// Whether an additional scroll page is loading.
    pub loading_more: bool,
    /// Error from the initial page load.
    pub error: Option<String>,
    /// Error from loading an additional page.
    pub more_error: Option<String>,
    /// Monotonic generation rejecting late `files.list` answers from older filters or closed views.
    pub request_gen: u64,
    /// Debounce tracker for search input typing.
    pub debounce: Debounce,
    /// Element key to restore focus to when closing the File browser.
    pub return_focus: Option<String>,
    /// Keyboard-selected file row ID.
    pub selected: Option<FileId>,
    /// Approximate index range of [`Self::items`] currently visible in the scroll viewport.
    pub visible_range: Option<Range<usize>>,
}

impl FileBrowserState {
    /// Cancels pending debounces and advances [`Self::request_gen`] so any outstanding
    /// `files.list` response is ignored.
    pub fn invalidate_requests(&mut self) {
        self.loading = false;
        self.loading_more = false;
        self.debounce.cancel();
        self.request_gen = self.request_gen.wrapping_add(1);
    }

    /// Closes the File browser page within the same workspace while keeping its search text,
    /// filters, and rows for the next time it is opened, invalidating any in-flight requests.
    pub fn close(&mut self) {
        self.open = false;
        self.menu = None;
        self.invalidate_requests();
    }

    /// Resets the entire File browser state (filters, query, rows, pagination, selection, and
    /// focus target) when switching workspaces or signing out, while preserving a monotonic
    /// [`Self::request_gen`] so late responses from the old workspace are still rejected. The
    /// [`Self::layout`] stays, because it's how the person likes to look at files anywhere.
    pub fn reset(&mut self) {
        let next_gen = self.request_gen.wrapping_add(1);
        *self = Self { request_gen: next_gen, layout: self.layout, ..Self::default() };
    }

    /// Records the visible slice of [`Self::items`] reported by the scroll container, returning
    /// `true` when the range changed.
    pub fn set_visible_range(&mut self, range: Range<usize>) -> bool {
        if self.visible_range.as_ref() == Some(&range) {
            return false;
        }
        self.visible_range = Some(range);
        true
    }

    /// Whether any search text or filter is currently applied.
    #[must_use]
    pub fn has_filters(&self) -> bool {
        !self.query.text.trim().is_empty() || self.kind.is_some() || self.channel.is_some() || self.from.is_some()
    }

    /// Removes `file` from the loaded list if present.
    pub fn remove_file(&mut self, file: FileId) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.file.id != file);
        if self.selected == Some(file) {
            self.selected = None;
        }
        self.close_orphaned_menu();
        self.items.len() != before
    }

    /// Closes the menu of a file that is no longer in [`Self::items`]. It isn't drawn without its
    /// file, so it would otherwise take the next Escape with nothing to show for it.
    fn close_orphaned_menu(&mut self) {
        if let Some(FileBrowserMenu::File { file, .. }) = self.menu
            && self.items.iter().all(|item| item.file.id != file)
        {
            self.menu = None;
        }
    }

    /// Updates a renamed file's metadata in place if present.
    pub fn update_file(&mut self, updated: &File) -> bool {
        let mut changed = false;
        for item in &mut self.items {
            if item.file.id == updated.id {
                item.file = updated.clone();
                changed = true;
            }
        }
        changed
    }
}

/// Per-workspace file preview caches, active downloads, origin index, and viewer state.
pub struct FilesState {
    /// Bounded LRU cache of message and browser thumbnails (`/files/{id}/thumbnail`).
    pub thumbs: BoundedImageCache,
    /// Bounded LRU cache of full-resolution images (`/files/{id}`), populated only by the viewer.
    pub full_images: BoundedImageCache,
    /// Bounded LRU cache of byte-capped text and code previews.
    pub texts: TextCache,
    /// Inline text/code preview cards currently expanded with "Show more".
    pub expanded_snippets: HashSet<FileId>,
    /// Running downloads keyed by [`FileId`].
    pub downloads: HashMap<FileId, ActiveDownload>,
    /// Known `(channel, message)` origins per file, for access-loss cleanup and "Show in channel".
    origins: HashMap<FileId, HashSet<FileOrigin>>,
    /// Channels this member lost access to during the current session so late responses or stale
    /// records from those channels are never re-recorded until access is regained.
    lost_channels: HashSet<ChannelId>,
    /// Files known to have been deleted in this workspace session so stale list answers skip them.
    deleted: HashSet<FileId>,
    /// File metadata for background downloads. Renames and gateway updates refresh it.
    /// Revoking access removes the entry.
    known_files: HashMap<FileId, File>,
    /// Optional known media durations (in seconds) seeded by demos or future metadata.
    pub durations: HashMap<FileId, u32>,
    /// Open full-window file viewer overlay, if any.
    pub viewer: Option<FileViewer>,
    /// Monotonic counter assigning unique local IDs to streaming downloads.
    next_download_id: u64,
    /// Monotonic version counter included in virtualized transcript row keys so rows redraw when
    /// thumbnails, text snippets, expansions, or download progress change.
    version: u64,
}

impl Default for FilesState {
    fn default() -> Self {
        Self::new()
    }
}

impl FilesState {
    /// Creates empty bounded caches and state for a workspace.
    #[must_use]
    pub fn new() -> Self {
        Self {
            thumbs: BoundedImageCache::new(MAX_THUMB_ENTRIES, MAX_THUMB_BYTES, MAX_IN_FLIGHT_THUMBS),
            full_images: BoundedImageCache::new(MAX_FULL_IMAGE_ENTRIES, MAX_FULL_IMAGE_BYTES, MAX_IN_FLIGHT_FULL_IMAGES),
            texts: TextCache::new(MAX_TEXT_ENTRIES, MAX_TEXT_BYTES, MAX_IN_FLIGHT_TEXT),
            expanded_snippets: HashSet::new(),
            downloads: HashMap::new(),
            origins: HashMap::new(),
            lost_channels: HashSet::new(),
            deleted: HashSet::new(),
            known_files: HashMap::new(),
            durations: HashMap::new(),
            viewer: None,
            next_download_id: 0,
            version: 0,
        }
    }

    /// Monotonic version counter bumped on any cache, download, snippet toggle, or revocation change.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Advances [`Self::version`] so virtualized transcript rows redraw.
    pub fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    /// Keeps the latest metadata for downloads unless the workspace already reported the file as deleted.
    pub fn record_file(&mut self, file: File) {
        if !self.deleted.contains(&file.id) {
            self.known_files.insert(file.id, file);
        }
    }

    /// Returns previously recorded metadata for `file`, if still known and not deleted.
    #[must_use]
    pub fn known_file(&self, file: FileId) -> Option<&File> {
        if self.deleted.contains(&file) { None } else { self.known_files.get(&file) }
    }

    /// Records that `file` was observed at `origin`, unless `file` was deleted or `origin.channel`
    /// was already lost.
    pub fn record_origin(&mut self, file: FileId, origin: FileOrigin) {
        if !self.deleted.contains(&file) && !self.lost_channels.contains(&origin.channel) {
            self.origins.entry(file).or_default().insert(origin);
        }
    }

    /// Records origins for every file directly attached to or forwarded inside `message`.
    pub fn record_message_origins(&mut self, message: &Message) {
        if message.deleted {
            return;
        }
        let origin = FileOrigin::from_message(message);
        for file in &message.files {
            self.record_origin(file.id, origin);
        }
        if let Some(fwd) = &message.forwarded {
            for file in &fwd.files {
                self.record_origin(file.id, origin);
            }
        }
    }

    /// Marks `channel` as lost for the current session so stale list answers cannot re-introduce it.
    pub fn mark_channel_lost(&mut self, channel: ChannelId) {
        self.lost_channels.insert(channel);
    }

    /// Clears a previous access-loss marker when the member joins or regains access to `channel`.
    pub fn mark_channel_accessible(&mut self, channel: ChannelId) {
        self.lost_channels.remove(&channel);
    }

    /// Whether `channel` was lost in this workspace session.
    #[must_use]
    pub fn is_channel_lost(&self, channel: ChannelId) -> bool {
        self.lost_channels.contains(&channel)
    }

    /// Returns one known readable [`FileOrigin`] for `file` outside `lost_channel`, if any.
    #[must_use]
    pub fn surviving_origin(&self, file: FileId, lost_channel: ChannelId) -> Option<FileOrigin> {
        self.origins.get(&file)?.iter().find(|o| o.channel != lost_channel && !self.lost_channels.contains(&o.channel)).copied()
    }

    /// Returns one known readable [`FileOrigin`] for `file`, if recorded.
    #[must_use]
    pub fn origin_for(&self, file: FileId) -> Option<FileOrigin> {
        self.origins.get(&file).and_then(|set| set.iter().find(|o| !self.lost_channels.contains(&o.channel)).copied())
    }

    /// Lists known share channels so a caller can choose one that its own policy permits.
    pub(crate) fn share_channels(&self, file: FileId) -> impl Iterator<Item = ChannelId> + '_ {
        self.origins.get(&file).into_iter().flatten().map(|origin| origin.channel)
    }

    /// Whether `file` was already observed as deleted in this workspace.
    #[must_use]
    pub fn is_deleted(&self, file: FileId) -> bool {
        self.deleted.contains(&file)
    }

    /// Toggles inline "Show more" / "Show less" expansion for a text/code message preview.
    pub fn toggle_snippet_expanded(&mut self, file: FileId) {
        if !self.expanded_snippets.remove(&file) {
            self.expanded_snippets.insert(file);
        }
        self.bump();
    }

    /// Whether inline text preview for `file` is expanded.
    #[must_use]
    pub fn is_snippet_expanded(&self, file: FileId) -> bool {
        self.expanded_snippets.contains(&file)
    }

    /// Active download state for `file`, if one is currently running.
    #[must_use]
    pub fn active_download(&self, file: FileId) -> Option<&ActiveDownload> {
        self.downloads.get(&file)
    }

    /// Seeds a deterministic active download for demo scenes and snapshots.
    pub fn seed_download(&mut self, file: FileId, received: u64, total: Option<u64>, open_after: bool) {
        self.next_download_id = self.next_download_id.wrapping_add(1);
        let id = self.next_download_id;
        self.downloads.insert(file, ActiveDownload { id, file, received, total, open_after });
        self.bump();
    }

    /// Evicts `file` from all caches, clears its origin tracking, closes or trims the viewer,
    /// remembers it as deleted when `mark_deleted` is `true`, and returns any active download ID
    /// that the caller must cancel on the backend.
    pub fn revoke_file(&mut self, file: FileId, mark_deleted: bool) -> Option<u64> {
        if mark_deleted {
            if self.deleted.len() >= MAX_REMEMBERED_DELETED {
                self.deleted.clear();
            }
            self.deleted.insert(file);
        }
        let mut changed = false;
        changed |= self.thumbs.evict(file);
        changed |= self.full_images.evict(file);
        changed |= self.texts.evict(file);
        changed |= self.expanded_snippets.remove(&file);
        self.origins.remove(&file);
        self.known_files.remove(&file);
        let cancel_id = self.downloads.remove(&file).map(|dl| {
            changed = true;
            dl.id
        });
        if let Some(viewer) = &mut self.viewer
            && viewer.remove_file(file)
        {
            self.viewer = None;
            changed = true;
        }
        if changed {
            self.bump();
        }
        cancel_id
    }
}

/// Computes the RGBA byte footprint of a decoded [`Pixels`] bitmap.
fn pixel_bytes(pixels: &Pixels) -> usize {
    let (width, height) = pixels.size();
    (width as usize).saturating_mul(height as usize).saturating_mul(4)
}

/// Decodes encoded thumbnail bytes into a bounded [`Pixels`] bitmap off the UI thread.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`] if decoding fails or exceeds safe limits.
pub fn decode_thumbnail(bytes: &[u8]) -> Result<Pixels, ApiError> {
    let limits = ImageLimits::new()
        .with_max_side(MAX_THUMB_SIDE)
        .with_max_alloc(8 * 1024 * 1024)
        .with_max_source_side(4_096)
        .with_max_source_pixels(16_000_000)
        .with_max_source_alloc(64 * 1024 * 1024)
        .with_first_frame_only(true);
    let (width, height, rgba) = rune::raster_rgba_contain(bytes, MAX_THUMB_SIDE, MAX_THUMB_SIDE, limits)
        .map_err(|_| ApiError::new(ErrorCode::Invalid, "Couldn't decode the thumbnail."))?;
    Ok(Pixels::from_rgba(width, height, rgba))
}

/// Decodes a full-resolution image for the viewer into a bounded [`Pixels`] bitmap off the UI
/// thread.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`] if decoding fails or exceeds safe limits.
pub fn decode_full_image(bytes: &[u8]) -> Result<Pixels, ApiError> {
    let limits = ImageLimits::new()
        .with_max_side(MAX_FULL_IMAGE_SIDE)
        .with_max_alloc(64 * 1024 * 1024)
        .with_max_source_side(16_384)
        .with_max_source_pixels(64_000_000)
        .with_max_source_alloc(128 * 1024 * 1024)
        .with_first_frame_only(true);
    let (width, height, rgba) = rune::raster_rgba_contain(bytes, MAX_FULL_IMAGE_SIDE, MAX_FULL_IMAGE_SIDE, limits)
        .map_err(|_| ApiError::new(ErrorCode::Invalid, "Couldn't decode the image."))?;
    Ok(Pixels::from_rgba(width, height, rgba))
}

/// Converts a bounded byte slice from `/files/{id}` into valid UTF-8 [`TextContent`], trimming
/// any trailing partial UTF-8 character cut by a `Range` boundary and rejecting binary NUL bytes.
///
/// # Errors
///
/// Returns a user-facing error message when the bytes are not valid UTF-8 text.
pub fn decode_text_bytes(bytes: &[u8], file_size: i64, limit_bytes: usize) -> Result<TextContent, String> {
    let capped = &bytes[..bytes.len().min(limit_bytes)];
    let text = match std::str::from_utf8(capped) {
        Ok(s) => s.to_owned(),
        Err(err) if err.error_len().is_none() => {
            // A byte-range fetch can slice in the middle of a multi-byte UTF-8 sequence at the end.
            std::str::from_utf8(&capped[..err.valid_up_to()]).map_err(|_| "This file isn't readable text.".to_owned())?.to_owned()
        }
        Err(_) => return Err("This file isn't readable text.".to_owned()),
    };
    if text.as_bytes().contains(&0) {
        return Err("This file isn't readable text.".to_owned());
    }
    let truncated = u64::try_from(file_size).is_ok_and(|size| size > text.len() as u64) || bytes.len() > limit_bytes;
    Ok(TextContent { text, truncated, limit_bytes })
}

/// Returns `true` only when `file` is safe to open in an external desktop application.
///
/// Refuses every executable, script, installer, shell launcher, active HTML/SVG/XML document,
/// Java/WASM bytecode file, disk image, macro-enabled office document, and unknown binary stream
/// (`application/octet-stream`).
#[must_use]
pub fn can_open_externally(file: &File) -> bool {
    let mime = file.media_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    // Never trust or open active web documents, scripts, binaries, or unknown octet streams.
    if mime.is_empty()
        || mime == "application/octet-stream"
        || mime == "image/svg+xml"
        || mime == "text/html"
        || mime == "application/xhtml+xml"
        || mime == "text/javascript"
        || mime == "application/javascript"
        || mime == "application/wasm"
        || mime.contains("executable")
        || mime.contains("dosexec")
        || mime.contains("msdownload")
        || mime.contains("shellscript")
        || mime.contains("x-sh")
        || mime.contains("mach-binary")
        || mime.contains("sharedlib")
        || mime.contains("java-archive")
        || mime.contains("macroenabled")
    {
        return false;
    }

    // Check every extension component (catches double extensions like `invoice.pdf.exe` as well
    // as final runnable extensions).
    let tail = file.name.rsplit(['/', '\\']).next().unwrap_or(&file.name);
    let Some(ext) = tail.rsplit_once('.').map(|(_, ext)| ext.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()) else {
        // Extensionless files can be opened only when sniffed as safe raster image, audio, video, or PDF.
        return is_safe_media_or_pdf_mime(&mime);
    };
    if RUNNABLE_EXTENSIONS.contains(&ext.as_str()) {
        return false;
    }
    if !SAFE_OPEN_EXTENSIONS.contains(&ext.as_str()) {
        return false;
    }

    if is_safe_media_or_pdf_mime(&mime) {
        return true;
    }
    if mime == "text/plain" || mime == "text/csv" || mime == "text/markdown" || mime == "application/rtf" {
        return matches!(ext.as_str(), "txt" | "csv" | "tsv" | "log" | "md" | "rtf");
    }
    // Non-macro OpenXML / OpenDocument office files sniff as zip or their office MIME types.
    if matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp") {
        return mime == "application/zip"
            || mime.starts_with("application/vnd.openxmlformats-officedocument.")
            || mime.starts_with("application/vnd.oasis.opendocument.");
    }
    false
}

/// Returns `true` for safe raster image, video, audio, or PDF MIME types (never SVG).
fn is_safe_media_or_pdf_mime(mime: &str) -> bool {
    (mime.starts_with("image/") && mime != "image/svg+xml")
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || mime == "application/pdf"
}

/// Detects the syntax highlighting language name for `file`, using its filename first and falling
/// back to its sniffed MIME type when helpful.
#[must_use]
pub fn syntax_language(file: &File) -> Option<&'static str> {
    if let Some(lang) = lang_for_path(&file.name) {
        return Some(lang);
    }
    let mime = file.media_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "application/json" => Some("json"),
        "text/html" | "application/xhtml+xml" => Some("html"),
        "text/css" => Some("css"),
        "application/xml" | "text/xml" => Some("xml"),
        "text/markdown" => Some("markdown"),
        _ => None,
    }
}

/// Human-readable short type label for a file card (e.g. `"PNG image"`, `"MP4 video"`, `"Rust"`).
#[must_use]
pub fn file_type_label(file: &File) -> String {
    let ext = file.name.rsplit_once('.').map(|(_, e)| e.trim().to_ascii_uppercase()).filter(|e| !e.is_empty() && e.len() <= 8);
    match file.kind {
        FileKind::Image => ext.map_or_else(|| "Image".to_owned(), |e| format!("{e} image")),
        FileKind::Video => ext.map_or_else(|| "Video".to_owned(), |e| format!("{e} video")),
        FileKind::Audio => ext.map_or_else(|| "Audio".to_owned(), |e| format!("{e} audio")),
        FileKind::Pdf => "PDF document".to_owned(),
        FileKind::Text => match syntax_language(file) {
            Some("rust") => "Rust".to_owned(),
            Some("typescript") => "TypeScript".to_owned(),
            Some("javascript") => "JavaScript".to_owned(),
            Some("python") => "Python".to_owned(),
            Some("json" | "jsonc" | "jsonl") => "JSON".to_owned(),
            Some("yaml" | "yml") => "YAML".to_owned(),
            Some("toml") => "TOML".to_owned(),
            Some("sql") => "SQL".to_owned(),
            Some("html") => "HTML".to_owned(),
            Some("css") => "CSS".to_owned(),
            Some("markdown") => "Markdown".to_owned(),
            Some("zsh" | "shellscript") => "Shell script".to_owned(),
            Some("go") => "Go".to_owned(),
            Some("c") => "C".to_owned(),
            Some("cpp") => "C++".to_owned(),
            Some("java") => "Java".to_owned(),
            Some("diff") => "Diff".to_owned(),
            Some(other) if other != "auto" => other.to_ascii_uppercase(),
            _ => "Plain text".to_owned(),
        },
        FileKind::Other => match ext.as_deref() {
            Some("ZIP" | "TAR" | "GZ" | "TGZ" | "7Z" | "RAR" | "XZ" | "ZST") => {
                format!("{} archive", ext.unwrap_or_default())
            }
            Some("DOCX" | "ODT" | "RTF") => "Document".to_owned(),
            Some("XLSX" | "ODS" | "CSV") => "Spreadsheet".to_owned(),
            Some("PPTX" | "ODP") => "Presentation".to_owned(),
            Some(e) if RUNNABLE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()) => format!("{e} executable"),
            Some(e) => format!("{e} file"),
            None => "File".to_owned(),
        },
    }
}

/// Formats a media duration in seconds as `m:ss` or `h:mm:ss`.
#[must_use]
pub fn format_duration(seconds: u32) -> String {
    let hours = seconds / 3600;
    let mins = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 { format!("{hours}:{mins:02}:{secs:02}") } else { format!("{mins}:{secs:02}") }
}

/// Resolves the user's Downloads folder on Linux, macOS, and Windows, falling back to the system
/// temporary folder if home variables are unset.
#[must_use]
pub fn downloads_dir() -> PathBuf {
    let var = |name: &str| env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(target_os = "windows") {
        var("USERPROFILE").map(|d| d.join("Downloads")).unwrap_or_else(env::temp_dir)
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|d| d.join("Downloads")).unwrap_or_else(env::temp_dir)
    } else {
        var("XDG_DOWNLOAD_DIR").or_else(|| var("HOME").map(|d| d.join("Downloads"))).unwrap_or_else(env::temp_dir)
    }
}

/// Resolves a dedicated local folder for files downloaded via "Open" so opening a previewed media
/// or document file never overwrites or clutters user-saved files.
#[must_use]
pub fn open_cache_dir() -> PathBuf {
    env::temp_dir().join("rivet-opened-files")
}

/// Computes the reserved `(width, height)` box for a single image attachment inside a message,
/// preserving aspect ratio from `(file.width, file.height)` (defaulting to 4:3 when absent).
#[must_use]
pub fn single_image_box(file: &File, compact: bool) -> (f32, f32) {
    let max_w: f32 = if compact { 280.0 } else { 360.0 };
    let max_h: f32 = if compact { 210.0 } else { 270.0 };
    let min_w: f32 = 96.0;
    let min_h: f32 = 72.0;

    let (nat_w, nat_h) = match (file.width, file.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (4.0, 3.0),
    };
    let ratio = (nat_w / nat_h).clamp(0.35, 3.0);
    let (mut w, mut h) = if ratio >= max_w / max_h {
        let w = nat_w.min(max_w).max(min_w);
        (w, w / ratio)
    } else {
        let h = nat_h.min(max_h).max(min_h);
        (h * ratio, h)
    };
    if w > max_w {
        let s = max_w / w;
        w *= s;
        h *= s;
    }
    if h > max_h {
        let s = max_h / h;
        w *= s;
        h *= s;
    }
    (w.max(min_w).round(), h.max(min_h).round())
}

/// Collects indices into a slice of length `len` centered at `focus`, or newest-first when
/// `newest_first` is `true`.
fn priority_indices(len: usize, focus: Option<usize>, newest_first: bool) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    if let Some(center) = focus.filter(|&i| i < len) {
        let mut order = Vec::with_capacity(len);
        order.push(center);
        let mut step = 1;
        while order.len() < len {
            if let Some(after) = center.checked_add(step)
                && after < len
            {
                order.push(after);
            }
            if let Some(before) = center.checked_sub(step) {
                order.push(before);
            }
            step += 1;
        }
        return order;
    }
    if newest_first { (0..len).rev().collect() } else { (0..len).collect() }
}

/// Returns the clamped slice of indices currently visible inside `0..len`.
fn visible_window_indices(len: usize, visible: Option<Range<usize>>) -> Vec<usize> {
    let Some(range) = visible else { return Vec::new() };
    let lo = range.start.min(len);
    let hi = range.end.min(len);
    if lo >= hi {
        return Vec::new();
    }
    (lo..hi).collect()
}

/// Returns indices outside `visible` fanning outward from the visible window (or falls back to
/// [`priority_indices`] when no visible window has been reported yet).
fn nearby_window_indices(len: usize, visible: Option<Range<usize>>, focus: Option<usize>, newest_first: bool) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let Some(range) = visible else {
        return priority_indices(len, focus, newest_first);
    };
    let lo = range.start.min(len);
    let hi = range.end.min(len);
    if lo >= hi {
        return priority_indices(len, focus, newest_first);
    }
    let mut order = Vec::with_capacity(len.saturating_sub(hi - lo));
    let mut step = 0usize;
    while order.len() < len - (hi - lo) {
        let mut pushed = false;
        if let Some(after) = hi.checked_add(step)
            && after < len
        {
            order.push(after);
            pushed = true;
        }
        if let Some(before) = lo.checked_sub(step + 1) {
            order.push(before);
            pushed = true;
        }
        if !pushed {
            break;
        }
        step += 1;
    }
    order
}

/// Collects `(file_id, origin)` pairs for all non-deleted `messages`, including forwarded files.
pub(crate) fn collect_message_origins(messages: &[Message]) -> Vec<(FileId, FileOrigin)> {
    let mut out = Vec::new();
    for msg in messages {
        if msg.deleted {
            continue;
        }
        let origin = FileOrigin::from_message(msg);
        for file in &msg.files {
            out.push((file.id, origin));
        }
        if let Some(fwd) = &msg.forwarded {
            for file in &fwd.files {
                out.push((file.id, origin));
            }
        }
    }
    out
}

/// Collects `(file_id, origin)` pairs for all non-deleted pinned messages.
pub(crate) fn collect_pin_origins(pins: &[Pin]) -> Vec<(FileId, FileOrigin)> {
    let mut out = Vec::new();
    for pin in pins {
        let msg = &pin.message;
        if msg.deleted {
            continue;
        }
        let origin = FileOrigin::from_message(msg);
        for file in &msg.files {
            out.push((file.id, origin));
        }
        if let Some(fwd) = &msg.forwarded {
            for file in &fwd.files {
                out.push((file.id, origin));
            }
        }
    }
    out
}

/// Collects `(file_id, origin)` pairs for all non-deleted Later saved items.
pub(crate) fn collect_saved_origins(items: &[SavedItem]) -> Vec<(FileId, FileOrigin)> {
    let mut out = Vec::new();
    for item in items {
        let msg = &item.message;
        if msg.deleted {
            continue;
        }
        let origin = FileOrigin::from_message(msg);
        for file in &msg.files {
            out.push((file.id, origin));
        }
        if let Some(fwd) = &msg.forwarded {
            for file in &fwd.files {
                out.push((file.id, origin));
            }
        }
    }
    out
}

/// Returns `true` if `file` is still referenced by at least one readable non-deleted message in
/// `home.store` (excluding `ignore_channel` when a channel is being removed).
fn file_still_in_store(home: &Home, file: FileId, ignore_channel: Option<ChannelId>) -> bool {
    for entry in home.store.channels() {
        let ch = entry.channel.id;
        if Some(ch) == ignore_channel {
            continue;
        }
        if let Some(tl) = home.store.timeline(ch)
            && timeline_has_file(tl.items(), file)
        {
            return true;
        }
        if let Some(pins) = home.store.pins(ch)
            && pins.iter().any(|p| !p.message.deleted && message_has_file(&p.message, file))
        {
            return true;
        }
    }
    if let Some(thread) = &home.thread
        && let Some(place) = thread.place()
        && Some(place.channel) != ignore_channel
        && let Some(tl) = thread.timeline(&home.store)
        && timeline_has_file(tl.items(), file)
    {
        return true;
    }
    for state in [SavedState::InProgress, SavedState::Archived, SavedState::Completed] {
        for record in home.store.saved_items(state) {
            if Some(record.entry.channel) == ignore_channel || home.store.channel(record.entry.channel).is_none() {
                continue;
            }
            if record.message.as_ref().is_some_and(|msg| !msg.deleted && message_has_file(msg, file)) {
                return true;
            }
        }
    }
    false
}

/// Returns one surviving [`FileOrigin`] for `file` from `home.store` outside `ignore_channel`.
fn store_origin_for(home: &Home, file: FileId, ignore_channel: Option<ChannelId>) -> Option<FileOrigin> {
    for entry in home.store.channels() {
        let ch = entry.channel.id;
        if Some(ch) == ignore_channel {
            continue;
        }
        if let Some(tl) = home.store.timeline(ch) {
            for item in tl.items() {
                if let Item::Message(msg) = item
                    && !msg.deleted
                    && message_has_file(msg, file)
                {
                    return Some(FileOrigin::from_message(msg));
                }
            }
        }
        if let Some(pins) = home.store.pins(ch) {
            for pin in pins {
                if !pin.message.deleted && message_has_file(&pin.message, file) {
                    return Some(FileOrigin::from_message(&pin.message));
                }
            }
        }
    }
    for state in [SavedState::InProgress, SavedState::Archived, SavedState::Completed] {
        for record in home.store.saved_items(state) {
            if Some(record.entry.channel) == ignore_channel || home.store.channel(record.entry.channel).is_none() {
                continue;
            }
            if let Some(msg) = &record.message
                && !msg.deleted
                && message_has_file(msg, file)
            {
                return Some(FileOrigin::from_message(msg));
            }
        }
    }
    None
}

/// Whether any confirmed non-deleted message in `items` carries or forwards `file`.
fn timeline_has_file(items: &[Item], file: FileId) -> bool {
    items.iter().any(|item| matches!(item, Item::Message(msg) if !msg.deleted && message_has_file(msg, file)))
}

/// Whether `message` directly attaches or forwards `file`.
fn message_has_file(message: &Message, file: FileId) -> bool {
    message.files.iter().any(|f| f.id == file) || message.forwarded.as_ref().is_some_and(|fwd| fwd.files.iter().any(|f| f.id == file))
}

/// Returns all file IDs directly attached to or forwarded inside `message`.
pub(crate) fn message_file_ids(message: &Message) -> Vec<FileId> {
    let mut ids: Vec<FileId> = message.files.iter().map(|f| f.id).collect();
    if let Some(fwd) = &message.forwarded {
        for f in &fwd.files {
            if !ids.contains(&f.id) {
                ids.push(f.id);
            }
        }
    }
    ids
}

/// File actions, bounded prefetching, viewer navigation, downloads, and revocation on [`App`].
impl App {
    /// Opens the full-window file viewer starting at `file_id`, collecting all readable files in
    /// the same conversation (`place`) for Previous / Next stepping.
    pub fn open_file_viewer_from_message(
        &mut self,
        channel: ChannelId,
        thread: Option<MessageId>,
        file_id: FileId,
        return_focus: Option<String>,
        tx: &mut Tx,
    ) {
        let items = {
            let Some(home) = &self.home else { return };
            let mut list: Vec<ViewerItem> = Vec::new();
            let mut seen: HashSet<FileId> = HashSet::new();
            let tl = match thread {
                Some(root) => home.store.thread(root),
                None => home.store.timeline(channel),
            };
            if let Some(tl) = tl {
                for item in tl.items() {
                    if let Item::Message(msg) = item
                        && !msg.deleted
                    {
                        let origin = FileOrigin::from_message(msg);
                        for file in &msg.files {
                            if seen.insert(file.id) {
                                list.push(ViewerItem {
                                    file: file.clone(),
                                    origin: Some(origin),
                                    duration_secs: home.files.durations.get(&file.id).copied(),
                                });
                            }
                        }
                    }
                }
            }
            if !seen.contains(&file_id) {
                // Fallback when opened from a pin or forwarded snapshot outside the main timeline.
                if let Some(pins) = home.store.pins(channel) {
                    for pin in pins {
                        if !pin.message.deleted {
                            let origin = FileOrigin::from_message(&pin.message);
                            for file in &pin.message.files {
                                if file.id == file_id && seen.insert(file.id) {
                                    list.push(ViewerItem {
                                        file: file.clone(),
                                        origin: Some(origin),
                                        duration_secs: home.files.durations.get(&file.id).copied(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            list
        };
        let index = items.iter().position(|item| item.file.id == file_id).unwrap_or(0);
        self.open_file_viewer_items(items, index, return_focus, tx);
    }

    /// Opens the full-window file viewer on an explicit list of [`ViewerItem`]s starting at `index`.
    pub fn open_file_viewer_items(&mut self, items: Vec<ViewerItem>, index: usize, return_focus: Option<String>, tx: &mut Tx) {
        let Some(viewer) = FileViewer::new(items, index, return_focus) else { return };
        if let Some(home) = &mut self.home {
            for item in &viewer.items {
                if let Some(origin) = item.origin {
                    home.files.record_origin(item.file.id, origin);
                }
            }
            home.files.viewer = Some(viewer);
            home.files.bump();
        }
        tx.focus_when_shown(crate::pages::file_viewer::VIEWER_KEY, false);
        self.request_viewer_content();
    }

    /// Closes the full-window file viewer and restores keyboard focus.
    pub fn close_file_viewer(&mut self, tx: &mut Tx) {
        let return_focus = self.home.as_mut().and_then(|home| home.files.viewer.take().and_then(|v| v.return_focus));
        if let Some(home) = &mut self.home {
            home.files.bump();
        }
        self.restore_focus(return_focus, tx);
    }

    /// Steps the open file viewer to the previous (`delta < 0`) or next (`delta > 0`) file and
    /// loads its full content if needed.
    pub fn step_file_viewer(&mut self, delta: isize) {
        let moved = self.home.as_mut().and_then(|home| home.files.viewer.as_mut()).is_some_and(|v| v.step(delta));
        if moved {
            if let Some(home) = &mut self.home {
                home.files.bump();
            }
            self.request_viewer_content();
        }
    }

    /// Jumps to the channel and message where `origin` was shared, closing the viewer and any
    /// covering utility page or dialog.
    pub fn show_file_in_channel(&mut self, origin: FileOrigin, tx: &mut Tx) {
        let workspace = match &self.home {
            Some(home) => home.store.workspace().id,
            None => return,
        };
        if let Some(home) = &mut self.home {
            home.files.viewer = None;
            home.files.bump();
        }
        self.details.close();
        if self.file_browser.open {
            self.file_browser.close();
        }
        let link = MessageLink { workspace, channel: origin.channel, message: origin.message, thread: origin.thread, seq: origin.seq };
        self.open_message_link(link, tx);
    }

    /// Ensures the currently viewed file has its full image (for images) or bounded full text
    /// (for text/code files) requested.
    pub(crate) fn request_viewer_content(&mut self) {
        let current = self.home.as_ref().and_then(|home| home.files.viewer.as_ref()).map(|v| v.current().file.clone());
        let Some(file) = current else { return };
        match file.kind {
            FileKind::Image => self.start_full_image_fetch(file.id),
            FileKind::Text => self.start_text_fetch(file.id, file.size, MAX_VIEWER_TEXT_BYTES),
            _ => {}
        }
    }

    /// Starts a full-resolution image fetch into `full_images` for `file_id` (only called by the
    /// viewer).
    fn start_full_image_fetch(&mut self, file_id: FileId) {
        let Some(token) = self.home.as_mut().and_then(|home| {
            home.files.full_images.touch(file_id);
            home.files.full_images.begin_load(file_id)
        }) else {
            return;
        };
        if let Some(home) = &mut self.home {
            home.files.bump();
        }
        self.backend.fetch_file_image(file_id, false, MAX_FULL_IMAGE_DOWNLOAD_BYTES, decode_full_image, move |app, answer| {
            if let Err(ref error) = answer
                && matches!(error.code, ErrorCode::NotFound | ErrorCode::Forbidden)
            {
                app.evict_lost_file(file_id, error.code == ErrorCode::NotFound);
                // A freed in-flight slot lets the currently viewed file start immediately.
                app.request_viewer_content();
                return;
            }
            if let Some(home) = &mut app.home
                && home.files.full_images.finish_load(file_id, token, answer)
            {
                home.files.bump();
            }
            // Retry only the currently displayed viewer item now that a full-image slot is free;
            // items the user already stepped past are never requested.
            app.request_viewer_content();
        });
    }

    /// Starts a bounded text fetch up to `limit_bytes` for `file_id`.
    fn start_text_fetch(&mut self, file_id: FileId, file_size: i64, limit_bytes: usize) {
        let Some(token) = self.home.as_mut().and_then(|home| {
            home.files.texts.touch(file_id);
            home.files.texts.begin_load(file_id, limit_bytes)
        }) else {
            return;
        };
        if let Some(home) = &mut self.home {
            home.files.bump();
        }
        self.backend.fetch_file_text(file_id, limit_bytes, move |app, answer| {
            match answer {
                Ok(bytes) => {
                    let decoded = decode_text_bytes(&bytes, file_size, limit_bytes);
                    if let Some(home) = &mut app.home
                        && home.files.texts.finish_load(file_id, token, decoded)
                    {
                        home.files.bump();
                    }
                }
                Err(error) => {
                    if matches!(error.code, ErrorCode::NotFound | ErrorCode::Forbidden) {
                        app.evict_lost_file(file_id, error.code == ErrorCode::NotFound);
                        app.request_viewer_content();
                        return;
                    }
                    if let Some(home) = &mut app.home
                        && home.files.texts.finish_load(file_id, token, Err(error.message))
                    {
                        home.files.bump();
                    }
                }
            }
            // Prioritize the currently viewed text file if it waited for a free text slot.
            app.request_viewer_content();
        });
    }

    /// Retries a failed thumbnail fetch for `file_id`.
    pub fn retry_file_thumbnail(&mut self, file_id: FileId) {
        if let Some(home) = &mut self.home
            && home.files.thumbs.clear_failed(file_id)
        {
            home.files.bump();
        }
        self.request_file_previews();
    }

    /// Retries a failed full-resolution image fetch in the viewer.
    pub fn retry_viewer_image(&mut self, file_id: FileId) {
        if let Some(home) = &mut self.home
            && home.files.full_images.clear_failed(file_id)
        {
            home.files.bump();
        }
        self.start_full_image_fetch(file_id);
    }

    /// Retries a failed text preview fetch for `file_id`.
    pub fn retry_file_text(&mut self, file_id: FileId, file_size: i64, viewer: bool) {
        if let Some(home) = &mut self.home
            && home.files.texts.clear_failed(file_id)
        {
            home.files.bump();
        }
        let limit = if viewer { MAX_VIEWER_TEXT_BYTES } else { MAX_SNIPPET_BYTES };
        self.start_text_fetch(file_id, file_size, limit);
    }

    /// Records each [`FileOrigin`] for `file_id` from timelines, threads, pins, saved and sent messages,
    /// the viewer, the file browser, channel details, and search results.
    pub(crate) fn sync_known_origins_for(&mut self, file_id: FileId) {
        let mut found: Vec<FileOrigin> = Vec::new();
        for item in &self.file_browser.items {
            if item.file.id == file_id
                && let Some(origin) = item.origin
            {
                found.push(origin);
            }
        }
        for hit in &self.search.files.hits {
            if hit.file.id == file_id {
                found.push(FileOrigin { channel: hit.channel.id, message: hit.message, thread: hit.thread, seq: hit.seq });
            }
        }
        for hit in &self.search.messages.hits {
            if !hit.message.deleted && message_has_file(&hit.message, file_id) {
                found.push(FileOrigin::from_message(&hit.message));
            }
        }
        let Some(home) = &mut self.home else { return };
        for hit in &home.later.sent_hits {
            if !hit.message.deleted && message_has_file(&hit.message, file_id) {
                found.push(FileOrigin::from_message(&hit.message));
            }
        }
        if let Some(viewer) = &home.files.viewer {
            for item in &viewer.items {
                if item.file.id == file_id
                    && let Some(origin) = item.origin
                {
                    found.push(origin);
                }
            }
        }
        for entry in home.store.channels() {
            let ch = entry.channel.id;
            if let Some(tl) = home.store.timeline(ch) {
                for item in tl.items() {
                    if let Item::Message(msg) = item
                        && !msg.deleted
                        && message_has_file(msg, file_id)
                    {
                        found.push(FileOrigin::from_message(msg));
                    }
                }
            }
            if let Some(pins) = home.store.pins(ch) {
                for pin in pins {
                    if !pin.message.deleted && message_has_file(&pin.message, file_id) {
                        found.push(FileOrigin::from_message(&pin.message));
                    }
                }
            }
        }
        if let Some(thread) = &home.thread
            && let Some(tl) = thread.timeline(&home.store)
        {
            for item in tl.items() {
                if let Item::Message(msg) = item
                    && !msg.deleted
                    && message_has_file(msg, file_id)
                {
                    found.push(FileOrigin::from_message(msg));
                }
            }
        }
        for state in [SavedState::InProgress, SavedState::Archived, SavedState::Completed] {
            for record in home.store.saved_items(state) {
                if let Some(msg) = &record.message
                    && !msg.deleted
                    && message_has_file(msg, file_id)
                {
                    found.push(FileOrigin::from_message(msg));
                }
            }
        }
        for origin in found {
            home.files.record_origin(file_id, origin);
        }
    }

    /// Starts a streaming download of `file` to the user's Downloads folder (or the open-cache
    /// folder when `open_after` is `true`, opening it in the default desktop app on completion).
    ///
    /// Refuses `open_after == true` for any file that can run code ([`can_open_externally`]).
    pub fn download_workspace_file(&mut self, file: File, open_after: bool) {
        self.download_workspace_file_from(file, None, open_after);
    }

    /// Like [`Self::download_workspace_file`], recording `origin` and any other known origins in
    /// `home.files` before starting the download so access loss cancels it reliably.
    pub fn download_workspace_file_from(&mut self, file: File, origin: Option<FileOrigin>, open_after: bool) {
        if open_after && !can_open_externally(&file) {
            self.toast_error("This file type can't be opened directly. Download it instead.");
            return;
        }
        let file_id = file.id;
        if let Some(orig) = origin
            && let Some(home) = &mut self.home
        {
            home.files.record_origin(file_id, orig);
        }
        self.sync_known_origins_for(file_id);
        let expected_size = u64::try_from(file.size).ok();
        let download_id = {
            let Some(home) = &mut self.home else { return };
            if home.files.downloads.contains_key(&file_id) {
                return;
            }
            home.files.next_download_id = home.files.next_download_id.wrapping_add(1);
            let id = home.files.next_download_id;
            home.files.downloads.insert(file_id, ActiveDownload { id, file: file_id, received: 0, total: expected_size, open_after });
            home.files.bump();
            id
        };

        let dest_dir = if open_after { open_cache_dir() } else { downloads_dir() };
        crate::actions::files::dispatch_download(
            self,
            download_id,
            file_id,
            dest_dir,
            file.name,
            expected_size,
            move |app, progress: DownloadProgress| {
                if let Some(home) = &mut app.home
                    && let Some(active) = home.files.downloads.get_mut(&file_id)
                    && active.id == download_id
                {
                    active.received = progress.received;
                    if progress.total.is_some() {
                        active.total = progress.total;
                    }
                    home.files.bump();
                }
            },
            move |app, answer, tx| {
                let was_active = app.home.as_mut().is_some_and(|home| {
                    if home.files.downloads.get(&file_id).is_some_and(|dl| dl.id == download_id) {
                        home.files.downloads.remove(&file_id);
                        home.files.bump();
                        true
                    } else {
                        false
                    }
                });
                if !was_active {
                    return;
                }
                match answer {
                    Ok(path) => {
                        if open_after {
                            if let Some(tx) = tx
                                && tx.open_path(&path).is_err()
                            {
                                app.toast_error("Couldn't open that file. Try downloading it instead.");
                            }
                        } else {
                            app.toast("Download saved.");
                        }
                    }
                    Err(error) => {
                        if matches!(error.code, ErrorCode::NotFound | ErrorCode::Forbidden) {
                            app.evict_lost_file(file_id, error.code == ErrorCode::NotFound);
                        }
                        app.toast_error(error.message);
                    }
                }
            },
        );
    }

    /// Cancels an active download for `file_id`, removing its progress state and temporary `.part`
    /// file immediately.
    pub fn cancel_file_download(&mut self, file_id: FileId) {
        let cancel_id = self.home.as_mut().and_then(|home| {
            let removed = home.files.downloads.remove(&file_id)?;
            home.files.bump();
            Some(removed.id)
        });
        if let Some(id) = cancel_id {
            self.backend.cancel_download(id);
            self.toast("Download cancelled.");
        }
    }

    /// Starts bounded background fetches for visible image thumbnails (`/files/{id}/thumbnail`)
    /// and inline text/code snippets (`MAX_SNIPPET_BYTES`), following the visible rows of the
    /// channel transcript, thread, and workspace Files page and recording every file's origin
    /// before any request starts.
    ///
    /// Never fetches full-resolution images (those load only inside the viewer) and never fetches
    /// for closed dialogs or inactive tabs, so an idle window always settles to zero requests.
    pub(crate) fn request_file_previews(&mut self) {
        let open_pins_channel = self.details.channel.filter(|_| self.details.tab == details::Tab::Pins);
        let open_details_files = self.details.is_open() && self.details.tab == details::Tab::Files;
        let browser_open = self.file_browser.open;
        let browser_visible = self.file_browser.visible_range.clone();
        let browser_selected = self.file_browser.selected;
        let thumb_limit = if browser_open && self.file_browser.layout == FileBrowserLayout::Grid {
            MAX_PREFETCH_GRID_THUMBS
        } else {
            MAX_PREFETCH_THUMBS
        };
        let details_files: Vec<File> = if open_details_files { self.details.files.files.clone() } else { Vec::new() };
        let browser_items: Vec<BrowserFile> = if browser_open { self.file_browser.items.clone() } else { Vec::new() };

        let (active_thumbs, active_texts, discovered_origins): (Vec<FileId>, Vec<(FileId, i64)>, Vec<(FileId, FileOrigin)>) = {
            let Some(home) = &self.home else { return };
            /// Bounded working-set accumulator collecting visible thumbnails, text previews, and
            /// file origins in priority order.
            struct PrefetchPlan<'a> {
                /// File cache state checked for deleted markers.
                files: &'a FilesState,
                /// The most thumbnails to plan for.
                thumb_limit: usize,
                /// Thumbnail IDs prioritized for fetching.
                thumbs: Vec<FileId>,
                /// Deduplication set for [`Self::thumbs`].
                seen_thumbs: HashSet<FileId>,
                /// Text file `(id, size)` pairs prioritized for fetching.
                texts: Vec<(FileId, i64)>,
                /// Deduplication set for [`Self::texts`].
                seen_texts: HashSet<FileId>,
                /// Every `(file, origin)` encountered so origins are recorded before fetching.
                origins: Vec<(FileId, FileOrigin)>,
            }
            impl PrefetchPlan<'_> {
                /// Whether thumbnail slots remain in the prefetch working set.
                fn need_thumbs(&self) -> bool {
                    self.thumbs.len() < self.thumb_limit
                }

                /// Whether text snippet slots remain in the prefetch working set.
                fn need_texts(&self) -> bool {
                    self.texts.len() < MAX_PREFETCH_TEXT
                }

                /// Records `file`'s origin and adds it to the active thumbnail/text lists if room
                /// remains.
                fn consider_file(&mut self, file: &File, origin: Option<FileOrigin>, include_text: bool) {
                    if let Some(orig) = origin {
                        self.origins.push((file.id, orig));
                    }
                    if self.files.is_deleted(file.id) {
                        return;
                    }
                    if file.kind == FileKind::Image && file.has_thumbnail && self.need_thumbs() && self.seen_thumbs.insert(file.id) {
                        self.thumbs.push(file.id);
                    }
                    if include_text
                        && file.kind == FileKind::Text
                        && self.texts.len() < MAX_PREFETCH_TEXT
                        && self.seen_texts.insert(file.id)
                    {
                        self.texts.push((file.id, file.size));
                    }
                }

                /// Considers every file directly attached to or forwarded inside `msg`.
                fn consider_message(&mut self, msg: &Message) {
                    if msg.deleted {
                        return;
                    }
                    let origin = Some(FileOrigin::from_message(msg));
                    for file in &msg.files {
                        self.consider_file(file, origin, true);
                    }
                    if let Some(fwd) = &msg.forwarded {
                        for file in &fwd.files {
                            self.consider_file(file, origin, false);
                        }
                    }
                }
            }

            let mut plan = PrefetchPlan {
                files: &home.files,
                thumb_limit,
                thumbs: Vec::with_capacity(thumb_limit),
                seen_thumbs: HashSet::with_capacity(thumb_limit),
                texts: Vec::with_capacity(MAX_PREFETCH_TEXT),
                seen_texts: HashSet::with_capacity(MAX_PREFETCH_TEXT),
                origins: Vec::new(),
            };

            // Workspace icons are visible even when no transcript is on screen.
            if let Some(id) = home.store.workspace().icon_file {
                plan.seen_thumbs.insert(id);
                plan.thumbs.push(id);
            }
            if let Some(page) = &self.workspace_settings
                && let rivet_core::member::Update::Set(id) = page.general.icon
                && plan.seen_thumbs.insert(id)
            {
                plan.thumbs.push(id);
            }
            let browser_focus = browser_selected.and_then(|sel| browser_items.iter().position(|item| item.file.id == sel));
            let browser_vis_indices = visible_window_indices(browser_items.len(), browser_visible.clone());
            let browser_near_indices = nearby_window_indices(browser_items.len(), browser_visible, browser_focus, false);

            // Precompute visible and nearby timeline indices for both main transcript and thread so
            // visible rows across every open pane take priority before off-screen prefetching.
            let mut transcript_slices: Vec<(&[Item], Vec<usize>, Vec<usize>)> = Vec::new();
            if !self.showing_utility_page() {
                for transcript in [Some(&home.transcript), home.thread.as_ref()].into_iter().flatten() {
                    let Some(timeline) = transcript.timeline(&home.store) else { continue };
                    let items = timeline.items();
                    let visible = transcript.visible_item_range();
                    let focus = transcript
                        .selected()
                        .and_then(|sel| items.iter().position(|item| matches!(item, Item::Message(msg) if msg.id == sel)));
                    let vis_idx = visible_window_indices(items.len(), visible.clone());
                    let near_idx = nearby_window_indices(items.len(), visible, focus, true);
                    transcript_slices.push((items, vis_idx, near_idx));
                }
            }

            // Pass 1: strictly visible rows on every open surface (browser, details, pins,
            // channel transcript, and thread).
            if browser_open {
                for &idx in &browser_vis_indices {
                    let item = &browser_items[idx];
                    plan.consider_file(&item.file, item.origin, false);
                    if !plan.need_thumbs() {
                        break;
                    }
                }
            }
            if open_details_files && plan.need_thumbs() {
                for file in &details_files {
                    plan.consider_file(file, home.files.origin_for(file.id), false);
                    if !plan.need_thumbs() {
                        break;
                    }
                }
            }
            if let Some(channel) = open_pins_channel
                && let Some(pins) = home.store.pins(channel)
            {
                for pin in pins {
                    plan.consider_message(&pin.message);
                    if !plan.need_thumbs() && !plan.need_texts() {
                        break;
                    }
                }
            }
            for (items, vis_idx, _) in &transcript_slices {
                if !plan.need_thumbs() && !plan.need_texts() {
                    break;
                }
                for &idx in vis_idx {
                    if let Item::Message(msg) = &items[idx] {
                        plan.consider_message(msg);
                    }
                    if !plan.need_thumbs() && !plan.need_texts() {
                        break;
                    }
                }
            }

            // Pass 2: prefetch buffer fanning outward around the visible rows (or newest-first /
            // top-first before the first layout pass reports a visible window).
            if browser_open && plan.need_thumbs() {
                for &idx in &browser_near_indices {
                    let item = &browser_items[idx];
                    plan.consider_file(&item.file, item.origin, false);
                    if !plan.need_thumbs() {
                        break;
                    }
                }
            }
            for (items, _, near_idx) in &transcript_slices {
                if !plan.need_thumbs() && !plan.need_texts() {
                    break;
                }
                for &idx in near_idx {
                    if let Item::Message(msg) = &items[idx] {
                        plan.consider_message(msg);
                    }
                    if !plan.need_thumbs() && !plan.need_texts() {
                        break;
                    }
                }
            }

            (plan.thumbs, plan.texts, plan.origins)
        };

        // Record every discovered origin and keep active on-screen entries hot in LRU BEFORE
        // starting any missing thumbnail or text fetch.
        if let Some(home) = &mut self.home {
            for (file_id, origin) in discovered_origins {
                home.files.record_origin(file_id, origin);
            }
            for &id in &active_thumbs {
                home.files.thumbs.touch(id);
            }
            for &(id, _) in &active_texts {
                home.files.texts.touch(id);
            }
        }

        for file_id in active_thumbs {
            let Some(token) = self.home.as_mut().and_then(|home| home.files.thumbs.begin_load(file_id)) else {
                if self.home.as_ref().is_some_and(|home| home.files.thumbs.remaining_slots() == 0) {
                    break;
                }
                continue;
            };
            if let Some(home) = &mut self.home {
                home.files.bump();
            }
            self.backend.fetch_file_image(file_id, true, MAX_THUMB_DOWNLOAD_BYTES, decode_thumbnail, move |app, answer| {
                if let Err(ref error) = answer
                    && matches!(error.code, ErrorCode::NotFound | ErrorCode::Forbidden)
                {
                    app.evict_lost_file(file_id, error.code == ErrorCode::NotFound);
                    return;
                }
                if let Some(home) = &mut app.home
                    && home.files.thumbs.finish_load(file_id, token, answer)
                {
                    home.files.bump();
                }
            });
        }

        for (file_id, file_size) in active_texts {
            if self.home.as_ref().is_some_and(|home| home.files.texts.remaining_slots() == 0) {
                break;
            }
            self.start_text_fetch(file_id, file_size, MAX_SNIPPET_BYTES);
        }
    }

    /// Handles a gateway event after `home.store.apply`, removing deleted or unreadable files from
    /// the viewer, the file browser, channel details, search results, and all caches, and updating
    /// renamed files in place.
    pub(crate) fn on_files_gateway_event(&mut self, event: &Event, prev_message_files: Option<(MessageId, Vec<FileId>)>) {
        match event {
            Event::MessagePosted { message, .. } => {
                if let Some(home) = &mut self.home {
                    home.files.record_message_origins(message);
                }
            }
            Event::MessageUpdated { message } => {
                let mut gone: Vec<FileId> = Vec::new();
                if let Some((msg_id, prev_ids)) = prev_message_files
                    && msg_id == message.id
                {
                    let current_ids: HashSet<FileId> =
                        if message.deleted { HashSet::new() } else { message_file_ids(message).into_iter().collect() };
                    for id in prev_ids {
                        if !current_ids.contains(&id) {
                            gone.push(id);
                        }
                    }
                }
                // Also check files recorded against this message via `files.list` / `origins` even
                // if the channel's timeline wasn't loaded in memory yet.
                if let Some(home) = &self.home {
                    let current_ids: HashSet<FileId> =
                        if message.deleted { HashSet::new() } else { message_file_ids(message).into_iter().collect() };
                    for (&fid, origins) in &home.files.origins {
                        if origins.iter().any(|o| o.message == message.id) && !current_ids.contains(&fid) && !gone.contains(&fid) {
                            gone.push(fid);
                        }
                    }
                }
                for file_id in gone {
                    let still_readable = self.home.as_ref().is_some_and(|home| file_still_in_store(home, file_id, None));
                    if !still_readable {
                        self.evict_lost_file(file_id, true);
                    }
                }
                if !message.deleted
                    && let Some(home) = &mut self.home
                    && !home.files.is_channel_lost(message.channel)
                {
                    home.files.record_message_origins(message);
                    for file in message.files.iter().chain(message.forwarded.iter().flat_map(|forward| &forward.files)) {
                        home.files.record_file(file.clone());
                        if let Some(viewer) = &mut home.files.viewer {
                            viewer.update_file(file);
                        }
                        self.file_browser.update_file(file);
                        for existing in &mut self.details.files.files {
                            if existing.id == file.id {
                                *existing = file.clone();
                            }
                        }
                    }
                }
            }
            Event::ChannelJoined { entry } => {
                if let Some(home) = &mut self.home
                    && home.store.channel(entry.channel.id).is_some()
                {
                    home.files.mark_channel_accessible(entry.channel.id);
                }
            }
            Event::ChannelUpdated { channel } => {
                if let Some(home) = &mut self.home
                    && home.store.channel(channel.id).is_some()
                {
                    home.files.mark_channel_accessible(channel.id);
                }
            }
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel } => {
                let channel = *channel;
                let still_visible = self.home.as_ref().is_some_and(|home| home.store.channel(channel).is_some());
                if !still_visible {
                    self.evict_lost_channel(channel);
                }
            }
            _ => {}
        }
    }

    /// Removes one deleted or unreadable `file_id` from the viewer, the file browser, details,
    /// search results, and all caches, cancelling any running UI or action download.
    pub(crate) fn evict_lost_file(&mut self, file_id: FileId, mark_deleted: bool) {
        let cancel_id = self.home.as_mut().and_then(|home| home.files.revoke_file(file_id, mark_deleted));
        if let Some(id) = cancel_id {
            self.backend.cancel_download(id);
        }
        let reason = if mark_deleted {
            crate::actions::ActionError::not_found("That file isn't available any more.")
        } else {
            crate::actions::ActionError::from(ApiError::forbidden("You no longer have access to that file."))
        };
        for transfer_id in self.actions.fail_file_downloads(file_id, reason) {
            self.backend.cancel_download(transfer_id);
        }
        self.file_browser.remove_file(file_id);
        self.details.files.files.retain(|f| f.id != file_id);
        self.search.files.hits.retain(|hit| hit.file.id != file_id);
    }

    /// Removes every file whose readable origins belonged only to `channel` when the reader leaves
    /// or loses access to `channel`, keeping files still readable through another channel, and
    /// invalidating any outstanding `files.list` request (reloading when the browser is open).
    fn evict_lost_channel(&mut self, channel: ChannelId) {
        let mut candidates: Vec<FileId> = Vec::new();
        let mut add_candidate = |id: FileId| {
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        };

        if let Some(home) = &mut self.home {
            home.files.mark_channel_lost(channel);
            for (&file_id, origins) in &mut home.files.origins {
                let had_channel = origins.iter().any(|o| o.channel == channel);
                origins.retain(|o| o.channel != channel);
                if had_channel {
                    add_candidate(file_id);
                }
            }
            if let Some(viewer) = &home.files.viewer {
                for item in &viewer.items {
                    if item.origin.is_some_and(|o| o.channel == channel) {
                        add_candidate(item.file.id);
                    }
                }
            }
            for hit in &home.later.sent_hits {
                if hit.channel.id == channel {
                    for id in message_file_ids(&hit.message) {
                        add_candidate(id);
                    }
                }
            }
            home.later.invalidate_sent_requests();
            home.later.sent_hits.retain(|hit| hit.channel.id != channel);
        }
        for item in &self.file_browser.items {
            if item.origin.is_some_and(|o| o.channel == channel) {
                add_candidate(item.file.id);
            }
        }
        if self.details.channel == Some(channel) {
            for file in &self.details.files.files {
                add_candidate(file.id);
            }
        }
        for hit in &self.search.files.hits {
            if hit.channel.id == channel {
                add_candidate(hit.file.id);
            }
        }
        for hit in &self.search.messages.hits {
            if hit.channel.id == channel {
                for id in message_file_ids(&hit.message) {
                    add_candidate(id);
                }
            }
        }
        self.search.files.hits.retain(|hit| hit.channel.id != channel);
        self.search.messages.hits.retain(|hit| hit.channel.id != channel);

        for file_id in candidates {
            let surviving = self
                .home
                .as_ref()
                .and_then(|home| home.files.surviving_origin(file_id, channel).or_else(|| store_origin_for(home, file_id, Some(channel))));
            let still_readable =
                surviving.is_some() || self.home.as_ref().is_some_and(|home| file_still_in_store(home, file_id, Some(channel)));
            if !still_readable {
                self.evict_lost_file(file_id, false);
            } else {
                // Keep the file and re-point any viewer or browser entry away from the lost channel.
                if let Some(home) = &mut self.home
                    && let Some(viewer) = &mut home.files.viewer
                {
                    for item in &mut viewer.items {
                        if item.file.id == file_id && item.origin.is_some_and(|o| o.channel == channel) {
                            item.origin = surviving;
                        }
                    }
                }
                for item in &mut self.file_browser.items {
                    if item.file.id == file_id && item.origin.is_some_and(|o| o.channel == channel) {
                        item.origin = surviving;
                    }
                }
            }
        }

        // Invalidate every in-flight `files.list` request (even when the filter is All channels)
        // so a late response from before access loss can never bring lost files back.
        self.file_browser.invalidate_requests();
        if self.file_browser.channel == Some(channel) {
            self.file_browser.channel = None;
        }
        if self.file_browser.open {
            self.dispatch_file_browser(false);
        }
    }

    /// Invalidates outstanding `files.list` requests after a same-workspace reload (`Update::Reload`
    /// or reconnect boot), drops filters pointing to removed channels or members, and reloads the
    /// open File browser or Details Files tab cleanly.
    pub(crate) fn on_workspace_reloaded_files(&mut self) {
        self.file_browser.invalidate_requests();
        self.file_browser.items.clear();
        self.file_browser.close_orphaned_menu();
        self.file_browser.next = None;
        self.file_browser.selected = None;
        self.file_browser.visible_range = None;
        self.file_browser.error = None;
        self.file_browser.more_error = None;
        if let Some(home) = &self.home {
            if let Some(ch) = self.file_browser.channel
                && home.store.channel(ch).is_none()
            {
                self.file_browser.channel = None;
            }
            if let Some(member) = self.file_browser.from
                && home.store.member(member).is_none()
            {
                self.file_browser.from = None;
            }
        }
        if self.file_browser.open {
            self.dispatch_file_browser(false);
        }
        if let Some(ch) = self.details.channel {
            if self.home.as_ref().is_some_and(|home| home.store.channel(ch).is_none()) {
                self.details.close();
            } else {
                self.details.files.asked += 1;
                self.details.files.loaded = false;
                self.details.files.busy = false;
                self.details.files.loading_more = false;
                self.details.files.files.clear();
                self.details.files.next = None;
                self.details.files.error = None;
                self.details.files.more_error = None;
                if self.details.tab == details::Tab::Files {
                    self.load_channel_files(ch, false);
                }
            }
        }
    }

    // File browser actions

    /// Opens the workspace File browser page, closing Search, Channel browser, and People directory.
    pub fn open_file_browser(&mut self, tx: &mut Tx) {
        if !self.leave_canvas_tx(Self::open_file_browser) {
            return;
        }
        if self.home.is_none() {
            return;
        }
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        self.directory.close();
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.later.schedule_menu = None;
            home.activity.close();
            home.threads_page.close();
        }
        if self.file_browser.return_focus.is_none() {
            self.file_browser.return_focus = self.default_return_focus();
        }
        self.workspace_settings = None;
        self.file_browser.open = true;
        self.file_browser.menu = None;
        self.file_browser.selected = None;
        self.dispatch_file_browser(false);
        tx.focus_when_shown(crate::pages::files::INPUT_KEY, false);
    }

    /// Closes the File browser page and restores keyboard focus.
    pub fn close_file_browser(&mut self, tx: &mut Tx) {
        let return_focus = self.file_browser.return_focus.take();
        self.file_browser.close();
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Schedules a debounced `files.list` call after typing in the File browser search box.
    pub fn file_browser_query_changed(&mut self) {
        let due = self.now.saturating_add(FILE_BROWSER_DEBOUNCE).unwrap_or(Timestamp::MAX);
        let debounce_gen = self.file_browser.debounce.schedule(due);
        let delay = std::time::Duration::from_millis(FILE_BROWSER_DEBOUNCE.as_millis().max(0) as u64);
        self.backend.delay(delay, move |app| app.run_debounced_file_browser(debounce_gen));
    }

    /// Shows files as a list or a grid. The caller's next [`App::changed`] loads the pictures that
    /// come into view.
    pub fn set_file_browser_layout(&mut self, layout: FileBrowserLayout) {
        if self.file_browser.layout != layout {
            self.file_browser.layout = layout;
            // The old range counted rows of the other layout. The next frame reports the new one.
            self.file_browser.visible_range = None;
            self.request_file_previews();
        }
    }

    /// Opens the menu of actions for `file` where a right-click landed, or beside the file when `at`
    /// is `None`, and selects that file.
    pub fn open_file_browser_item_menu(&mut self, file: FileId, at: Option<[f32; 2]>) {
        self.file_browser.selected = Some(file);
        self.file_browser.menu = Some(FileBrowserMenu::File { file, at });
    }

    /// Fires a debounced File browser refresh when `debounce_gen` is still current.
    pub(crate) fn run_debounced_file_browser(&mut self, debounce_gen: u64) {
        if !self.file_browser.open || !self.file_browser.debounce.take(debounce_gen) {
            return;
        }
        self.dispatch_file_browser(false);
    }

    /// Flushes any File browser debounce due at `now` from [`App::tick`].
    pub(crate) fn flush_due_file_browser_debounce(&mut self, now: Timestamp) {
        if self.file_browser.open && self.file_browser.debounce.take_due(now) {
            self.dispatch_file_browser(false);
        }
    }

    /// Runs a fresh File browser query immediately (on Enter or filter change).
    pub fn submit_file_browser(&mut self) {
        self.file_browser.debounce.cancel();
        self.dispatch_file_browser(false);
    }

    /// Updates the File browser's file-kind filter and reloads from page 1.
    pub fn set_file_browser_kind(&mut self, kind: Option<FileKind>) {
        if self.file_browser.kind != kind {
            self.file_browser.kind = kind;
            self.submit_file_browser();
        }
    }

    /// Updates the File browser's channel filter and reloads from page 1.
    pub fn set_file_browser_channel(&mut self, channel: Option<ChannelId>) {
        self.file_browser.menu = None;
        if self.file_browser.channel != channel {
            self.file_browser.channel = channel;
            self.submit_file_browser();
        }
    }

    /// Updates the File browser's person (uploader) filter and reloads from page 1.
    pub fn set_file_browser_from(&mut self, from: Option<MemberId>) {
        self.file_browser.menu = None;
        if self.file_browser.from != from {
            self.file_browser.from = from;
            self.submit_file_browser();
        }
    }

    /// Clears all File browser search text and filters and reloads.
    pub fn clear_file_browser_filters(&mut self) {
        self.file_browser.query = TextEdit::default();
        self.file_browser.kind = None;
        self.file_browser.channel = None;
        self.file_browser.from = None;
        self.file_browser.menu = None;
        self.submit_file_browser();
    }

    /// Loads the next page of files when scrolling near the end of the File browser.
    pub fn load_more_file_browser(&mut self) {
        if !self.file_browser.open
            || self.file_browser.loading
            || self.file_browser.loading_more
            || self.file_browser.more_error.is_some()
            || self.file_browser.next.is_none()
        {
            return;
        }
        self.dispatch_file_browser(true);
    }

    /// Retries loading the next page of files after a pagination error.
    pub fn retry_more_file_browser(&mut self) {
        self.file_browser.more_error = None;
        self.load_more_file_browser();
    }

    /// Sends `files.list` for either a fresh query (`more == false`) or the next cursor page
    /// (`more == true`), stamping [`FileBrowserState::request_gen`] so stale answers are dropped.
    pub(crate) fn dispatch_file_browser(&mut self, more: bool) {
        if self.home.is_none() || !self.file_browser.open {
            return;
        }
        let after = if more {
            let Some(cursor) = self.file_browser.next else { return };
            Some(cursor)
        } else {
            self.file_browser.request_gen = self.file_browser.request_gen.wrapping_add(1);
            None
        };
        let generation = self.file_browser.request_gen;
        let trimmed = self.file_browser.query.text.trim().to_owned();
        let query = (!trimmed.is_empty()).then_some(trimmed.clone());
        let request =
            ListFiles { channel: self.file_browser.channel, from: self.file_browser.from, kind: self.file_browser.kind, query, after };
        if more {
            self.file_browser.loading_more = true;
            self.file_browser.more_error = None;
        } else {
            self.file_browser.submitted_query = trimmed;
            self.file_browser.visible_range = None;
            self.file_browser.loading = true;
            self.file_browser.loading_more = false;
            self.file_browser.error = None;
            self.file_browser.more_error = None;
        }

        crate::actions::files::dispatch_list(
            self,
            request,
            move |app| app.file_browser.open && app.file_browser.request_gen == generation,
            move |app, answer| {
                if !app.file_browser.open || app.file_browser.request_gen != generation {
                    return;
                }
                if more {
                    app.file_browser.loading_more = false;
                } else {
                    app.file_browser.loading = false;
                }
                match answer {
                    Ok(page) => {
                        let share_map: HashMap<FileId, FileOrigin> =
                            page.shares.iter().map(|s| (s.file, FileOrigin::from_share(s))).collect();
                        let mut incoming = Vec::with_capacity(page.files.len());
                        for file in page.files {
                            if app.home.as_ref().is_some_and(|h| h.files.is_deleted(file.id)) {
                                continue;
                            }
                            let origin =
                                share_map.get(&file.id).copied().or_else(|| app.home.as_ref().and_then(|h| h.files.origin_for(file.id)));
                            // Drop files whose share channel was already lost in this session.
                            if let Some(orig) = origin
                                && app.home.as_ref().is_some_and(|h| h.files.is_channel_lost(orig.channel))
                            {
                                continue;
                            }
                            incoming.push(BrowserFile { file, origin });
                        }
                        if more {
                            for item in incoming {
                                if app.file_browser.items.iter().all(|old| old.file.id != item.file.id) {
                                    app.file_browser.items.push(item);
                                }
                            }
                        } else {
                            app.file_browser.items = incoming;
                            app.file_browser.close_orphaned_menu();
                        }
                        app.file_browser.next = page.next;
                        app.file_browser.error = None;
                        app.file_browser.more_error = None;
                    }
                    Err(error) => {
                        if more {
                            app.file_browser.more_error = Some(error.message);
                        } else {
                            app.file_browser.items.clear();
                            app.file_browser.close_orphaned_menu();
                            app.file_browser.next = None;
                            app.file_browser.error = Some(error.message);
                        }
                    }
                }
            },
        );
    }
}

/// Deterministic illustration styles for demo file previews and viewer snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoFileArt {
    /// Warm architectural alpine sunset landscape (4:3 photo).
    AlpineDusk,
    /// Clean hardware PCB / workbench schematic (16:9 wide).
    BoardLayout,
    /// Crisp UI dashboard mockup (4:3 product screenshot).
    InterfaceMock,
    /// Calm portrait botanical / studio study (3:4 vertical photo).
    StudioPortrait,
}

/// Generates a crisp, deterministic [`Pixels`] image for demo scenes and tests without network I/O.
#[must_use]
pub fn demo_file_image(kind: DemoFileArt) -> Pixels {
    let (w, h): (u32, u32) = match kind {
        DemoFileArt::AlpineDusk => (640, 480),
        DemoFileArt::BoardLayout => (720, 405),
        DemoFileArt::InterfaceMock => (640, 480),
        DemoFileArt::StudioPortrait => (450, 600),
    };
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let ty = y as f32 / (h - 1) as f32;
        for x in 0..w {
            let tx = x as f32 / (w - 1) as f32;
            let rgb = match kind {
                DemoFileArt::AlpineDusk => {
                    let mut c = blend([238, 178, 134], [62, 54, 82], ty);
                    let sun = ((x as f32 - w as f32 * 0.72).hypot(y as f32 - h as f32 * 0.28) - 48.0) / 2.0;
                    c = blend(c, [252, 232, 194], (1.0 - sun.clamp(0.0, 1.0)) * 0.9);
                    let m1 = 0.56 + 0.10 * (tx * 6.0).sin() + 0.05 * (tx * 13.0).cos();
                    if ty > m1 {
                        c = blend(c, [120, 76, 86], ((ty - m1) * h as f32 / 2.0).clamp(0.0, 1.0));
                    }
                    let m2 = 0.72 + 0.07 * (tx * 4.2 + 1.1).sin();
                    if ty > m2 {
                        c = blend(c, [42, 34, 52], ((ty - m2) * h as f32 / 2.0).clamp(0.0, 1.0));
                    }
                    c
                }
                DemoFileArt::BoardLayout => {
                    let mut c = blend([24, 52, 46], [16, 36, 32], ty);
                    // Subtle PCB grid traces and copper pads.
                    if x % 36 < 2 || y % 36 < 2 {
                        c = blend(c, [44, 96, 82], 0.35);
                    }
                    if (y > h / 3 && y < h / 3 + 6 && x > 60 && x < w - 80)
                        || (y > h * 2 / 3 && y < h * 2 / 3 + 6 && x > 110 && x < w - 120)
                    {
                        c = [210, 148, 86];
                    }
                    let chip = x > w * 3 / 8 && x < w * 5 / 8 && y > h / 4 && y < h * 3 / 4;
                    if chip {
                        c = [36, 40, 46];
                        if (x - w * 3 / 8) < 6 || (w * 5 / 8 - x) < 6 {
                            c = [194, 162, 118];
                        }
                    }
                    c
                }
                DemoFileArt::InterfaceMock => {
                    let mut c = blend([242, 244, 248], [228, 232, 240], ty);
                    if y < 56 {
                        c = [44, 52, 68];
                    } else if x < 140 {
                        c = [234, 238, 245];
                    } else if x > 170 && x < w - 36 && y > 84 && y < 220 {
                        c = [255, 255, 255];
                        if y > 170 && y < 196 && x > 194 && x < 340 {
                            c = [196, 108, 62];
                        }
                    } else if x > 170 && x < w - 36 && y > 244 && y < h - 36 {
                        c = [250, 251, 253];
                        if y > 276 && y < 390 && x > 200 && x < 248 {
                            c = [78, 128, 176];
                        } else if y > 310 && y < 390 && x > 268 && x < 316 {
                            c = [110, 162, 148];
                        } else if y > 264 && y < 390 && x > 336 && x < 384 {
                            c = [196, 108, 62];
                        }
                    }
                    c
                }
                DemoFileArt::StudioPortrait => {
                    let mut c = blend([214, 204, 192], [148, 134, 122], ty);
                    let arch_x = (tx - 0.5) * 2.2;
                    let arch_y = ty - 0.16;
                    if arch_y > 0.0 && (arch_x * arch_x + (arch_y.min(0.28) - 0.28).powi(2) * 3.0) < 0.72 {
                        c = blend(c, [72, 92, 86], 0.85);
                    }
                    let orb = ((x as f32 - w as f32 * 0.5).hypot(y as f32 - h as f32 * 0.44) - 66.0) / 2.0;
                    c = blend(c, [232, 168, 118], (1.0 - orb.clamp(0.0, 1.0)) * 0.92);
                    c
                }
            };
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    Pixels::from_rgba(w, h, rgba)
}

/// Blends two RGB colours by factor `t` in `[0.0, 1.0]`.
fn blend(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let lerp = |u: u8, v: u8| (f32::from(u) + (f32::from(v) - f32::from(u)) * t).round().clamp(0.0, 255.0) as u8;
    [lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2])]
}

#[cfg(test)]
mod tests {
    //! Unit tests for bounded image/text caches, revocation, text decoding, and executable safety.

    use super::*;
    use rivet_core::samples;

    /// Evicting settled entries past count or byte limits never drops an active in-flight fetch.
    #[test]
    fn image_cache_enforces_count_and_byte_limits_without_evicting_in_flight() {
        let mut cache = BoundedImageCache::new(4, 64, 2);
        let active = FileId::new();
        let active_token = cache.begin_load(active).expect("slot available");

        // Each 2x2 RGBA image is 16 bytes -> 4 images = 64 bytes; inserting 6 forces eviction.
        let mut ids = Vec::new();
        for _ in 0..6 {
            let id = FileId::new();
            cache.seed_ready(id, Pixels::from_rgba(2, 2, vec![255; 16]));
            ids.push(id);
        }
        assert!(cache.len() <= 4);
        assert!(cache.total_bytes() <= 64);
        assert!(cache.state(ids[0]).is_none());
        assert!(cache.state(ids[5]).is_some());
        // Active in-flight fetch was never evicted.
        assert!(matches!(cache.state(active), Some(FileImageState::Loading)));
        assert_eq!(cache.in_flight_count(), 1);
        assert!(cache.finish_load(active, active_token, Ok(Pixels::from_rgba(2, 2, vec![1; 16]))));
        assert!(cache.total_bytes() <= 64);
    }

    /// Evicting a file while a fetch is in flight causes its late answer to be discarded.
    #[test]
    fn revoked_file_discards_stale_in_flight_answers() {
        let mut images = BoundedImageCache::new(8, 1024, 4);
        let id = FileId::new();
        let token = images.begin_load(id).expect("started");
        assert!(images.evict(id));
        assert!(!images.finish_load(id, token, Ok(Pixels::from_rgba(2, 2, vec![255; 16]))));
        assert!(images.state(id).is_none());

        let mut texts = TextCache::new(8, 1024, 4);
        let text_token = texts.begin_load(id, MAX_SNIPPET_BYTES).expect("started");
        assert!(texts.evict(id));
        assert!(!texts.finish_load(
            id,
            text_token,
            Ok(TextContent { text: "secret".into(), truncated: false, limit_bytes: MAX_SNIPPET_BYTES }),
        ));
        assert!(texts.state(id).is_none());
    }

    /// Text cache enforces byte and entry limits without dropping in-flight reads, and upgrades
    /// truncated snippets when the viewer requests a larger cap.
    #[test]
    fn text_cache_bounds_memory_and_upgrades_truncated_snippets() {
        let mut cache = TextCache::new(4, 32, 2);
        let active = FileId::new();
        let _active_tok = cache.begin_load(active, MAX_SNIPPET_BYTES).expect("in flight");

        for _ in 0..5 {
            let id = FileId::new();
            cache.seed_ready(id, TextContent { text: "0123456789abcdef".into(), truncated: false, limit_bytes: MAX_SNIPPET_BYTES });
        }
        assert!(cache.len() <= 2);
        assert!(cache.total_bytes() <= 32);
        assert_eq!(cache.in_flight_count(), 1);

        let snippet_id = FileId::new();
        cache.seed_ready(snippet_id, TextContent { text: "short".into(), truncated: true, limit_bytes: MAX_SNIPPET_BYTES });
        // Same small limit does not re-fetch, but viewer limit starts an upgrade fetch.
        assert!(cache.begin_load(snippet_id, MAX_SNIPPET_BYTES).is_none());
        assert!(cache.begin_load(snippet_id, MAX_VIEWER_TEXT_BYTES).is_some());
    }

    /// `can_open_externally` refuses executables, scripts, HTML, SVG, macro docs, and octet-stream,
    /// while allowing safe images, video, audio, PDFs, and plain documents.
    #[test]
    fn can_open_externally_blocks_runnable_types() {
        let mut f = samples::file();
        for (name, mime, expected) in [
            ("photo.png", "image/png", true),
            ("clip.mp4", "video/mp4", true),
            ("voice.mp3", "audio/mpeg", true),
            ("report.pdf", "application/pdf", true),
            ("notes.txt", "text/plain", true),
            ("deck.pptx", "application/zip", true),
            ("run.sh", "text/plain", false),
            ("setup.exe", "application/x-dosexec", false),
            ("invoice.pdf.exe", "application/x-dosexec", false),
            ("installer.dmg", "application/octet-stream", false),
            ("script.py", "text/plain", false),
            ("payload.js", "text/javascript", false),
            ("page.html", "text/html", false),
            ("vector.svg", "image/svg+xml", false),
            ("macros.xlsm", "application/zip", false),
            ("launcher.desktop", "text/plain", false),
            ("app.jar", "application/zip", false),
            ("mystery.bin", "application/octet-stream", false),
            ("fake.png", "application/x-executable", false),
        ] {
            f.name = name.into();
            f.media_type = mime.into();
            assert_eq!(can_open_externally(&f), expected, "name={name} mime={mime}");
        }
    }

    /// `decode_text_bytes` trims trailing incomplete UTF-8 characters from range cuts and rejects
    /// binary bytes containing NUL.
    #[test]
    fn decode_text_bytes_handles_utf8_range_boundaries_and_binary() {
        let full = "hello 🎉 world";
        // Cut right inside the 4-byte emoji sequence.
        let cut = &full.as_bytes()[..8];
        let decoded = decode_text_bytes(cut, full.len() as i64, 8).expect("valid prefix");
        assert_eq!(decoded.text, "hello ");
        assert!(decoded.truncated);

        assert!(decode_text_bytes(b"abc\0def", 7, 16).is_err());
    }
}
