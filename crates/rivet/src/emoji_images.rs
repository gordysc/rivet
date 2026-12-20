//! Asynchronous loading, decoding, and bounded caching of custom workspace emoji pictures.
//!
//! Images are downloaded through `GET /emoji/{id}` with a strict [`MAX_IMAGE_BYTES`] cap and
//! decoded off the UI thread into [`Pixels`] handles. Animated GIFs keep both an animating handle
//! and a paused frame-0 handle so reduced motion stops movement immediately without re-downloading.
//! Backed by [`BoundedImageCache`] so running downloads stay apart from settled entries and are
//! never evicted to make room. Until an image finishes decoding (or if downloading/decoding fails
//! or the emoji is removed), callers receive `None` and show `:name:` text instead.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use rivet_client::store::{Item, Store};
use rivet_core::EmojiId;
use rivet_core::emoji::{MAX_IMAGE_BYTES, MAX_IMAGE_SIDE};
use rivet_core::markup::{self, Block, Inline};
use rivet_core::member::Member;
use rivet_core::message::Message;
use rivet_core::scheduled::ScheduledStatus;
use rune::{AnimationControl, ImageCache, ImageLimits, Pixels};

use crate::app::{App, Home, Place};
use crate::compose;
use crate::find::SearchTab;
use crate::image_cache::BoundedImageCache;
use crate::later::{self, LaterTab};
use crate::pages::details;

/// Maximum decoded custom emoji entries retained in memory per workspace.
pub const MAX_CACHE_ENTRIES: usize = 256;
/// Maximum total decoded byte budget retained across all cached custom emoji (16 MiB).
pub const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum decoded pixel allocation allowed for a single custom emoji (4 MiB).
pub const MAX_DECODE_ALLOC: u64 = 4 * 1024 * 1024;
/// Maximum distinct custom emoji IDs considered active on screen during one prefetch pass.
///
/// Strictly smaller than both [`MAX_CACHE_ENTRIES`] and the static-emoji byte capacity of
/// [`MAX_CACHE_BYTES`] minus one [`MAX_DECODE_ALLOC`] margin, so an idle window always settles to
/// zero requests even when more custom emoji are visible than the cache can hold.
pub const MAX_PREFETCH_EMOJI: usize = 128;
/// Maximum concurrent `GET /emoji/{id}` downloads started at once.
pub const MAX_IN_FLIGHT: usize = 8;

const _: () = assert!(MAX_PREFETCH_EMOJI <= MAX_CACHE_ENTRIES, "prefetch working set must fit in emoji count limit");
const _: () = assert!(
    MAX_PREFETCH_EMOJI * (MAX_IMAGE_SIDE as usize) * (MAX_IMAGE_SIDE as usize) * 4 + (MAX_DECODE_ALLOC as usize) <= MAX_CACHE_BYTES,
    "prefetch static working set plus one max animated margin must fit in byte budget"
);

/// Decoded static and optional animated [`Pixels`] produced off the UI thread.
#[derive(Clone, Debug)]
pub struct DecodedEmoji {
    /// Pixel handle that plays animation frames when the source is an animated GIF.
    pub animated: Pixels,
    /// Pixel handle pinned to frame 0 for reduced motion (identical to `animated` for stills).
    pub still: Pixels,
    /// Approximate decoded memory footprint in bytes, used to enforce [`MAX_CACHE_BYTES`].
    pub bytes: usize,
    /// Whether the decoded picture has multiple animation frames.
    pub is_animated: bool,
}

/// Settled cache payload stored inside [`EmojiImages`].
#[derive(Clone, Debug)]
enum CachedEmoji {
    /// Decoded and ready to paint.
    Ready(DecodedEmoji),
    /// Download or decode failed; avoids re-requesting on every frame.
    Failed,
}

/// Bounded in-memory cache and background fetch tracker for custom emoji pictures.
#[derive(Debug)]
pub struct EmojiImages {
    /// Settled ready/failed entries and running fetches keyed by backing image [`EmojiId`].
    cache: BoundedImageCache<EmojiId, CachedEmoji>,
}

impl Default for EmojiImages {
    fn default() -> Self {
        Self::new()
    }
}

