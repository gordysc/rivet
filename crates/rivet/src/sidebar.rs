//! Sidebar organisation state and optimistic actions for custom sections, built-in groups,
//! drag-and-drop reordering, context menus, and unread filtering.
//!
//! Every sidebar mutation updates [`Store`](rivet_client::Store) immediately so the screen reacts
//! without waiting on the network. If the server refuses a request, the local change is undone and
//! an error notice explains why.

use std::cmp::Reverse;
use std::collections::HashMap;

use rivet_core::channel::{ChannelEntry, MarkRead, SetPreferences};
use rivet_core::sections::{
    BuiltInGroup, Create, Delete, MoveChannel, Reorder, Section, SectionSort, Update, UpdateBuiltIn, check_emoji, check_name,
};
use rivet_core::{ChannelId, SectionId};
use rune::{TextEdit, Tx};
use rune_kit::{SortableMove, SortableState};

use crate::app::{App, Home};
use crate::ui::dialogs::Confirm;

/// Sortable group ID for the Starred built-in group.
pub const GROUP_STARRED: &str = "builtin:starred";
/// Sortable group ID for the Channels built-in group.
pub const GROUP_CHANNELS: &str = "builtin:channels";
/// Sortable group ID for the Direct messages built-in group.
pub const GROUP_DIRECTS: &str = "builtin:direct_messages";
/// Prefix for custom section sortable group IDs (`"section:{uuid}"`).
const SECTION_GROUP_PREFIX: &str = "section:";

/// Curated emoji short names offered as one-click picks in the section dialog.
pub const SECTION_EMOJIS: &[&str] =
    &["rocket", "star", "fire", "sparkles", "books", "wrench", "mega", "briefcase", "bulb", "heart", "pushpin", "compass"];

/// Builds the [`SortableGroup`](rune_kit::SortableGroup) ID for custom section `id`.
#[must_use]
pub fn section_group_id(id: SectionId) -> String {
    format!("{SECTION_GROUP_PREFIX}{id}")
}

/// Parses a [`SortableGroup`](rune_kit::SortableGroup) ID back into its semantic sidebar group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarGroupId {
    /// One of the three built-in groups.
    BuiltIn(BuiltInGroup),
    /// A custom section owned by the member.
    Custom(SectionId),
}

impl SidebarGroupId {
    /// Parses a group ID string emitted by [`SortableList`](rune_kit::SortableList).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            GROUP_STARRED => Some(Self::BuiltIn(BuiltInGroup::Starred)),
            GROUP_CHANNELS => Some(Self::BuiltIn(BuiltInGroup::Channels)),
            GROUP_DIRECTS => Some(Self::BuiltIn(BuiltInGroup::DirectMessages)),
            other => other.strip_prefix(SECTION_GROUP_PREFIX)?.parse::<SectionId>().ok().map(Self::Custom),
        }
    }
}

/// Which item a sidebar context menu acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    /// A channel or direct message row.
    Channel(ChannelId),
    /// A custom section header.
    CustomSection(SectionId),
    /// A built-in group header.
    BuiltInSection(BuiltInGroup),
}

/// Which submenu inside an open [`SidebarMenu`] is currently expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarSubmenu {
    /// The "Notifications" submenu on a conversation context menu.
    Notifications,
    /// The "Move to" submenu on a conversation context menu.
    MoveTo,
    /// The "Sort" submenu on a section header context menu.
    Sort,
}

/// An open context or action menu inside the sidebar.
#[derive(Clone, Debug, PartialEq)]
pub struct SidebarMenu {
    /// The conversation or section header this menu belongs to.
    pub target: MenuTarget,
    /// Window coordinates `(x, y)` for a right-click context menu, or `None` when anchored to a
    /// menu button element.
    pub at: Option<(f32, f32)>,
    /// Element key to anchor to when `at` is `None`.
    pub anchor: Option<String>,
    /// Currently open submenu, if any.
    pub submenu: Option<SidebarSubmenu>,
}

