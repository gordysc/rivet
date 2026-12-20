//! Channel browser page (`Ctrl+Shift+L` / `Cmd+Shift+L`), creating channels, adding people after
//! creating, and choosing who to write to.

use std::collections::HashSet;

use jiff::Timestamp;
use rivet_core::channel::{Browse, BrowseEntry, BrowseOutput, ChannelKind, Create, MAX_NAME, MAX_PURPOSE, Permissions, normalize_name};
use rivet_core::workspace::{Member, Role};
use rivet_core::{ApiError, ChannelId, MemberId};
use rune::{El, HasPopup, Icon, Key, Mods, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::Toolbar;
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, Menu, MenuItem, SegmentedControl, Spinner, TextInput,
};

use crate::app::{App, Home};
use crate::find::{BROWSE_DEBOUNCE, ChannelFilter, ChannelSort, Debounce, filter_and_sort_channels};
use crate::icons;
use crate::preferences::Density;
use crate::ui::{Ui, avatar, dialogs, people, widgets};

/// More people than this won't be listed at once; typing finds the rest.
const PEOPLE_SHOWN: usize = 50;
/// The field that has the caret when a dialog or browser opens.
pub const FIRST_FIELD: &str = "browse-first";
/// Scroll container key for the channel browser list.
const CHANNEL_LIST_SCROLL: &str = "found";
/// Focus container key for the channel browser listbox.
const CHANNEL_LIST_KEY: &str = "browser-list";

/// Which surface is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    /// Full-page channel browser.
    Find,
    /// Modal dialog for making a channel.
    Create,
    /// Adding people straight after creating a channel.
    AddPeople,
    /// Modal dialog for choosing who to write to.
    People,
}

/// Metadata for a channel just created, shown in the follow-up "Add people" step.
#[derive(Clone, Debug)]
struct CreatedChannel {
    /// Newly created channel's ID.
    id: ChannelId,
    /// Normalized channel name without `#`.
    name: String,
    /// Whether the new channel is private.
    private: bool,
}

/// The state of the channel browser and the dialogs that lead to a conversation.
#[derive(Default)]
pub struct Browser {
    /// Which surface is currently shown, if any.
    open: Option<Open>,
    /// Whether the "Make a channel" modal was opened on top of the channel browser page.
    return_to_find: bool,
    /// Filter text shared by the channel browser, add-people, and new-message dialogs.
    query: TextEdit,
    /// Channels returned by the latest `channels.browse` request.
    found: Vec<BrowseEntry>,
    /// Cursor for loading the next page of channels, or `None` at the end of results.
    next: Option<String>,
    /// Counts searches, so that a slow answer can't replace a newer one.
    asked: u64,
    /// Active filter tab in the channel browser.
    filter: ChannelFilter,
    /// Active sort order in the channel browser.
    sort: ChannelSort,
    /// Whether the sort menu is open.
    sort_menu: bool,
    /// Keyboard-selected channel ID inside the channel browser list.
    selected: Option<ChannelId>,
    /// Channels currently running an inline Join or Leave request.
    pending_membership: HashSet<ChannelId>,
    /// Pending debounced browse call consumed once by either `tick` or `Backend::delay`.
    debounce: Debounce,
    /// Element key to restore focus to when closing the channel browser.
    return_focus: Option<String>,
    /// New channel name in the create-channel dialog.
    name: TextEdit,
    /// Optional purpose text in the create-channel dialog.
    purpose: TextEdit,
    /// Whether the channel being created is private.
    private: bool,
    /// Channel just created, awaiting optional teammate invites in [`Open::AddPeople`].
    created: Option<CreatedChannel>,
    /// Members currently checked in the new-message or add-people dialog.
    chosen: Vec<MemberId>,
    /// Waiting on a search, create, or invite request.
    busy: bool,
    /// Waiting on a follow-up page of channel search results.
    loading_more: bool,
    /// Error message from the last failed request.
    error: Option<String>,
    /// Error message when loading an additional page of channels failed.
    more_error: Option<String>,
}

impl Browser {
    /// Resets fields, opens `open`, records `return_focus`, and schedules focus on [`FIRST_FIELD`].
    fn show(&mut self, open: Open, return_focus: &'static str, tx: &mut Tx) {
        let return_to_find = open == Open::Create && self.open == Some(Open::Find);
        let kept_found = if return_to_find { std::mem::take(&mut self.found) } else { Vec::new() };
        let kept_next = if return_to_find { self.next.take() } else { None };
        let kept_filter = if return_to_find { self.filter } else { ChannelFilter::default() };
        let kept_sort = if return_to_find { self.sort } else { ChannelSort::default() };
        let kept_return = if return_to_find { self.return_focus.take() } else { Some(return_focus.to_owned()) };
        let mut debounce = self.debounce;
        debounce.cancel();
        *self = Self {
            open: Some(open),
            return_to_find,
            found: kept_found,
            next: kept_next,
            filter: kept_filter,
            sort: kept_sort,
            asked: self.asked + 1,
            debounce,
            return_focus: kept_return,
            ..Self::default()
        };
        tx.focus_when_shown(FIRST_FIELD, false);
    }

    /// Opens the channel browser page. Follow it with [`App::search_channels`].
    pub fn find(&mut self, tx: &mut Tx) {
        self.show(Open::Find, "find", tx);
    }

    /// Opens the channel browser page without moving keyboard focus, for window actions.
    pub(crate) fn open_page_without_focus(&mut self) {
        let mut debounce = self.debounce;
        debounce.cancel();
        *self = Self { open: Some(Open::Find), asked: self.asked + 1, debounce, ..Self::default() };
    }

    /// Opens the form for a new channel.
    pub fn create(&mut self, tx: &mut Tx) {
        self.show(Open::Create, "add-channel", tx);
    }

    /// Opens the list of people to write to.
    pub fn people(&mut self, tx: &mut Tx) {
        self.show(Open::People, "new-direct", tx);
    }

    /// Transitions to the follow-up "Add people" step right after creating a channel.
    fn add_people_for(&mut self, id: ChannelId, name: String, private: bool) {
        let return_focus = self.return_focus.take();
        let mut debounce = self.debounce;
        debounce.cancel();
        *self = Self {
            open: Some(Open::AddPeople),
            asked: self.asked + 1,
            debounce,
            created: Some(CreatedChannel { id, name, private }),
            return_focus,
            ..Self::default()
        };
    }

    /// Closes whichever surface is open, returning to the channel browser if `Create` was opened
    /// from it.
    pub fn close_dialog_or_all(&mut self) {
        if self.open == Some(Open::Create) && self.return_to_find {
            self.open = Some(Open::Find);
            self.return_to_find = false;
            self.name = TextEdit::default();
            self.purpose = TextEdit::default();
            self.private = false;
            self.busy = false;
            self.error = None;
            return;
        }
        self.close();
    }