impl EmojiImages {
    /// Creates an empty cache with [`MAX_CACHE_ENTRIES`], [`MAX_CACHE_BYTES`], and [`MAX_IN_FLIGHT`].
    #[must_use]
    pub fn new() -> Self {
        Self { cache: BoundedImageCache::new(MAX_CACHE_ENTRIES, MAX_CACHE_BYTES, MAX_IN_FLIGHT) }
    }

    /// Monotonic version counter bumped whenever cached pictures change, for `virtual_rows_version`.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.cache.version()
    }

    /// Returns the ready [`Pixels`] handle for `id`, honouring `reduced_motion` for animated GIFs.
    ///
    /// Returns `None` while the image is still downloading/decoding, when it failed, or when it
    /// has not been cached yet.
    #[must_use]
    pub fn pixels(&self, id: EmojiId, reduced_motion: bool) -> Option<&Pixels> {
        match self.cache.get(&id)? {
            CachedEmoji::Ready(decoded) => Some(if reduced_motion { &decoded.still } else { &decoded.animated }),
            CachedEmoji::Failed => None,
        }
    }

    /// Returns whether `id` is cached as an animated multi-frame image.
    #[must_use]
    pub fn is_animated(&self, id: EmojiId) -> bool {
        matches!(self.cache.get(&id), Some(CachedEmoji::Ready(decoded)) if decoded.is_animated)
    }

    /// Whether a download/decode for `id` is currently running.
    #[must_use]
    pub fn is_in_flight(&self, id: EmojiId) -> bool {
        self.cache.is_in_flight(&id)
    }

    /// Number of running downloads currently in flight.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.cache.in_flight_count()
    }

    /// How many additional concurrent emoji downloads may start right now.
    #[must_use]
    pub fn remaining_slots(&self) -> usize {
        self.cache.remaining_slots()
    }

    /// Number of settled entries currently stored in the cache (ready + failed).
    #[must_use]
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Whether the cache currently holds no settled entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Total approximate decoded bytes currently retained in the cache.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.cache.total_bytes()
    }

    /// Refreshes the LRU recency stamp of an already-cached `id`.
    pub fn touch(&mut self, id: EmojiId) {
        self.cache.touch(&id);
    }

    /// Reserves an in-flight download slot for `id` if it is neither already running nor cached
    /// and concurrency allows another fetch.
    pub fn begin_load(&mut self, id: EmojiId) -> bool {
        self.cache.begin_load(id)
    }

    /// Inserts pre-built [`Pixels`] directly into the cache, for deterministic demo scenes and
    /// tests.
    pub fn insert_demo(&mut self, id: EmojiId, animated: Pixels, still: Pixels, is_animated: bool) {
        let decoded = DecodedEmoji { animated, still, bytes: 64 * 64 * 4, is_animated };
        self.insert_decoded(id, decoded);
    }

    /// Stores a decoded image into the cache, clearing any in-flight slot and evicting
    /// least-recently-used settled entries if over budget.
    pub fn insert_decoded(&mut self, id: EmojiId, decoded: DecodedEmoji) {
        let bytes = decoded.bytes;
        self.cache.insert(id, CachedEmoji::Ready(decoded), bytes);
    }

    /// Marks `id` as failed so the UI falls back to `:name:` without hammering the server.
    pub fn mark_failed(&mut self, id: EmojiId) {
        self.cache.insert(id, CachedEmoji::Failed, 0);
    }

    /// Removes `id` from both settled entries and in-flight tracking, for example after
    /// `Event::EmojiRemoved`.
    pub fn remove(&mut self, id: EmojiId) {
        self.cache.remove(&id);
    }

    /// Removes any cached or in-flight images whose [`EmojiId`] no longer exists in `store`.
    pub fn prune_removed(&mut self, store: &Store) {
        let live_ids: HashSet<EmojiId> = store.custom_emojis().filter(|emoji| emoji.image().is_some()).map(|emoji| emoji.id).collect();
        self.cache.retain(|id| live_ids.contains(id));
    }

    /// Returns the total cached byte footprint of `active_ids` that are already settled.
    fn active_cached_bytes(&self, active_ids: &[EmojiId]) -> usize {
        active_ids.iter().fold(0usize, |acc, id| acc.saturating_add(self.cache.entry_bytes(id)))
    }
}

