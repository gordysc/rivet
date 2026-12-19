//! Composer file attachments: staging, validation, streaming uploads, previews, and send waiting.
//!
//! Files staged in a channel or thread draft stay in memory for the current run and are kept per
//! [`Place`]. Unsent staged files are intentionally not persisted in `SavedState` and are forgotten
//! if the app restarts. File paths and filenames are never written to logs.

use std::collections::HashMap;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rivet_client::upload::{UploadProgress, UploadSource};
use rivet_core::file::{File, FileKind, MAX_PER_MESSAGE, Rename, clean_name};
use rivet_core::{ApiError, ChannelId, FileId};
use rune::{ClipboardContent, ClipboardImage, FileDialogFilesResult, FileDialogOptions, ImageLimits, Pixels, TextEdit, Tx};
use uuid::Uuid;

use crate::app::{App, Place};
use crate::pages::composer;

/// Longest pixel side for decoded composer image previews (64 pt at 2× display scale).
const PREVIEW_MAX_SIDE: u32 = 128;
/// Largest encoded image file read into memory to build a local preview thumbnail (25 MiB).
const MAX_PREVIEW_INPUT_BYTES: u64 = 25 * 1024 * 1024;
/// Largest source image side accepted for local preview decoding, blocking decompression bombs.
const MAX_PREVIEW_SOURCE_SIDE: u32 = 16_384;
/// Largest total source pixel count accepted for local preview decoding (64 MP).
const MAX_PREVIEW_SOURCE_PIXELS: u64 = 64 * 1024 * 1024;
/// Largest intermediate pixel buffer allocated during local preview decoding (64 MiB).
const MAX_PREVIEW_SOURCE_ALLOC: u64 = 64 * 1024 * 1024;
/// Largest output pixel buffer allocated for one scaled preview thumbnail (4 MiB).
const MAX_PREVIEW_OUTPUT_ALLOC: u64 = 4 * 1024 * 1024;

/// Upload lifecycle of one file staged in a composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadState {
    /// Streaming bytes to the server.
    Uploading {
        /// Bytes handed to the upload stream so far.
        sent: u64,
        /// Total bytes expected from the source.
        total: u64,
    },
    /// Uploaded to the server and ready to share in a message.
    Ready(File),
    /// Upload failed and can be retried or removed.
    Failed(String),
}

impl UploadState {
    /// Progress fraction in `0.0..=1.0` while uploading, or `None` when not uploading.
    #[must_use]
    pub fn fraction(&self) -> Option<f32> {
        let Self::Uploading { sent, total } = *self else { return None };
        if total == 0 {
            return Some(0.0);
        }
        Some((sent as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// One file staged in a channel or thread composer before sending.
///
/// Custom `Debug` omits the filename and upload path so neither reaches a log.
pub struct Attachment {
    /// Local identifier unique within the open workspace session.
    pub id: u64,
    /// Display name shown on the tile and sent to the server.
    pub name: String,
    /// Size of the file in bytes.
    pub size: u64,
    /// Coarse file category for choosing the fallback icon and preview decoding.
    pub kind: FileKind,
    /// Where bytes are read from on upload and retry.
    pub source: UploadSource,
    /// Current upload state.
    pub state: UploadState,
    /// Decoded small thumbnail preview for raster images, once ready.
    pub preview: Option<Pixels>,
    /// Whether a `files.rename` request is currently in flight for this attachment.
    pub renaming: bool,
    /// `true` when the user renamed this file while its upload was still running.
    needs_rename: bool,
}

// Custom `Debug` omits `name` and `source` path so file names and paths never reach logs.
impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("id", &self.id)
            .field("size", &self.size)
            .field("kind", &self.kind)
            .field("source", &self.source)
            .field("state", &self.state)
            .field("has_preview", &self.preview.is_some())
            .field("renaming", &self.renaming)
            .finish_non_exhaustive()
    }
}

impl Attachment {
    /// Builds a staged attachment with synthetic bytes for demo scenes and snapshots.
    #[must_use]
    pub fn demo(id: u64, name: impl Into<String>, size: u64, kind: FileKind, state: UploadState, preview: Option<Pixels>) -> Self {
        Self {
            id,
            name: name.into(),
            size,
            kind,
            source: UploadSource::Bytes(Arc::from(&[][..])),
            state,
            preview,
            renaming: false,
            needs_rename: false,
        }
    }
}

/// Inline rename state for one staged attachment tile.
#[derive(Clone, Debug)]
pub struct Renaming {
    /// Conversation holding the attachment being renamed.
    pub place: Place,
    /// Local identifier of the attachment being renamed.
    pub id: u64,
    /// Editable filename field.
    pub edit: TextEdit,
    /// Validation message shown when the entered name is empty or too long.
    pub error: Option<String>,
}

/// Staged attachments and send-wait status for one channel or thread draft.
#[derive(Debug, Default)]
pub struct DraftAttachments {
    /// Staged files in display and message-attachment order.
    pub items: Vec<Attachment>,
    /// How many batches of chosen files are still being read from disk, before they become items.
    checking: usize,
    /// `true` when the user pressed Send while file checks, uploads or renames were still running.
    pub waiting_to_send: bool,
    /// Discrete screen-reader status announcement updated only on state milestones, never on
    /// per-chunk progress ticks.
    pub announcement: String,
}

impl DraftAttachments {
    /// Whether chosen files are still being checked, or any attachment is uploading or being renamed.
    #[must_use]
    pub fn has_in_flight(&self) -> bool {
        self.checking > 0 || self.items.iter().any(|item| matches!(item.state, UploadState::Uploading { .. }) || item.renaming)
    }

    /// Whether any attachment failed to upload.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.items.iter().any(|item| matches!(item.state, UploadState::Failed(_)))
    }

    /// Whether every chosen file is checked and uploaded, and no rename is in flight.
    #[must_use]
    pub fn all_ready(&self) -> bool {
        self.checking == 0 && self.items.iter().all(|item| matches!(item.state, UploadState::Ready(_)) && !item.renaming)
    }
}

/// Workspace-scoped attachment state held on [`crate::app::Home`].
///
/// Unsent staged files stay with each channel or thread draft while the app is open, and are
/// forgotten after a restart.
#[derive(Debug, Default)]
pub struct AttachState {
    /// Staged files keyed by channel or thread [`Place`].
    pub drafts: HashMap<Place, DraftAttachments>,
    /// Conversation currently highlighted as an active external file-drop target.
    pub drop_hover: Option<Place>,
    /// Active inline rename input on one attachment tile, if any.
    pub renaming: Option<Renaming>,
    /// Uploaded files attached to optimistic sends still waiting for confirmation or retry,
    /// keyed by client nonce.
    pub pending_files: HashMap<Uuid, Vec<File>>,
    /// Next local identifier assigned to a staged [`Attachment`].
    next_id: u64,
    /// Counter used to name pasted clipboard images uniquely within a session.
    next_paste: u64,
}

impl AttachState {
    /// Allocates a fresh local attachment identifier.
    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Returns the staged draft attachments for `place`, if any.
    #[must_use]
    pub fn draft(&self, place: Place) -> Option<&DraftAttachments> {
        self.drafts.get(&place)
    }

