//! State, validation, permissions, and async API operations for the custom emoji management page.
//!
//! Every dialog open and form submission carries a monotonic generation ID so late file reads,
//! preview decodes, uploads, or API responses arriving after closing or reopening the dialog are
//! silently ignored. Renames and removals apply optimistically through [`Store`] and roll back
//! cleanly on refusal without losing live gateway events.

use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rivet_client::store::Store;
use rivet_client::upload::UploadSource;
use rivet_core::emoji::{
    self, Add, Alias, CustomEmoji, MAX_ALIAS_DEPTH, MAX_CUSTOM_EMOJI, MAX_IMAGE_SIDE, Remove, Rename, check_custom_name, check_name,
    is_builtin_name,
};
use rivet_core::workspace::Role;
use rivet_core::{EmojiId, MemberId};
use rune::{ClipboardContent, ClipboardImage, FileDialogOptions, FileDialogResult, ImageLimits, Pixels, ScrollPos, TextEdit, Tx};

use crate::app::App;
use crate::attach::format_bytes;
use crate::ui::dialogs::Confirm;

/// Largest source image file accepted by `rivet-server` for a custom emoji (10 MiB).
pub const MAX_SOURCE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum source dimension allowed when building a local preview before upload.
const MAX_PREVIEW_SOURCE_SIDE: u32 = 4_096;
/// Maximum source pixel count allowed for local preview decoding.
const MAX_PREVIEW_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
/// Maximum intermediate decode buffer for local preview decoding (64 MiB).
const MAX_PREVIEW_SOURCE_ALLOC: u64 = 64 * 1024 * 1024;
/// Maximum output buffer for the scaled 128×128 preview thumbnail (4 MiB).
const MAX_PREVIEW_OUTPUT_ALLOC: u64 = 4 * 1024 * 1024;
/// Upload ID base reserved for custom emoji uploads so they never collide with composer attachment
/// IDs (which count up from 1).
const EMOJI_UPLOAD_ID_BASE: u64 = 1 << 62;

/// Whether the signed-in member in `store` may add custom emoji or aliases.
///
/// Mirrors `rivet-server`'s `require_can_add`: checks `workspace.settings.add_emoji` and never
/// allows guests.
#[must_use]
pub fn can_add(store: &Store) -> bool {
    store.me().role != Role::Guest && store.can_add_emoji()
}

/// Whether the signed-in member in `store` may rename or remove `emoji`.
///
/// Mirrors `rivet-server`'s `emoji::rename` and `emoji::remove`: the member who added it or any
/// workspace admin/owner, never guests.
#[must_use]
pub fn can_edit(store: &Store, emoji: &CustomEmoji) -> bool {
    let me = store.me();
    me.role != Role::Guest && (emoji.created_by == me.id || me.role >= Role::Admin)
}

/// Validates a proposed new custom emoji or alias name against `rivet_core::emoji` rules,
/// workspace uniqueness, and workspace capacity before sending.
///
/// Pass `renaming_id` when renaming an existing emoji so keeping its own name is distinguished
/// cleanly from colliding with another emoji.
///
/// # Errors
///
/// Returns a user-facing validation message when `raw` fails [`check_custom_name`], duplicates an
/// existing workspace custom emoji, or exceeds [`MAX_CUSTOM_EMOJI`].
pub fn validate_new_name(store: &Store, raw: &str, renaming_id: Option<EmojiId>) -> Result<String, String> {
    let name = check_custom_name(raw).map_err(|err| err.message)?;
    if let Some(existing) = store.custom_emoji(name)
        && Some(existing.id) != renaming_id
    {
        return Err("A custom emoji with that name already exists. Choose another name.".into());
    }
    if renaming_id.is_none() && store.custom_emojis().len() >= MAX_CUSTOM_EMOJI {
        return Err(format!("A workspace can have up to {MAX_CUSTOM_EMOJI} custom emoji."));
    }
    Ok(name.to_owned())
}

/// Validates an alias `(name, target)` pair against core rules, target existence, and alias depth
/// before sending.
///
/// # Errors
///
/// Returns a user-facing validation message when `raw_name` or `raw_target` is invalid, points to
/// itself, targets a missing emoji, or exceeds [`MAX_ALIAS_DEPTH`].
pub fn validate_alias(store: &Store, raw_name: &str, raw_target: &str) -> Result<(String, String), String> {
    let name = validate_new_name(store, raw_name, None)?;
    let target = check_name(raw_target.trim().trim_matches(':')).map_err(|err| err.message)?;
    if name == target {
        return Err("An emoji alias can't point to itself.".into());
    }
    if is_builtin_name(target) {
        return Ok((name, target.to_owned()));
    }
    if store.custom_emoji(target).is_none() {
        return Err("That target emoji doesn't exist.".into());
    }
    // Count existing alias hops from `target` to make sure adding this alias stays within
    // `MAX_ALIAS_DEPTH`.
    let mut hops = 0usize;
    let mut current = target;
    let mut visited = [""; MAX_ALIAS_DEPTH + 1];
    loop {
        if hops >= MAX_ALIAS_DEPTH {
            return Err(format!("Emoji aliases can be chained at most {MAX_ALIAS_DEPTH} levels deep."));
        }
        if visited[..hops].contains(&current) {
            return Err("That target emoji has a circular alias.".into());
        }
        visited[hops] = current;
        let Some(entry) = store.custom_emoji(current) else {
            if is_builtin_name(current) {
                break;
            }
            return Err("That target emoji doesn't exist.".into());
        };
        match entry.alias_target() {
            Some(next) => {
                hops += 1;
                current = next;
            }
            None => break,
        }
    }
    Ok((name, target.to_owned()))
}