/// Decodes custom emoji image bytes off the UI thread with strict dimension, pixel, and byte
/// limits.
///
/// Animated GIFs return both an animating [`Pixels`] handle and a paused frame-0 handle for
/// reduced motion.
///
/// # Errors
///
/// Returns a short diagnostic string when `bytes` is empty, exceeds [`MAX_IMAGE_BYTES`], or fails
/// decoding under [`ImageLimits`].
pub fn decode_emoji_bytes(bytes: &[u8]) -> Result<DecodedEmoji, String> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err("Custom emoji image size out of bounds.".into());
    }
    let limits = ImageLimits::new()
        .with_max_side(MAX_IMAGE_SIDE)
        .with_max_pixels(u64::from(MAX_IMAGE_SIDE) * u64::from(MAX_IMAGE_SIDE))
        .with_max_alloc(MAX_DECODE_ALLOC)
        .with_max_encoded_bytes(MAX_IMAGE_BYTES as u64);
    // A dedicated cache with a no-op waker lets `wait()` complete synchronously on this worker
    // thread while the returned `Pixels` keeps the decoded `Arc` alive after `cache` drops.
    let cache = ImageCache::new(Arc::new(|| {}));
    let image = cache.load_with_limits(bytes.to_vec(), limits);
    image.wait().map_err(|err| err.0.clone())?;
    let is_animated = image.is_animated();
    let animated = image.pixels().clone();
    let still = if is_animated {
        let control = AnimationControl::new();
        control.pause();
        control.seek_frame(0);
        image.controlled(&control)
    } else {
        animated.clone()
    };
    let decoded_bytes = image.decoded_bytes().max(4);
    Ok(DecodedEmoji { animated, still, bytes: decoded_bytes, is_animated })
}

/// Builds a crisp deterministic square [`Pixels`] badge for demo scenes and snapshots.
#[must_use]
pub fn demo_badge_pixels(bg: [u8; 3], fg: [u8; 3], ring: [u8; 3]) -> Pixels {
    const SIDE: u32 = 64;
    let center = (SIDE as f32) * 0.5;
    let mut rgba = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let dist = dx.hypot(dy);
            if dist > 29.5 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else if dist > 25.0 {
                rgba.extend_from_slice(&[ring[0], ring[1], ring[2], 255]);
            } else {
                // Draw a small crisp diamond sparkle in the center of the badge.
                let diamond = dx.abs() + dy.abs();
                let rgb = if diamond < 12.0 { fg } else { bg };
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
    }
    Pixels::from_rgba(SIDE, SIDE, rgba)
}

/// Bounded collector of distinct custom emoji [`EmojiId`]s prioritized around what is on screen.
struct WorkingSet<'a> {
    /// Workspace store used to resolve short names and alias chains to backing image IDs.
    store: &'a Store,
    /// Distinct IDs collected in priority order (capped at [`MAX_PREFETCH_EMOJI`]).
    ids: Vec<EmojiId>,
    /// Fast deduplication set matching [`Self::ids`].
    seen: HashSet<EmojiId>,
}

impl<'a> WorkingSet<'a> {
    /// Creates an empty working-set collector capped at [`MAX_PREFETCH_EMOJI`].
    fn new(store: &'a Store) -> Self {
        Self { store, ids: Vec::with_capacity(MAX_PREFETCH_EMOJI), seen: HashSet::with_capacity(MAX_PREFETCH_EMOJI) }
    }

    /// Returns `true` when the working set still has room for more distinct IDs.
    fn has_room(&self) -> bool {
        self.ids.len() < MAX_PREFETCH_EMOJI
    }

    /// Adds a resolved image `id` if distinct and within [`MAX_PREFETCH_EMOJI`].
    fn push_id(&mut self, id: EmojiId) -> bool {
        if !self.has_room() {
            return false;
        }
        if self.seen.insert(id) {
            self.ids.push(id);
        }
        self.has_room()
    }

    /// Resolves `name` (with or without colons) to a custom image ID and adds it if present.
    fn push_name(&mut self, name: &str) -> bool {
        let clean = name.trim().trim_matches(':');
        if clean.is_empty() || clean.contains("::skin-tone-") {
            return self.has_room();
        }
        if let Some(emoji) = self.store.resolve_emoji_image(clean) {
            return self.push_id(emoji.id);
        }
        self.has_room()
    }

