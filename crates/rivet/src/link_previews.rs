//! Link preview image cache, background fetching, and message-preview actions.
//!
//! Preview images are always fetched through the signed-in [`rivet_client::api::Api`] from the
//! server's `/links/images/{id}` endpoint rather than directly from third-party hosts. Both the
//! download and raster decoding run off the UI thread with bounded size, concurrency, and memory
//! limits.

use std::collections::{HashMap, HashSet};

use rivet_client::store::Item;
use rivet_core::links::{Expand, RemovePreview, message_links};
use rivet_core::message::{Message, MessageKind};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, ErrorCode, MessageId};
use rune::{ImageLimits, Pixels};

use crate::app::{App, Home};
use crate::find::SearchTab;
use crate::pages::details;

/// Largest encoded preview image downloaded from the server, in bytes (5 MiB).
pub const MAX_PREVIEW_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Maximum decoded edge length for a preview card image, in pixels.
pub const MAX_PREVIEW_IMAGE_SIDE: u32 = 640;
/// Largest source edge accepted by the image decoder, in pixels.
const MAX_PREVIEW_IMAGE_SOURCE_SIDE: u32 = 4_096;
/// Largest source pixel count accepted by the image decoder.
const MAX_PREVIEW_IMAGE_SOURCE_PIXELS: u64 = 16_000_000;
/// Largest output RGBA allocation accepted by the image decoder, in bytes (8 MiB).
const MAX_PREVIEW_IMAGE_OUTPUT_ALLOC: u64 = 8 * 1024 * 1024;
/// Largest intermediate source allocation accepted by the image decoder, in bytes (64 MiB).
const MAX_PREVIEW_IMAGE_SOURCE_ALLOC: u64 = 64 * 1024 * 1024;
/// Maximum number of settled preview image entries kept in memory per workspace.
pub const MAX_CACHED_IMAGES: usize = 64;
/// Maximum total decoded RGBA byte budget kept in memory per workspace (32 MiB).
pub const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
/// Maximum distinct preview image paths requested for messages at or near what is on screen.
///
/// Strictly smaller than both [`MAX_CACHED_IMAGES`] and the worst-case byte capacity of
/// [`MAX_CACHED_BYTES`] at [`MAX_PREVIEW_IMAGE_SIDE`], so an idle window can never evict its own
/// working set and loop downloads.
pub const MAX_PREFETCH_IMAGES: usize = 16;
/// Maximum preview image fetches allowed to run concurrently for one workspace.
pub const MAX_IN_FLIGHT_IMAGES: usize = 6;

const _: () = assert!(MAX_PREFETCH_IMAGES <= MAX_CACHED_IMAGES, "prefetch working set must fit in image count limit");
const _: () = assert!(
    MAX_PREFETCH_IMAGES * (MAX_PREVIEW_IMAGE_SIDE as usize) * (MAX_PREVIEW_IMAGE_SIDE as usize) * 4 <= MAX_CACHED_BYTES,
    "prefetch working set must fit in decoded RGBA byte budget"
);

/// Shared static loading marker returned by [`PreviewImageCache::state`] for in-flight paths.
static LOADING_STATE: PreviewImageState = PreviewImageState::Loading;

/// Loading state of one server-stored preview image.
#[derive(Clone, Debug)]
pub enum PreviewImageState {
    /// Fetch or decode is currently running off the UI thread.
    Loading,
    /// Decoded RGBA bitmap ready to draw.
    Ready(Pixels),
    /// Download, access check, or decode failed; the card draws without an image.
    Failed,
}

/// Identifies one preview or expansion card that currently owns keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FocusedPreview {
    /// Message owning the focused card.
    pub message: MessageId,
    /// Whether the focused card is a same-workspace message expansion (`true`) or external preview (`false`).
    pub expansion: bool,
    /// Zero-based index of the card within its message's previews or expansions list.
    pub index: usize,
}

/// One settled cache entry inside [`PreviewImageCache`], tracked with its byte size and recency stamp.
#[derive(Clone, Debug)]
struct CacheEntry {
    /// Settled ready or failed state (never `Loading`; running requests live in `in_flight`).
    state: PreviewImageState,
    /// Decoded RGBA byte footprint (`0` when failed).
    bytes: usize,
    /// Monotonic touch counter used for least-recently-used eviction.
    touched: u64,
}