    /// Returns the staged files for `place`, or an empty slice when none are attached.
    #[must_use]
    pub fn items(&self, place: Place) -> &[Attachment] {
        self.drafts.get(&place).map_or(&[], |draft| draft.items.as_slice())
    }

    /// Whether `place` has at least one staged file, or files that are still being checked.
    #[must_use]
    pub fn has_files(&self, place: Place) -> bool {
        self.drafts.get(&place).is_some_and(|draft| !draft.items.is_empty() || draft.checking > 0)
    }

    /// Whether `channel` or any thread in it holds unsent staged files.
    #[must_use]
    pub fn has_draft(&self, channel: ChannelId) -> bool {
        self.drafts.iter().any(|(place, draft)| place.channel == channel && !draft.items.is_empty())
    }

    /// Whether `place` is waiting for uploads or renames to finish before sending.
    #[must_use]
    pub fn is_waiting(&self, place: Place) -> bool {
        self.drafts.get(&place).is_some_and(|draft| draft.waiting_to_send)
    }

    /// Records the confirmed [`File`] entries attached to an optimistic send identified by `nonce`.
    pub fn record_pending(&mut self, nonce: Uuid, files: Vec<File>) {
        if !files.is_empty() {
            self.pending_files.insert(nonce, files);
        }
    }

    /// Returns the attached files for a pending or failed optimistic send, if any.
    #[must_use]
    pub fn pending_files(&self, nonce: Uuid) -> &[File] {
        self.pending_files.get(&nonce).map_or(&[], Vec::as_slice)
    }

    /// Returns the attached [`FileId`]s for retrying a failed optimistic send in original tile order.
    #[must_use]
    pub fn pending_file_ids(&self, nonce: Uuid) -> Vec<FileId> {
        self.pending_files.get(&nonce).map(|files| files.iter().map(|file| file.id).collect()).unwrap_or_default()
    }

    /// Removes stored pending files once a message is confirmed or discarded.
    pub fn finish_pending(&mut self, nonce: Uuid) {
        self.pending_files.remove(&nonce);
    }

    /// Drops staged drafts for `channel` (returning their attachment IDs so running uploads can be
    /// cancelled) and clears any rename or drop highlight in that channel.
    pub fn drop_channel(&mut self, channel: ChannelId) -> Vec<u64> {
        let mut ids = Vec::new();
        self.drafts.retain(|place, draft| {
            if place.channel == channel {
                ids.extend(draft.items.iter().map(|item| item.id));
                false
            } else {
                true
            }
        });
        if self.drop_hover.is_some_and(|place| place.channel == channel) {
            self.drop_hover = None;
        }
        if self.renaming.as_ref().is_some_and(|r| r.place.channel == channel) {
            self.renaming = None;
        }
        ids
    }

    /// Inserts a pre-built attachment directly into `place` for deterministic demo scenes and tests.
    pub fn push_demo(&mut self, place: Place, attachment: Attachment) {
        self.next_id = self.next_id.max(attachment.id);
        self.drafts.entry(place).or_default().items.push(attachment);
    }