    /// Scans markup `text` for `:emoji:` tokens and adds any matching custom emoji IDs.
    fn push_markup(&mut self, text: &str) -> bool {
        if !text.contains(':') || !self.has_room() {
            return self.has_room();
        }
        let blocks = markup::parse(text);
        for block in &blocks {
            match block {
                Block::Paragraph(inlines) | Block::Quote(inlines) => {
                    if !self.push_inlines(inlines) {
                        return false;
                    }
                }
                Block::List(items) => {
                    for item in items {
                        if !self.push_inlines(&item.content) {
                            return false;
                        }
                    }
                }
                Block::Code { .. } => {}
            }
        }
        self.has_room()
    }

    /// Adds any custom emoji inside `inlines`.
    fn push_inlines(&mut self, inlines: &[Inline]) -> bool {
        for inline in inlines {
            if let Inline::Emoji(name) = inline
                && !self.push_name(name)
            {
                return false;
            }
        }
        self.has_room()
    }

    /// Adds custom emoji referenced in `message`'s body, forwarded body, reactions, and expansions.
    fn push_message(&mut self, message: &Message) -> bool {
        if message.deleted {
            return self.has_room();
        }
        if !self.push_markup(&message.text) {
            return false;
        }
        if let Some(forwarded) = &message.forwarded
            && !self.push_markup(&forwarded.text)
        {
            return false;
        }
        for reaction in &message.reactions {
            if !self.push_name(&reaction.emoji) {
                return false;
            }
        }
        for expansion in self.store.expansions(message.id) {
            if !self.push_markup(&expansion.text) {
                return false;
            }
        }
        self.has_room()
    }

    /// Adds the custom emoji of `member`'s active status at `now`, if any.
    fn push_member_status(&mut self, member: &Member, now: jiff::Timestamp) -> bool {
        if let Some(status) = member.active_status(now) {
            return self.push_name(&status.emoji);
        }
        self.has_room()
    }
}

/// Yields indices into a slice of length `len` fanning outward from `focus`, or newest-first /
/// oldest-first when `focus` is `None`.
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

/// Yields indices into a slice of length `len` covering `visible` first, then fanning outward
/// symmetrically from the visible window.
fn visible_window_indices(len: usize, visible: Range<usize>) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let start = visible.start.min(len);
    let end = visible.end.min(len);
    let (start, end) = if start < end { (start, end) } else { (0, len.min(12)) };
    let mut order = Vec::with_capacity(len);
    for idx in start..end {
        order.push(idx);
    }
    let mut step = 0usize;
    while order.len() < len {
        if let Some(after) = end.checked_add(step)
            && after < len
        {
            order.push(after);
        }
        if let Some(before) = start.checked_sub(step + 1) {
            order.push(before);
        }
        step += 1;
    }
    order
}

