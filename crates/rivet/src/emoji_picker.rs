//! Unified emoji picker state, catalog indexing, keyboard navigation, and recent-emoji history.
//!
//! One picker serves reactions, the message composer, the status dialog and bookmarks. Built-in emoji
//! metadata is indexed once in a [`OnceLock`] so opening and searching stay fast, and the view splits entries
//! into fixed-width [`PickerRow`]s so only visible rows are constructed on each frame.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::OnceLock;

use rivet_client::session::MAX_RECENT_EMOJI;
use rivet_client::store::Store;
use rivet_core::{EmojiId, MessageId};
use rune::{ScrollPos, TextEdit, Tx};

use crate::app::{App, Place};
use crate::compose::ComposerTarget;
use crate::preferences::EmojiSkinTone;
use crate::status::{STATUS_EMOJI_BUTTON, STATUS_FIELD};
use crate::ui::composer as ui_composer;
use crate::ui::emoji;

/// Number of emoji tiles drawn per row in the picker grid.
pub const GRID_COLS: usize = 8;

/// Fallback frequently used shortcodes shown in the Recent category when an account has no saved
/// history yet.
pub const DEFAULT_RECENT: [&str; 16] = [
    "+1",
    "heart",
    "tada",
    "fire",
    "eyes",
    "rocket",
    "100",
    "white_check_mark",
    "sparkles",
    "clap",
    "raised_hands",
    "pray",
    "thinking",
    "joy",
    "smile",
    "wave",
];

/// What receives the emoji chosen in [`EmojiPicker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerTarget {
    /// Set the optional icon on the open bookmark form.
    Bookmark,
    /// Toggle a reaction on a specific message in `place`.
    Reaction {
        /// Channel or thread showing the message.
        place: Place,
        /// Message receiving the reaction.
        message: MessageId,
    },
    /// Insert `:shortcode:` at the cursor in a channel, thread, or inline-edit composer.
    Composer(ComposerTarget),
    /// Set the emoji of the status being written in the "Set a status" dialog.
    Status {
        /// The [`StatusDialog::session`](crate::status::StatusDialog::session) that opened the picker.
        /// A later editor has another number, so it never receives this picker's choice.
        session: u64,
    },
}

/// Top-level category tabs in the emoji picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    /// Recently used emoji (or defaults when empty).
    Recent,
    /// Workspace custom emoji and aliases.
    Custom,
    /// Unicode Smileys & Emotion group.
    Smileys,
    /// Unicode People & Body group.
    People,
    /// Unicode Animals & Nature group.
    Nature,
    /// Unicode Food & Drink group.
    Food,
    /// Unicode Travel & Places group.
    Travel,
    /// Unicode Activities group.
    Activities,
    /// Unicode Objects group.
    Objects,
    /// Unicode Symbols group.
    Symbols,
    /// Unicode Flags group.
    Flags,
}

impl Category {
    /// Every picker category in display order.
    pub const ALL: [Self; 11] = [
        Self::Recent,
        Self::Custom,
        Self::Smileys,
        Self::People,
        Self::Nature,
        Self::Food,
        Self::Travel,
        Self::Activities,
        Self::Objects,
        Self::Symbols,
        Self::Flags,
    ];

    /// Plain heading label shown in tooltips and section headers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recently used",
            Self::Custom => "Custom",
            Self::Smileys => "Smileys & emotion",
            Self::People => "People & body",
            Self::Nature => "Animals & nature",
            Self::Food => "Food & drink",
            Self::Travel => "Travel & places",
            Self::Activities => "Activities",
            Self::Objects => "Objects",
            Self::Symbols => "Symbols",
            Self::Flags => "Flags",
        }
    }

    /// Stable element-key slug for this category.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Custom => "custom",
            Self::Smileys => "smileys",
            Self::People => "people",
            Self::Nature => "nature",
            Self::Food => "food",
            Self::Travel => "travel",
            Self::Activities => "activities",
            Self::Objects => "objects",
            Self::Symbols => "symbols",
            Self::Flags => "flags",
        }
    }

    /// Maps a Unicode CLDR [`emojis::Group`] to its picker [`Category`].
    #[must_use]
    pub const fn from_group(group: emojis::Group) -> Self {
        match group {
            emojis::Group::SmileysAndEmotion => Self::Smileys,
            emojis::Group::PeopleAndBody => Self::People,
            emojis::Group::AnimalsAndNature => Self::Nature,
            emojis::Group::FoodAndDrink => Self::Food,
            emojis::Group::TravelAndPlaces => Self::Travel,
            emojis::Group::Activities => Self::Activities,
            emojis::Group::Objects => Self::Objects,
            emojis::Group::Symbols => Self::Symbols,
            emojis::Group::Flags => Self::Flags,
        }
    }
}

/// Pre-indexed static metadata for one built-in Unicode emoji with a shortcode.
struct BuiltinMeta {
    /// Static reference into the `emojis` catalog.
    emoji: &'static emojis::Emoji,
    /// Primary shortcode without colons.
    shortcode: &'static str,
    /// Lowercase CLDR name cached for fast search.
    name_lower: String,
    /// Picker category derived from `emoji.group()`.
    category: Category,
}

/// Pre-indexed built-in emoji grouped by [`Category`], initialized once per process.
struct BuiltinCatalog {
    /// All built-in emoji that have at least one shortcode, in CLDR order.
    all: Vec<BuiltinMeta>,
    /// Indices into [`Self::all`] grouped by [`Category`].
    by_category: HashMap<Category, Vec<usize>>,
}