    /// Looks up a mutable attachment by `(place, id)`.
    fn item_mut(&mut self, place: Place, id: u64) -> Option<&mut Attachment> {
        self.drafts.get_mut(&place)?.items.iter_mut().find(|item| item.id == id)
    }

    /// Allocates a unique default filename for a pasted clipboard image in `place`.
    fn next_pasted_image_name(&mut self, place: Place) -> String {
        let taken = |candidate: &str| self.drafts.get(&place).is_some_and(|draft| draft.items.iter().any(|item| item.name == candidate));
        if self.next_paste == 0 && !taken("image.png") {
            self.next_paste = 1;
            return "image.png".to_owned();
        }
        loop {
            self.next_paste += 1;
            let candidate = format!("image-{}.png", self.next_paste);
            if !taken(&candidate) {
                return candidate;
            }
        }
    }
}

/// Stable element key for the inline rename field of attachment `id`.
#[must_use]
pub fn rename_input_key(id: u64) -> String {
    format!("attach-rename-input-{id}")
}

/// Formats `bytes` into a short human-readable size using binary units (`B`, `KB`, `MB`, `GB`),
/// matching the server's limit wording.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;

    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format_unit(bytes, KB, "KB")
    } else if bytes < GB {
        format_unit(bytes, MB, "MB")
    } else {
        format_unit(bytes, GB, "GB")
    }
}

/// Formats `bytes / unit` cleanly, omitting `.0` when `bytes` is an exact multiple or >= 10 units.
fn format_unit(bytes: u64, unit: u64, suffix: &str) -> String {
    let whole = bytes / unit;
    let remainder = bytes % unit;
    if remainder == 0 || whole >= 100 {
        format!("{whole} {suffix}")
    } else {
        let tenths = ((u128::from(remainder) * 10) / u128::from(unit)) as u64;
        if tenths == 0 { format!("{whole} {suffix}") } else { format!("{whole}.{tenths} {suffix}") }
    }
}

/// User-facing refusal when a file exceeds `limit` bytes.
#[must_use]
pub fn too_large_message(limit: u64) -> String {
    format!("That file is too large. The limit is {}.", format_bytes(limit))
}

/// Result of inspecting one local path off the UI thread.
enum InspectedPath {
    /// A readable regular file ready to stage and upload.
    File {
        /// Path on disk.
        path: PathBuf,
        /// Cleaned display filename.
        name: String,
        /// File size in bytes.
        size: u64,
        /// Guessed file kind for icon choice and preview decoding.
        kind: FileKind,
    },
    /// A directory, which Rivet refuses to attach.
    Folder,
    /// Missing or unreadable path.
    Unreadable,
}

/// Inspects `path` on a blocking worker thread: rejects folders, reads size, verifies readability,
/// and sniffs the leading 16 bytes to recognise raster images without reading the whole file.
fn inspect_path(path: PathBuf) -> InspectedPath {
    let Ok(meta) = std::fs::metadata(&path) else {
        return InspectedPath::Unreadable;
    };
    if meta.is_dir() {
        return InspectedPath::Folder;
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return InspectedPath::Unreadable;
    };
    let mut head = [0u8; 16];
    let read = file.read(&mut head).unwrap_or(0);
    let raw_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let name = clean_name(raw_name).unwrap_or_else(|_| "file".to_owned());
    let kind = guess_kind(&path, &head[..read]);
    InspectedPath::File { path, name, size: meta.len(), kind }
}

/// Guesses [`FileKind`] from leading magic bytes first, then file extension.
fn guess_kind(path: &Path, head: &[u8]) -> FileKind {
    if is_raster_magic(head) {
        return FileKind::Image;
    }
    if head.starts_with(b"%PDF-") {
        return FileKind::Pdf;
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico") => FileKind::Image,
        Some("mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v") => FileKind::Video,
        Some("mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" | "opus") => FileKind::Audio,
        Some("pdf") => FileKind::Pdf,
        Some(
            "txt" | "md" | "markdown" | "json" | "toml" | "yaml" | "yml" | "xml" | "csv" | "log" | "rs" | "ts" | "tsx" | "js" | "jsx"
            | "py" | "go" | "c" | "h" | "cpp" | "java" | "sh" | "sql" | "html" | "css",
        ) => FileKind::Text,
        _ => FileKind::Other,
    }
}