/// Scans `app` and `home` for at most [`MAX_PREFETCH_EMOJI`] distinct custom emoji IDs currently
/// visible or open in the UI so they can be fetched off the UI thread without thrashing the cache.
fn collect_needed_ids(app: &App, home: &Home) -> Vec<EmojiId> {
    if home.store.custom_emojis().len() == 0 {
        return Vec::new();
    }
    let mut set = WorkingSet::new(&home.store);

    // 1. Open emoji picker: prioritize custom entries in the visible scrolled rows first, then
    // fan outward so mouse scrolling loads pictures beyond `MAX_PREFETCH_EMOJI`.
    if let Some(picker) = &home.emoji_picker {
        let rows = &picker.layout.rows;
        let entries = &picker.layout.entries;
        for row_idx in visible_window_indices(rows.len(), picker.visible_rows.clone()) {
            if let crate::emoji_picker::PickerRow::Grid { start, len, .. } = rows[row_idx] {
                for entry in &entries[start..start + len] {
                    if matches!(entry.kind, crate::emoji_picker::EntryKind::Custom { .. }) && !set.push_name(&entry.shortcode) {
                        return set.ids;
                    }
                }
            }
        }
    }

    // The bar can be the only place that uses a workspace emoji.
    if let Some(form) = &home.bookmarks.form
        && !set.push_name(&form.emoji)
    {
        return set.ids;
    }
    for name in home.links().iter().filter_map(|link| link.emoji.as_deref()) {
        if !set.push_name(name) {
            return set.ids;
        }
    }

    // 2. Open custom emoji management dialog: prioritize visible scrolled filtered rows first,
    // then fan outward so scrolling past `MAX_PREFETCH_EMOJI` loads later rows.
    if home.emoji_manager.is_open() {
        let filtered = home.emoji_manager.filtered(&home.store);
        for idx in visible_window_indices(filtered.len(), home.emoji_manager.visible_rows.clone()) {
            if !set.push_name(&filtered[idx].name) {
                return set.ids;
            }
        }
    }

    // 3. Open status dialog, profile pane, or hover card.
    if let Some(dialog) = &app.profile.status_dialog
        && !set.push_name(&dialog.emoji)
    {
        return set.ids;
    }
    for member_id in [app.profile.open, app.profile.hover.as_ref().map(|h| h.member), Some(home.store.me().id)].into_iter().flatten() {
        if let Some(member) = home.store.member(member_id)
            && !set.push_member_status(member, app.now)
        {
            return set.ids;
        }
    }

    // 4. Open channel details pins & members tabs.
    if let Some(channel) = app.details.channel {
        match app.details.tab {
            details::Tab::Pins => {
                if let Some(pins) = home.store.pins(channel) {
                    for pin in pins {
                        if !set.push_message(&pin.message) {
                            return set.ids;
                        }
                    }
                }
            }
            details::Tab::Members => {
                for member in home.store.members() {
                    if !set.push_member_status(member, app.now) {
                        return set.ids;
                    }
                }
            }
            _ => {}
        }
    }

    // 5. Open search results (message hits and people hits).
    if app.search.is_open() {
        match app.search.tab {
            SearchTab::Messages => {
                let hits = &app.search.messages.hits;
                for idx in priority_indices(hits.len(), app.search.selected, false) {
                    let hit = &hits[idx];
                    if !set.push_markup(&hit.excerpt.text) || !set.push_message(&hit.message) {
                        return set.ids;
                    }
                }
            }
            SearchTab::People => {
                for member in &app.search.server_members {
                    if !set.push_member_status(member, app.now) {
                        return set.ids;
                    }
                }
                for member in home.store.members() {
                    if !set.push_member_status(member, app.now) {
                        return set.ids;
                    }
                }
            }
            _ => {}
        }
    }

    // 6. Open Later page: scan the active tab (saved messages, reminders, scheduled messages,
    // drafts, or sent messages) so custom emoji used only in Later still load.
    if home.later.open {
        match home.later.tab {
            LaterTab::Saved => {
                for record in home.store.saved_items(home.later.saved_filter) {
                    if let Some(message) = &record.message {
                        if !set.push_message(message) {
                            return set.ids;
                        }
                        if let Some(author) = home.store.member(message.author)
                            && !set.push_member_status(author, app.now)
                        {
                            return set.ids;
                        }
                    }
                }
            }
            LaterTab::Reminders => {
                let show_completed = home.later.show_completed_reminders;
                for reminder in home.store.reminders().into_iter().filter(|r| show_completed || r.completed_at.is_none()) {
                    if !set.push_markup(&reminder.text) {
                        return set.ids;
                    }
                    if let (Some(ch), Some(msg_id)) = (reminder.channel, reminder.message)
                        && let Some(msg) = home.store.find_message(ch, None, msg_id)
                        && !set.push_message(msg)
                    {
                        return set.ids;
                    }
                }
            }
            LaterTab::Scheduled => {
                for msg in home.store.scheduled_messages().into_iter().filter(|m| m.status != ScheduledStatus::Sent) {
                    if !set.push_markup(&msg.text) {
                        return set.ids;
                    }
                }
            }
            LaterTab::Drafts => {
                let mut rows: Vec<(Option<jiff::Timestamp>, Place, String)> = later::active_draft_places(home)
                    .into_iter()
                    .map(|place| {
                        let local_text = home.drafts.get(&place).map(compose::to_markup).filter(|t| !t.trim().is_empty());
                        let synced = home.store.draft(place.channel, place.thread);
                        let text = local_text.or_else(|| synced.map(|d| d.text.clone())).unwrap_or_default();
                        let updated_at = synced.map(|d| d.updated_at);
                        (updated_at, place, text)
                    })
                    .collect();
                rows.sort_by(|a, b| (b.0, a.1.channel, a.1.thread).cmp(&(a.0, b.1.channel, b.1.thread)));
                for (_, _, text) in rows {
                    if !set.push_markup(&text) {
                        return set.ids;
                    }
                }
            }
            LaterTab::Sent => {
                for hit in &home.later.sent_hits {
                    if !set.push_message(&hit.message) {
                        return set.ids;
                    }
                }
            }
        }
    }

    // 7. Open Activity page: excerpts and the reactions shown beside them.
    if home.activity.open {
        for item in &home.activity.items {
            if !set.push_markup(&item.excerpt) {
                return set.ids;
            }
            for reaction in &item.reactions {
                if !set.push_name(&reaction.emoji) {
                    return set.ids;
                }
            }
        }
    }

    // 8. Open Threads page: each root message and the replies previewed under it.
    if home.threads_page.open {
        for entry in home.store.followed_threads() {
            if !set.push_message(&entry.root) {
                return set.ids;
            }
            for reply in &entry.replies {
                if !set.push_message(reply) {
                    return set.ids;
                }
            }
        }
    }

    // 9. Open people directory or group card / group members editor.
    if app.directory.open || home.groups.manager.is_some() {
        for member in home.store.members() {
            if !set.push_member_status(member, app.now) {
                return set.ids;
            }
        }
    }
    if let Some(card) = &home.groups.card {
        for &member_id in &card.members {
            if let Some(member) = home.store.member(member_id)
                && !set.push_member_status(member, app.now)
            {
                return set.ids;
            }
        }
    }

    // 10. Open channel and thread timelines: message bodies, reactions, expansions, and author statuses.
    for transcript in [Some(&home.transcript), home.thread.as_ref()].into_iter().flatten() {
        let Some(timeline) = transcript.timeline(&home.store) else { continue };
        let items = timeline.items();
        let focus_idx =
            transcript.selected().and_then(|sel| items.iter().position(|item| matches!(item, Item::Message(msg) if msg.id == sel)));
        for idx in priority_indices(items.len(), focus_idx, true) {
            match &items[idx] {
                Item::Message(message) => {
                    if !set.push_message(message) {
                        return set.ids;
                    }
                    if let Some(author) = home.store.member(message.author)
                        && !set.push_member_status(author, app.now)
                    {
                        return set.ids;
                    }
                }
                Item::Pending { text, .. } => {
                    if !set.push_markup(text) {
                        return set.ids;
                    }
                }
            }
        }
    }

    // 11. Active DM peer status and sidebar custom section icons.
    if let Some(channel) = home.channel()
        && let Some(other) = home.other_person(channel)
        && !set.push_member_status(other, app.now)
    {
        return set.ids;
    }
    for section in home.store.sections().custom() {
        if let Some(code) = &section.emoji
            && !set.push_name(code)
        {
            return set.ids;
        }
    }

    set.ids
}