/// Tracks in-flight and queued `links.expand` calls for one message so edits or deletions during
/// an active call never apply stale quotes or drop newer links.
#[derive(Clone, Debug)]
struct ExpandState {
    /// Generation bumped on every post, edit, or deletion observed while a call is running.
    generation: u64,
    /// Latest message snapshot waiting to be expanded once the active request finishes.
    queued: Option<Message>,
}

/// Bounded in-memory cache of decoded link-preview images for the open workspace.
///
/// Running fetches are tracked apart from settled cache entries so cache eviction never drops an
/// active download. Evicts the least recently used settled entries whenever [`MAX_CACHED_IMAGES`]
/// or [`MAX_CACHED_BYTES`] would be exceeded, and bumps [`Self::version`] on every state change so
/// virtualized transcript rows redraw.
#[derive(Debug, Default)]
pub struct PreviewImageCache {
    /// Settled ready or failed entries keyed by server-relative image path (`/links/images/{id}`).
    entries: HashMap<String, CacheEntry>,
    /// Server-relative paths whose image fetches are currently running off the UI thread.
    in_flight: HashSet<String>,
    /// Deterministic loading placeholders seeded for demo scenes and snapshot tests.
    demo_loading: HashSet<String>,
    /// Sum of decoded RGBA bytes across all [`PreviewImageState::Ready`] entries.
    total_bytes: usize,
    /// Monotonic counter incremented on every insert or touch for LRU ordering.
    clock: u64,
    /// Monotonic version counter included in virtualized transcript row keys.
    version: u64,
    /// Preview or expansion card that currently holds keyboard focus, so its remove button stays visible.
    focused: Option<FocusedPreview>,
    /// Messages with an in-flight `links.expand` call and any edit queued behind it.
    expanding: HashMap<MessageId, ExpandState>,
}