/// State for the modal dialog that creates or edits a custom sidebar section.
#[derive(Clone, Debug)]
pub struct SectionDialog {
    /// `None` when creating a new section; `Some(id)` when editing an existing one.
    pub editing: Option<SectionId>,
    /// Optional conversation to move into the newly created section once creation succeeds.
    pub move_channel: Option<ChannelId>,
    /// Input field for the section name.
    pub name: TextEdit,
    /// Input field for the optional emoji short name (without colons).
    pub emoji: TextEdit,
    /// Whether a create request is in flight.
    pub busy: bool,
    /// Validation or server refusal message shown inside the dialog.
    pub error: Option<String>,
}

impl SectionDialog {
    /// Starts a dialog to create a new custom section, optionally moving `move_channel` into it.
    #[must_use]
    pub fn create(move_channel: Option<ChannelId>) -> Self {
        let mut name = TextEdit::default();
        name.focused = true;
        Self { editing: None, move_channel, name, emoji: TextEdit::default(), busy: false, error: None }
    }

    /// Starts a dialog to edit `section`'s name and emoji.
    #[must_use]
    pub fn edit(section: &Section) -> Self {
        let mut name = TextEdit::new(&section.name);
        name.focused = true;
        let emoji = TextEdit::new(section.emoji.as_deref().unwrap_or_default());
        Self { editing: Some(section.id), move_channel: None, name, emoji, busy: false, error: None }
    }
}

/// Tracks pointer dragging of a custom section header to reorder custom sections.
#[derive(Clone, Debug, Default)]
pub struct SectionDrag {
    /// The custom section currently held by the pointer.
    pub dragging: Option<SectionId>,
    /// Whether pointer travel has crossed drag slop.
    pub active: bool,
    /// Pre-removal insertion gap (`0..=custom.len()`) among custom sections while dragging.
    pub target_gap: Option<usize>,
    /// Last measured `[x, y, w, h]` window rects of custom section headers.
    pub header_rects: HashMap<SectionId, [f32; 4]>,
}

impl SectionDrag {
    /// Computes the pre-removal insertion gap (`0..=order.len()`) for pointer coordinate `y`.
    #[must_use]
    pub fn gap_for_y(&self, order: &[SectionId], y: f32) -> usize {
        for (idx, id) in order.iter().enumerate() {
            if let Some(rect) = self.header_rects.get(id) {
                let mid = rect[1] + rect[3] * 0.5;
                if y < mid {
                    return idx;
                }
            }
        }
        order.len()
    }

    /// Converts a pre-removal `gap` to the post-removal destination index for dragging `from`.
    #[must_use]
    pub fn gap_to_index(from: usize, gap: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        if gap > from { (gap - 1).min(len - 1) } else { gap.min(len - 1) }
    }

    /// Clears active drag state.
    pub fn reset(&mut self) {
        self.dragging = None;
        self.active = false;
        self.target_gap = None;
    }
}

/// UI state for organising the open workspace's sidebar.
#[derive(Clone, Debug, Default)]
pub struct SidebarOrg {
    /// When `true`, only unmuted unread conversations are shown in the sidebar.
    pub unread_only: bool,
    /// Sortable list drag-and-drop and keyboard reorder state for conversations.
    pub sort_state: SortableState,
    /// Pointer drag state for reordering custom section headers.
    pub section_drag: SectionDrag,
    /// Currently open conversation or section header context menu, if any.
    pub menu: Option<SidebarMenu>,
    /// Currently open "New section" or "Edit section" dialog, if any.
    pub dialog: Option<SectionDialog>,
}

/// Returns whether `entry` should be shown inside a section given `collapsed` and `unread_only`.
///
/// When `unread_only` is active, only unmuted unread conversations appear. Otherwise, a collapsed
/// section still shows unmuted unread conversations and the currently open conversation.
#[must_use]
pub fn show_conversation(home: &Home, entry: &ChannelEntry, collapsed: bool, unread_only: bool) -> bool {
    let id = entry.channel.id;
    let unread = home.store.unread(id);
    let is_unread = unread.has_unread && !entry.membership.muted;
    if unread_only {
        return is_unread;
    }
    if !collapsed {
        return true;
    }
    let is_open = home.channel().is_some_and(|shown| shown.id == id);
    is_unread || is_open
}