impl App {
    /// Touches active custom emoji IDs and dispatches off-thread downloads for missing ones up to
    /// [`MAX_IN_FLIGHT`], stopping whenever the active working set already fills the cache budget
    /// within one [`MAX_DECODE_ALLOC`] margin so an idle window always settles to zero requests.
    pub(crate) fn pump_emoji_images(&mut self) {
        let active_ids = {
            let Some(home) = &self.home else { return };
            collect_needed_ids(self, home)
        };
        self.dispatch_emoji_fetches(active_ids);
    }

    /// Requests specific custom emoji `ids` (such as active `:` suggestions) and dispatches any
    /// available fetch slots within cache limits.
    pub(crate) fn request_emoji_images(&mut self, ids: impl IntoIterator<Item = EmojiId>) {
        let mut active = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if active.len() >= MAX_PREFETCH_EMOJI {
                break;
            }
            if seen.insert(id) {
                active.push(id);
            }
        }
        self.dispatch_emoji_fetches(active);
    }

    /// Keeps `active_ids` hot in LRU and starts missing downloads while both concurrency slots and
    /// byte-budget headroom allow.
    fn dispatch_emoji_fetches(&mut self, active_ids: Vec<EmojiId>) {
        if active_ids.is_empty() {
            return;
        }
        let batch = {
            let Some(home) = &mut self.home else { return };
            for &id in &active_ids {
                home.emoji_images.touch(id);
            }
            // If settled entries from this active working set already occupy the cache within one
            // worst-case decoded entry of `MAX_CACHE_BYTES`, stop fetching more so adding another
            // large animated emoji cannot evict an active entry and cause a download loop.
            let active_bytes = home.emoji_images.active_cached_bytes(&active_ids);
            if active_bytes.saturating_add(MAX_DECODE_ALLOC as usize) > MAX_CACHE_BYTES {
                return;
            }
            let mut to_start = Vec::new();
            for id in active_ids {
                if home.emoji_images.remaining_slots() == 0 {
                    break;
                }
                if home.emoji_images.begin_load(id) {
                    to_start.push(id);
                }
            }
            to_start
        };
        for id in batch {
            self.start_emoji_image_fetch(id);
        }
    }

    /// Starts downloading and off-thread decoding for one custom emoji `id`.
    fn start_emoji_image_fetch(&mut self, id: EmojiId) {
        let workspace = self.home.as_ref().map(|home| home.store.workspace().id);
        self.backend.fetch_emoji_image(id, move |app, answer| {
            let still_same_workspace = app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace);
            if !still_same_workspace {
                return;
            }
            let still_exists = app.home.as_ref().is_some_and(|home| home.store.custom_emoji_by_id(id).is_some());
            if !still_exists {
                if let Some(home) = &mut app.home {
                    home.emoji_images.remove(id);
                }
                return;
            }
            match answer {
                Ok(bytes) => {
                    app.backend.background(
                        move || decode_emoji_bytes(&bytes),
                        move |app, decoded| {
                            let same_ws = app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace);
                            if !same_ws {
                                return;
                            }
                            let Some(home) = &mut app.home else { return };
                            if home.store.custom_emoji_by_id(id).is_none() {
                                home.emoji_images.remove(id);
                                return;
                            }
                            match decoded {
                                Ok(ready) => home.emoji_images.insert_decoded(id, ready),
                                Err(_) => home.emoji_images.mark_failed(id),
                            }
                        },
                    );
                }
                Err(_) => {
                    if let Some(home) = &mut app.home {
                        home.emoji_images.mark_failed(id);
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for custom emoji decoding, animated GIF reduced-motion handling, in-flight
    //! isolation, and bounded cache settlement.

    use super::*;

    /// Minimal 1×1 two-frame animated GIF (red 100 ms, blue 100 ms).
    const TWO_FRAME_GIF: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x91, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0', 0x03, 0x01, 0x00, 0x00, 0x00,
        0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01,
        0x00, 0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x4C,
        0x01, 0x00, 0x3B,
    ];

    /// Checks that an animated GIF decodes with `is_animated == true` and yields distinct animated
    /// and paused frame-0 pixel handles.
    #[test]
    fn animated_gif_decodes_with_reduced_motion_static_frame() {
        let decoded = decode_emoji_bytes(TWO_FRAME_GIF).expect("valid animated gif");
        assert!(decoded.is_animated);
        let mut cache = EmojiImages::new();
        let id = EmojiId::new();
        cache.insert_decoded(id, decoded);
        assert!(cache.is_animated(id));
        assert!(cache.pixels(id, false).is_some());
        assert!(cache.pixels(id, true).is_some());
    }

    /// Checks that empty, corrupt, and oversized payloads are refused cleanly.
    #[test]
    fn rejects_empty_corrupt_and_oversized_bytes() {
        assert!(decode_emoji_bytes(&[]).is_err());
        assert!(decode_emoji_bytes(b"not an image").is_err());
        assert!(decode_emoji_bytes(&vec![0u8; MAX_IMAGE_BYTES + 1]).is_err());
    }

    /// Checks LRU eviction keeps recently used entries, respects [`MAX_CACHE_ENTRIES`], and never
    /// evicts running downloads tracked in `in_flight`.
    #[test]
    fn lru_eviction_caps_cache_entries_without_dropping_in_flight() {
        let mut cache = EmojiImages::new();
        let running = EmojiId::new();
        assert!(cache.begin_load(running));
        let first = EmojiId::new();
        let px = demo_badge_pixels([200, 80, 40], [255, 255, 255], [160, 60, 30]);
        cache.insert_demo(first, px.clone(), px.clone(), false);
        for _ in 0..MAX_CACHE_ENTRIES {
            cache.insert_demo(EmojiId::new(), px.clone(), px.clone(), false);
        }
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(cache.pixels(first, false).is_none(), "oldest entry evicted");
        assert!(cache.is_in_flight(running), "running download was never evicted to make room");
        assert_eq!(cache.in_flight_count(), 1);
    }
}