/// Returns the process-wide indexed built-in emoji catalog, building it once on first use.
fn builtin_catalog() -> &'static BuiltinCatalog {
    static CATALOG: OnceLock<BuiltinCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut all = Vec::with_capacity(2_000);
        let mut by_category: HashMap<Category, Vec<usize>> = HashMap::new();
        for item in emojis::iter() {
            let Some(shortcode) = item.shortcode() else {
                continue;
            };
            let category = Category::from_group(item.group());
            let idx = all.len();
            all.push(BuiltinMeta { emoji: item, shortcode, name_lower: item.name().to_lowercase(), category });
            by_category.entry(category).or_default().push(idx);
        }
        BuiltinCatalog { all, by_category }
    })
}

/// Whether an entry in [`PickerLayout`] is a built-in emoji or a workspace custom emoji.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A built-in Unicode emoji (skin tone applied when rendering or inserting).
    Builtin(&'static emojis::Emoji),
    /// A workspace custom emoji picture or alias.
    Custom {
        /// Custom emoji ID in the workspace.
        id: EmojiId,
        /// Target short name if this entry is an alias.
        alias_target: Option<String>,
    },
}

/// One selectable emoji entry in the picker grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerEntry {
    /// Short name to insert or react with (without colons; skin-tone suffix already applied when
    /// appropriate).
    pub shortcode: String,
    /// Human-readable name displayed in the picker footer preview.
    pub name: String,
    /// Built-in emoji reference or custom workspace emoji metadata.
    pub kind: EntryKind,
    /// Category this tile belongs to in the current layout.
    pub category: Category,
}

impl PickerEntry {
    /// Builds a built-in [`PickerEntry`] with `tone` applied when supported.
    fn from_builtin(meta: &BuiltinMeta, category: Category, tone: EmojiSkinTone) -> Self {
        Self {
            shortcode: tone.format_shortcode(meta.shortcode, meta.emoji),
            name: meta.emoji.name().to_owned(),
            kind: EntryKind::Builtin(meta.emoji),
            category,
        }
    }

    /// Builds a built-in [`PickerEntry`] from a saved shortcode (preserving explicit skin tone or
    /// applying `tone` if untoned).
    fn from_recent_builtin(code: &str, tone: EmojiSkinTone) -> Option<Self> {
        let (base, explicit_tone) = match code.split_once("::skin-tone-") {
            Some((b, _)) => (b, true),
            None => (code, false),
        };
        let item = emojis::get_by_shortcode(base)?;
        let shortcode = if explicit_tone { code.to_owned() } else { tone.format_shortcode(base, item) };
        Some(Self { shortcode, name: item.name().to_owned(), kind: EntryKind::Builtin(item), category: Category::Recent })
    }

    /// Unicode glyph to render if this entry resolves to a built-in glyph, or `None` for custom
    /// pictures.
    #[must_use]
    pub fn glyph(&self, tone: EmojiSkinTone) -> Option<&'static str> {
        match self.kind {
            EntryKind::Builtin(item) => emoji::glyph(&self.shortcode).or_else(|| Some(tone.glyph_for(item))),
            EntryKind::Custom { .. } => None,
        }
    }
}

/// One virtualized row in the emoji picker's scrollable body.
#[derive(Clone, Debug)]
pub enum PickerRow {
    /// Category section heading row.
    Header {
        /// Category started by this heading.
        category: Category,
        /// Display heading text.
        label: &'static str,
    },
    /// Up to [`GRID_COLS`] emoji tiles laid out horizontally.
    Grid {
        /// Category owning this row.
        category: Category,
        /// Linear index of the first item in [`PickerLayout::entries`].
        start: usize,
        /// Number of items in this row (`1..=GRID_COLS`).
        len: usize,
    },
}

/// Flattened, virtual-row-ready layout of the emoji picker for the current query, workspace, and
/// skin tone.
#[derive(Clone, Debug, Default)]
pub struct PickerLayout {
    /// Virtualized rows (headers + 8-column tile rows).
    pub rows: Vec<PickerRow>,
    /// Linear list of selectable emoji entries referenced by [`PickerRow::Grid`].
    pub entries: Vec<PickerEntry>,
    /// First row index in [`Self::rows`] for each present [`Category`].
    pub category_rows: HashMap<Category, usize>,
    /// First linear index in [`Self::entries`] for each present [`Category`].
    pub category_starts: HashMap<Category, usize>,
    /// Row index in [`Self::rows`] containing each linear entry index.
    pub entry_row: Vec<usize>,
    /// Column index (`0..GRID_COLS`) within its row for each linear entry index.
    pub entry_col: Vec<usize>,
}

impl PickerLayout {
    /// Appends a category section (header + 8-column grid rows) when `items` is non-empty.
    fn push_section(&mut self, category: Category, label: &'static str, items: Vec<PickerEntry>) {
        if items.is_empty() {
            return;
        }
        let header_row = self.rows.len();
        self.category_rows.insert(category, header_row);
        self.category_starts.insert(category, self.entries.len());
        self.rows.push(PickerRow::Header { category, label });
        for chunk in items.chunks(GRID_COLS) {
            let start = self.entries.len();
            let row_idx = self.rows.len();
            for (col, entry) in chunk.iter().cloned().enumerate() {
                self.entries.push(entry);
                self.entry_row.push(row_idx);
                self.entry_col.push(col);
            }
            self.rows.push(PickerRow::Grid { category, start, len: chunk.len() });
        }
    }