/// Suggests a clean default emoji short name from a chosen image filename (e.g., `"Party Parrot.png"`
/// -> `"party_parrot"`).
#[must_use]
pub fn suggest_name_from_filename(filename: &str) -> String {
    let stem = Path::new(filename).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let mut out = String::with_capacity(stem.len().min(emoji::MAX_NAME));
    let mut prev_sep = false;
    for ch in stem.chars() {
        if out.len() >= emoji::MAX_NAME {
            break;
        }
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '_' | '-' | '+' | '\'') {
            out.push(lower);
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// A local image file or pasted clipboard PNG staged in the "Add emoji" form before upload.
#[derive(Clone)]
pub struct StagedEmojiImage {
    /// Original filename sent to `POST /files`.
    pub file_name: String,
    /// Size in bytes.
    pub size: u64,
    /// File path or in-memory PNG bytes to stream to `/files`.
    pub source: UploadSource,
    /// Local 128×128 preview thumbnail once decoded off the UI thread.
    pub preview: Option<Pixels>,
}

impl std::fmt::Debug for StagedEmojiImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedEmojiImage")
            .field("size", &self.size)
            .field("source", &self.source)
            .field("has_preview", &self.preview.is_some())
            .finish_non_exhaustive()
    }
}

/// Active sub-view inside the custom emoji management dialog.
#[derive(Clone, Debug)]
pub enum ManagerMode {
    /// Searchable list of all workspace custom emoji and aliases.
    List,
    /// Form to upload a new custom emoji image and choose its short name.
    AddImage(Box<AddImageForm>),
    /// Form to add an alias pointing to an existing built-in or custom emoji.
    AddAlias(Box<AddAliasForm>),
}

/// Default initial number of manager list rows assumed visible before the first scroll report.
const INITIAL_MANAGER_VISIBLE_ROWS: usize = 20;

/// Form state for uploading a new custom emoji picture.
#[derive(Clone, Debug)]
pub struct AddImageForm {
    /// Monotonic form ID guarding against late file-read, preview, upload, and API answers.
    pub form_id: u64,
    /// Monotonic per-choice inspection ID so an older file/paste read never overwrites a newer
    /// choice or clears [`Self::checking`] prematurely.
    pub inspect_id: u64,
    /// Chosen, dropped, or pasted image waiting to upload.
    pub staged: Option<StagedEmojiImage>,
    /// Short name input (without colons).
    pub name: TextEdit,
    /// Whether an external file drag is hovering over the drop zone.
    pub drop_hover: bool,
    /// Whether the latest chosen image is currently being inspected on a background thread.
    pub checking: bool,
    /// Upload phase label (`"Uploading…"` / `"Saving…"`) while a submission is in flight.
    pub busy_label: Option<&'static str>,
    /// Active [`crate::backend::Backend::upload`] ID so cancelling or closing aborts it.
    pub upload_id: Option<u64>,
    /// Inline error message shown below the form.
    pub error: Option<String>,
}

/// Form state for creating a new custom emoji alias.
#[derive(Clone, Debug)]
pub struct AddAliasForm {
    /// Monotonic form ID guarding against late API answers.
    pub form_id: u64,
    /// Target emoji short name (built-in or custom, without colons).
    pub target: TextEdit,
    /// New alias short name (without colons).
    pub name: TextEdit,
    /// Whether `emoji.alias` is currently in flight.
    pub busy: bool,
    /// Inline error message shown below the form.
    pub error: Option<String>,
}

/// Inline rename state for one row in the custom emoji list.
#[derive(Clone, Debug)]
pub struct InlineRename {
    /// Custom emoji being renamed.
    pub id: EmojiId,
    /// Name before editing, so an unchanged Save sends nothing.
    pub original: String,
    /// Editable name input.
    pub edit: TextEdit,
    /// Validation error shown beside the input.
    pub error: Option<String>,
}

/// Workspace-scoped custom emoji management dialog state held on [`crate::app::Home`].
#[derive(Clone, Debug)]
pub struct EmojiManager {
    /// Whether the Custom emoji dialog is open.
    pub open: bool,
    /// Monotonic session ID bumped on every open and close to discard late async callbacks.
    pub session_id: u64,
    /// Monotonic form/request ID counter.
    next_form_id: u64,
    /// Search input filtering the custom emoji list.
    pub query: TextEdit,
    /// Active view inside the dialog (list, add image, or add alias).
    pub mode: ManagerMode,
    /// Active inline rename editor on one list row, if any.
    pub renaming: Option<InlineRename>,
    /// Row index range currently visible in the virtualized manager list (with small overscan),
    /// updated on scroll so custom emoji prefetching follows the visible rows.
    pub visible_rows: Range<usize>,
}