impl PreviewImageCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic version counter bumped whenever any image state or focus changes.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Current loading state for `path`, if known.
    #[must_use]
    pub fn state(&self, path: &str) -> Option<&PreviewImageState> {
        if self.in_flight.contains(path) || self.demo_loading.contains(path) {
            return Some(&LOADING_STATE);
        }
        self.entries.get(path).map(|entry| &entry.state)
    }

    /// Whether `card` currently contains keyboard focus.
    #[must_use]
    pub fn is_focused(&self, card: FocusedPreview) -> bool {
        self.focused == Some(card)
    }

    /// Updates which preview or expansion card currently contains keyboard focus.
    pub fn set_focused(&mut self, card: FocusedPreview, inside: bool) {
        let next = if inside {
            Some(card)
        } else if self.focused == Some(card) {
            None
        } else {
            return;
        };
        if self.focused != next {
            self.focused = next;
            self.bump();
        }
    }

    /// Number of settled entries currently stored in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache has no settled entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of image fetches currently running.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// How many additional concurrent image fetches may start right now.
    #[must_use]
    pub fn remaining_slots(&self) -> usize {
        MAX_IN_FLIGHT_IMAGES.saturating_sub(self.in_flight.len())
    }

    /// Total decoded RGBA bytes currently held by ready entries.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Refreshes the LRU recency stamp of an already-cached `path` so active on-screen entries
    /// stay hot ahead of older off-screen images.
    pub fn touch(&mut self, path: &str) {
        if self.entries.contains_key(path) {
            let stamp = self.next_stamp();
            if let Some(entry) = self.entries.get_mut(path) {
                entry.touched = stamp;
            }
        }
    }

    /// Marks `path` as running if it is not already tracked and concurrency allows another fetch.
    ///
    /// Returns `true` when the caller should start a fetch, or `false` when `path` is already
    /// loading, cached, or the in-flight limit ([`MAX_IN_FLIGHT_IMAGES`]) is full.
    pub fn begin_load(&mut self, path: &str) -> bool {
        if self.in_flight.len() >= MAX_IN_FLIGHT_IMAGES {
            return false;
        }
        if self.in_flight.contains(path) || self.demo_loading.contains(path) || self.entries.contains_key(path) {
            return false;
        }
        self.in_flight.insert(path.to_owned());
        self.bump();
        true
    }

    /// Records the finished fetch `result` for `path`, clearing its in-flight slot and enforcing
    /// cache count and byte limits on settled entries only.
    pub fn finish_load(&mut self, path: &str, result: Result<Pixels, ApiError>) {
        self.in_flight.remove(path);
        self.demo_loading.remove(path);
        match result {
            Ok(pixels) => self.insert_ready(path.to_owned(), pixels),
            Err(_) => self.insert_failed(path.to_owned()),
        }
    }

    /// Seeds `path` as [`PreviewImageState::Loading`], for deterministic demo scenes and tests.
    pub fn seed_loading(&mut self, path: impl Into<String>) {
        let path = path.into();
        self.remove_existing(&path);
        self.in_flight.remove(&path);
        self.demo_loading.insert(path);
        self.bump();
    }

    /// Seeds `path` as [`PreviewImageState::Ready`] with `pixels`, for demo scenes and tests.
    pub fn seed_ready(&mut self, path: impl Into<String>, pixels: Pixels) {
        let path = path.into();
        self.in_flight.remove(&path);
        self.demo_loading.remove(&path);
        self.insert_ready(path, pixels);
    }

    /// Seeds `path` as [`PreviewImageState::Failed`], for deterministic demo scenes and tests.
    pub fn seed_failed(&mut self, path: impl Into<String>) {
        let path = path.into();
        self.in_flight.remove(&path);
        self.demo_loading.remove(&path);
        self.insert_failed(path);
    }

    /// Inserts a ready bitmap and evicts oldest settled entries until within bounds.
    fn insert_ready(&mut self, path: String, pixels: Pixels) {
        self.remove_existing(&path);
        let bytes = pixel_bytes(&pixels);
        let stamp = self.next_stamp();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(path.clone(), CacheEntry { state: PreviewImageState::Ready(pixels), bytes, touched: stamp });
        self.evict_if_needed(Some(&path));
        self.bump();
    }

    /// Inserts a failed marker and evicts oldest settled entries until within bounds.
    fn insert_failed(&mut self, path: String) {
        self.remove_existing(&path);
        let stamp = self.next_stamp();
        self.entries.insert(path.clone(), CacheEntry { state: PreviewImageState::Failed, bytes: 0, touched: stamp });
        self.evict_if_needed(Some(&path));
        self.bump();
    }

    /// Removes any existing settled entry for `path` and adjusts [`Self::total_bytes`].
    fn remove_existing(&mut self, path: &str) {
        if let Some(prev) = self.entries.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
    }

    /// Evicts least-recently-used settled entries (excluding `keep`) until both entry count and
    /// byte budget are within limits. Running requests in [`Self::in_flight`] are never evicted.
    fn evict_if_needed(&mut self, keep: Option<&str>) {
        while self.entries.len() > MAX_CACHED_IMAGES || self.total_bytes > MAX_CACHED_BYTES {
            let need_bytes = self.total_bytes > MAX_CACHED_BYTES;
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| keep.is_none_or(|k| k != key.as_str()) && (!need_bytes || entry.bytes > 0))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
                .or_else(|| {
                    self.entries
                        .iter()
                        .filter(|(key, _)| keep.is_none_or(|k| k != key.as_str()))
                        .min_by_key(|(_, entry)| entry.touched)
                        .map(|(key, _)| key.clone())
                });
            let Some(victim) = victim else { break };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    /// Advances and returns the next LRU timestamp.
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Advances the redraw version counter.
    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }
}

/// Computes the RGBA byte footprint of a decoded [`Pixels`] bitmap.
fn pixel_bytes(pixels: &Pixels) -> usize {
    let (width, height) = pixels.size();
    (width as usize).saturating_mul(height as usize).saturating_mul(4)
}