    /// Computes the next linear selection index when moving horizontally (`dx`) or vertically
    /// (`dy`) across rows of varying lengths.
    #[must_use]
    pub fn move_selection(&self, current: usize, dx: isize, dy: isize) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let cur = current.min(self.entries.len() - 1);
        if dx != 0 {
            let max = self.entries.len() - 1;
            return cur.saturating_add_signed(dx).min(max);
        }
        if dy != 0 {
            let cur_row = self.entry_row[cur];
            let cur_col = self.entry_col[cur];
            // Step to the previous or next `PickerRow::Grid`, skipping category headers cleanly.
            let target_grid = if dy < 0 {
                (0..cur_row).rev().find(|&r| matches!(self.rows[r], PickerRow::Grid { .. }))
            } else {
                ((cur_row + 1)..self.rows.len()).find(|&r| matches!(self.rows[r], PickerRow::Grid { .. }))
            };
            if let Some(row_idx) = target_grid
                && let PickerRow::Grid { start, len, .. } = self.rows[row_idx]
            {
                return start + cur_col.min(len - 1);
            }
        }
        cur
    }
}

/// Builds the full or search-filtered [`PickerLayout`] from `store`, account `recent` history,
/// `query`, and preferred `tone`.
#[must_use]
pub fn build_layout(store: &Store, recent: &[String], query: &str, tone: EmojiSkinTone) -> PickerLayout {
    let mut layout = PickerLayout::default();
    let needle = query.trim().trim_matches(':').to_lowercase();

    if !needle.is_empty() {
        let items = search_entries(store, recent, &needle, tone);
        if !items.is_empty() {
            layout.push_section(Category::Recent, "Search results", items);
        }
        return layout;
    }

    // 1. Recent (account history or default frequent reactions).
    let recent_items = recent_entries(store, recent, tone);
    layout.push_section(Category::Recent, Category::Recent.label(), recent_items);

    // 2. Workspace custom emoji, sorted alphabetically by short name.
    let custom_items = custom_entries(store);
    layout.push_section(Category::Custom, Category::Custom.label(), custom_items);

    // 3. Built-in Unicode categories.
    let catalog = builtin_catalog();
    for category in [
        Category::Smileys,
        Category::People,
        Category::Nature,
        Category::Food,
        Category::Travel,
        Category::Activities,
        Category::Objects,
        Category::Symbols,
        Category::Flags,
    ] {
        if let Some(indices) = catalog.by_category.get(&category) {
            let items: Vec<PickerEntry> = indices.iter().map(|&idx| PickerEntry::from_builtin(&catalog.all[idx], category, tone)).collect();
            layout.push_section(category, category.label(), items);
        }
    }

    layout
}

/// Builds the Recent category entries from saved `recent` shortcodes, falling back to
/// [`DEFAULT_RECENT`] when empty.
fn recent_entries(store: &Store, recent: &[String], tone: EmojiSkinTone) -> Vec<PickerEntry> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    let push_code = |code: &str, out: &mut Vec<PickerEntry>, seen: &mut Vec<String>| {
        let clean = code.trim().trim_matches(':');
        if clean.is_empty() || seen.iter().any(|s| s == clean) {
            return;
        }
        if let Some(custom) = store.custom_emoji(clean) {
            // Skip broken aliases that no longer resolve to an image or built-in.
            if store.resolve_emoji(clean).is_some() {
                seen.push(clean.to_owned());
                let name = custom.alias_target().map_or_else(|| custom.name.clone(), |t| format!("{} (alias for :{t}:)", custom.name));
                out.push(PickerEntry {
                    shortcode: custom.name.clone(),
                    name,
                    kind: EntryKind::Custom { id: custom.id, alias_target: custom.alias_target().map(str::to_owned) },
                    category: Category::Recent,
                });
            }
            return;
        }
        if let Some(entry) = PickerEntry::from_recent_builtin(clean, tone) {
            seen.push(clean.to_owned());
            out.push(entry);
        }
    };

    for code in recent {
        push_code(code, &mut out, &mut seen);
    }
    if out.is_empty() {
        for &code in &DEFAULT_RECENT {
            push_code(code, &mut out, &mut seen);
        }
    }
    out
}