    /// Closes whichever dialog is open, returning to the channel browser if `Create` was opened
    /// from it, or restoring focus to its trigger otherwise.
    pub fn close_dialog_with_focus(&mut self, tx: &mut Tx) {
        if self.open == Some(Open::Create) && self.return_to_find {
            self.close_dialog_or_all();
            tx.focus("browser-create", false);
            return;
        }
        self.close_with_focus(tx);
    }

    /// Closes whichever dialog or page is open and returns keyboard focus to its trigger.
    pub fn close_with_focus(&mut self, tx: &mut Tx) {
        let target = self.return_focus.take();
        self.close();
        if let Some(key) = target {
            tx.focus(key, false);
        }
    }

    /// Closes whichever channel browser or dialog is open.
    pub fn close(&mut self) {
        let mut debounce = self.debounce;
        debounce.cancel();
        *self = Self { asked: self.asked + 1, debounce, ..Self::default() };
    }

    /// Whether any channel browser page or dialog is open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Whether the full-page channel browser is currently shown.
    #[must_use]
    pub const fn is_page(&self) -> bool {
        matches!(self.open, Some(Open::Find)) || (matches!(self.open, Some(Open::Create)) && self.return_to_find)
    }

    /// Whether a modal dialog (`Make a channel`, `Add people`, or `New message`) is currently open.
    #[must_use]
    pub const fn is_dialog_open(&self) -> bool {
        matches!(self.open, Some(Open::Create | Open::AddPeople | Open::People))
    }

    /// Consumes a debounced channel browse when it is due at `now`.
    pub(crate) fn take_due_debounce(&mut self, now: Timestamp) -> bool {
        self.debounce.take_due(now)
    }

    /// Active channel browser filter.
    #[must_use]
    pub const fn filter(&self) -> ChannelFilter {
        self.filter
    }

    /// Active channel browser sort order.
    #[must_use]
    pub const fn sort(&self) -> ChannelSort {
        self.sort
    }

    /// Sets the channel browser filter for snapshots and tests.
    pub fn set_filter_state(&mut self, filter: ChannelFilter) {
        self.filter = filter;
    }

    /// Sets the channel browser sort order for snapshots and tests.
    pub fn set_sort_state(&mut self, sort: ChannelSort) {
        self.sort = sort;
    }

    /// Opens the channel browser page, for snapshots.
    pub fn show_find(&mut self) {
        self.open = Some(Open::Find);
    }

    /// Opens the form for a new channel, for snapshots.
    pub fn show_create(&mut self) {
        self.open = Some(Open::Create);
    }

    /// Pre-fills the create-channel form for snapshots and tests.
    pub fn fill_create(&mut self, name: &str, purpose: &str, private: bool) {
        self.name = TextEdit::new(name);
        self.purpose = TextEdit::new(purpose);
        self.private = private;
    }

    /// Opens the follow-up "Add people" step with `chosen` checked, for snapshots.
    pub fn show_add_people(&mut self, id: ChannelId, name: impl Into<String>, private: bool, chosen: Vec<MemberId>) {
        self.open = Some(Open::AddPeople);
        self.created = Some(CreatedChannel { id, name: name.into(), private });
        self.chosen = chosen;
    }

    /// Opens the list of people with some chosen, for snapshots.
    pub fn show_people(&mut self, chosen: Vec<MemberId>) {
        self.open = Some(Open::People);
        self.chosen = chosen;
    }

    /// The members checked in the new-message or add-people dialog, in the order they were chosen.
    #[must_use]
    pub fn chosen(&self) -> &[MemberId] {
        &self.chosen
    }

    /// Shows channels that were found, for snapshots.
    pub fn show_found(&mut self, found: Vec<BrowseEntry>) {
        self.found = found;
        self.busy = false;
    }

    /// Channels currently loaded in the channel browser list.
    #[must_use]
    pub fn found(&self) -> &[BrowseEntry] {
        &self.found
    }

    /// Whether another page of channel results is available to load.
    #[must_use]
    pub fn has_more(&self) -> bool {
        self.next.is_some()
    }

    /// Mutable reference to the search filter text field.
    pub fn query_mut(&mut self) -> &mut TextEdit {
        &mut self.query
    }

    /// Mutable reference to the new channel name field.
    pub fn name_mut(&mut self) -> &mut TextEdit {
        &mut self.name
    }

    /// Drops `member` from the people picker's current selection when they are no longer visible.
    pub fn forget_chosen(&mut self, member: MemberId) {
        self.chosen.retain(|id| *id != member);
    }
}

impl App {
    /// Opens the Channel browser page (`Ctrl+Shift+L` / `Cmd+Shift+L`) and loads channels.
    pub fn open_channel_browser(&mut self, tx: &mut Tx) {
        if !self.leave_canvas_tx(Self::open_channel_browser) {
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
        self.directory.close();
        self.workspace_settings = None;
        if self.file_browser.open {
            self.file_browser.close();
        }
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.later.schedule_menu = None;
            home.activity.close();
            home.threads_page.close();
        }
        let return_focus = self.browser.return_focus.take().or_else(|| self.default_return_focus());
        self.browser.find(tx);
        self.browser.return_focus = return_focus;
        self.search_channels();
    }