impl Default for EmojiManager {
    fn default() -> Self {
        Self {
            open: false,
            session_id: 0,
            next_form_id: 0,
            query: TextEdit::default(),
            mode: ManagerMode::List,
            renaming: None,
            visible_rows: 0..INITIAL_MANAGER_VISIBLE_ROWS,
        }
    }
}

impl EmojiManager {
    /// Whether the custom emoji management dialog is open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Allocates the next monotonic form ID.
    fn next_form_id(&mut self) -> u64 {
        self.next_form_id += 1;
        self.next_form_id
    }

    /// Returns the sorted list of custom emoji matching [`Self::query`] (by emoji name, alias target,
    /// or creator display name).
    #[must_use]
    pub fn filtered<'a>(&self, store: &'a Store) -> Vec<&'a CustomEmoji> {
        let needle = self.query.text.trim().trim_matches(':').to_lowercase();
        let mut items: Vec<&CustomEmoji> = store
            .custom_emojis()
            .filter(|entry| {
                if needle.is_empty() {
                    return true;
                }
                if entry.name.to_lowercase().contains(&needle) {
                    return true;
                }
                if entry.alias_target().is_some_and(|t| t.to_lowercase().contains(&needle)) {
                    return true;
                }
                store.member_name(entry.created_by).is_some_and(|who| who.to_lowercase().contains(&needle))
            })
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        items
    }

    /// Returns the active upload ID if an Add Image upload is running, so it can be cancelled.
    fn active_upload_id(&self) -> Option<u64> {
        match &self.mode {
            ManagerMode::AddImage(form) => form.upload_id,
            ManagerMode::List | ManagerMode::AddAlias(_) => None,
        }
    }

    /// Formats the creator attribution string for `created_by` in `store`.
    #[must_use]
    pub fn creator_name(store: &Store, created_by: MemberId) -> &str {
        store.member_name(created_by).unwrap_or("Someone")
    }
}

/// Result of inspecting a chosen or dropped local image file off the UI thread.
enum InspectedEmojiFile {
    /// Valid readable raster image ready to stage and preview.
    Ready {
        /// Original filename.
        file_name: String,
        /// File size in bytes.
        size: u64,
        /// Disk path source for streaming upload.
        source: UploadSource,
        /// Optional local preview RGBA pixels `(width, height, rgba)`.
        preview: Option<(u32, u32, Vec<u8>)>,
    },
    /// Rejected with a plain user-facing explanation.
    Rejected(String),
}

/// Checks magic bytes for the four server-accepted emoji image formats (PNG, GIF, JPEG, WebP).
fn is_supported_emoji_image(head: &[u8]) -> bool {
    head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || head.starts_with(&[0xFF, 0xD8, 0xFF])
        || (head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP")
}

/// Decodes a bounded 128×128 RGBA preview from encoded raster image bytes off the UI thread.
fn decode_preview_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_SOURCE_BYTES {
        return None;
    }
    let limits = ImageLimits::new()
        .with_max_side(MAX_IMAGE_SIDE)
        .with_max_alloc(MAX_PREVIEW_OUTPUT_ALLOC)
        .with_max_source_side(MAX_PREVIEW_SOURCE_SIDE)
        .with_max_source_pixels(MAX_PREVIEW_SOURCE_PIXELS)
        .with_max_source_alloc(MAX_PREVIEW_SOURCE_ALLOC)
        .with_first_frame_only(true);
    rune::raster_rgba_contain(bytes, MAX_IMAGE_SIDE, MAX_IMAGE_SIDE, limits).ok()
}