/// Sorts `entries` in place according to `sort`, using `manual_order` when `sort` is
/// [`SectionSort::Manual`].
pub fn sort_entries(entries: &mut Vec<&ChannelEntry>, home: &Home, sort: SectionSort, manual_order: Option<&[ChannelId]>) {
    match sort {
        SectionSort::Alphabetical => {
            entries.sort_by_cached_key(|entry| (home.channel_title(&entry.channel).to_lowercase(), entry.channel.id));
        }
        SectionSort::Recent => {
            // `Reverse` places the highest `last_seq` first; title and ID break ties deterministically.
            entries.sort_by_cached_key(|entry| {
                (Reverse(entry.channel.last_seq), home.channel_title(&entry.channel).to_lowercase(), entry.channel.id)
            });
        }
        SectionSort::Manual => {
            let positions: HashMap<ChannelId, usize> = manual_order.into_iter().flatten().enumerate().map(|(idx, &id)| (id, idx)).collect();
            entries.sort_by_cached_key(|entry| {
                (
                    positions.get(&entry.channel.id).copied().unwrap_or(usize::MAX),
                    home.channel_title(&entry.channel).to_lowercase(),
                    entry.channel.id,
                )
            });
        }
    }
}

/// Returns whether `channel` may land in `group`, preventing direct messages from moving into
/// built-in Channels and non-direct channels from moving into Direct messages.
#[must_use]
pub fn can_move_channel_to_group(home: &Home, channel: ChannelId, group: SidebarGroupId) -> bool {
    let Some(entry) = home.store.channel(channel) else { return false };
    match group {
        SidebarGroupId::BuiltIn(BuiltInGroup::Starred) | SidebarGroupId::Custom(_) => true,
        SidebarGroupId::BuiltIn(BuiltInGroup::Channels) => !entry.channel.kind.is_direct(),
        SidebarGroupId::BuiltIn(BuiltInGroup::DirectMessages) => entry.channel.kind.is_direct(),
    }
}

/// Human-readable label for a [`SectionSort`] mode.
#[must_use]
pub const fn sort_label(sort: SectionSort) -> &'static str {
    match sort {
        SectionSort::Alphabetical => "A to Z",
        SectionSort::Recent => "Most recent",
        SectionSort::Manual => "By hand",
    }
}

/// Human-readable heading for a [`BuiltInGroup`].
#[must_use]
pub const fn built_in_title(group: BuiltInGroup) -> &'static str {
    match group {
        BuiltInGroup::Starred => "Starred",
        BuiltInGroup::Channels => "Channels",
        BuiltInGroup::DirectMessages => "Direct messages",
    }
}

impl App {
    /// Toggles the sidebar's "Unread only" filter.
    pub fn toggle_unread_only(&mut self) {
        if let Some(home) = &mut self.home {
            home.sidebar.unread_only = !home.sidebar.unread_only;
            home.sidebar.menu = None;
        }
    }

    /// Opens a sidebar context menu at window coordinates `(x, y)`.
    pub fn open_sidebar_context_menu(&mut self, target: MenuTarget, x: f32, y: f32) {
        if let Some(home) = &mut self.home {
            home.sidebar.menu = Some(SidebarMenu { target, at: Some((x, y)), anchor: None, submenu: None });
        }
    }

    /// Opens a sidebar menu anchored to a trigger button keyed `anchor`.
    pub fn open_sidebar_button_menu(&mut self, target: MenuTarget, anchor: String) {
        if let Some(home) = &mut self.home {
            let same = home.sidebar.menu.as_ref().is_some_and(|m| m.target == target && m.at.is_none());
            home.sidebar.menu = if same { None } else { Some(SidebarMenu { target, at: None, anchor: Some(anchor), submenu: None }) };
        }
    }

    /// Closes any open sidebar context menu.
    pub fn close_sidebar_menu(&mut self) {
        if let Some(home) = &mut self.home {
            home.sidebar.menu = None;
        }
    }