/// Decodes encoded image `bytes` into a bounded [`Pixels`] bitmap, refusing oversized or invalid
/// inputs.
///
/// Intended to run on a background worker thread via [`crate::backend::Backend::fetch_image`].
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`] if `bytes` cannot be decoded or exceeds the
/// safe raster limits.
pub fn decode_preview_image(bytes: &[u8]) -> Result<Pixels, ApiError> {
    let limits = ImageLimits::new()
        .with_max_side(MAX_PREVIEW_IMAGE_SIDE)
        .with_max_alloc(MAX_PREVIEW_IMAGE_OUTPUT_ALLOC)
        .with_max_source_side(MAX_PREVIEW_IMAGE_SOURCE_SIDE)
        .with_max_source_pixels(MAX_PREVIEW_IMAGE_SOURCE_PIXELS)
        .with_max_source_alloc(MAX_PREVIEW_IMAGE_SOURCE_ALLOC)
        .with_first_frame_only(true);
    let (width, height, rgba) = rune::raster_rgba_contain(bytes, MAX_PREVIEW_IMAGE_SIDE, MAX_PREVIEW_IMAGE_SIDE, limits)
        .map_err(|_| ApiError::new(ErrorCode::Invalid, "Couldn't decode the preview image."))?;
    Ok(Pixels::from_rgba(width, height, rgba))
}

/// Deterministic illustration style for demo link-preview snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoImage {
    /// Warm architectural dawn gradient with subtle horizon bands (hardware release notes).
    WarmHorizon,
    /// Cool coastal slate gradient with crisp geometric bars (engineering blog post).
    CoastalChart,
}

/// Generates a calm 16:9 [`Pixels`] illustration for deterministic demo scenes and tests.
#[must_use]
pub fn demo_card_image(kind: DemoImage) -> Pixels {
    const W: u32 = 480;
    const H: u32 = 270;
    let mut rgba = Vec::with_capacity((W * H * 4) as usize);
    let (top, bottom, band, accent) = match kind {
        DemoImage::WarmHorizon => ([224u8, 170, 126], [84u8, 56, 48], [164u8, 102, 72], [244u8, 214, 178]),
        DemoImage::CoastalChart => ([116u8, 152, 184], [42u8, 62, 86], [74u8, 106, 138], [186u8, 212, 232]),
    };

    for y in 0..H {
        let ty = y as f32 / (H - 1) as f32;
        for x in 0..W {
            let tx = x as f32 / (W - 1) as f32;
            let mut rgb = [lerp_u8(top[0], bottom[0], ty), lerp_u8(top[1], bottom[1], ty), lerp_u8(top[2], bottom[2], ty)];
            // Soft anti-aliased disc accent in the upper right quadrant behind the horizon ridges.
            let dist = ((x as f32 - 356.0).hypot(y as f32 - 84.0) - 36.0) / 1.5;
            let disc_alpha = (1.0 - dist.clamp(0.0, 1.0)) * 0.85;
            if disc_alpha > 0.0 {
                rgb = blend_rgb(rgb, accent, disc_alpha);
            }
            // Anti-aliased stepped horizon ridges in the lower third for a calm editorial card.
            let ridge = 0.58 + 0.08 * (tx * 5.2).sin() + 0.04 * (tx * 11.0).cos();
            let ridge_alpha = ((ty - ridge) * H as f32 / 1.5).clamp(0.0, 1.0);
            if ridge_alpha > 0.0 {
                let ridge_col = blend_rgb(band, bottom, ((ty - ridge) / 0.32).clamp(0.0, 1.0));
                rgb = blend_rgb(rgb, ridge_col, ridge_alpha);
            }
            let foreground = 0.74 + 0.05 * (tx * 3.8 + 1.4).sin();
            let fg_alpha = ((ty - foreground) * H as f32 / 1.5).clamp(0.0, 1.0);
            if fg_alpha > 0.0 {
                let fg_col = blend_rgb(bottom, [24, 24, 28], 0.28);
                rgb = blend_rgb(rgb, fg_col, fg_alpha);
            }
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    Pixels::from_rgba(W, H, rgba)
}

/// Blends two RGB colours by factor `t` in `[0.0, 1.0]`.
fn blend_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [lerp_u8(a[0], b[0], t), lerp_u8(a[1], b[1], t), lerp_u8(a[2], b[2], t)]
}

/// Linearly interpolates between two colour channel bytes with `t` clamped to `[0.0, 1.0]`.
fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    let value = f32::from(a) + (f32::from(b) - f32::from(a)) * t;
    value.round().clamp(0.0, 255.0) as u8
}

/// Returns `true` when the signed-in member may remove previews on `message`, matching
/// `rivet-server`'s `links.remove` authorization (author or admin/owner in an unarchived channel).
#[must_use]
pub fn can_remove_preview(home: &Home, message: &Message) -> bool {
    if message.deleted || message.kind != MessageKind::Text {
        return false;
    }
    let Some(entry) = home.store.channel(message.channel) else {
        return false;
    };
    if entry.channel.archived {
        return false;
    }
    message.author == home.store.me().id || home.store.me().role >= Role::Admin
}

/// Yields indices into a slice of length `len` centered at `focus` (fanning outward), or from the
/// end backward when `focus` is `None` and `newest_first` is `true`, or forward from `0` otherwise.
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

/// Link-preview actions and background loaders on [`App`].
impl App {
    /// Optimistically removes one preview (`url = Some(...)`) or every preview (`url = None`) on
    /// `message`, sending `links.remove` and rolling back with an error toast if the server refuses.
    pub fn remove_link_preview(&mut self, channel: ChannelId, message: MessageId, url: Option<String>) {
        let Some(pending) = self.home.as_mut().and_then(|home| home.store.begin_remove_preview(channel, message, url.clone())) else {
            return;
        };
        self.backend.call(RemovePreview { message, url }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_remove_preview(pending);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Updates which preview or expansion card owns keyboard focus so its remove button stays shown.
    pub(crate) fn set_focused_preview(&mut self, card: FocusedPreview, inside: bool) {
        if let Some(home) = &mut self.home {
            home.link_previews.set_focused(card, inside);
        }
    }

    /// Starts background fetches for a bounded set of preview images ([`MAX_PREFETCH_IMAGES`]) at
    /// or near what is currently on screen, running at most [`MAX_IN_FLIGHT_IMAGES`] requests at
    /// once.
    ///
    /// Closed dialogs and inactive tabs are skipped so pictures are never fetched for views the
    /// reader hasn't opened. Because [`MAX_PREFETCH_IMAGES`] fits strictly inside the cache count
    /// and byte limits, an idle window always settles to zero requests even when hundreds of
    /// messages with pictures are loaded.
    pub(crate) fn request_preview_images(&mut self) {
        if !self.preferences.show_link_previews || !self.preferences.show_link_preview_images {
            return;
        }
        let open_pins_channel = self.details.channel.filter(|_| self.details.tab == details::Tab::Pins);
        let search_messages_open = self.search.is_open() && self.search.tab == SearchTab::Messages;
        let search_selected = self.search.selected;

        // Collect at most `MAX_PREFETCH_IMAGES` distinct image paths (whether cached, loading, or
        // missing) prioritized around what is currently on screen.
        let active_paths: Vec<String> = {
            let Some(home) = &self.home else { return };
            let mut active = Vec::with_capacity(MAX_PREFETCH_IMAGES);
            let mut seen = HashSet::with_capacity(MAX_PREFETCH_IMAGES);
            let mut consider = |msg: &Message| -> bool {
                if msg.deleted {
                    return active.len() < MAX_PREFETCH_IMAGES;
                }
                for preview in &msg.previews {
                    if active.len() >= MAX_PREFETCH_IMAGES {
                        return false;
                    }
                    let Some(path) = preview.image.as_deref() else { continue };
                    if path.starts_with("/links/images/") && seen.insert(path.to_owned()) {
                        active.push(path.to_owned());
                    }
                }
                active.len() < MAX_PREFETCH_IMAGES
            };

            let mut has_room = true;
            if let Some(channel) = open_pins_channel
                && let Some(pins) = home.store.pins(channel)
            {
                for pin in pins {
                    has_room = consider(&pin.message);
                    if !has_room {
                        break;
                    }
                }
            }
            if has_room && search_messages_open {
                let hits = &self.search.messages.hits;
                for idx in priority_indices(hits.len(), search_selected, false) {
                    has_room = consider(&hits[idx].message);
                    if !has_room {
                        break;
                    }
                }
            }
            for transcript in [Some(&home.transcript), home.thread.as_ref()].into_iter().flatten() {
                if !has_room {
                    break;
                }
                let Some(timeline) = transcript.timeline(&home.store) else { continue };
                let items = timeline.items();
                let focus_idx =
                    transcript.selected().and_then(|sel| items.iter().position(|item| matches!(item, Item::Message(msg) if msg.id == sel)));
                for idx in priority_indices(items.len(), focus_idx, true) {
                    if let Item::Message(msg) = &items[idx] {
                        has_room = consider(msg);
                        if !has_room {
                            break;
                        }
                    }
                }
            }
            active
        };

        if active_paths.is_empty() {
            return;
        }

        // Keep already-cached on-screen paths hot in LRU before starting missing fetches.
        if let Some(home) = &mut self.home {
            for path in &active_paths {
                home.link_previews.touch(path);
            }
        }

        for path in active_paths {
            let started = self.home.as_mut().is_some_and(|home| home.link_previews.begin_load(&path));
            if !started {
                if self.home.as_ref().is_some_and(|home| home.link_previews.remaining_slots() == 0) {
                    break;
                }
                continue;
            }
            let path_for_done = path.clone();
            self.backend.fetch_image(path, MAX_PREVIEW_IMAGE_BYTES, decode_preview_image, move |app, answer| {
                if let Some(home) = &mut app.home {
                    home.link_previews.finish_load(&path_for_done, answer);
                }
            });
        }
    }

    /// Requests per-reader same-workspace message expansions via `links.expand` when a posted or
    /// edited `message` contains a `rivet://` link into the open workspace.
    ///
    /// If an edit or deletion arrives while an earlier `links.expand` request for the same message
    /// is still running, the older answer is discarded on arrival and a fresh request is started
    /// for the latest links so edited messages never show stale quotes.
    pub(crate) fn request_expansions_for(&mut self, message: &Message) {
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let id = message.id;
        let needs_expand = !message.deleted
            && message.kind == MessageKind::Text
            && message_links(&message.text).into_iter().any(|(_, link)| link.workspace == workspace);

        // If a request for `id` is already in flight, bump its generation so its stale answer is
        // ignored and record the latest message to re-expand once the in-flight request completes.
        if let Some(state) = home.link_previews.expanding.get_mut(&id) {
            state.generation = state.generation.wrapping_add(1);
            state.queued = if needs_expand { Some(message.clone()) } else { None };
            return;
        }

        if !needs_expand {
            return;
        }

        let since = home.store.seq();
        let expected_gen = 1_u64;
        let expected_text = message.text.clone();
        let channel = message.channel;
        let thread = message.thread;
        home.link_previews.expanding.insert(id, ExpandState { generation: expected_gen, queued: None });

        self.backend.call(Expand { messages: vec![id] }, move |app, answer| {
            let queued_next = {
                let Some(home) = &mut app.home else { return };
                let Some(state) = home.link_previews.expanding.remove(&id) else { return };
                if state.generation != expected_gen {
                    // An edit or deletion occurred while this request was in flight: drop the
                    // stale answer and re-expand the latest message if it still has links.
                    state.queued
                } else {
                    if let Ok(output) = answer {
                        let still_matches =
                            home.store.find_message(channel, thread, id).is_none_or(|cur| !cur.deleted && cur.text == expected_text);
                        if still_matches {
                            let valid_urls: HashSet<String> = message_links(&expected_text)
                                .into_iter()
                                .filter(|(_, link)| link.workspace == workspace)
                                .map(|(url, _)| url)
                                .collect();
                            let list =
                                output.expansions.into_iter().filter(|exp| exp.source == id && valid_urls.contains(&exp.url)).collect();
                            home.store.set_expansions_since(id, since, list);
                        }
                    }
                    None
                }
            };
            if let Some(latest) = queued_next {
                app.request_expansions_for(&latest);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for the bounded preview image cache and concurrency limits.

    use super::*;

    /// Checks that inserting more than `MAX_CACHED_IMAGES` evicts the least recently used entries
    /// while keeping total decoded bytes under `MAX_CACHED_BYTES`, and never evicts `in_flight`.
    #[test]
    fn cache_evicts_oldest_entries_beyond_count_limit_without_evicting_in_flight() {
        let mut cache = PreviewImageCache::new();
        assert!(cache.begin_load("/links/images/active"));
        for i in 0..(MAX_CACHED_IMAGES + 8) {
            let px = Pixels::from_rgba(2, 2, vec![255; 16]);
            cache.seed_ready(format!("/links/images/{i}"), px);
        }
        assert!(cache.len() <= MAX_CACHED_IMAGES);
        assert!(cache.total_bytes() <= MAX_CACHED_BYTES);
        assert!(cache.state("/links/images/0").is_none());
        assert!(cache.state(&format!("/links/images/{}", MAX_CACHED_IMAGES + 7)).is_some());
        // Active in-flight fetch was never evicted by cache churn.
        assert!(matches!(cache.state("/links/images/active"), Some(PreviewImageState::Loading)));
        assert_eq!(cache.in_flight_count(), 1);
    }

    /// Checks that `begin_load` deduplicates paths and enforces `MAX_IN_FLIGHT_IMAGES`.
    #[test]
    fn begin_load_deduplicates_and_caps_concurrency() {
        let mut cache = PreviewImageCache::new();
        for i in 0..MAX_IN_FLIGHT_IMAGES {
            assert!(cache.begin_load(&format!("/links/images/r{i}")));
        }
        // Concurrency cap refuses additional fetches until one completes.
        assert!(!cache.begin_load("/links/images/overflow"));
        assert!(!cache.begin_load("/links/images/r0"));

        cache.finish_load("/links/images/r0", Err(ApiError::invalid("bad")));
        assert!(matches!(cache.state("/links/images/r0"), Some(PreviewImageState::Failed)));
        assert!(!cache.begin_load("/links/images/r0"));
        assert!(cache.begin_load("/links/images/overflow"));
    }
}