/// Builds sorted workspace custom emoji entries for the Custom category.
fn custom_entries(store: &Store) -> Vec<PickerEntry> {
    let mut entries: Vec<PickerEntry> = store
        .custom_emojis()
        .filter(|custom| store.resolve_emoji(&custom.name).is_some())
        .map(|custom| {
            let name = custom.alias_target().map_or_else(|| custom.name.clone(), |t| format!("{} (alias for :{t}:)", custom.name));
            PickerEntry {
                shortcode: custom.name.clone(),
                name,
                kind: EntryKind::Custom { id: custom.id, alias_target: custom.alias_target().map(str::to_owned) },
                category: Category::Custom,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.shortcode.cmp(&b.shortcode));
    entries
}

/// Searches custom and built-in emoji by shortcode and CLDR name, placing matching recent emoji
/// first, then exact/prefix/substring matches.
fn search_entries(store: &Store, recent: &[String], needle: &str, tone: EmojiSkinTone) -> Vec<PickerEntry> {
    let recent_rank = |code: &str| -> Option<usize> {
        recent.iter().position(|entry| {
            let base = entry.split_once("::skin-tone-").map_or(entry.as_str(), |(b, _)| b);
            entry == code || base == code
        })
    };

    // Tuple order: (not_recent, recent_idx, match_rank, is_builtin, name_len, shortcode, entry).
    let mut ranked: Vec<(bool, usize, u8, u8, usize, String, PickerEntry)> = Vec::new();

    for custom in store.custom_emojis() {
        if store.resolve_emoji(&custom.name).is_none() {
            continue;
        }
        let rank = rank_match(&custom.name, needle).or_else(|| custom.alias_target().and_then(|t| rank_match(t, needle)).map(|r| r + 2));
        let Some(rank) = rank else { continue };
        let rec = recent_rank(&custom.name);
        let name = custom.alias_target().map_or_else(|| custom.name.clone(), |t| format!("{} (alias for :{t}:)", custom.name));
        let entry = PickerEntry {
            shortcode: custom.name.clone(),
            name,
            kind: EntryKind::Custom { id: custom.id, alias_target: custom.alias_target().map(str::to_owned) },
            category: Category::Custom,
        };
        ranked.push((rec.is_none(), rec.unwrap_or(usize::MAX), rank, 0, custom.name.len(), custom.name.clone(), entry));
    }

    let catalog = builtin_catalog();
    for meta in &catalog.all {
        let code_rank = meta.emoji.shortcodes().filter_map(|code| rank_match(code, needle).map(|r| (r, code.len(), code))).min();
        let best = match code_rank {
            Some((r, len, code)) => Some((r, len, code)),
            None => rank_match(&meta.name_lower, needle).map(|r| (r + 3, meta.shortcode.len(), meta.shortcode)),
        };
        let Some((rank, len, matched_code)) = best else { continue };
        let rec = meta.emoji.shortcodes().filter_map(&recent_rank).min();
        let shortcode = tone.format_shortcode(matched_code, meta.emoji);
        let entry = PickerEntry {
            shortcode: shortcode.clone(),
            name: meta.emoji.name().to_owned(),
            kind: EntryKind::Builtin(meta.emoji),
            category: meta.category,
        };
        ranked.push((rec.is_none(), rec.unwrap_or(usize::MAX), rank, 1, len, shortcode, entry));
    }

    ranked.sort_by(|a, b| (a.0, a.1, a.2, a.3, a.4, &a.5).cmp(&(b.0, b.1, b.2, b.3, b.4, &b.5)));
    ranked.into_iter().map(|(_, _, _, _, _, _, entry)| entry).collect()
}

/// Scores how closely lowercase `haystack` matches lowercase `needle` (`0` exact, `1` prefix,
/// `2` word-prefix, `3` substring).
fn rank_match(haystack: &str, needle: &str) -> Option<u8> {
    if haystack == needle {
        return Some(0);
    }
    if haystack.starts_with(needle) {
        return Some(1);
    }
    if haystack.split(['_', '-', ' ']).skip(1).any(|part| part.starts_with(needle)) {
        return Some(2);
    }
    haystack.contains(needle).then_some(3)
}

/// Records `shortcode` at the front of `recent`, deduplicating and capping at [`MAX_RECENT_EMOJI`].
pub fn record_recent(recent: &mut Vec<String>, shortcode: &str) {
    let clean = shortcode.trim().trim_matches(':');
    if clean.is_empty() {
        return;
    }
    let base = clean.split_once("::skin-tone-").map_or(clean, |(b, _)| b);
    // Replace any older entry for the same emoji (even in another skin tone) so Recent has no duplicates.
    recent.retain(|existing| {
        let existing_base = existing.split_once("::skin-tone-").map_or(existing.as_str(), |(b, _)| b);
        existing != clean && existing_base != base
    });
    recent.insert(0, clean.to_owned());
    recent.truncate(MAX_RECENT_EMOJI);
}

/// Stable identity of one picker entry used to keep keyboard selection and hover pinned to the
/// same emoji across live custom-emoji additions, renames, and removals.
#[derive(Clone, Debug, PartialEq, Eq)]
enum EntryIdentity {
    /// Custom workspace emoji (matched by ID so renames keep selection on the renamed emoji).
    Custom(EmojiId),
    /// Built-in emoji matched by shortcode.
    Builtin(String),
}

impl PickerEntry {
    /// Returns this entry's `(category, identity)` key for preserving selection across refreshes.
    fn identity(&self) -> (Category, EntryIdentity) {
        match self.kind {
            EntryKind::Custom { id, .. } => (self.category, EntryIdentity::Custom(id)),
            EntryKind::Builtin(_) => (self.category, EntryIdentity::Builtin(self.shortcode.clone())),
        }
    }
}

/// Default initial number of virtual picker rows assumed visible before the first scroll report.
const INITIAL_VISIBLE_ROWS: usize = 12;

/// State of the unified emoji picker popover when open.
#[derive(Clone, Debug)]
pub struct EmojiPicker {
    /// Monotonic identifier distinguishing this open picker instance from earlier ones.
    pub id: u64,
    /// Whether this picker adds a reaction, inserts into a composer, or sets a status emoji.
    pub target: PickerTarget,
    /// Key of the trigger button or element this popover anchors to.
    pub anchor_key: String,
    /// Live search input filtering built-in and custom emoji.
    pub query: TextEdit,
    /// Highlighted category tab.
    pub active_category: Category,
    /// Keyboard-selected linear entry index in the current [`PickerLayout`].
    pub selected: usize,
    /// Pointer-hovered linear entry index (takes precedence over `selected` in the preview footer).
    pub hovered: Option<usize>,
    /// Whether the inline skin-tone swatch strip in the footer is expanded.
    pub skin_tone_open: bool,
    /// Row index range currently visible in the virtualized picker viewport (with small overscan),
    /// updated on scroll so custom emoji prefetching follows the visible rows.
    pub visible_rows: Range<usize>,
    /// Cached layout rebuilt lazily whenever query, skin tone, recent list, or custom emoji change.
    pub layout: PickerLayout,
    /// Signature of the inputs used to compute [`Self::layout`].
    layout_key: (String, EmojiSkinTone, u64, usize),
}

impl EmojiPicker {
    /// Creates a new open picker targeting `target` anchored to `anchor_key`.
    #[must_use]
    pub fn new(id: u64, target: PickerTarget, anchor_key: String, store: &Store, recent: &[String], tone: EmojiSkinTone) -> Self {
        let mut query = TextEdit::default();
        query.focused = true;
        let layout = build_layout(store, recent, "", tone);
        let active_category = layout.entries.first().map_or(Category::Smileys, |e| e.category);
        let visible_rows = 0..layout.rows.len().min(INITIAL_VISIBLE_ROWS);
        Self {
            id,
            target,
            anchor_key,
            query,
            active_category,
            selected: 0,
            hovered: None,
            skin_tone_open: false,
            visible_rows,
            layout,
            layout_key: (String::new(), tone, store.emoji_version(), recent.len()),
        }
    }

    /// Rebuilds [`Self::layout`] when the search query, skin tone, custom emoji version, or recent
    /// count has changed, preserving the query, scroll window, and selection where it still exists.
    pub fn sync_layout(&mut self, store: &Store, recent: &[String], tone: EmojiSkinTone) {
        let version = store.emoji_version();
        if self.layout_key.0 == self.query.text
            && self.layout_key.1 == tone
            && self.layout_key.2 == version
            && self.layout_key.3 == recent.len()
        {
            return;
        }
        let query_changed = self.layout_key.0 != self.query.text;
        let prev_selected = self.layout.entries.get(self.selected).map(PickerEntry::identity);
        let prev_hovered = self.hovered.and_then(|h| self.layout.entries.get(h)).map(PickerEntry::identity);
        let old_selected_idx = self.selected;

        self.layout = build_layout(store, recent, &self.query.text, tone);
        self.layout_key = (self.query.text.clone(), tone, version, recent.len());

        let row_len = self.layout.rows.len();
        if query_changed {
            self.visible_rows = 0..row_len.min(INITIAL_VISIBLE_ROWS);
        } else {
            let start = self.visible_rows.start.min(row_len);
            let end = self.visible_rows.end.min(row_len);
            self.visible_rows = if start < end { start..end } else { 0..row_len.min(INITIAL_VISIBLE_ROWS) };
        }

        if query_changed || self.layout.entries.is_empty() {
            self.selected = 0;
            self.hovered = None;
        } else {
            self.selected = prev_selected
                .as_ref()
                .and_then(|id| find_entry_by_identity(&self.layout.entries, id))
                .unwrap_or_else(|| old_selected_idx.min(self.layout.entries.len() - 1));
            self.hovered = prev_hovered.as_ref().and_then(|id| find_entry_by_identity(&self.layout.entries, id));
        }
        if let Some(entry) = self.layout.entries.get(self.selected) {
            self.active_category = entry.category;
        }
    }

    /// Returns the entry currently previewed in the picker footer (hovered tile, else selected).
    #[must_use]
    pub fn preview_entry(&self) -> Option<&PickerEntry> {
        let idx = self.hovered.unwrap_or(self.selected);
        self.layout.entries.get(idx).or_else(|| self.layout.entries.first())
    }

    /// Returns the reaction target `(place, message)` when this picker was opened for a reaction.
    #[must_use]
    pub const fn reaction_target(&self) -> Option<(Place, MessageId)> {
        match self.target {
            PickerTarget::Reaction { place, message } => Some((place, message)),
            PickerTarget::Composer(_) | PickerTarget::Status { .. } | PickerTarget::Bookmark => None,
        }
    }

    /// Whether `target` is a reaction on `message` in `place`.
    #[must_use]
    pub fn is_reaction_on(&self, place: Place, message: MessageId) -> bool {
        self.target == PickerTarget::Reaction { place, message }
    }
}

/// Finds an entry matching `(category, id)` first, or falling back to `id` in any category.
fn find_entry_by_identity(entries: &[PickerEntry], target: &(Category, EntryIdentity)) -> Option<usize> {
    entries.iter().position(|entry| entry.identity() == *target).or_else(|| entries.iter().position(|entry| entry.identity().1 == target.1))
}

/// Computes the row range intersecting `pos` given per-row header and grid heights plus top padding.
fn visible_picker_rows(rows: &[PickerRow], pos: ScrollPos, top_pad: f32, header_h: f32, grid_row_h: f32) -> Range<usize> {
    if rows.is_empty() {
        return 0..0;
    }
    let view_top = pos.offset[1].max(0.0);
    let view_bottom = view_top + pos.viewport[1].max(grid_row_h);
    let mut y = top_pad;
    let mut first = None;
    let mut last = 0usize;
    for (idx, row) in rows.iter().enumerate() {
        let h = match row {
            PickerRow::Header { .. } => header_h,
            PickerRow::Grid { .. } => grid_row_h,
        };
        let row_bottom = y + h;
        if row_bottom >= view_top && y <= view_bottom {
            if first.is_none() {
                first = Some(idx);
            }
            last = idx + 1;
        } else if y > view_bottom {
            break;
        }
        y = row_bottom;
    }
    match first {
        Some(start) => start.saturating_sub(1)..(last + 2).min(rows.len()),
        None => rows.len().saturating_sub(INITIAL_VISIBLE_ROWS)..rows.len(),
    }
}

/// Stable scroll container key for the emoji picker's virtualized list.
pub const PICKER_SCROLL_KEY: &str = "emoji-picker-scroll";

/// Stable element key for virtual row `row_idx` inside the emoji picker.
#[must_use]
pub fn picker_row_key(row_idx: usize) -> String {
    format!("ep-row-{row_idx}")
}

impl App {
    /// Returns the signed-in account's recently used emoji short names, newest first.
    #[must_use]
    pub fn recent_emoji(&self) -> &[String] {
        self.saved_account().map_or(&[], |account| account.recent_emoji.as_slice())
    }

    /// Records `shortcode` as recently used for the signed-in account and queues a background save.
    pub fn record_recent_emoji(&mut self, shortcode: &str) {
        if let Some(account) = self.saved_account_mut_pub() {
            record_recent(&mut account.recent_emoji, shortcode);
            self.save();
        }
    }

    /// Opens the unified emoji picker for reacting to `(place, message)` anchored to `anchor_key`.
    pub fn open_reaction_picker(&mut self, place: Place, message: MessageId, anchor_key: String, tx: &mut Tx) {
        self.open_emoji_picker(PickerTarget::Reaction { place, message }, anchor_key, tx);
    }

    /// Opens the unified emoji picker for inserting into `target`'s composer anchored to
    /// `anchor_key`.
    pub fn open_composer_emoji_picker(&mut self, target: ComposerTarget, anchor_key: String, tx: &mut Tx) {
        self.open_emoji_picker(PickerTarget::Composer(target), anchor_key, tx);
    }

    /// Opens the unified emoji picker for the status being written in the "Set a status" dialog.
    ///
    /// Does nothing when the dialog is closed or shows the scheduled list.
    pub fn open_status_emoji_picker(&mut self, tx: &mut Tx) {
        let Some(dialog) = self.profile.status_dialog.as_mut().filter(|dialog| dialog.shows_form()) else { return };
        // The picker's search field takes the keyboard, so the status text must stop showing a cursor.
        dialog.text.focused = false;
        let session = dialog.session;
        self.open_emoji_picker(PickerTarget::Status { session }, STATUS_EMOJI_BUTTON.to_owned(), tx);
    }

    /// Whether the open emoji picker belongs to the status dialog.
    #[must_use]
    pub fn status_emoji_picker_open(&self) -> bool {
        self.home
            .as_ref()
            .and_then(|home| home.emoji_picker.as_ref())
            .is_some_and(|picker| matches!(picker.target, PickerTarget::Status { .. }))
    }

    /// Whether the status editor numbered `session` is still open and shows its form.
    fn status_editor_open(&self, session: u64) -> bool {
        self.profile.status_dialog.as_ref().is_some_and(|dialog| dialog.session == session && dialog.shows_form())
    }

    /// Closes the emoji picker if it belongs to the status dialog, and leaves any other picker open.
    pub(crate) fn close_status_emoji_picker(&mut self) {
        if self.status_emoji_picker_open() {
            self.close_emoji_picker();
        }
    }

    /// Takes the emoji off the status being written, closes the picker, and focuses its button.
    pub fn remove_status_emoji(&mut self, tx: &mut Tx) {
        if let Some(dialog) = &mut self.profile.status_dialog {
            dialog.emoji.clear();
        }
        if self.status_emoji_picker_open() {
            self.close_emoji_picker_with_focus(tx);
        }
    }

    /// Opens the unified emoji picker for `target`, closing any open message menu or floating card,
    /// clearing composer focus, and focusing the picker's search field so typing works immediately.
    pub(crate) fn open_emoji_picker(&mut self, target: PickerTarget, anchor_key: String, tx: &mut Tx) {
        self.profile.close_hover_card();
        self.close_group_card();
        let recent = self.recent_emoji().to_vec();
        let tone = self.preferences.emoji_skin_tone;
        let picker_id = self.next_emoji_picker_id();
        let Some(home) = &mut self.home else { return };
        home.message_menu = None;
        for draft in home.drafts.values_mut() {
            draft.focused = false;
        }
        if let Some(editing) = &mut home.editing {
            editing.edit.focused = false;
        }
        let mut picker = EmojiPicker::new(picker_id, target, anchor_key, &home.store, &recent, tone);
        picker.query.focused = true;
        home.emoji_picker = Some(picker);
        tx.focus_when_shown("reaction-search", false);
        self.changed();
    }

    /// Closes the open emoji picker, if any.
    pub fn close_emoji_picker(&mut self) {
        if let Some(home) = &mut self.home {
            home.emoji_picker = None;
        }
    }

    /// Closes the open emoji picker and restores keyboard focus to the composer (preserving its
    /// cursor), or to the button that opened it for a reaction or a status.
    pub fn close_emoji_picker_with_focus(&mut self, tx: &mut Tx) {
        let closed = self.home.as_mut().and_then(|home| home.emoji_picker.take());
        let Some(picker) = closed else { return };
        match picker.target {
            PickerTarget::Composer(composer_target) => {
                self.composer_edit_mut(composer_target).focused = true;
                tx.focus(ui_composer::field_key(composer_target), false);
            }
            PickerTarget::Reaction { .. } | PickerTarget::Status { .. } | PickerTarget::Bookmark => {
                tx.focus(picker.anchor_key, false);
            }
        }
    }

    /// Closes the open emoji picker, if any (alias kept for compatibility with existing callers).
    pub fn close_reaction_picker(&mut self) {
        self.close_emoji_picker();
    }

    /// Mutable access to the open emoji picker's search field.
    pub fn reaction_picker_query_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.emoji_picker.as_mut()).map_or(&mut self.stray, |picker| &mut picker.query)
    }

    /// Re-syncs the open emoji picker layout after store emoji events or preference changes,
    /// preserving query, scroll window, and selection where the entry still exists.
    ///
    /// Also closes a picker whose status editor has gone, such as when the server's answer closes the
    /// dialog while the picker is open.
    pub(crate) fn sync_open_emoji_picker(&mut self) {
        let Some(target) = self.home.as_ref().and_then(|home| home.emoji_picker.as_ref()).map(|picker| picker.target) else {
            return;
        };
        if let PickerTarget::Status { session } = target
            && !self.status_editor_open(session)
        {
            self.close_emoji_picker();
            return;
        }
        let recent = self.recent_emoji().to_vec();
        let tone = self.preferences.emoji_skin_tone;
        if let Some(home) = &mut self.home
            && let Some(picker) = &mut home.emoji_picker
        {
            picker.sync_layout(&home.store, &recent, tone);
        }
    }

    /// Re-syncs the open emoji picker layout after the search text changes and refreshes visible
    /// custom emoji fetches.
    pub fn emoji_picker_query_changed(&mut self) {
        self.sync_open_emoji_picker();
        self.pump_emoji_images();
    }

    /// Updates the picker's visible row window when the viewport scrolls and loads custom emoji
    /// images entering view without triggering an immediate view rebuild.
    pub(crate) fn emoji_picker_scrolled(&mut self, pos: ScrollPos, header_h: f32, grid_row_h: f32, tx: &mut Tx) {
        let changed = {
            let Some(picker) = self.home.as_mut().and_then(|home| home.emoji_picker.as_mut()) else {
                tx.live_only();
                return;
            };
            let next = visible_picker_rows(&picker.layout.rows, pos, 6.0, header_h, grid_row_h);
            if picker.visible_rows == next {
                false
            } else {
                picker.visible_rows = next;
                true
            }
        };
        if changed {
            self.pump_emoji_images();
        }
        tx.live_only();
    }

    /// Updates which emoji tile is hovered under the pointer for the footer preview.
    pub fn emoji_picker_hover(&mut self, index: Option<usize>) {
        if let Some(picker) = self.home.as_mut().and_then(|home| home.emoji_picker.as_mut()) {
            picker.hovered = index;
        }
    }

    /// Toggles the inline skin-tone chooser inside the open emoji picker.
    pub fn emoji_picker_toggle_skin_tone(&mut self) {
        if let Some(picker) = self.home.as_mut().and_then(|home| home.emoji_picker.as_mut()) {
            picker.skin_tone_open = !picker.skin_tone_open;
        }
    }

    /// Changes the saved preferred emoji skin tone and refreshes any open picker layout.
    pub fn set_emoji_skin_tone(&mut self, tone: EmojiSkinTone) {
        if self.preferences.emoji_skin_tone != tone {
            self.preferences.emoji_skin_tone = tone;
            self.save_preferences();
        }
        let recent = self.recent_emoji().to_vec();
        if let Some(home) = &mut self.home
            && let Some(picker) = &mut home.emoji_picker
        {
            picker.skin_tone_open = false;
            picker.sync_layout(&home.store, &recent, tone);
        }
    }

    /// Jumps the open emoji picker to `category` (clearing any search filter) and scrolls it into
    /// view.
    pub fn emoji_picker_jump_category(&mut self, category: Category, tx: &mut Tx) {
        let recent = self.recent_emoji().to_vec();
        let tone = self.preferences.emoji_skin_tone;
        let scroll_row = {
            let Some(home) = &mut self.home else { return };
            let Some(picker) = &mut home.emoji_picker else { return };
            if !picker.query.text.is_empty() {
                picker.query = TextEdit::default();
            }
            picker.sync_layout(&home.store, &recent, tone);
            picker.active_category = category;
            if let Some(&start) = picker.layout.category_starts.get(&category) {
                picker.selected = start;
                picker.hovered = None;
            }
            let row_idx = picker.layout.category_rows.get(&category).copied();
            if let Some(idx) = row_idx {
                let row_len = picker.layout.rows.len();
                picker.visible_rows = idx.saturating_sub(1)..(idx + INITIAL_VISIBLE_ROWS).min(row_len);
            }
            row_idx
        };
        if let Some(row_idx) = scroll_row {
            tx.scroll_into_view_in(PICKER_SCROLL_KEY, picker_row_key(row_idx));
            self.pump_emoji_images();
        }
    }

    /// Moves keyboard selection inside the open emoji picker by `(dx, dy)` and scrolls the newly
    /// selected row into view.
    pub fn emoji_picker_move(&mut self, dx: isize, dy: isize, tx: &mut Tx) {
        let scroll_row = {
            let Some(picker) = self.home.as_mut().and_then(|home| home.emoji_picker.as_mut()) else { return };
            if picker.layout.entries.is_empty() {
                return;
            }
            let next = picker.layout.move_selection(picker.selected, dx, dy);
            picker.selected = next;
            picker.hovered = None;
            if let Some(entry) = picker.layout.entries.get(next) {
                picker.active_category = entry.category;
            }
            let row_idx = picker.layout.entry_row.get(next).copied();
            if let Some(idx) = row_idx
                && !picker.visible_rows.contains(&idx)
            {
                let row_len = picker.layout.rows.len();
                let start = idx.saturating_sub(INITIAL_VISIBLE_ROWS / 2);
                picker.visible_rows = start..(start + INITIAL_VISIBLE_ROWS).min(row_len);
            }
            row_idx
        };
        if let Some(row_idx) = scroll_row {
            tx.scroll_into_view_in(PICKER_SCROLL_KEY, picker_row_key(row_idx));
            self.pump_emoji_images();
        }
    }

    /// Picks the currently selected emoji when pressing Return in the picker.
    pub fn reaction_picker_submit(&mut self) {
        let mut tx = Tx::default();
        self.emoji_picker_submit(&mut tx);
    }

    /// Picks the currently selected emoji in the open picker and updates focus via `tx`.
    pub fn emoji_picker_submit(&mut self, tx: &mut Tx) {
        let recent = self.recent_emoji().to_vec();
        let tone = self.preferences.emoji_skin_tone;
        let choice = self.home.as_mut().and_then(|home| {
            let picker = home.emoji_picker.as_mut()?;
            picker.sync_layout(&home.store, &recent, tone);
            let idx = picker.selected.min(picker.layout.entries.len().saturating_sub(1));
            picker.layout.entries.get(idx).map(|entry| entry.shortcode.clone())
        });
        if let Some(shortcode) = choice {
            self.emoji_picker_choose(&shortcode, tx);
        }
    }

    /// Applies `shortcode` to the open emoji picker's target (toggling a reaction, inserting
    /// `:shortcode:` into the composer, or setting the status emoji), records it in recent history,
    /// and closes the picker.
    pub fn emoji_picker_choose(&mut self, shortcode: &str, tx: &mut Tx) {
        let target = self.home.as_ref().and_then(|home| home.emoji_picker.as_ref()).map(|p| p.target);
        let Some(target) = target else { return };
        self.record_recent_emoji(shortcode);
        match target {
            PickerTarget::Bookmark => {
                self.set_bookmark_emoji(shortcode);
                self.close_emoji_picker_with_focus(tx);
                self.changed();
            }
            PickerTarget::Reaction { place, message } => {
                let msg = self.home.as_ref().and_then(|home| home.store.find_message(place.channel, place.thread, message)).cloned();
                self.close_emoji_picker_with_focus(tx);
                if let Some(msg) = msg {
                    self.toggle_reaction(&msg, shortcode);
                }
            }
            PickerTarget::Composer(composer_target) => {
                self.close_emoji_picker();
                self.composer_insert_emoji(composer_target, shortcode, tx);
            }
            PickerTarget::Status { session } => {
                self.close_emoji_picker();
                if let Some(dialog) = self.profile.status_dialog.as_mut().filter(|dialog| dialog.session == session) {
                    shortcode.clone_into(&mut dialog.emoji);
                    dialog.text_error = None;
                    dialog.error = None;
                    // The note usually comes next, so typing goes straight into it.
                    tx.focus(STATUS_FIELD, false);
                }
                // A custom emoji's picture may not be loaded yet, and the dialog now shows it.
                self.pump_emoji_images();
            }
        }
    }

    /// Inserts `:shortcode:` at the cursor of `target`'s composer with tidy surrounding spaces and
    /// returns focus to the field.
    pub fn composer_insert_emoji(&mut self, target: ComposerTarget, shortcode: &str, tx: &mut Tx) {
        let clean = shortcode.trim().trim_matches(':');
        if clean.is_empty() {
            return;
        }
        let edit = self.composer_edit_mut(target);
        let (a, b) = edit.range();
        let needs_leading_space = a > 0 && edit.text[..a].chars().next_back().is_some_and(|ch| !ch.is_whitespace());
        let needs_trailing_space = edit.text[b..].chars().next().is_none_or(|ch| !ch.is_whitespace());
        let mut insert = String::new();
        if needs_leading_space {
            insert.push(' ');
        }
        insert.push(':');
        insert.push_str(clean);
        insert.push(':');
        if needs_trailing_space {
            insert.push(' ');
        }
        edit.insert(&insert);
        edit.focused = true;
        self.composer_changed(target);
        tx.focus(ui_composer::field_key(target), false);
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for emoji picker layout, search ranking, skin tones, and recent history.

    use super::*;

    /// Checks that recording recent emoji moves repeats to front, replaces old skin tones, and
    /// caps at [`MAX_RECENT_EMOJI`].
    #[test]
    fn record_recent_deduplicates_replaces_skin_tones_and_caps() {
        let mut recent = Vec::new();
        record_recent(&mut recent, "wave");
        record_recent(&mut recent, "tada");
        record_recent(&mut recent, "wave::skin-tone-4");
        assert_eq!(recent, vec!["wave::skin-tone-4", "tada"]);

        for i in 0..(MAX_RECENT_EMOJI + 10) {
            record_recent(&mut recent, &format!("custom_{i}"));
        }
        assert_eq!(recent.len(), MAX_RECENT_EMOJI);
        assert_eq!(recent[0], format!("custom_{}", MAX_RECENT_EMOJI + 9));
    }

    /// Checks that vertical arrow movement skips category headers cleanly.
    #[test]
    fn move_selection_skips_headers_and_clamps_columns() {
        let boot = rivet_core::samples::boot();
        let store = Store::new(boot).expect("sample store");
        let layout = build_layout(&store, &["tada".into()], "", EmojiSkinTone::Default);
        assert!(layout.entries.len() > 20);
        // Row 0 is Recent header, Row 1 is Recent grid (1 item: tada), Row 2 is Smileys header,
        // Row 3 is Smileys grid (8 items).
        assert_eq!(layout.move_selection(0, 0, 1), 1, "Down from single-item Recent jumps into Smileys row");
        assert_eq!(layout.move_selection(1, 0, -1), 0, "Up from Smileys returns to Recent");
        assert_eq!(layout.move_selection(1, 1, 0), 2, "Right advances linearly");
    }
}