    /// Closes the Channel browser page and restores focus to the prior control.
    pub fn close_channel_browser(&mut self, tx: &mut Tx) {
        let return_focus = self.browser.return_focus.take();
        self.browser.close();
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Schedules a debounced channel browse while typing so rapid keys do not flood the server.
    pub fn browse_query_changed(&mut self) {
        let due = self.now.saturating_add(BROWSE_DEBOUNCE).unwrap_or(Timestamp::MAX);
        let generation = self.browser.debounce.schedule(due);
        let delay = std::time::Duration::from_millis(BROWSE_DEBOUNCE.as_millis().max(0) as u64);
        self.backend.delay(delay, move |app| app.run_debounced_channel_browse(generation));
    }

    /// Fires the debounced `channels.browse` request when `generation` has not already been consumed.
    pub(crate) fn run_debounced_channel_browse(&mut self, generation: u64) {
        if !self.browser.is_page() || !self.browser.debounce.take(generation) {
            return;
        }
        self.search_channels();
    }

    /// Switches the channel browser filter tab and refreshes matching channels from the server.
    pub fn set_browser_filter(&mut self, filter: ChannelFilter) {
        if self.browser.filter == filter {
            return;
        }
        self.browser.filter = filter;
        self.browser.selected = None;
        self.search_channels();
    }

    /// Changes the channel browser sort order.
    pub fn set_browser_sort(&mut self, sort: ChannelSort) {
        self.browser.sort_menu = false;
        self.browser.sort = sort;
    }

    /// Looks for the channels that match what's typed.
    pub fn search_channels(&mut self) {
        self.browser.debounce.cancel();
        self.browser.asked += 1;
        self.browser.loading_more = false;
        self.browser.next = None;
        self.browser.more_error = None;
        self.browser.error = None;

        // Guests are not permitted to call `channels.browse`; show their joined channels from the store.
        if let Some(home) = self.home.as_ref().filter(|home| home.store.me().role == Role::Guest) {
            self.browser.busy = false;
            self.browser.found = joined_channels(home);
            return;
        }

        self.browser.busy = true;
        let asked = self.browser.asked;
        let query = self.browser.query.text.clone();
        let include_archived = self.browser.filter.include_archived();
        let filter = self.browser.filter.to_browse_filter();
        crate::actions::channels::dispatch_browse(self, Browse { query, after: None, include_archived, filter }, move |app, answer| {
            app.channels_found(asked, false, answer);
        });
    }

    /// Loads the next page of channels for the current search, if one is available.
    pub fn more_channels(&mut self) {
        if self.browser.busy || self.browser.loading_more {
            return;
        }
        let Some(after) = self.browser.next.clone() else { return };
        self.browser.loading_more = true;
        self.browser.more_error = None;
        let asked = self.browser.asked;
        let query = self.browser.query.text.clone();
        let include_archived = self.browser.filter.include_archived();
        let filter = self.browser.filter.to_browse_filter();
        crate::actions::channels::dispatch_browse(
            self,
            Browse { query, after: Some(after), include_archived, filter },
            move |app, answer| {
                app.channels_found(asked, true, answer);
            },
        );
    }

    /// Stores or appends search results when `asked` still matches the latest request generation.
    fn channels_found(&mut self, asked: u64, append: bool, answer: Result<BrowseOutput, ApiError>) {
        if self.browser.asked != asked {
            return;
        }
        if append {
            self.browser.loading_more = false;
        } else {
            self.browser.busy = false;
        }
        match answer {
            Ok(page) => {
                if append {
                    for entry in page.channels {
                        if self.browser.found.iter().all(|known| known.channel.id != entry.channel.id) {
                            self.browser.found.push(entry);
                        }
                    }
                } else {
                    self.browser.found = page.channels;
                }
                self.browser.next = page.next;
                self.browser.error = None;
                self.browser.more_error = None;
            }
            Err(error) if append => self.browser.more_error = Some(error.message),
            Err(error) => self.browser.error = Some(error.message),
        }
    }

    /// Joins `channel` directly inside the channel browser list without navigating away.
    pub fn join_channel_in_browser(&mut self, channel: ChannelId) {
        if !self.browser.pending_membership.insert(channel) {
            return;
        }
        crate::actions::channels::dispatch_join(self, channel, move |app, answer| {
            app.browser.pending_membership.remove(&channel);
            match answer {
                Ok(joined) => {
                    if let Some(entry) = app.browser.found.iter_mut().find(|e| e.channel.id == channel) {
                        entry.joined = true;
                        entry.channel = joined.channel;
                    }
                }
                Err(error) => app.toast_error(error.message),
            }
        });
    }

    /// Leaves `channel` directly inside the channel browser list (confirming first for private
    /// channels since rejoining requires an invite).
    pub fn leave_channel_in_browser(&mut self, channel: ChannelId, name: String, private: bool) {
        if private {
            self.confirm = Some(dialogs::Confirm::new(
                format!("Leave #{name}?"),
                "Someone has to add you back to a private channel.",
                "Leave",
                move |app| app.run_leave_in_browser(channel),
            ));
        } else {
            self.run_leave_in_browser(channel);
        }
    }

    /// Executes `channels.leave` for `channel` and updates the channel browser row in place.
    fn run_leave_in_browser(&mut self, channel: ChannelId) {
        if !self.browser.pending_membership.insert(channel) {
            return;
        }
        crate::actions::channels::dispatch_leave(self, channel, move |app, answer| {
            app.browser.pending_membership.remove(&channel);
            match answer {
                Ok(_) => {
                    if let Some(entry) = app.browser.found.iter_mut().find(|e| e.channel.id == channel) {
                        entry.joined = false;
                        entry.channel.member_count = (entry.channel.member_count - 1).max(0);
                    }
                }
                Err(error) => app.toast_error(error.message),
            }
        });
    }

    /// Moves keyboard selection inside the channel browser list by `delta`.
    pub fn move_browser_selection(&mut self, delta: isize, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let visible = visible_channels(&self.browser, home);
        if visible.is_empty() {
            self.browser.selected = None;
            return;
        }
        let next = match self.browser.selected.and_then(|id| visible.iter().position(|e| e.channel.id == id)) {
            Some(cur) => visible[cur.saturating_add_signed(delta).min(visible.len() - 1)].channel.id,
            None if delta < 0 => visible[visible.len() - 1].channel.id,
            None => visible[0].channel.id,
        };
        self.browser.selected = Some(next);
        tx.scroll_into_view_in(CHANNEL_LIST_SCROLL, format!("found-{next}"));
    }

    /// Jumps keyboard selection in the channel browser to the first or last visible row.
    pub fn edge_browser_selection(&mut self, end: bool, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let visible = visible_channels(&self.browser, home);
        let picked = if end { visible.last() } else { visible.first() }.map(|e| e.channel.id);
        self.browser.selected = picked;
        if let Some(id) = picked {
            tx.scroll_into_view_in(CHANNEL_LIST_SCROLL, format!("found-{id}"));
        }
    }

    /// Activates the currently selected channel in the channel browser: opens joined channels, or
    /// previews unjoined public channels when permitted.
    pub fn activate_browser_selection(&mut self) {
        let picked = self.home.as_ref().and_then(|home| {
            let visible = visible_channels(&self.browser, home);
            let target = self.browser.selected.or_else(|| visible.first().map(|e| e.channel.id))?;
            visible.into_iter().find(|e| e.channel.id == target)
        });
        let Some(entry) = picked else { return };
        if entry.joined {
            self.browser.close();
            self.open_channel(entry.channel.id);
        } else if entry.channel.kind == ChannelKind::Public && self.home.as_ref().is_some_and(|h| h.store.me().role > Role::Guest) {
            self.preview_channel(entry.channel);
        } else {
            self.browser.close();
            self.open_channel(entry.channel.id);
        }
    }

    /// Validates and creates the channel described in the form, then offers to add people to it.
    pub fn create_channel(&mut self) {
        if self.browser.busy {
            return;
        }
        let name = match normalize_name(&self.browser.name.text) {
            Ok(name) => name,
            Err(err) => {
                self.browser.error = Some(err.message);
                return;
            }
        };
        let purpose = self.browser.purpose.text.trim().to_owned();
        if purpose.chars().count() > MAX_PURPOSE {
            self.browser.error = Some(format!("Channel descriptions can be up to {MAX_PURPOSE} characters."));
            return;
        }
        let asked = self.browser.asked;
        let workspace = self.home.as_ref().map(|h| h.store.workspace().id);
        self.browser.busy = true;
        self.browser.error = None;
        let request = Create { name, purpose, private: self.browser.private };
        crate::actions::channels::dispatch_create(self, request, move |app, answer| {
            let same_workspace = app.home.as_ref().map(|h| h.store.workspace().id) == workspace;
            let same_dialog = same_workspace && app.browser.asked == asked && app.browser.open == Some(Open::Create);
            if same_dialog {
                app.browser.busy = false;
            }
            match answer {
                Ok(entry) => {
                    if !same_workspace {
                        return;
                    }
                    let id = entry.channel.id;
                    let name = entry.channel.name.clone();
                    let private = entry.channel.kind == ChannelKind::Private;
                    if same_dialog {
                        // Open or queue opening the new channel behind the follow-up dialog.
                        app.entered(Ok(id));
                        // Offer adding teammates right away instead of dropping into an empty room.
                        app.browser.add_people_for(id, name, private);
                    } else {
                        app.toast(format!("Created #{name}."));
                    }
                }
                Err(error) => {
                    if same_dialog {
                        app.browser.error = Some(error.message);
                    } else if same_workspace {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Invites the members checked in [`Open::AddPeople`] to the newly created channel.
    fn add_chosen_to_created(&mut self) {
        if self.browser.busy {
            return;
        }
        let Some(created) = self.browser.created.clone() else { return };
        let members = self.browser.chosen.clone();
        if members.is_empty() {
            self.browser.close();
            return;
        }
        let count = members.len();
        let asked = self.browser.asked;
        let workspace = self.home.as_ref().map(|h| h.store.workspace().id);
        self.browser.busy = true;
        self.browser.error = None;
        crate::actions::channels::dispatch_invite(self, created.id, members, move |app, answer| {
            let same_workspace = app.home.as_ref().map(|h| h.store.workspace().id) == workspace;
            let same_dialog = same_workspace && app.browser.asked == asked && app.browser.open == Some(Open::AddPeople);
            if same_dialog {
                app.browser.busy = false;
            }
            match answer {
                Ok(_) => {
                    if same_dialog {
                        app.browser.close();
                    }
                    if same_workspace {
                        let who = if count == 1 { "1 person".to_owned() } else { format!("{count} people") };
                        app.toast(format!("Added {who} to #{}.", created.name));
                    }
                }
                Err(error) => {
                    if same_dialog {
                        app.browser.error = Some(error.message);
                    } else if same_workspace {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Answers Return in the "Add people" search: chooses the first match, or adds the chosen people
    /// when nothing is typed.
    fn submit_people_to_add(&mut self) {
        if self.browser.query.text.trim().is_empty() {
            self.add_chosen_to_created();
            return;
        }
        let first = self.home.as_ref().and_then(|home| people_to_add(home, &self.browser.query.text).first().map(|member| member.id));
        if let Some(id) = first {
            people::choose(&mut self.browser.chosen, &mut self.browser.query, id);
        }
    }

    /// Answers Return in the "New message" search: chooses the first match, or opens the conversation
    /// when nothing is typed.
    fn submit_people_to_write_to(&mut self) {
        if self.browser.query.text.trim().is_empty() {
            self.write_to_chosen();
            return;
        }
        let first = self.home.as_ref().and_then(|home| people_to_write_to(home, &self.browser.query.text).first().map(|member| member.id));
        if let Some(id) = first {
            people::choose(&mut self.browser.chosen, &mut self.browser.query, id);
        }
    }

    /// Takes a person out of the choice from their chip, and goes back to the search field.
    fn remove_chosen(&mut self, tx: &mut Tx, member: MemberId) {
        self.browser.forget_chosen(member);
        // The chip that had the focus is gone, so the focus needs a new place.
        tx.focus(FIRST_FIELD, false);
    }

    /// Opens a direct message with the members currently selected in [`App::browser`].
    fn write_to_chosen(&mut self) {
        let members = self.browser.chosen.clone();
        if !members.is_empty() {
            self.open_direct(members);
        }
    }
}

/// Lists joined channels when the browser has no server results to use.
fn joined_channels(home: &Home) -> Vec<BrowseEntry> {
    home.store
        .channels()
        .filter(|entry| !entry.channel.kind.is_direct())
        .map(|entry| BrowseEntry { channel: entry.channel.clone(), joined: true })
        .collect()
}

/// Computes the filtered and sorted channels visible in the channel browser, merging live store
/// membership so joined channels and local changes stay accurate.
#[must_use]
pub fn visible_channels(browser: &Browser, home: &Home) -> Vec<BrowseEntry> {
    let entries = if browser.found.is_empty() && !browser.busy {
        // Only an idle, empty page falls back to all joined channels.
        joined_channels(home)
    } else {
        // Only check membership for rows on this page. Keep the server's page intact for later redraws.
        let mut entries = browser.found.clone();
        for entry in &mut entries {
            entry.joined = entry.joined || home.store.channel(entry.channel.id).is_some_and(|local| !local.channel.kind.is_direct());
        }
        entries
    };
    filter_and_sort_channels(entries, browser.filter, browser.sort, &browser.query.text)
}

/// Room for a list in a modal dialog, leaving other parts in view in a low window.
fn list_height(ui: &Ui<'_>) -> f32 {
    (ui.height - 240.0).clamp(160.0, 340.0)
}

/// Builds the workspace toolbar when the Channel browser page is active.
pub fn toolbar(app: &App, home: &Home, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let title = row()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::HASH, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("Channels").key("page-title").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"));
    let mut bar = Toolbar::new().leading(title);
    if app.browser.busy {
        bar = bar.trailing(row().h(k.text_size(28.0)).px(8.0).center_y().child(widgets::busy(k, "Loading…")));
    }
    if home.store.me().role >= Role::Member {
        bar = bar.trailing(widgets::primary(k, "Create channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx)).key("browser-create"));
    }
    bar.trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close channel browser", |s: &mut App, tx: &mut Tx| s.close_channel_browser(tx))
            .key("browser-close"),
    )
}

/// Draws the full-page Channel browser inside the main workspace panel.
pub fn page(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let visible = visible_channels(browser, home);
    let compact = ui.prefs.density == Density::Compact;
    let field = TextInput::new(&browser.query)
        .label("Search channels")
        .placeholder("Search channels by name or purpose…")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_change(|s: &mut App, _| s.browse_query_changed())
        .on_submit(|s: &mut App, _| s.search_channels())
        .build(k)
        .key(FIRST_FIELD)
        .landmark_entry()
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Down && event.mods == Mods::NONE {
                s.move_browser_selection(1, tx);
                tx.focus(CHANNEL_LIST_KEY, true);
                return true;
            }
            // A focused field would use the first Escape to drop its focus, and the page would stay.
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        });

    let slot_w = k.text_size(28.0);
    let trailing = if browser.busy {
        row().size(slot_w, slot_w).center().role("status").label("Loading channels").child(Spinner::new().size(k.text_size(14.0)).build(k))
    } else if !browser.query.text.is_empty() {
        widgets::icon_button(k, &icons::CLOSE, "Clear", |s: &mut App, tx: &mut Tx| {
            s.browser.query = TextEdit::default();
            s.search_channels();
            tx.focus(FIRST_FIELD, false);
        })
        .key("browser-clear")
    } else {
        el().size(slot_w, slot_w)
    };

    // Filter tabs (`All`, `Mine`, `Not joined`, `Private`, `Archived`).
    let filter_labels: Vec<&str> = ChannelFilter::ALL.iter().map(|f| f.label()).collect();
    let filter_idx = ChannelFilter::ALL.iter().position(|f| *f == browser.filter).unwrap_or(0);
    let mut filter_tabs = SegmentedControl::new(&filter_labels, Some(filter_idx))
        .key("browser-filters")
        .label("Filter channels")
        .as_tabs()
        .fit()
        .scrolls(true)
        .on_pick(|s: &mut App, idx: usize, _| {
            if let Some(filter) = ChannelFilter::ALL.get(idx).copied() {
                s.set_browser_filter(filter);
            }
        });
    for (i, filter) in ChannelFilter::ALL.iter().enumerate() {
        filter_tabs = filter_tabs.segment_key(i, filter.key());
    }

    // Sort menu.
    let chevron_size = k.text_size(13.0);
    let sort_trigger = Button::new(format!("Sort: {}", browser.sort.label()))
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .trailing_with(move |ink| icon(&icons::CHEVRON_DOWN, chevron_size).color(ink))
        .on_press(|s: &mut App| s.browser.sort_menu = !s.browser.sort_menu)
        .build(k)
        .key("browser-sort")
        .has_popup(HasPopup::Menu)
        .expanded(browser.sort_menu);
    let mut sort_menu = Menu::new("browser-sort-menu")
        .trigger(sort_trigger)
        .open(browser.sort_menu)
        .min_width(k.text_size(180.0))
        .on_close(|s: &mut App| s.browser.sort_menu = false);
    for option in ChannelSort::ALL {
        sort_menu = sort_menu.item(
            MenuItem::new(option.label())
                .key(format!("browser-sort-{}", option.id()))
                .checked(browser.sort == option)
                .on_select(move |s: &mut App| s.set_browser_sort(option)),
        );
    }

    let controls = col()
        .w_full()
        .px(20.0)
        .py(14.0)
        .gap(10.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(row().w_full().gap(8.0).center_y().child(field.grow(1.0).min_w(0.0)).child(trailing))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(filter_tabs.build(k))
                .child(el().grow(1.0).min_w(8.0))
                .child(sort_menu.build(k, &mut ui.layer)),
        );

    let list = if let Some(error) = &browser.error {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.search_channels()).key("browser-retry");
        widgets::empty(k, &icons::UNPLUG, "Couldn't load channels", error, Some(retry))
    } else if visible.is_empty() && browser.busy {
        col().key("browser-loading").w_full().h_full().center().child(widgets::busy(k, "Looking for channels…"))
    } else if visible.is_empty() && browser.loading_more {
        col().key("more-loading").w_full().h_full().center().child(widgets::busy(k, "Loading more…"))
    } else if visible.is_empty() && browser.next.is_some() {
        if let Some(error) = &browser.more_error {
            let retry = widgets::secondary(k, "Try again", |s: &mut App| s.more_channels()).key("load-more-channels");
            widgets::empty(k, &icons::UNPLUG, "Couldn't load more channels", error, Some(retry))
        } else {
            let load_more = widgets::secondary(k, "Show more", |s: &mut App| s.more_channels()).key("load-more-channels");
            widgets::empty(
                k,
                &icons::HASH,
                "No matching channels on this page",
                "More channels are available from the workspace.",
                Some(load_more),
            )
        }
    } else if visible.is_empty() {
        let has_filter = browser.filter != ChannelFilter::All || !browser.query.text.trim().is_empty();
        let action = if has_filter {
            Some(
                widgets::secondary(k, "Show all channels", |s: &mut App| {
                    s.browser.query = TextEdit::default();
                    s.browser.filter = ChannelFilter::All;
                    s.search_channels();
                })
                .key("browser-reset-filters"),
            )
        } else if home.store.me().role >= Role::Member {
            Some(widgets::primary(k, "Create channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx)).key("browser-empty-create"))
        } else {
            None
        };
        let title = match browser.filter {
            ChannelFilter::Archived => "No archived channels",
            ChannelFilter::Private => "No private channels",
            ChannelFilter::NotJoined => "You've joined every public channel",
            ChannelFilter::Mine => "You aren't in any matching channels",
            ChannelFilter::All => "No channels found",
        };
        let detail = if has_filter { "Try another word or switch filters." } else { "Create a channel to start a conversation." };
        widgets::empty(k, &icons::HASH, title, detail, action)
    } else {
        let mut rows = col()
            .key(CHANNEL_LIST_KEY)
            .w_full()
            .max_w(860.0)
            .px(20.0)
            .py(12.0)
            .gap(if compact { 4.0 } else { 6.0 })
            .focusable(true)
            .no_focus_ring()
            .role("listbox")
            .label("Channels")
            .on_key(|s: &mut App, event, tx| match event.key {
                Key::Down if event.mods == Mods::NONE => {
                    s.move_browser_selection(1, tx);
                    true
                }
                Key::Up if event.mods == Mods::NONE => {
                    s.move_browser_selection(-1, tx);
                    true
                }
                Key::Home if event.mods == Mods::NONE => {
                    s.edge_browser_selection(false, tx);
                    true
                }
                Key::End if event.mods == Mods::NONE => {
                    s.edge_browser_selection(true, tx);
                    true
                }
                Key::Enter if event.mods == Mods::NONE => {
                    s.activate_browser_selection();
                    true
                }
                _ => false,
            });
        if let Some(sel) = browser.selected {
            rows = rows.active_descendant(format!("found-{sel}"));
        }
        for entry in &visible {
            let selected = browser.selected == Some(entry.channel.id);
            rows = rows.child(channel_row(home, browser, entry, selected, compact, ui));
        }
        if browser.loading_more {
            rows = rows.child(row().key("more-loading").w_full().h(k.text_size(36.0)).center().child(widgets::busy(k, "Loading more…")));
        } else if let Some(error) = &browser.more_error {
            rows = rows.child(
                row()
                    .key("more-error")
                    .w_full()
                    .px(8.0)
                    .py(8.0)
                    .gap(8.0)
                    .flex_wrap()
                    .center_y()
                    .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                    .child(widgets::secondary(k, "Try again", |s: &mut App| s.more_channels()).key("load-more-channels")),
            );
        } else if browser.next.is_some() {
            rows = rows.child(
                row()
                    .key("more-channels")
                    .w_full()
                    .h(k.text_size(36.0))
                    .center()
                    .child(widgets::secondary(k, "Show more", |s: &mut App| s.more_channels()).key("load-more-channels")),
            );
        }
        widgets::scroll(k, CHANNEL_LIST_SCROLL, rows)
    };
    col()
        .key("channel-browser")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(controls)
        .child(list.grow(1.0).min_h(0.0))
}

/// Draws one channel row in the Channel browser with member count, badges, Preview, Join, and Leave.
fn channel_row(home: &Home, browser: &Browser, entry: &BrowseEntry, selected: bool, compact: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let channel = &entry.channel;
    let id = channel.id;
    let me = home.store.me();
    let perms = Permissions::for_channel(me.role, me.id, channel, entry.joined);
    let pending = browser.pending_membership.contains(&id);
    let can_preview = !entry.joined && channel.kind == ChannelKind::Public && me.role > Role::Guest;
    let can_join = !entry.joined && !channel.archived && channel.kind == ChannelKind::Public && me.role > Role::Guest;

    let people = if channel.member_count == 1 { "1 member".to_owned() } else { format!("{} members", channel.member_count) };
    let detail = if channel.purpose.is_empty() { people } else { format!("{people} · {}", channel.purpose) };

    let mut title_row =
        row().gap(6.0).center_y().flex_wrap().child(text(channel.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate());
    if entry.joined {
        title_row = title_row.child(Badge::new("Joined").variant(BadgeVariant::Subtle).build(k));
    }
    if channel.archived {
        title_row = title_row.child(Badge::new("Archived").variant(BadgeVariant::Neutral).icon(&icons::ARCHIVE).build(k));
    }

    let mut actions = row().gap(6.0).center_y();
    if pending {
        actions = actions.child(widgets::busy(k, "Updating…"));
    } else if entry.joined {
        actions = actions.child(
            widgets::secondary(k, "Open", move |s: &mut App| {
                s.browser.close();
                s.open_channel(id);
            })
            .key(format!("browser-open-{id}")),
        );
        if perms.leave {
            let name = channel.name.clone();
            let private = channel.kind == ChannelKind::Private;
            actions = actions.child(
                widgets::quiet(k, "Leave", move |s: &mut App| s.leave_channel_in_browser(id, name.clone(), private))
                    .key(format!("browser-leave-{id}")),
            );
        }
    } else {
        if can_preview {
            let preview_ch = channel.clone();
            actions = actions.child(
                widgets::secondary(k, "Preview", move |s: &mut App| s.preview_channel(preview_ch.clone()))
                    .key(format!("browser-preview-{id}")),
            );
        }
        if can_join {
            actions = actions
                .child(widgets::primary(k, "Join", move |s: &mut App| s.join_channel_in_browser(id)).key(format!("browser-join-{id}")));
        }
    }

    let open_ch = channel.clone();
    let is_joined = entry.joined;
    let mut item = row()
        .key(format!("found-{id}"))
        .w_full()
        .px(12.0)
        .py(if compact { 7.0 } else { 10.0 })
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .role("option")
        .a11y_selected(selected)
        .label(format!("#{}, {detail}", channel.name))
        .focusable(true)
        .on_press(move |s: &mut App| {
            if is_joined {
                s.browser.close();
                s.open_channel(id);
            } else if can_preview {
                s.preview_channel(open_ch.clone());
            } else {
                s.browser.close();
                s.open_channel(id);
            }
        })
        .child(icon(widgets::channel_icon(channel.kind), k.text_size(17.0).min(24.0)).color(k.c.icon_muted).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .min_w(160.0)
                .gap(2.0)
                .child(title_row)
                .child(text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        )
        .child(actions);
    if selected {
        item = item.fill(k.c.layer_02);
    }
    item
}

/// The open modal dialog (`Make a channel`, `Add people`, or `New message`), if there is one.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let (Some(open), Some(home)) = (app.browser.open, &app.home) else { return };
    let (title, body): (String, El) = match open {
        Open::Find => return,
        Open::Create => ("Make a channel".into(), create(app, ui)),
        Open::AddPeople => {
            let name = app.browser.created.as_ref().map_or("channel", |c| c.name.as_str());
            (format!("Add people to #{name}"), add_people(app, home, ui))
        }
        Open::People => ("New message".into(), new_message(app, home, ui)),
    };
    let width = (ui.width - 32.0).min(ui.k.text_size(520.0).min(680.0));
    Dialog::new("browse", title)
        .width(width)
        .fit()
        .open(true)
        .on_close_tx(|s: &mut App, tx: &mut Tx| s.browser.close_dialog_with_focus(tx))
        .child(body)
        .build(ui.k, &mut ui.layer);
}

/// Draws the "Make a channel" form with live name rules, purpose counter, and visibility cards.
fn create(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let submit = |s: &mut App, _: &mut Tx| s.create_channel();

    let raw_name = browser.name.text.trim();
    let (name_invalid, name_hint, name_hint_color) = if raw_name.is_empty() {
        (false, format!("Lowercase letters, numbers, hyphens and underscores, up to {MAX_NAME} characters."), k.c.text_muted)
    } else {
        match normalize_name(raw_name) {
            Ok(normalized) => {
                let len = normalized.chars().count();
                let message = if normalized == raw_name {
                    format!("#{normalized} · {len}/{MAX_NAME}")
                } else {
                    format!("Will be created as #{normalized} · {len}/{MAX_NAME}")
                };
                (false, message, k.c.text_muted)
            }
            Err(err) => (true, err.message, k.c.danger.fg),
        }
    };

    let name_input = TextInput::new(&browser.name)
        .label("Name")
        .placeholder("launch-plans")
        .invalid(name_invalid)
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.name)
        .on_change(|s: &mut App, _| s.browser.error = None)
        .on_submit(submit)
        .build(k)
        .key(FIRST_FIELD);

    let name_block = col()
        .w_full()
        .gap(6.0)
        .child(text("Name").font(k.ty.text_small_medium).color(k.c.text_base))
        .child(name_input)
        .child(text(name_hint).key("create-name-hint").font(k.ty.small).color(name_hint_color).wrap());

    let purpose_len = browser.purpose.text.trim().chars().count();
    let purpose_over = purpose_len > MAX_PURPOSE;
    let purpose_input = TextInput::new(&browser.purpose)
        .label("Description")
        .placeholder("What this channel is for (optional)")
        .invalid(purpose_over)
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.purpose)
        .on_change(|s: &mut App, _| s.browser.error = None)
        .on_submit(submit)
        .build(k)
        .key("create-purpose");

    let mut purpose_block =
        col().w_full().gap(6.0).child(text("Description").font(k.ty.text_small_medium).color(k.c.text_base)).child(purpose_input);
    if purpose_len > 0 {
        purpose_block = purpose_block.child(
            text(format!("{purpose_len}/{MAX_PURPOSE} characters")).key("create-purpose-count").font(k.ty.small).color(if purpose_over {
                k.c.danger.fg
            } else {
                k.c.text_muted
            }),
        );
    }

    let visibility = col().w_full().gap(8.0).child(text("Visibility").font(k.ty.text_small_medium).color(k.c.text_base)).child(
        col()
            .w_full()
            .gap(8.0)
            .role("radiogroup")
            .label("Channel visibility")
            .child(visibility_choice(
                k,
                "create-visibility-public",
                &icons::HASH,
                "Public",
                "Anyone in the workspace can find, read, and join.",
                !browser.private,
                |s: &mut App| s.browser.private = false,
            ))
            .child(visibility_choice(
                k,
                "create-visibility-private",
                &icons::LOCK,
                "Private",
                "Only people invited to this channel can find or read it.",
                browser.private,
                |s: &mut App| s.browser.private = true,
            )),
    );

    let mut form = col().w_full().px(20.0).gap(14.0).child(name_block).child(purpose_block).child(visibility);
    if let Some(error) = &browser.error {
        form = form.child(widgets::problem(k, error).key("create-error"));
    }

    col().key("browse-create").w_full().child(form).child(dialogs::footer(
        widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.browser.close_dialog_with_focus(tx)).key("create-cancel"),
        if browser.busy {
            widgets::busy(k, "Making it…")
        } else {
            widgets::primary(k, "Make channel", |s: &mut App| s.create_channel()).key("create-submit")
        },
    ))
}

/// Draws one selectable Public or Private radio card in the create-channel dialog.
fn visibility_choice(
    k: &Kit,
    key: &'static str,
    glyph: &'static Icon,
    title: &'static str,
    detail: &'static str,
    selected: bool,
    on_pick: fn(&mut App),
) -> El {
    let border = if selected { k.c.text_accent } else { k.c.border_weak };
    let fill = if selected { k.c.text_accent.alpha(0.08) } else { k.c.layer_01 };
    let dot_size = k.text_size(16.0).min(22.0);
    let inner_dot = (dot_size * 0.375).round();
    let dot = if selected {
        row()
            .size(dot_size, dot_size)
            .center()
            .radius(dot_size * 0.5)
            .fill(k.c.text_accent)
            .a11y_hidden()
            .child(el().size(inner_dot, inner_dot).radius(inner_dot * 0.5).fill(k.c.white))
    } else {
        el().size(dot_size, dot_size).radius(dot_size * 0.5).border(1.5, k.c.border_strong).a11y_hidden()
    };
    row()
        .key(key)
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.md)
        .fill(fill)
        .border(1.0, border)
        .hover_fill(k.c.hover)
        .role("radio")
        .label(format!("{title}. {detail}"))
        .focusable(true)
        .checked(selected)
        .on_press(on_pick)
        .child(icon(glyph, k.text_size(16.0).min(22.0)).color(if selected { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
                .child(text(detail).font(k.ty.text_small).color(k.c.text_muted).wrap()),
        )
        .child(dot)
}

/// The people who can join a new channel and match `query`: everyone active but the reader.
fn people_to_add<'a>(home: &'a Home, query: &str) -> Vec<&'a Member> {
    let me = home.store.me().id;
    people::matching(home, query, |member| member.id != me)
}

/// The people to write to who match `query`, the reader last, as writing to oneself is rarer.
fn people_to_write_to<'a>(home: &'a Home, query: &str) -> Vec<&'a Member> {
    let me = home.store.me().id;
    let mut found = people::matching(home, query, |member| !member.bot);
    // This sort is stable, so everyone else stays in order of their names.
    found.sort_by_key(|member| member.id == me);
    found
}

/// Draws the follow-up "Add people" step straight after creating a channel.
fn add_people(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let compact = ui.prefs.density == Density::Compact;
    let browser = &app.browser;
    let private = browser.created.as_ref().is_some_and(|c| c.private);
    let subtitle = if private {
        "Only people you invite can find or read this private channel."
    } else {
        "Add teammates now, or skip and let anyone join whenever they like."
    };

    let matching = people_to_add(home, &browser.query.text);
    let first_add = matching.first().map(|member| format!("add-person-{}", member.id));
    let field = TextInput::new(&browser.query)
        .label("Search people")
        .placeholder("Search people to add")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_submit(|s: &mut App, _| s.submit_people_to_add())
        .build(k)
        .key(FIRST_FIELD)
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == Key::Down
                && event.mods == Mods::default()
                && let Some(target) = &first_add
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });

    let list = if matching.is_empty() {
        widgets::empty(k, &icons::USERS, "Nobody found", "Try another name.", None)
    } else {
        let rows =
            matching.iter().take(PEOPLE_SHOWN).fold(
                col().w_full().gap(1.0).px(12.0).pb(12.0).role("list").label("People to add").focus_group(),
                |list, member| {
                    let id = member.id;
                    let chosen = browser.chosen.contains(&id);
                    let full_name = Some(member.full_name.as_str()).filter(|name| *name != member.display_name);
                    let detail =
                        [full_name, Some(member.title.as_str())].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>();
                    let detail = detail.join(" · ");
                    let mark_size = k.text_size(16.0).min(22.0);
                    let mark = if chosen {
                        icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden()
                    } else {
                        el().size(mark_size, mark_size)
                    };
                    let name_row = row()
                        .gap(6.0)
                        .center_y()
                        .min_w(0.0)
                        .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                        .children(member.bot.then(|| widgets::app_badge(k)));
                    let checkbox_label = if member.bot { format!("{}, App", member.display_name) } else { member.display_name.clone() };
                    list.child(
                        row()
                            .key(format!("add-person-{id}"))
                            .w_full()
                            .px(8.0)
                            .py(if compact { 4.0 } else { 6.0 })
                            .gap(12.0)
                            .center_y()
                            .radius(k.radius.md)
                            .hover_fill(k.c.hover)
                            .role("checkbox")
                            .label(checkbox_label)
                            .focusable(true)
                            .checked(chosen)
                            .on_press(move |s: &mut App, tx: &mut Tx| {
                                let searched = people::toggle(&mut s.browser.chosen, &mut s.browser.query, id);
                                // Someone who goes down the list with the keyboard stays there.
                                if searched || !tx.focus_visible() {
                                    tx.focus(FIRST_FIELD, false);
                                }
                            })
                            .child(avatar::member(k, member, k.text_size(28.0).min(36.0)))
                            .child(col().grow(1.0).min_w(0.0).child(name_row).children(
                                (!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                            ))
                            .child(mark),
                    )
                },
            );
        widgets::scroll(k, "add-people", rows)
    };

    let go = if browser.busy {
        widgets::busy(k, "Adding…")
    } else {
        match browser.chosen.len() {
            0 => text("Choose someone, or skip").font(k.ty.ui).color(k.c.text_faint),
            1 => widgets::primary(k, "Add 1 person", |s: &mut App| s.add_chosen_to_created()).key("create-add-people"),
            n => widgets::primary(k, &format!("Add {n} people"), |s: &mut App| s.add_chosen_to_created()).key("create-add-people"),
        }
    };

    let mut body = col()
        .key("browse-add-people")
        .w_full()
        .child(row().w_full().px(20.0).pb(10.0).child(text(subtitle).font(k.ty.text_small).color(k.c.text_muted).wrap()))
        .child(row().w_full().px(20.0).pb(12.0).child(field.grow(1.0)))
        .child(choice(k, home, &browser.chosen, list, ui));
    if let Some(error) = &browser.error {
        body = body.child(row().key("add-people-error").w_full().px(20.0).pt(8.0).child(widgets::problem(k, error)));
    }
    body.child(dialogs::footer(
        widgets::quiet(k, "Skip for now", |s: &mut App, tx: &mut Tx| s.browser.close_with_focus(tx)).key("create-skip-add"),
        row().h(32.0).center_y().child(go),
    ))
}

/// The chips of the `chosen` people above the `list` to choose from.
///
/// Both share one fixed height, so the dialog keeps its size when the first chip appears.
fn choice(k: &Kit, home: &Home, chosen: &[MemberId], list: El, ui: &Ui<'_>) -> El {
    col()
        .w_full()
        .h(list_height(ui))
        .children(people::chips(k, home, chosen, App::remove_chosen))
        .child(el().w_full().grow(1.0).min_h(0.0).child(list))
}

/// Draws the "New message" dialog, where the reader chooses who to write to.
fn new_message(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let matching = people_to_write_to(home, &browser.query.text);
    let first_person = matching.first().map(|member| format!("person-{}", member.id));
    let field = TextInput::new(&browser.query)
        .label("Search people")
        .placeholder("Search by name")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_submit(|s: &mut App, _| s.submit_people_to_write_to())
        .build(k)
        .key(FIRST_FIELD)
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == Key::Down
                && event.mods == Mods::default()
                && let Some(target) = &first_person
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });
    let rows = matching.iter().take(PEOPLE_SHOWN).fold(
        col().w_full().gap(1.0).px(12.0).pb(12.0).role("list").label("People").focus_group(),
        |list, member| {
            let id = member.id;
            let chosen = browser.chosen.contains(&id);
            // The full name only says something when it isn't the name above it.
            let full_name = Some(member.full_name.as_str()).filter(|name| *name != member.display_name);
            let detail = [full_name, Some(member.title.as_str())].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>();
            let detail = detail.join(" · ");
            let mark_size = k.text_size(16.0).min(22.0);
            let mark =
                if chosen { icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden() } else { el().size(mark_size, mark_size) };
            list.child(
                row()
                    .key(format!("person-{id}"))
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(12.0)
                    .center_y()
                    .radius(k.radius.md)
                    .hover_fill(k.c.hover)
                    .role("checkbox")
                    .label(member.display_name.clone())
                    .checked(chosen)
                    .focusable(true)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        // Back to the field, so that the next name can be typed and Return goes on.
                        tx.focus(FIRST_FIELD, false);
                        people::toggle(&mut s.browser.chosen, &mut s.browser.query, id);
                    })
                    .child(avatar::member(k, member, k.text_size(28.0).min(38.0)))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                            // Nobody has to fill these in, and a name with nothing under it belongs in the middle.
                            .children((!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate())),
                    )
                    .child(mark),
            )
        },
    );
    let list = if matching.is_empty() {
        widgets::empty(k, &icons::USERS, "Nobody found", "Try another name.", None)
    } else {
        widgets::scroll(k, "people", rows)
    };
    let go = match browser.chosen.len() {
        0 => text("Choose someone").font(k.ty.ui).color(k.c.text_faint),
        1 => widgets::primary(k, "Write", |s: &mut App| s.write_to_chosen()),
        n => widgets::primary(k, &format!("Write to {n} people"), |s: &mut App| s.write_to_chosen()),
    };
    col()
        .key("browse-people")
        .w_full()
        .child(row().w_full().px(20.0).pb(12.0).child(field.grow(1.0)))
        .child(choice(k, home, &browser.chosen, list, ui))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", |s: &mut App| s.browser.close()),
            row().min_h(k.text_size(32.0)).center_y().child(go),
        ))
}

/// Checks which channels appear while loading, after an empty reply and after a membership change.
#[test]
fn visible_channels_merge_membership_without_adding_unrelated_rows() {
    use rivet_core::samples;

    let mut boot = samples::boot();
    let mut other = samples::channel();
    other.id = ChannelId::new();
    other.name = "other".into();
    boot.channels.push(samples::channel_entry(other));
    let home = Home::new(rivet_client::Store::new(boot).unwrap(), None);
    let mut browser = Browser { busy: true, ..Browser::default() };
    assert!(visible_channels(&browser, &home).is_empty());

    browser.show_found(Vec::new());
    assert_eq!(visible_channels(&browser, &home).len(), 2);

    // A join can reach the store before the browser receives an older page.
    let mut remote = samples::channel();
    remote.id = ChannelId::new();
    remote.name = "remote".into();
    browser.show_found(vec![
        BrowseEntry { channel: samples::channel(), joined: false },
        BrowseEntry { channel: remote.clone(), joined: true },
    ]);
    browser.set_filter_state(ChannelFilter::Mine);
    assert_eq!(
        visible_channels(&browser, &home),
        [BrowseEntry { channel: samples::channel(), joined: true }, BrowseEntry { channel: remote, joined: true }]
    );
}