/// Validates and previews a local image path off the UI thread.
fn inspect_emoji_file(path: PathBuf) -> InspectedEmojiFile {
    let Ok(meta) = std::fs::metadata(&path) else {
        return InspectedEmojiFile::Rejected("Couldn't read that file. Check that it still exists and try again.".into());
    };
    if meta.is_dir() {
        return InspectedEmojiFile::Rejected("Folders can't be used as custom emoji. Choose an image file instead.".into());
    }
    let size = meta.len();
    if size == 0 {
        return InspectedEmojiFile::Rejected("That file is empty. Choose a PNG, GIF, JPEG, or WebP image.".into());
    }
    if size > MAX_SOURCE_BYTES {
        return InspectedEmojiFile::Rejected(format!(
            "That image is too large ({}). Choose an image under {}.",
            format_bytes(size),
            format_bytes(MAX_SOURCE_BYTES)
        ));
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return InspectedEmojiFile::Rejected("Couldn't open that file. Check your permissions and try again.".into());
    };
    let mut bytes = Vec::new();
    if file.take(MAX_SOURCE_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_SOURCE_BYTES {
        return InspectedEmojiFile::Rejected("That image is too large. Choose an image under 10 MB.".into());
    }
    if !is_supported_emoji_image(&bytes) {
        return InspectedEmojiFile::Rejected("Custom emoji must be a PNG, GIF, JPEG, or WebP image.".into());
    }
    let preview = decode_preview_rgba(&bytes);
    if preview.is_none() {
        return InspectedEmojiFile::Rejected("Couldn't read that image. Choose a valid PNG, GIF, JPEG, or WebP file.".into());
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("emoji.png").to_owned();
    InspectedEmojiFile::Ready { file_name, size, source: UploadSource::Path(path), preview }
}

impl App {
    /// Opens the custom emoji management dialog on its searchable list view.
    pub fn open_emoji_manager(&mut self, tx: &mut Tx) {
        self.workspace_menu = false;
        let Some(home) = &mut self.home else { return };
        home.emoji_picker = None;
        home.message_menu = None;
        let prev_upload = home.emoji_manager.active_upload_id();
        home.emoji_manager.session_id += 1;
        home.emoji_manager.open = true;
        home.emoji_manager.query = TextEdit::default();
        home.emoji_manager.mode = ManagerMode::List;
        home.emoji_manager.renaming = None;
        home.emoji_manager.visible_rows = 0..INITIAL_MANAGER_VISIBLE_ROWS;
        if let Some(upload_id) = prev_upload {
            self.backend.cancel_upload(upload_id);
        }
        tx.focus_when_shown("emoji-manager-search", false);
        self.changed();
    }

    /// Opens the custom emoji management dialog directly on the "Add emoji" form if allowed.
    pub fn open_emoji_manager_add(&mut self, tx: &mut Tx) {
        self.open_emoji_manager(tx);
        self.emoji_manager_start_add_image(tx);
    }

    /// Closes the custom emoji management dialog, cancelling any running upload and invalidating
    /// any in-flight form answers.
    pub fn close_emoji_manager(&mut self) {
        let upload_id = self.home.as_mut().and_then(|home| {
            let id = home.emoji_manager.active_upload_id();
            home.emoji_manager.session_id += 1;
            home.emoji_manager.open = false;
            home.emoji_manager.mode = ManagerMode::List;
            home.emoji_manager.renaming = None;
            id
        });
        if let Some(upload_id) = upload_id {
            self.backend.cancel_upload(upload_id);
        }
    }

    /// Closes the active sub-form (Add image, Add alias, or inline rename) back to the list, or
    /// closes the dialog when already on the list. Used by [`App::close_top`].
    pub(crate) fn close_emoji_manager_layer(&mut self) -> bool {
        let Some(home) = &mut self.home else { return false };
        if !home.emoji_manager.open {
            return false;
        }
        if home.emoji_manager.renaming.take().is_some() {
            return true;
        }
        match home.emoji_manager.mode {
            ManagerMode::AddImage(_) | ManagerMode::AddAlias(_) => {
                self.emoji_manager_back_to_list();
                true
            }
            ManagerMode::List => {
                self.close_emoji_manager();
                true
            }
        }
    }

    /// Returns from an Add image or Add alias sub-form back to the main list, cancelling any
    /// running upload.
    pub fn emoji_manager_back_to_list(&mut self) {
        let upload_id = self.home.as_mut().and_then(|home| {
            let id = home.emoji_manager.active_upload_id();
            home.emoji_manager.mode = ManagerMode::List;
            home.emoji_manager.renaming = None;
            id
        });
        if let Some(upload_id) = upload_id {
            self.backend.cancel_upload(upload_id);
        }
    }

    /// Mutable access to the custom emoji manager's search field.
    pub fn emoji_manager_search_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().map_or(&mut self.stray, |home| &mut home.emoji_manager.query)
    }

    /// Resets the visible row window after the manager search query changes and refreshes custom
    /// emoji image fetches for matching rows.
    pub fn emoji_manager_search_changed(&mut self) {
        if let Some(home) = &mut self.home {
            home.emoji_manager.visible_rows = 0..INITIAL_MANAGER_VISIBLE_ROWS;
        }
        self.pump_emoji_images();
    }

    /// Updates the manager list's visible row window when scrolled and loads custom emoji images
    /// entering view without triggering an immediate view rebuild.
    pub(crate) fn emoji_manager_scrolled(&mut self, pos: ScrollPos, row_h: f32, tx: &mut Tx) {
        let changed = {
            let Some(home) = &mut self.home else {
                tx.live_only();
                return;
            };
            if !home.emoji_manager.open {
                tx.live_only();
                return;
            }
            let row_h = row_h.max(1.0);
            let top = (pos.offset[1] - 6.0).max(0.0);
            let bottom = (pos.offset[1] + pos.viewport[1].max(row_h) - 6.0).max(row_h);
            let start = (top / row_h).floor().max(0.0) as usize;
            let end = (bottom / row_h).ceil().max(1.0) as usize;
            let next = start.saturating_sub(2)..end.saturating_add(2);
            if home.emoji_manager.visible_rows == next {
                false
            } else {
                home.emoji_manager.visible_rows = next;
                true
            }
        };
        if changed {
            self.pump_emoji_images();
        }
        tx.live_only();
    }

    /// Switches the management dialog to the "Add emoji" upload form when allowed by permissions.
    pub fn emoji_manager_start_add_image(&mut self, tx: &mut Tx) {
        let allowed = self.home.as_ref().is_some_and(|home| can_add(&home.store));
        if !allowed {
            return;
        }
        let upload_id = self.home.as_mut().and_then(|home| {
            let prev = home.emoji_manager.active_upload_id();
            let form_id = home.emoji_manager.next_form_id();
            home.emoji_manager.renaming = None;
            home.emoji_manager.mode = ManagerMode::AddImage(Box::new(AddImageForm {
                form_id,
                inspect_id: 0,
                staged: None,
                name: TextEdit::default(),
                drop_hover: false,
                checking: false,
                busy_label: None,
                upload_id: None,
                error: None,
            }));
            prev
        });
        if let Some(id) = upload_id {
            self.backend.cancel_upload(id);
        }
        tx.focus_when_shown("emoji-add-name", false);
    }

    /// Switches the management dialog to the "Add alias" form (optionally prefilled with `target`)
    /// when allowed by permissions.
    pub fn emoji_manager_start_add_alias(&mut self, target: Option<String>, tx: &mut Tx) {
        let allowed = self.home.as_ref().is_some_and(|home| can_add(&home.store));
        if !allowed {
            return;
        }
        let prefilled = target.is_some();
        let upload_id = self.home.as_mut().and_then(|home| {
            let prev = home.emoji_manager.active_upload_id();
            let form_id = home.emoji_manager.next_form_id();
            home.emoji_manager.renaming = None;
            home.emoji_manager.mode = ManagerMode::AddAlias(Box::new(AddAliasForm {
                form_id,
                target: TextEdit::new(target.unwrap_or_default()),
                name: TextEdit::default(),
                busy: false,
                error: None,
            }));
            prev
        });
        if let Some(id) = upload_id {
            self.backend.cancel_upload(id);
        }
        tx.focus_when_shown(if prefilled { "emoji-alias-name" } else { "emoji-alias-target" }, false);
    }

    /// Opens the OS file chooser to pick an image for the "Add emoji" form.
    pub fn emoji_manager_choose_file(&mut self, tx: &mut Tx) {
        let Some((session_id, form_id)) = self.active_add_image_ids() else { return };
        let options = FileDialogOptions { title: "Choose emoji image".into(), ..FileDialogOptions::default() }
            .filter("Images", &["png", "gif", "jpg", "jpeg", "webp"]);
        tx.open_file(options, move |s: &mut App, result, _| s.emoji_manager_file_chosen(session_id, form_id, result));
    }

    /// Handles the result of Rune's native file chooser for the "Add emoji" form.
    pub fn emoji_manager_file_chosen(&mut self, session_id: u64, form_id: u64, result: FileDialogResult) {
        if self.active_add_image_ids() != Some((session_id, form_id)) {
            return;
        }
        match result {
            Ok(Some(path)) => self.emoji_manager_stage_path(path),
            Ok(None) => {}
            Err(_) => {
                if let Some(form) = self.add_image_form_mut() {
                    form.error = Some("Couldn't open the file dialog.".into());
                }
            }
        }
    }

    /// Updates drop-hover styling on the "Add emoji" drop zone.
    pub fn emoji_manager_set_drop_hover(&mut self, over: bool) {
        if let Some(form) = self.add_image_form_mut() {
            form.drop_hover = over;
        }
    }

    /// Accepts dropped files on the "Add emoji" drop zone, inspecting the first path off-thread.
    pub fn emoji_manager_drop_files(&mut self, paths: &[PathBuf]) {
        if let Some(form) = self.add_image_form_mut() {
            form.drop_hover = false;
        }
        if let Some(first) = paths.first() {
            self.emoji_manager_stage_path(first.clone());
        }
    }

    /// Handles clipboard paste when the "Add emoji" form is open, accepting copied image files or
    /// clipboard PNG images.
    pub fn emoji_manager_paste(&mut self, clipboard: &ClipboardContent) -> bool {
        if self.active_add_image_ids().is_none() {
            return false;
        }
        if let Some(first) = clipboard.files().first() {
            self.emoji_manager_stage_path(first.clone());
            return true;
        }
        if let Some(image) = clipboard.image() {
            self.emoji_manager_stage_pasted_image(image);
            return true;
        }
        false
    }

    /// Inspects `path` off the UI thread and stages it in the open "Add emoji" form if the form
    /// has not closed, reopened, or received a newer image choice in the meantime.
    pub fn emoji_manager_stage_path(&mut self, path: PathBuf) {
        let Some((session_id, form_id)) = self.active_add_image_ids() else { return };
        let Some(inspect_id) = self.add_image_form_mut().and_then(|form| {
            if form.busy_label.is_some() {
                return None;
            }
            form.inspect_id = form.inspect_id.wrapping_add(1);
            form.checking = true;
            form.error = None;
            Some(form.inspect_id)
        }) else {
            return;
        };
        self.backend.background(
            move || inspect_emoji_file(path),
            move |app, inspected| app.finish_inspect_emoji_file(session_id, form_id, inspect_id, inspected),
        );
    }

    /// Stages a pasted clipboard PNG image in the open "Add emoji" form and decodes its local
    /// preview off the UI thread.
    pub fn emoji_manager_stage_pasted_image(&mut self, image: &ClipboardImage) {
        let Some((session_id, form_id)) = self.active_add_image_ids() else { return };
        let bytes: Arc<[u8]> = Arc::from(image.png());
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size == 0 || size > MAX_SOURCE_BYTES {
            if let Some(form) = self.add_image_form_mut()
                && form.busy_label.is_none()
            {
                // Invalidate any earlier in-flight image read so it cannot overwrite this error.
                form.inspect_id = form.inspect_id.wrapping_add(1);
                form.checking = false;
                form.error = Some("That pasted image is too large. Use an image under 10 MB.".into());
            }
            return;
        }
        let Some(inspect_id) = self.add_image_form_mut().and_then(|form| {
            if form.busy_label.is_some() {
                return None;
            }
            form.inspect_id = form.inspect_id.wrapping_add(1);
            form.checking = true;
            form.error = None;
            Some(form.inspect_id)
        }) else {
            return;
        };
        self.backend.background(
            move || {
                let preview = decode_preview_rgba(&bytes);
                match preview {
                    Some(rgba) => InspectedEmojiFile::Ready {
                        file_name: "pasted-emoji.png".into(),
                        size,
                        source: UploadSource::Bytes(bytes),
                        preview: Some(rgba),
                    },
                    None => InspectedEmojiFile::Rejected("Couldn't read that pasted image.".into()),
                }
            },
            move |app, inspected| app.finish_inspect_emoji_file(session_id, form_id, inspect_id, inspected),
        );
    }

    /// Applies the off-thread image inspection result when `(session_id, form_id, inspect_id)`
    /// still matches the latest image choice in the open form.
    fn finish_inspect_emoji_file(&mut self, session_id: u64, form_id: u64, inspect_id: u64, inspected: InspectedEmojiFile) {
        if self.active_add_image_ids() != Some((session_id, form_id)) {
            return;
        }
        let Some(form) = self.add_image_form_mut() else { return };
        if form.inspect_id != inspect_id {
            return;
        }
        form.checking = false;
        match inspected {
            InspectedEmojiFile::Ready { file_name, size, source, preview } => {
                let pixels = preview.map(|(w, h, rgba)| Pixels::from_rgba(w, h, rgba));
                if form.name.text.trim().is_empty() {
                    let suggested = suggest_name_from_filename(&file_name);
                    if !suggested.is_empty() {
                        form.name = TextEdit::new(suggested);
                    }
                }
                form.staged = Some(StagedEmojiImage { file_name, size, source, preview: pixels });
                form.error = None;
            }
            InspectedEmojiFile::Rejected(reason) => {
                form.error = Some(reason);
            }
        }
    }

    /// Mutable access to the "Add emoji" name field.
    pub fn emoji_add_name_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && home.emoji_manager.open
            && let ManagerMode::AddImage(form) = &mut home.emoji_manager.mode
        {
            return &mut form.name;
        }
        &mut self.stray
    }

    /// Clears the inline error after editing the "Add emoji" name field.
    pub fn emoji_add_name_changed(&mut self) {
        if let Some(form) = self.add_image_form_mut() {
            form.error = None;
        }
    }

    /// Validates and submits the "Add emoji" form: uploads the staged image to `/files`, then
    /// calls `emoji.add` once the upload completes.
    pub fn emoji_manager_submit_image(&mut self) {
        let Some((session_id, form_id)) = self.active_add_image_ids() else { return };
        let validation = self.home.as_ref().and_then(|home| {
            if !can_add(&home.store) {
                return Some(Err("You aren't allowed to add custom emoji.".to_owned()));
            }
            let ManagerMode::AddImage(form) = &home.emoji_manager.mode else { return None };
            if form.busy_label.is_some() || form.checking {
                return None;
            }
            let Some(staged) = form.staged.clone() else {
                return Some(Err("Choose, drop, or paste an image first.".to_owned()));
            };
            match validate_new_name(&home.store, &form.name.text, None) {
                Ok(name) => Some(Ok((name, staged))),
                Err(msg) => Some(Err(msg)),
            }
        });
        let Some(result) = validation else { return };
        let (name, staged) = match result {
            Ok(ok) => ok,
            Err(msg) => {
                if let Some(form) = self.add_image_form_mut() {
                    form.error = Some(msg);
                }
                return;
            }
        };

        let upload_id = EMOJI_UPLOAD_ID_BASE | form_id;
        if let Some(form) = self.add_image_form_mut() {
            form.busy_label = Some("Uploading…");
            form.upload_id = Some(upload_id);
            form.error = None;
        }

        let name_for_add = name.clone();
        self.backend.upload(
            upload_id,
            staged.file_name,
            staged.size,
            staged.source,
            |_, _| {},
            move |app, upload_res| {
                if app.active_add_image_ids() != Some((session_id, form_id)) {
                    return;
                }
                match upload_res {
                    Ok(file) => {
                        if let Some(form) = app.add_image_form_mut() {
                            form.upload_id = None;
                            form.busy_label = Some("Saving…");
                        }
                        let since = app.home.as_ref().map_or(rivet_core::EventSeq::ZERO, |h| h.store.seq());
                        app.backend.call(Add { name: name_for_add.clone(), file: file.id }, move |app, answer| {
                            if app.active_add_image_ids() != Some((session_id, form_id)) {
                                // Still apply a confirmed emoji to the store if we're in the same
                                // workspace, without mutating a closed or reopened dialog.
                                if let Ok(created) = answer
                                    && let Some(home) = &mut app.home
                                {
                                    home.store.apply_local_emoji_added(created, since);
                                }
                                return;
                            }
                            match answer {
                                Ok(created) => {
                                    let added_name = created.name.clone();
                                    if let Some(home) = &mut app.home {
                                        home.store.apply_local_emoji_added(created, since);
                                        home.emoji_manager.mode = ManagerMode::List;
                                    }
                                    app.toast(format!("Added :{added_name}:."));
                                }
                                Err(error) => {
                                    if let Some(form) = app.add_image_form_mut() {
                                        form.busy_label = None;
                                        form.error = Some(error.message);
                                    }
                                }
                            }
                        });
                    }
                    Err(error) => {
                        if let Some(form) = app.add_image_form_mut() {
                            form.upload_id = None;
                            form.busy_label = None;
                            form.error = Some(error.message);
                        }
                    }
                }
            },
        );
    }

    /// Mutable access to the "Add alias" target field.
    pub fn emoji_alias_target_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && home.emoji_manager.open
            && let ManagerMode::AddAlias(form) = &mut home.emoji_manager.mode
        {
            return &mut form.target;
        }
        &mut self.stray
    }

    /// Mutable access to the "Add alias" name field.
    pub fn emoji_alias_name_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && home.emoji_manager.open
            && let ManagerMode::AddAlias(form) = &mut home.emoji_manager.mode
        {
            return &mut form.name;
        }
        &mut self.stray
    }

    /// Clears the inline error after editing either "Add alias" field.
    pub fn emoji_alias_changed(&mut self) {
        if let Some(form) = self.add_alias_form_mut() {
            form.error = None;
        }
    }

    /// Validates and submits `emoji.alias` for the active "Add alias" form.
    pub fn emoji_manager_submit_alias(&mut self) {
        let Some((session_id, form_id)) = self.active_add_alias_ids() else { return };
        let validation = self.home.as_ref().and_then(|home| {
            if !can_add(&home.store) {
                return Some(Err("You aren't allowed to add custom emoji.".to_owned()));
            }
            let ManagerMode::AddAlias(form) = &home.emoji_manager.mode else { return None };
            if form.busy {
                return None;
            }
            Some(validate_alias(&home.store, &form.name.text, &form.target.text))
        });
        let Some(result) = validation else { return };
        let (name, target) = match result {
            Ok(pair) => pair,
            Err(msg) => {
                if let Some(form) = self.add_alias_form_mut() {
                    form.error = Some(msg);
                }
                return;
            }
        };
        if let Some(form) = self.add_alias_form_mut() {
            form.busy = true;
            form.error = None;
        }
        let since = self.home.as_ref().map_or(rivet_core::EventSeq::ZERO, |h| h.store.seq());
        self.backend.call(Alias { name, target }, move |app, answer| {
            if app.active_add_alias_ids() != Some((session_id, form_id)) {
                if let Ok(created) = answer
                    && let Some(home) = &mut app.home
                {
                    home.store.apply_local_emoji_added(created, since);
                }
                return;
            }
            match answer {
                Ok(created) => {
                    let added_name = created.name.clone();
                    if let Some(home) = &mut app.home {
                        home.store.apply_local_emoji_added(created, since);
                        home.emoji_manager.mode = ManagerMode::List;
                    }
                    app.toast(format!("Added alias :{added_name}:."));
                }
                Err(error) => {
                    if let Some(form) = app.add_alias_form_mut() {
                        form.busy = false;
                        form.error = Some(error.message);
                    }
                }
            }
        });
    }

    /// Starts inline renaming for custom emoji `id` when allowed by permissions.
    pub fn emoji_manager_start_rename(&mut self, id: EmojiId, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        let Some(entry) = home.store.custom_emoji_by_id(id) else { return };
        if !can_edit(&home.store, entry) {
            return;
        }
        let name = entry.name.clone();
        let mut edit = TextEdit::new(name.clone());
        edit.focused = true;
        edit.set_selection(0, name.len());
        home.emoji_manager.renaming = Some(InlineRename { id, original: name, edit, error: None });
        tx.focus_when_shown(format!("emoji-rename-input-{id}"), false);
    }

    /// Mutable access to the active inline emoji rename field.
    pub fn emoji_manager_rename_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.emoji_manager.renaming.as_mut()).map_or(&mut self.stray, |renaming| &mut renaming.edit)
    }

    /// Clears the inline rename validation error when the user edits the name.
    pub fn emoji_manager_rename_changed(&mut self) {
        if let Some(renaming) = self.home.as_mut().and_then(|home| home.emoji_manager.renaming.as_mut()) {
            renaming.error = None;
        }
    }

    /// Cancels inline renaming without sending any request.
    pub fn emoji_manager_cancel_rename(&mut self) {
        if let Some(home) = &mut self.home {
            home.emoji_manager.renaming = None;
        }
    }

    /// Validates and optimistically applies the active inline custom emoji rename, rolling back
    /// cleanly on server refusal without losing live events.
    pub fn emoji_manager_commit_rename(&mut self) {
        let checked = self.home.as_ref().and_then(|home| {
            let renaming = home.emoji_manager.renaming.as_ref()?;
            let entry = home.store.custom_emoji_by_id(renaming.id)?;
            if !can_edit(&home.store, entry) {
                return Some(Err("You aren't allowed to rename this custom emoji.".to_owned()));
            }
            match validate_new_name(&home.store, &renaming.edit.text, Some(renaming.id)) {
                Ok(name) => Some(Ok((renaming.id, renaming.original.clone(), name))),
                Err(msg) => Some(Err(msg)),
            }
        });
        let Some(result) = checked else { return };
        let (id, original, new_name) = match result {
            Ok(tuple) => tuple,
            Err(msg) => {
                if let Some(renaming) = self.home.as_mut().and_then(|home| home.emoji_manager.renaming.as_mut()) {
                    renaming.error = Some(msg);
                }
                return;
            }
        };
        if let Some(home) = &mut self.home {
            home.emoji_manager.renaming = None;
        }
        if new_name == original {
            return;
        }
        let pending_id = self.home.as_mut().and_then(|home| home.store.begin_emoji_rename(id, &new_name));
        let Some(pending_id) = pending_id else { return };
        self.backend.call(Rename { emoji: id, name: new_name }, move |app, answer| match answer {
            Ok(updated) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_emoji_rename(pending_id, updated);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Opens a confirmation dialog before removing custom emoji `id`, noting any aliases that
    /// will also be removed.
    pub fn ask_to_remove_emoji(&mut self, id: EmojiId) {
        let info = self.home.as_ref().and_then(|home| {
            let entry = home.store.custom_emoji_by_id(id)?;
            if !can_edit(&home.store, entry) {
                return None;
            }
            let aliases = home.store.dependent_alias_count(id);
            Some((entry.name.clone(), aliases))
        });
        let Some((name, aliases)) = info else { return };
        let body = match aliases {
            0 => format!("Removing :{name}: can't be undone. Messages using it will show :{name}:."),
            1 => format!("Removing :{name}: also removes 1 alias pointing to it. This can't be undone."),
            n => format!("Removing :{name}: also removes {n} aliases pointing to it. This can't be undone."),
        };
        self.confirm = Some(Confirm::new(format!("Remove :{name}:?"), body, "Remove", move |app| {
            app.remove_emoji(id);
        }));
    }

    /// Optimistically removes custom emoji `id` (and cascading aliases) and rolls back cleanly on
    /// refusal without losing live events.
    pub fn remove_emoji(&mut self, id: EmojiId) {
        let Some(home) = &mut self.home else { return };
        if home.emoji_manager.renaming.as_ref().is_some_and(|r| r.id == id) {
            home.emoji_manager.renaming = None;
        }
        let Some(pending_id) = home.store.begin_emoji_remove(id) else { return };
        self.backend.call(Remove { emoji: id }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_emoji_remove(pending_id);
                    home.emoji_images.remove(id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Returns `(session_id, form_id)` when the dialog is open on [`ManagerMode::AddImage`].
    fn active_add_image_ids(&self) -> Option<(u64, u64)> {
        let home = self.home.as_ref()?;
        if !home.emoji_manager.open {
            return None;
        }
        let ManagerMode::AddImage(form) = &home.emoji_manager.mode else { return None };
        Some((home.emoji_manager.session_id, form.form_id))
    }

    /// Returns `(session_id, form_id)` when the dialog is open on [`ManagerMode::AddAlias`].
    fn active_add_alias_ids(&self) -> Option<(u64, u64)> {
        let home = self.home.as_ref()?;
        if !home.emoji_manager.open {
            return None;
        }
        let ManagerMode::AddAlias(form) = &home.emoji_manager.mode else { return None };
        Some((home.emoji_manager.session_id, form.form_id))
    }

    /// Mutable access to the active [`AddImageForm`], if open.
    fn add_image_form_mut(&mut self) -> Option<&mut AddImageForm> {
        let home = self.home.as_mut()?;
        if !home.emoji_manager.open {
            return None;
        }
        match &mut home.emoji_manager.mode {
            ManagerMode::AddImage(form) => Some(form),
            ManagerMode::List | ManagerMode::AddAlias(_) => None,
        }
    }

    /// Mutable access to the active [`AddAliasForm`], if open.
    fn add_alias_form_mut(&mut self) -> Option<&mut AddAliasForm> {
        let home = self.home.as_mut()?;
        if !home.emoji_manager.open {
            return None;
        }
        match &mut home.emoji_manager.mode {
            ManagerMode::AddAlias(form) => Some(form),
            ManagerMode::List | ManagerMode::AddImage(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for custom emoji filename suggestions and validation rules.

    use super::*;

    /// Checks filename-to-shortcode normalization.
    #[test]
    fn filename_suggests_valid_custom_shortcode() {
        assert_eq!(suggest_name_from_filename("Party Parrot!!.gif"), "party_parrot");
        assert_eq!(suggest_name_from_filename("ship-it+1.png"), "ship-it+1");
        assert_eq!(suggest_name_from_filename("  spaced  name.webp"), "spaced_name");
    }
}