    /// Opens the dialog to create a new custom section, optionally moving `move_channel` into it.
    pub fn open_new_section_dialog(&mut self, move_channel: Option<ChannelId>, tx: &mut Tx) {
        if let Some(home) = &mut self.home {
            home.sidebar.menu = None;
            home.sidebar.dialog = Some(SectionDialog::create(move_channel));
            tx.focus_when_shown("section-dialog-name", false);
        }
    }

    /// Opens the dialog to rename or change the emoji of custom section `id`.
    pub fn open_edit_section_dialog(&mut self, id: SectionId, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(section) = home.store.sections().section(id).cloned()
        {
            home.sidebar.menu = None;
            home.sidebar.dialog = Some(SectionDialog::edit(&section));
            tx.focus_when_shown("section-dialog-name", false);
        }
    }

    /// Closes the section create/edit dialog.
    pub fn close_section_dialog(&mut self) {
        if let Some(home) = &mut self.home {
            home.sidebar.dialog = None;
        }
    }

    /// Returns a mutable reference to the section dialog's name field, or a fallback buffer when
    /// closed.
    pub fn section_dialog_name(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()).map_or(&mut self.stray, |dialog| &mut dialog.name)
    }

    /// Returns a mutable reference to the section dialog's emoji field, or a fallback buffer when
    /// closed.
    pub fn section_dialog_emoji(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()).map_or(&mut self.stray, |dialog| &mut dialog.emoji)
    }

    /// Picks a quick-select emoji inside the section dialog (or clears it when `emoji` is `None`).
    pub fn pick_section_dialog_emoji(&mut self, emoji: Option<&str>) {
        if let Some(dialog) = self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) {
            dialog.emoji = TextEdit::new(emoji.unwrap_or_default());
            dialog.error = None;
        }
    }

    /// Validates and submits the open section dialog (creating or editing a custom section).
    pub fn submit_section_dialog(&mut self) {
        let (editing, move_channel, raw_name, raw_emoji) = {
            let Some(dialog) = self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) else { return };
            if dialog.busy {
                return;
            }
            (dialog.editing, dialog.move_channel, dialog.name.text.clone(), dialog.emoji.text.clone())
        };
        let name = match check_name(&raw_name) {
            Ok(name) => name.to_owned(),
            Err(error) => {
                if let Some(dialog) = self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) {
                    dialog.error = Some(error.message);
                }
                return;
            }
        };
        let emoji = match check_emoji(&raw_emoji) {
            Ok(emoji) => emoji.map(str::to_owned),
            Err(error) => {
                if let Some(dialog) = self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) {
                    dialog.error = Some(error.message);
                }
                return;
            }
        };

        if let Some(id) = editing {
            // Update optimistically and close the dialog at once; undo with a toast on server refusal.
            let Some(home) = &mut self.home else { return };
            home.sidebar.dialog = None;
            let Some((previous, started_at)) =
                home.store.sections_mut().set_local_section(id, Some(name.clone()), Some(emoji.clone()), None, None)
            else {
                return;
            };
            let request = Update {
                section: id,
                name: Some(name.clone()),
                // Send `Some("")` to clear an emoji on the server, since `None` leaves it unchanged.
                emoji: Some(emoji.clone().unwrap_or_default()),
                collapsed: None,
                sort: None,
            };
            self.backend.call(request, move |app, answer| match answer {
                Ok(updated) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().apply_updated_at(updated.seq, updated.section.meta());
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().rollback_section(
                            id,
                            started_at,
                            Some((&name, previous.name)),
                            Some((emoji.as_deref(), previous.emoji)),
                            None,
                            None,
                        );
                    }
                    app.toast_error(error.message);
                }
            });
        } else {
            if let Some(dialog) = self.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) {
                dialog.busy = true;
                dialog.error = None;
            }
            let request = Create { name, emoji, sort: SectionSort::Alphabetical };
            self.backend.call(request, move |app, answer| match answer {
                Ok(created) => {
                    let id = created.section.id;
                    let still_exists = if let Some(home) = &mut app.home {
                        home.store.sections_mut().apply_updated_at(created.seq, created.section.meta());
                        home.sidebar.dialog = None;
                        home.store.sections().section(id).is_some()
                    } else {
                        false
                    };
                    if still_exists && let Some(channel) = move_channel {
                        app.move_channel_to_section(channel, Some(id), None);
                    }
                }
                Err(error) => {
                    if let Some(dialog) = app.home.as_mut().and_then(|home| home.sidebar.dialog.as_mut()) {
                        dialog.busy = false;
                        dialog.error = Some(error.message);
                    } else {
                        app.toast_error(error.message);
                    }
                }
            });
        }
    }

    /// Toggles a custom section's collapsed state immediately and syncs it to the server.
    pub fn toggle_custom_section_collapsed(&mut self, id: SectionId) {
        let Some(home) = &mut self.home else { return };
        let Some(current) = home.store.sections().section(id) else { return };
        let next = !current.collapsed;
        let Some((previous, started_at)) = home.store.sections_mut().set_local_section(id, None, None, Some(next), None) else { return };
        self.backend.call(Update { section: id, name: None, emoji: None, collapsed: Some(next), sort: None }, move |app, answer| {
            match answer {
                Ok(updated) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().apply_updated_at(updated.seq, updated.section.meta());
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().rollback_section(id, started_at, None, None, Some((next, previous.collapsed)), None);
                    }
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Changes a custom section's sort order immediately and syncs it to the server.
    pub fn set_custom_section_sort(&mut self, id: SectionId, sort: SectionSort) {
        let Some(home) = &mut self.home else { return };
        if home.store.sections().section(id).is_none_or(|s| s.sort == sort) {
            return;
        }
        let Some((previous, started_at)) = home.store.sections_mut().set_local_section(id, None, None, None, Some(sort)) else { return };
        self.backend.call(Update { section: id, name: None, emoji: None, collapsed: None, sort: Some(sort) }, move |app, answer| {
            match answer {
                Ok(updated) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().apply_updated_at(updated.seq, updated.section.meta());
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.sections_mut().rollback_section(id, started_at, None, None, None, Some((sort, previous.sort)));
                    }
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Toggles a built-in group's collapsed state immediately and syncs it to the server.
    pub fn toggle_built_in_collapsed(&mut self, group: BuiltInGroup) {
        let Some(home) = &mut self.home else { return };
        let next = !home.store.sections().built_in(group).collapsed;
        let (previous, started_at) = home.store.sections_mut().set_local_built_in(group, Some(next), None);
        self.backend.call(UpdateBuiltIn { group, collapsed: Some(next), sort: None }, move |app, answer| match answer {
            Ok(updated) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().apply_built_in_updated_at(updated.seq, updated.section);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().rollback_built_in(group, started_at, Some((next, previous.collapsed)), None);
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Changes a built-in group's sort order immediately and syncs it to the server.
    pub fn set_built_in_sort(&mut self, group: BuiltInGroup, sort: SectionSort) {
        let Some(home) = &mut self.home else { return };
        if home.store.sections().built_in(group).sort == sort {
            return;
        }
        let (previous, started_at) = home.store.sections_mut().set_local_built_in(group, None, Some(sort));
        self.backend.call(UpdateBuiltIn { group, collapsed: None, sort: Some(sort) }, move |app, answer| match answer {
            Ok(updated) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().apply_built_in_updated_at(updated.seq, updated.section);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().rollback_built_in(group, started_at, None, Some((sort, previous.sort)));
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Asks the user to confirm before deleting custom section `id`.
    pub fn ask_to_delete_section(&mut self, id: SectionId) {
        let Some(name) = self.home.as_ref().and_then(|home| home.store.sections().section(id)).map(|s| s.name.clone()) else {
            return;
        };
        self.close_sidebar_menu();
        self.confirm = Some(Confirm::new(
            format!("Delete “{name}”?"),
            "Its conversations return to Channels and Direct messages.",
            "Delete",
            move |app| app.delete_section(id),
        ));
    }

    /// Deletes custom section `id` immediately and restores it with a notice if the server refuses.
    pub fn delete_section(&mut self, id: SectionId) {
        let Some(home) = &mut self.home else { return };
        let Some((removed, started_at)) = home.store.sections_mut().delete_section_local(id) else { return };
        self.backend.call(Delete { section: id }, move |app, answer| {
            if let Err(error) = answer {
                if let Some(home) = &mut app.home {
                    let joined: Vec<ChannelId> = home.store.channels().map(|e| e.channel.id).collect();
                    home.store.sections_mut().rollback_deleted(removed, started_at, |ch| joined.contains(&ch));
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Reorders custom section `id` to `to_index` immediately and syncs the new order to the server.
    pub fn reorder_custom_section(&mut self, id: SectionId, to_index: usize) {
        let Some(home) = &mut self.home else { return };
        let prev_order: Vec<SectionId> = home.store.sections().custom().iter().map(|s| s.id).collect();
        let Some(from_index) = prev_order.iter().position(|&sid| sid == id) else { return };
        let clamped = to_index.min(prev_order.len().saturating_sub(1));
        if from_index == clamped {
            return;
        }
        let mut next_order = prev_order.clone();
        let moved = next_order.remove(from_index);
        next_order.insert(clamped, moved);

        let (previous_order, started_at) = home.store.sections_mut().reorder_local(&next_order);
        let sent_order = next_order.clone();
        self.backend.call(Reorder { order: next_order }, move |app, answer| match answer {
            Ok(output) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().apply_reordered_at(output.seq, &output.order);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().rollback_reordered(&sent_order, &previous_order, started_at);
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Moves custom section `id` up (`delta = -1`) or down (`delta = 1`) by one slot.
    pub fn step_custom_section(&mut self, id: SectionId, delta: isize) {
        let Some(home) = &self.home else { return };
        let custom = home.store.sections().custom();
        let Some(pos) = custom.iter().position(|s| s.id == id) else { return };
        let Some(next) = pos.checked_add_signed(delta) else { return };
        if next < custom.len() {
            self.reorder_custom_section(id, next);
        }
    }

    /// Moves `channel` to custom section `target` (or back to built-in groups when `target` is
    /// `None`) at optional manual `position`. Unstars the channel if it was starred so it visibly
    /// lands in the chosen section immediately. Choosing the section `channel` is already in
    /// without an explicit new position changes nothing.
    pub fn move_channel_to_section(&mut self, channel: ChannelId, target: Option<SectionId>, position: Option<usize>) {
        let was_starred = self.home.as_ref().and_then(|home| home.store.channel(channel)).is_some_and(|e| e.membership.starred);
        if was_starred {
            self.set_channel_starred(channel, false);
        }

        let Some(home) = &mut self.home else { return };
        let Some(undo) = home.store.sections_mut().move_channel_local(channel, target, position) else {
            return;
        };
        let pos_u32 = position.and_then(|p| u32::try_from(p).ok());
        self.backend.call(MoveChannel { channel, section: target, position: pos_u32 }, move |app, answer| match answer {
            Ok(output) => {
                if let Some(home) = &mut app.home {
                    let joined: Vec<ChannelId> = home.store.channels().map(|e| e.channel.id).collect();
                    home.store
                        .sections_mut()
                        .apply_channel_moved_at(output.seq, channel, output.section, &output.order, |id| joined.contains(&id));
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.sections_mut().rollback_channel_move(undo);
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Moves `channel` up (`delta = -1`) or down (`delta = 1`) inside a by-hand custom section.
    pub fn step_channel_in_section(&mut self, channel: ChannelId, section: SectionId, delta: isize) {
        let Some(home) = &self.home else { return };
        let Some(sec) = home.store.sections().section(section) else { return };
        let Some(pos) = sec.channels.iter().position(|&id| id == channel) else { return };
        let Some(next) = pos.checked_add_signed(delta) else { return };
        if next < sec.channels.len() {
            self.move_channel_to_section(channel, Some(section), Some(next));
        }
    }

    /// Moves a focused conversation up (`delta = -1`) or down (`delta = 1`) from the keyboard.
    ///
    /// Inside a by-hand custom section, steps one slot within that section until reaching an edge,
    /// then crosses into the adjacent valid section. In sorted sections or built-in groups, moves
    /// directly into the adjacent valid section (skipping Direct messages for channels and Channels
    /// for direct messages). Returns `true` when the conversation moved.
    pub fn move_focused_channel(&mut self, channel: ChannelId, delta: isize, tx: &mut Tx) -> bool {
        let step = (|| {
            let home = self.home.as_ref()?;
            let entry = home.store.channel(channel)?;
            let is_direct = entry.channel.kind.is_direct();
            let current_group = if entry.membership.starred {
                SidebarGroupId::BuiltIn(BuiltInGroup::Starred)
            } else if let Some(sid) = home.store.sections().section_for(channel) {
                SidebarGroupId::Custom(sid)
            } else if is_direct {
                SidebarGroupId::BuiltIn(BuiltInGroup::DirectMessages)
            } else {
                SidebarGroupId::BuiltIn(BuiltInGroup::Channels)
            };

            // Inside a by-hand custom section, move within the section first before crossing out.
            if let SidebarGroupId::Custom(sid) = current_group
                && let Some(sec) = home.store.sections().section(sid)
                && sec.sort == SectionSort::Manual
                && let Some(pos) = sec.channels.iter().position(|&id| id == channel)
                && let Some(next_pos) = pos.checked_add_signed(delta)
                && next_pos < sec.channels.len()
            {
                return Some((SidebarGroupId::Custom(sid), Some(next_pos)));
            }
            let mut valid_groups = Vec::with_capacity(2 + home.store.sections().custom().len());
            valid_groups.push(SidebarGroupId::BuiltIn(BuiltInGroup::Starred));
            valid_groups.extend(home.store.sections().custom().iter().map(|s| SidebarGroupId::Custom(s.id)));
            valid_groups.push(SidebarGroupId::BuiltIn(if is_direct { BuiltInGroup::DirectMessages } else { BuiltInGroup::Channels }));
            let cur_idx = valid_groups.iter().position(|&g| g == current_group)?;
            let next_idx = cur_idx.checked_add_signed(delta)?;
            let target_group = *valid_groups.get(next_idx)?;
            let pos = match target_group {
                SidebarGroupId::Custom(_) if delta > 0 => Some(0),
                _ => None,
            };
            Some((target_group, pos))
        })();
        let Some((target, pos)) = step else { return false };
        match target {
            SidebarGroupId::BuiltIn(BuiltInGroup::Starred) => self.set_channel_starred(channel, true),
            SidebarGroupId::BuiltIn(BuiltInGroup::Channels | BuiltInGroup::DirectMessages) => {
                self.move_channel_to_section(channel, None, None);
            }
            SidebarGroupId::Custom(sid) => self.move_channel_to_section(channel, Some(sid), pos),
        }
        tx.focus_when_shown(format!("channel-{channel}"), true);
        true
    }

    /// Applies a completed drag or keyboard reorder from the sidebar's
    /// [`SortableList`](rune_kit::SortableList).
    pub fn apply_sortable_move(&mut self, mv: SortableMove) {
        let Ok(channel) = mv.item_id.parse::<ChannelId>() else { return };
        let Some(to_group) = mv.to_group.as_deref().and_then(SidebarGroupId::parse) else { return };
        let from_group = mv.from_group.as_deref().and_then(SidebarGroupId::parse);

        if let Some(home) = &self.home
            && !can_move_channel_to_group(home, channel, to_group)
        {
            return;
        }

        match to_group {
            SidebarGroupId::BuiltIn(BuiltInGroup::Starred) => {
                if from_group != Some(to_group) {
                    self.set_channel_starred(channel, true);
                }
            }
            SidebarGroupId::BuiltIn(BuiltInGroup::Channels | BuiltInGroup::DirectMessages) => {
                if from_group != Some(to_group) {
                    self.move_channel_to_section(channel, None, None);
                }
            }
            SidebarGroupId::Custom(section_id) => {
                let (sort, target_pos) = {
                    let Some(home) = &self.home else { return };
                    let Some(sec) = home.store.sections().section(section_id) else { return };
                    let pos = if sec.sort == SectionSort::Manual {
                        Some(map_visible_index_to_manual(home, sec, channel, mv.to_index))
                    } else {
                        None
                    };
                    (sec.sort, pos)
                };
                // Within a non-manual custom section, dropping on another slot leaves its A-Z or
                // recent order untouched so an aborted cross-section drag never rewrites sort mode.
                if from_group == Some(to_group) && sort != SectionSort::Manual {
                    return;
                }
                self.move_channel_to_section(channel, Some(section_id), target_pos);
            }
        }
    }

    /// Stars or unstars `channel` immediately and syncs via `channels.setPreferences`.
    pub fn set_channel_starred(&mut self, channel: ChannelId, starred: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.channel(channel).is_none_or(|e| e.membership.starred == starred) {
            return;
        }
        let Some(pending_id) = home.store.begin_channel_starred(channel, starred) else { return };
        self.backend.call(SetPreferences { channel, muted: None, starred: Some(starred) }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_channel_starred(pending_id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Mutes or unmutes `channel` immediately and syncs via `channels.setPreferences`.
    pub fn set_channel_muted(&mut self, channel: ChannelId, muted: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.channel(channel).is_none_or(|e| e.membership.muted == muted) {
            return;
        }
        let Some(pending_id) = home.store.begin_channel_muted(channel, muted) else { return };
        self.backend.call(SetPreferences { channel, muted: Some(muted), starred: None }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_channel_muted(pending_id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Marks `channel` read up to its newest message immediately and syncs via `channels.markRead`.
    pub fn mark_channel_read_now(&mut self, channel: ChannelId) {
        let Some(home) = &mut self.home else { return };
        let Some((newest, already_read)) = home
            .store
            .channel(channel)
            .map(|e| (e.channel.last_seq, e.membership.last_read >= e.channel.last_seq && e.membership.mentions == 0))
        else {
            return;
        };
        if already_read {
            return;
        }
        let Some(pending_id) = home.store.begin_mark_read(channel, newest) else { return };
        home.manual_unread.remove(&channel);
        home.read_told.insert(channel, newest);
        self.on_channel_marked_read(channel);
        self.sync_notifications_shell();
        self.backend.call(MarkRead { channel, seq: newest }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_mark_read(pending_id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                    if home.read_told.get(&channel) == Some(&newest) {
                        home.read_told.remove(&channel);
                    }
                }
                app.toast_error(error.message);
            }
        });
    }

    /// Asks the user to confirm before leaving `channel`.
    pub fn ask_to_leave_channel(&mut self, channel: ChannelId) {
        let Some((name, private)) = self
            .home
            .as_ref()
            .and_then(|home| home.store.channel(channel))
            .map(|e| (e.channel.name.clone(), e.channel.kind == rivet_core::channel::ChannelKind::Private))
        else {
            return;
        };
        self.close_sidebar_menu();
        let body = if private {
            "You'll need an invitation to rejoin this private channel."
        } else {
            "You can rejoin this channel later from Browse channels."
        };
        self.confirm = Some(Confirm::new(format!("Leave #{name}?"), body, "Leave", move |app| app.leave_channel(channel)));
    }
}

/// Translates a drop index within the visible rows of a manual `section` (which may be a subset
/// when collapsed or filtered) into the corresponding post-removal index in `section.channels`.
fn map_visible_index_to_manual(home: &Home, section: &Section, moved: ChannelId, visible_index: usize) -> usize {
    let remaining: Vec<ChannelId> = section.channels.iter().copied().filter(|&id| id != moved).collect();
    let visible: Vec<ChannelId> = remaining
        .iter()
        .copied()
        .filter(|&id| {
            home.store.channel(id).is_some_and(|entry| {
                !entry.channel.archived
                    && !entry.membership.starred
                    && show_conversation(home, entry, section.collapsed, home.sidebar.unread_only)
            })
        })
        .collect();
    if visible_index >= visible.len() {
        return remaining.len();
    }
    let anchor = visible[visible_index];
    remaining.iter().position(|&id| id == anchor).unwrap_or(remaining.len())
}