/// Returns `true` when `head` begins with the magic bytes of a supported raster image container.
fn is_raster_magic(head: &[u8]) -> bool {
    head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(&[0xFF, 0xD8, 0xFF])
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || (head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP")
        || head.starts_with(b"BM")
}

/// Decodes a bounded thumbnail preview `(width, height, rgba)` off the UI thread.
///
/// Returns `None` when the file exceeds [`MAX_PREVIEW_INPUT_BYTES`], exceeds the source dimension
/// or allocation caps, or is not a valid raster image.
fn decode_preview(source: UploadSource) -> Option<(u32, u32, Vec<u8>)> {
    let bytes: Vec<u8> = match source {
        UploadSource::Path(path) => {
            let file = std::fs::File::open(path).ok()?;
            let mut buf = Vec::new();
            let read = file.take(MAX_PREVIEW_INPUT_BYTES + 1).read_to_end(&mut buf).ok()?;
            if u64::try_from(read).unwrap_or(u64::MAX) > MAX_PREVIEW_INPUT_BYTES {
                return None;
            }
            buf
        }
        UploadSource::Bytes(bytes) => {
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_PREVIEW_INPUT_BYTES {
                return None;
            }
            bytes.to_vec()
        }
    };
    let limits = ImageLimits::new()
        .with_max_side(PREVIEW_MAX_SIDE)
        .with_max_alloc(MAX_PREVIEW_OUTPUT_ALLOC)
        .with_max_source_side(MAX_PREVIEW_SOURCE_SIDE)
        .with_max_source_pixels(MAX_PREVIEW_SOURCE_PIXELS)
        .with_max_source_alloc(MAX_PREVIEW_SOURCE_ALLOC)
        .with_first_frame_only(true);
    rune::raster_rgba_contain(&bytes, PREVIEW_MAX_SIDE, PREVIEW_MAX_SIDE, limits).ok()
}

/// Builds a [`Pixels`] swatch from a solid colour with a soft stripe, for deterministic demo scenes.
#[must_use]
pub fn demo_preview_pixels(primary: [u8; 3], accent: [u8; 3]) -> Pixels {
    const SIDE: u32 = 64;
    let mut rgba = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let band = (x + y) / 16 % 2 == 0;
            let rgb = if band { primary } else { accent };
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    Pixels::from_rgba(SIDE, SIDE, rgba)
}

/// Attachment actions on [`App`].
impl App {
    /// Returns the conversation composer that should receive a global attach shortcut or
    /// unfocused paste: the thread when focused or replacing the channel, else the open channel.
    /// Returns `None` when signed out, in no channel, or while inline-editing an existing message.
    #[must_use]
    pub fn active_attach_place(&self) -> Option<Place> {
        let home = self.home.as_ref()?;
        if home.editing.is_some() {
            return None;
        }
        if let Some(thread_place) = home.thread.as_ref().and_then(|t| t.place()) {
            let thread_focused = home.drafts.get(&thread_place).is_some_and(|edit| edit.focused)
                || home.attach.renaming.as_ref().is_some_and(|r| r.place == thread_place);
            if thread_focused || self.thread_hides_channel(self.window_width) {
                return Some(thread_place);
            }
        }
        home.transcript.place()
    }

    /// Opens the system file dialog to attach one or more files to `place`.
    ///
    /// On Linux this uses the XDG desktop portal FileChooser via Rune's `native-file-dialog`;
    /// on macOS AppKit `NSOpenPanel`; on Windows Win32 `IFileOpenDialog`.
    pub fn choose_files(&mut self, place: Place, tx: &mut Tx) {
        if !self.channel_allows_attachments(place) {
            return;
        }
        let options = FileDialogOptions { title: "Attach files".into(), ..FileDialogOptions::default() };
        tx.open_files(options, move |s: &mut App, result, _| s.files_chosen(place, result));
    }

    /// Opens the system file dialog for the currently active channel or thread composer.
    pub fn choose_files_for_active(&mut self, tx: &mut Tx) {
        if let Some(place) = self.active_attach_place() {
            self.choose_files(place, tx);
        }
    }

    /// Handles the answer from Rune's system file dialog for `place`.
    pub fn files_chosen(&mut self, place: Place, result: FileDialogFilesResult) {
        match result {
            Ok(Some(paths)) => self.attach_paths(place, &paths),
            Ok(None) => {}
            Err(_) => self.toast_error("Couldn't open the file dialog."),
        }
    }

    /// Updates which conversation pane shows the external file-drop highlight.
    ///
    /// Ignores drags while an existing message is being edited inline or a modal dialog is open.
    pub fn set_drop_hover(&mut self, place: Place, over: bool) {
        if over && self.has_blocking_dialog() {
            if let Some(home) = &mut self.home {
                home.attach.drop_hover = None;
            }
            return;
        }
        let Some(home) = &mut self.home else { return };
        if over {
            let archived = home.store.channel(place.channel).is_none_or(|entry| entry.channel.archived);
            if !archived && home.editing.is_none() {
                home.attach.drop_hover = Some(place);
            }
        } else if home.attach.drop_hover == Some(place) {
            home.attach.drop_hover = None;
        }
    }

    /// Inspects `paths` off the UI thread and stages every valid file into `place`'s composer.
    pub fn attach_paths(&mut self, place: Place, paths: &[PathBuf]) {
        if let Some(home) = &mut self.home
            && home.attach.drop_hover == Some(place)
        {
            home.attach.drop_hover = None;
        }
        if paths.is_empty() || !self.channel_allows_attachments(place) {
            return;
        }
        if let Some(home) = &mut self.home {
            // Reading the files can take a while on a slow drive. Send waits for this count.
            home.attach.drafts.entry(place).or_default().checking += 1;
        }
        let owned: Vec<PathBuf> = paths.to_vec();
        self.backend.background(
            move || owned.into_iter().map(inspect_path).collect::<Vec<_>>(),
            move |app, inspected| app.finish_inspect_paths(place, inspected),
        );
    }

    /// Stages a pasted clipboard image into `place`'s composer and starts its upload and preview.
    pub fn attach_pasted_image(&mut self, place: Place, image: &ClipboardImage) {
        if !self.channel_allows_attachments(place) {
            return;
        }
        let bytes: Arc<[u8]> = Arc::from(image.png());
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if let Some(limit) = self.home.as_ref().and_then(|home| home.store.max_file_bytes())
            && size > limit
        {
            self.toast_error(too_large_message(limit));
            return;
        }
        let Some(home) = &mut self.home else { return };
        let existing = home.attach.items(place).len();
        if existing >= MAX_PER_MESSAGE {
            self.toast_error(format!("A message can carry up to {MAX_PER_MESSAGE} files."));
            return;
        }
        let name = home.attach.next_pasted_image_name(place);
        let id = home.attach.next_id();
        let source = UploadSource::Bytes(bytes);
        let attachment = Attachment {
            id,
            name: name.clone(),
            size,
            kind: FileKind::Image,
            source: source.clone(),
            state: UploadState::Uploading { sent: 0, total: size },
            preview: None,
            renaming: false,
            needs_rename: false,
        };
        let draft = home.attach.drafts.entry(place).or_default();
        draft.items.push(attachment);
        draft.announcement = "1 file attached, uploading.".to_owned();
        self.start_attachment_upload(place, id, name, size, source.clone());
        self.start_preview_decode(place, id, source);
    }

    /// Handles a paste event when no text field is focused, attaching copied files or images to
    /// the active composer while ignoring plain text.
    pub fn paste_into_active_composer(&mut self, clipboard: &ClipboardContent) {
        if self.confirm.is_some() || self.invite.is_some() || self.preferences_open.is_some() || self.browser.is_open() {
            return;
        }
        let Some(place) = self.active_attach_place() else { return };
        if !clipboard.files().is_empty() {
            self.attach_paths(place, clipboard.files());
        } else if let Some(image) = clipboard.image()
            && clipboard.text().is_empty()
        {
            self.attach_pasted_image(place, image);
        }
    }

    /// Cancels any running upload for `id` and removes the attachment tile from `place`.
    pub fn remove_attachment(&mut self, place: Place, id: u64) {
        self.backend.cancel_upload(id);
        let Some(home) = &mut self.home else { return };
        if home.attach.renaming.as_ref().is_some_and(|r| r.place == place && r.id == id) {
            home.attach.renaming = None;
        }
        let mut should_send = false;
        let mut removed = false;
        if let Some(draft) = home.attach.drafts.get_mut(&place) {
            let before = draft.items.len();
            draft.items.retain(|item| item.id != id);
            removed = draft.items.len() != before;
            if removed {
                draft.announcement = "Attachment removed.".to_owned();
                if draft.waiting_to_send {
                    let has_text = home.drafts.get(&place).is_some_and(|edit| !edit.text.trim().is_empty());
                    if draft.items.is_empty() && draft.checking == 0 && !has_text {
                        draft.waiting_to_send = false;
                    } else if !draft.has_failed() && draft.all_ready() {
                        should_send = true;
                    }
                }
            }
            if draft.items.is_empty() && draft.checking == 0 && !draft.waiting_to_send {
                home.attach.drafts.remove(&place);
            }
        }
        if should_send {
            self.send(place);
        } else if removed {
            self.changed();
        }
    }

    /// Retries a failed upload for attachment `id` in `place`.
    pub fn retry_attachment(&mut self, place: Place, id: u64) {
        let Some((name, size, source)) = self.home.as_mut().and_then(|home| {
            let draft = home.attach.drafts.get_mut(&place)?;
            let item = draft.items.iter_mut().find(|item| item.id == id)?;
            if !matches!(item.state, UploadState::Failed(_)) {
                return None;
            }
            item.state = UploadState::Uploading { sent: 0, total: item.size };
            item.needs_rename = false;
            draft.announcement = "Retrying upload.".to_owned();
            Some((item.name.clone(), item.size, item.source.clone()))
        }) else {
            return;
        };
        self.start_attachment_upload(place, id, name, size, source);
    }

    /// Opens the inline rename input for attachment `id` in `place`.
    pub fn start_rename_attachment(&mut self, place: Place, id: u64, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        let Some(name) = home.attach.items(place).iter().find(|item| item.id == id).map(|item| item.name.clone()) else {
            return;
        };
        let mut edit = TextEdit::new(name.clone());
        edit.focused = true;
        // Select the stem before the last extension dot when one exists so renaming keeps the extension.
        let select_end = name.rfind('.').filter(|&dot| dot > 0).unwrap_or(name.len());
        edit.set_selection(0, select_end);
        for draft in home.drafts.values_mut() {
            draft.focused = false;
        }
        home.attach.renaming = Some(Renaming { place, id, edit, error: None });
        tx.focus_when_shown(rename_input_key(id), false);
    }

    /// Mutable access to the active attachment rename [`TextEdit`], falling back to `stray`.
    pub(crate) fn rename_attachment_edit_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.attach.renaming.as_mut()).map_or(&mut self.stray, |renaming| &mut renaming.edit)
    }

    /// Clears the inline rename error after the user edits the filename.
    pub(crate) fn rename_attachment_changed(&mut self) {
        if let Some(renaming) = self.home.as_mut().and_then(|home| home.attach.renaming.as_mut()) {
            renaming.error = None;
        }
    }

    /// Cancels inline attachment renaming and returns keyboard focus to the composer field.
    pub fn cancel_rename_attachment(&mut self, tx: &mut Tx) {
        if let Some(renaming) = self.home.as_mut().and_then(|home| home.attach.renaming.take()) {
            tx.focus(composer::composer_key(renaming.place), false);
        }
    }

    /// Validates and applies the active inline attachment rename.
    pub fn commit_rename_attachment(&mut self, tx: &mut Tx) {
        let Some((place, id, raw)) =
            self.home.as_ref().and_then(|home| home.attach.renaming.as_ref()).map(|r| (r.place, r.id, r.edit.text.clone()))
        else {
            return;
        };
        let clean = match clean_name(&raw) {
            Ok(name) => name,
            Err(error) => {
                if let Some(renaming) = self.home.as_mut().and_then(|home| home.attach.renaming.as_mut()) {
                    renaming.error = Some(error.message);
                }
                return;
            }
        };
        if let Some(home) = &mut self.home {
            home.attach.renaming = None;
        }
        tx.focus(composer::composer_key(place), false);
        self.apply_attachment_rename(place, id, clean);
    }

    /// Applies a validated display name to attachment `id` in `place`, calling `files.rename` when
    /// the file is already on the server.
    ///
    /// # Errors
    ///
    /// When `name` is empty after cleaning or exceeds [`rivet_core::file::MAX_NAME`] characters.
    pub fn rename_attachment(&mut self, place: Place, id: u64, name: &str) -> Result<(), ApiError> {
        let clean = clean_name(name)?;
        self.apply_attachment_rename(place, id, clean);
        Ok(())
    }

    /// Stops waiting for running uploads to send in `place`, keeping the draft text and files.
    pub fn cancel_waiting_send(&mut self, place: Place) {
        if let Some(draft) = self.home.as_mut().and_then(|home| home.attach.drafts.get_mut(&place))
            && draft.waiting_to_send
        {
            draft.waiting_to_send = false;
            draft.announcement = "Sending cancelled.".to_owned();
        }
    }

    /// Cancels a waiting-to-send bar in the active thread or channel composer, returning `true`
    /// when one was active. Used by [`App::close_top`] so Escape follows one order.
    pub(crate) fn cancel_active_waiting_send(&mut self) -> bool {
        let place = self.home.as_ref().and_then(|home| {
            let thread = home.thread.as_ref().and_then(|t| t.place()).filter(|p| home.attach.is_waiting(*p));
            thread.or_else(|| home.transcript.place().filter(|p| home.attach.is_waiting(*p)))
        });
        if let Some(place) = place {
            self.cancel_waiting_send(place);
            return true;
        }
        false
    }

    /// Reports whether a modal dialog or full-page utility view covers the composer and must block
    /// composer drops.
    #[must_use]
    pub fn has_blocking_dialog(&self) -> bool {
        self.confirm.is_some()
            || self.invite.is_some()
            || self.preferences_open.is_some()
            || self.quick_switcher.open
            || self.showing_utility_page()
            || self.browser.is_open()
            || self.details.is_open()
            || self.profile.has_dialog()
            || self.home.as_ref().is_some_and(|home| {
                home.sidebar.dialog.is_some() || home.groups.manager.is_some() || home.files.viewer.is_some() || home.is_previewing()
            })
    }

    /// Checks whether `place` belongs to an open, non-archived channel and no message is being
    /// edited inline or covered by a modal dialog; toasts an error if the channel is archived.
    fn channel_allows_attachments(&mut self, place: Place) -> bool {
        if self.has_blocking_dialog() {
            return false;
        }
        let Some(home) = &self.home else { return false };
        if home.editing.is_some() {
            return false;
        }
        let Some(entry) = home.store.channel(place.channel) else { return false };
        if entry.channel.archived {
            self.toast_error("This channel is archived, so files can't be added to it.");
            return false;
        }
        true
    }

    /// Processes off-thread path inspection results, enforcing folder refusal, file-size limits,
    /// and [`MAX_PER_MESSAGE`], then starts streaming uploads and image preview decoding.
    ///
    /// If a file is refused, a waiting send stops, so that no message goes out without a file its
    /// author chose.
    fn finish_inspect_paths(&mut self, place: Place, inspected: Vec<InspectedPath>) {
        if let Some(draft) = self.home.as_mut().and_then(|home| home.attach.drafts.get_mut(&place)) {
            draft.checking = draft.checking.saturating_sub(1);
        }
        if !self.channel_allows_attachments(place) {
            self.settle_checked_files(place, true);
            return;
        }
        let limit = self.home.as_ref().and_then(|home| home.store.max_file_bytes());
        let mut saw_folder = false;
        let mut saw_unreadable = false;
        let mut saw_too_large = false;
        let mut saw_over_count = false;
        let mut started: Vec<(u64, String, u64, FileKind, UploadSource)> = Vec::new();

        {
            let Some(home) = &mut self.home else { return };
            for item in inspected {
                match item {
                    InspectedPath::Folder => saw_folder = true,
                    InspectedPath::Unreadable => saw_unreadable = true,
                    InspectedPath::File { path, name, size, kind } => {
                        if let Some(max_bytes) = limit
                            && size > max_bytes
                        {
                            saw_too_large = true;
                            continue;
                        }
                        if home.attach.items(place).len() >= MAX_PER_MESSAGE {
                            saw_over_count = true;
                            continue;
                        }
                        let id = home.attach.next_id();
                        let source = UploadSource::Path(path);
                        let attachment = Attachment {
                            id,
                            name: name.clone(),
                            size,
                            kind,
                            source: source.clone(),
                            state: UploadState::Uploading { sent: 0, total: size },
                            preview: None,
                            renaming: false,
                            needs_rename: false,
                        };
                        home.attach.drafts.entry(place).or_default().items.push(attachment);
                        started.push((id, name, size, kind, source));
                    }
                }
            }
            if !started.is_empty()
                && let Some(draft) = home.attach.drafts.get_mut(&place)
            {
                draft.announcement = if started.len() == 1 {
                    "1 file attached, uploading.".to_owned()
                } else {
                    format!("{} files attached, uploading.", started.len())
                };
            }
        }

        if saw_folder {
            self.toast_error("Folders can't be attached. Choose files instead.");
        }
        if saw_unreadable {
            self.toast_error("Couldn't read one of those files. Check that it still exists and try again.");
        }
        if saw_too_large && let Some(max_bytes) = limit {
            self.toast_error(too_large_message(max_bytes));
        }
        if saw_over_count {
            self.toast_error(format!("A message can carry up to {MAX_PER_MESSAGE} files."));
        }

        self.settle_checked_files(place, saw_folder || saw_unreadable || saw_too_large || saw_over_count);

        for (id, name, size, kind, source) in started {
            self.start_attachment_upload(place, id, name, size, source.clone());
            if kind == FileKind::Image && size <= MAX_PREVIEW_INPUT_BYTES {
                self.start_preview_decode(place, id, source);
            }
        }
    }

    /// Stops a waiting send if a file was `refused`, and forgets the draft if nothing is left in it.
    fn settle_checked_files(&mut self, place: Place, refused: bool) {
        let Some(home) = &mut self.home else { return };
        let Some(draft) = home.attach.drafts.get_mut(&place) else { return };
        if refused && draft.waiting_to_send {
            draft.waiting_to_send = false;
            draft.announcement = "Not sent, because a file couldn't be attached.".to_owned();
        }
        if draft.items.is_empty() && draft.checking == 0 && !draft.waiting_to_send {
            home.attach.drafts.remove(&place);
        }
    }

    /// Starts the backend streaming upload for attachment `(place, id)`.
    fn start_attachment_upload(&mut self, place: Place, id: u64, name: String, size: u64, source: UploadSource) {
        self.backend.upload(
            id,
            name,
            size,
            source,
            move |app, progress| app.on_upload_progress(place, id, progress),
            move |app, answer| app.on_upload_finished(place, id, answer),
        );
    }

    /// Decodes a bounded image thumbnail off the UI thread and attaches it if `id` is still staged.
    fn start_preview_decode(&mut self, place: Place, id: u64, source: UploadSource) {
        self.backend.background(
            move || decode_preview(source),
            move |app, decoded| {
                if let Some((w, h, rgba)) = decoded
                    && let Some(item) = app.home.as_mut().and_then(|home| home.attach.item_mut(place, id))
                {
                    item.preview = Some(Pixels::from_rgba(w, h, rgba));
                }
            },
        );
    }

    /// Updates the progress snapshot for a running attachment upload without touching live-region text.
    fn on_upload_progress(&mut self, place: Place, id: u64, progress: UploadProgress) {
        if let Some(item) = self.home.as_mut().and_then(|home| home.attach.item_mut(place, id))
            && matches!(item.state, UploadState::Uploading { .. })
        {
            item.state = UploadState::Uploading { sent: progress.sent, total: progress.total };
        }
    }

    /// Handles completion or failure of one attachment upload, triggering any deferred rename or
    /// queued send once every attachment in `place` is ready.
    fn on_upload_finished(&mut self, place: Place, id: u64, answer: Result<File, ApiError>) {
        let mut deferred_rename: Option<(FileId, String)> = None;
        let mut should_send = false;

        {
            let Some(home) = &mut self.home else { return };
            let Some(draft) = home.attach.drafts.get_mut(&place) else { return };
            let Some(item) = draft.items.iter_mut().find(|item| item.id == id) else { return };
            match answer {
                Ok(file) => {
                    item.kind = file.kind;
                    if let Ok(size) = u64::try_from(file.size) {
                        item.size = size;
                    }
                    let rename_target = (item.needs_rename && item.name != file.name).then(|| (file.id, item.name.clone()));
                    item.needs_rename = false;
                    if rename_target.is_none() {
                        item.name.clone_from(&file.name);
                    }
                    item.state = UploadState::Ready(file);
                    deferred_rename = rename_target;
                    if deferred_rename.is_none() && draft.all_ready() {
                        draft.announcement = "All uploads ready.".to_owned();
                        if draft.waiting_to_send {
                            should_send = true;
                        }
                    }
                }
                Err(error) => {
                    item.state = UploadState::Failed(error.message);
                    // If an upload fails, nothing is sent and nothing is lost.
                    draft.waiting_to_send = false;
                    draft.announcement = "An upload failed. Try again or remove the file.".to_owned();
                }
            }
        }

        if let Some((file_id, new_name)) = deferred_rename {
            self.send_attachment_rename(place, id, file_id, new_name);
        } else if should_send {
            self.send(place);
        }
    }

    /// Updates an attachment's display name and dispatches `files.rename` when already uploaded.
    fn apply_attachment_rename(&mut self, place: Place, id: u64, clean: String) {
        let server_rename = {
            let Some(home) = &mut self.home else { return };
            let Some(draft) = home.attach.drafts.get_mut(&place) else { return };
            let Some(item) = draft.items.iter_mut().find(|item| item.id == id) else { return };
            if item.name == clean {
                return;
            }
            item.name = clean.clone();
            draft.announcement = "File renamed.".to_owned();
            match &item.state {
                UploadState::Uploading { .. } => {
                    item.needs_rename = true;
                    None
                }
                UploadState::Failed(_) => None,
                UploadState::Ready(file) => Some(file.id),
            }
        };
        if let Some(file_id) = server_rename {
            self.send_attachment_rename(place, id, file_id, clean);
        }
    }

    /// Calls `files.rename` for an already-uploaded staged attachment, pausing send until confirmed.
    ///
    /// Only one rename runs at a time for each file, because the server keeps the name from the
    /// request that reaches it last. While one runs, the newest name waits in [`Attachment::name`],
    /// and [`App::on_rename_finished`] sends it.
    fn send_attachment_rename(&mut self, place: Place, id: u64, file_id: FileId, name: String) {
        let Some(item) = self.home.as_mut().and_then(|home| home.attach.item_mut(place, id)) else { return };
        if item.renaming {
            return;
        }
        item.renaming = true;
        // The closure keeps its own copy to compare with the name on the tile when the answer comes.
        let sent = name.clone();
        self.backend.call(Rename { file: file_id, name }, move |app, answer| app.on_rename_finished(place, id, &sent, answer));
    }

    /// Handles the answer to a rename that asked for the name `sent`.
    ///
    /// If someone chose another name in the meantime, this asks for that one next. Otherwise it
    /// sends the message if Send was waiting. A refused rename puts the server's name back on the
    /// tile and stops the waiting send.
    fn on_rename_finished(&mut self, place: Place, id: u64, sent: &str, answer: Result<File, ApiError>) {
        let mut should_send = false;
        let mut next_rename = None;
        let mut failed_message = None;
        {
            let Some(home) = &mut self.home else { return };
            let Some(draft) = home.attach.drafts.get_mut(&place) else { return };
            let Some(item) = draft.items.iter_mut().find(|item| item.id == id) else { return };
            item.renaming = false;
            let newer_name = item.name != sent;
            match answer {
                Ok(file) => {
                    if newer_name && item.name != file.name {
                        next_rename = Some((file.id, item.name.clone()));
                    } else {
                        item.name.clone_from(&file.name);
                    }
                    item.state = UploadState::Ready(file);
                }
                Err(error) => {
                    if let UploadState::Ready(file) = &item.state {
                        if newer_name && item.name != file.name {
                            // The refused name is no longer wanted, so only the newer one matters.
                            next_rename = Some((file.id, item.name.clone()));
                        } else if !newer_name {
                            item.name.clone_from(&file.name);
                            failed_message = Some(error.message);
                        }
                    }
                }
            }
            if failed_message.is_some() {
                draft.waiting_to_send = false;
            } else if next_rename.is_none() && draft.waiting_to_send && draft.all_ready() {
                should_send = true;
            }
        }
        if let Some((file_id, name)) = next_rename {
            self.send_attachment_rename(place, id, file_id, name);
        } else if let Some(message) = failed_message {
            self.toast_error(message);
        } else if should_send {
            self.send(place);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for byte formatting and file-kind sniffing.

    use super::*;

    /// Checks human-readable byte sizes across units.
    #[test]
    fn formats_byte_sizes_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1 GB");
    }

    /// Checks raster magic-byte detection and extension fallbacks.
    #[test]
    fn guesses_file_kinds_from_magic_and_extension() {
        assert_eq!(guess_kind(Path::new("blob"), b"\x89PNG\r\n\x1a\n12345678"), FileKind::Image);
        assert_eq!(guess_kind(Path::new("doc.bin"), b"%PDF-1.7"), FileKind::Pdf);
        assert_eq!(guess_kind(Path::new("clip.mp4"), b""), FileKind::Video);
        assert_eq!(guess_kind(Path::new("notes.md"), b""), FileKind::Text);
        assert_eq!(guess_kind(Path::new("archive.tar.gz"), b""), FileKind::Other);
    }
}
