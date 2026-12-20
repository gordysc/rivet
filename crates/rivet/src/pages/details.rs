//! Channel details: about, members, pins, files, and settings in one tabbed dialog.
//!
//! Opens from the channel's title or member count in the toolbar. Every action follows
//! [`Permissions::for_channel`] so guests and non-moderators only see controls the server allows.
//! Mutations update the local [`Store`](rivet_client::store::Store) immediately and roll back with
//! an error notice if the server refuses them.

use rivet_client::store::ChannelPatch;
use rivet_core::channel::{
    Browse, Channel, ChannelKind, MAX_NAME, MAX_PURPOSE, MAX_TOPIC, Members, MembersOutput, Permissions, Update, normalize_name,
};
use rivet_core::file::{self, File};
use rivet_core::member::Member;
use rivet_core::message::Forwarded;
use rivet_core::pins::Pin;
use rivet_core::{ApiError, ChannelId, FileId, MemberId, MessageId};
use rune::{El, FocusGroupAxis, Icon, Orientation, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, SegmentedControl, TextInput};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::icons;
use crate::link::MessageLink;
use crate::pages::profile;
use crate::preferences::Density;
use crate::ui::dialogs::Confirm;
use crate::ui::{Ui, attach, avatar, emoji, link_preview, markup, people, time, widgets};

/// Element key focused when editing an About field inline.
const INLINE_EDIT_FIELD: &str = "details-inline-input";
/// Element key focused when searching channel members.
const MEMBERS_SEARCH_FIELD: &str = "details-members-search";
/// Element key of the "Add people" button at the start of a channel's conversation.
pub(crate) const START_ADD_PEOPLE: &str = "start-add-people";
/// Element key focused when searching workspace members to add to a channel.
const ADD_PEOPLE_SEARCH_FIELD: &str = "details-add-people-search";
/// Maximum workspace members shown at once in the "Add people" picker before typing filters further.
const ADD_PEOPLE_SHOWN: usize = 50;

/// Which tab is active inside the channel details dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    /// Name, topic, purpose, creator, creation date, and leaving the channel.
    #[default]
    About,
    /// Searchable list of channel members with presence, role, add, and remove controls.
    Members,
    /// Pinned messages in the channel, with unpin when allowed.
    Pins,
    /// Plain list of files shared in the channel from `files.list`.
    Files,
    /// Make private, archive or unarchive, and delete, gated by server permissions.
    Settings,
}

impl Tab {
    /// Human-readable label shown on the tab segment.
    #[must_use]
    const fn label(self) -> &'static str {
        match self {
            Self::About => "About",
            Self::Members => "Members",
            Self::Pins => "Pins",
            Self::Files => "Files",
            Self::Settings => "Settings",
        }
    }

    /// Stable element key for the tab segment.
    #[must_use]
    const fn key(self) -> &'static str {
        match self {
            Self::About => "details-tab-about",
            Self::Members => "details-tab-members",
            Self::Pins => "details-tab-pins",
            Self::Files => "details-tab-files",
            Self::Settings => "details-tab-settings",
        }
    }
}

/// Which metadata field in the About tab is being edited in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AboutField {
    /// Channel name, validated through [`normalize_name`].
    Name,
    /// Channel topic, up to [`MAX_TOPIC`] characters.
    Topic,
    /// Channel purpose, up to [`MAX_PURPOSE`] characters.
    Purpose,
}

/// State of an in-place edit inside the About tab.
#[derive(Clone, Debug)]
pub struct InlineEdit {
    /// Field currently being edited.
    pub field: AboutField,
    /// Live text buffer.
    pub edit: TextEdit,
    /// Validation error displayed under the input.
    pub error: Option<String>,
}

/// State of the "Add people" sub-view inside the Members tab.
#[derive(Clone, Debug, Default)]
pub struct AddPeopleState {
    /// Filter query over visible workspace members.
    pub query: TextEdit,
    /// Members selected to invite.
    pub chosen: Vec<MemberId>,
    /// Whether `channels.invite` is currently in flight.
    pub busy: bool,
    /// Error returned by the last failed invite attempt.
    pub error: Option<String>,
}

/// One in-flight optimistic add or remove in the Members tab, kept apart from confirmed rows so
/// background refreshes preserve optimistic changes and refusals undo only this edit.
#[derive(Clone, Debug)]
struct PendingMemberEdit {
    /// Monotonic identifier for this optimistic edit.
    id: u64,
    /// `true` for an optimistic `channels.invite`, `false` for `channels.remove`.
    add: bool,
    /// Members added or removed by this request.
    members: Vec<MemberId>,
}

/// Paginated `channels.members` state for the Members tab.
#[derive(Clone, Debug, Default)]
pub struct MembersList {
    /// Search input filtering channel members.
    pub query: TextEdit,
    /// Visible member IDs: server-confirmed rows with in-flight optimistic edits layered on top.
    pub members: Vec<MemberId>,
    /// Server-confirmed member IDs from the latest `channels.members` response.
    confirmed: Vec<MemberId>,
    /// In-flight optimistic member additions and removals for the open channel.
    pending: Vec<PendingMemberEdit>,
    /// Monotonic counter assigning unique IDs to [`PendingMemberEdit`] entries.
    next_pending: u64,
    /// Pagination cursor for loading the next page, if any.
    pub next: Option<String>,
    /// Whether at least one response has arrived for this channel.
    pub loaded: bool,
    /// Whether an initial or search request is currently in flight.
    pub busy: bool,
    /// Whether a quiet background refresh is currently in flight (keeps existing rows mounted).
    pub refreshing: bool,
    /// Whether membership changed since the last refresh started and needs one coalesced reload.
    pub stale: bool,
    /// Whether a follow-up page request is currently in flight.
    pub loading_more: bool,
    /// Error from the last initial/search request.
    pub error: Option<String>,
    /// Error from the last "Show more" page request.
    pub more_error: Option<String>,
    /// Request generation counter so stale responses are ignored.
    pub asked: u64,
}

impl MembersList {
    /// Recomputes visible [`members`](Self::members) from [`confirmed`](Self::confirmed) plus
    /// active in-flight optimistic edits.
    fn reconcile(&mut self) {
        let mut visible = self.confirmed.clone();
        for edit in &self.pending {
            if edit.add {
                for &id in &edit.members {
                    if !visible.contains(&id) {
                        visible.push(id);
                    }
                }
            } else {
                visible.retain(|id| !edit.members.contains(id));
            }
        }
        self.members = visible;
    }

    /// Records an optimistic add (`add == true`) or remove (`add == false`) and returns its ID.
    fn begin_pending(&mut self, add: bool, members: Vec<MemberId>) -> u64 {
        if self.pending.is_empty() && self.confirmed != self.members {
            self.confirmed = self.members.clone();
        }
        self.next_pending += 1;
        let id = self.next_pending;
        self.pending.push(PendingMemberEdit { id, add, members });
        self.reconcile();
        id
    }

    /// Commits a succeeded optimistic edit into [`confirmed`](Self::confirmed) and reconciles.
    fn finish_pending(&mut self, id: u64) {
        let Some(pos) = self.pending.iter().position(|edit| edit.id == id) else { return };
        let edit = self.pending.remove(pos);
        if edit.add {
            for member in edit.members {
                if !self.confirmed.contains(&member) {
                    self.confirmed.push(member);
                }
            }
        } else {
            self.confirmed.retain(|member| !edit.members.contains(member));
        }
        self.reconcile();
    }

    /// Undoes a refused optimistic edit regardless of unrelated channel events and reconciles.
    fn fail_pending(&mut self, id: u64) {
        self.pending.retain(|edit| edit.id != id);
        self.reconcile();
    }
}

/// Paginated `files.list` state for the Files tab.
#[derive(Clone, Debug, Default)]
pub struct FilesList {
    /// Files returned by `files.list`, newest first.
    pub files: Vec<File>,
    /// Pagination cursor for loading older files, if any.
    pub next: Option<FileId>,
    /// Whether at least one response has arrived for this channel.
    pub loaded: bool,
    /// Whether an initial `files.list` call is currently in flight.
    pub busy: bool,
    /// Whether a follow-up page request is currently in flight.
    pub loading_more: bool,
    /// Error from the last initial `files.list` call.
    pub error: Option<String>,
    /// Error from the last "Show more" page request.
    pub more_error: Option<String>,
    /// Request generation counter so stale responses are ignored.
    pub asked: u64,
}

/// All UI state for the channel details dialog.
#[derive(Clone, Debug, Default)]
pub struct DetailsUi {
    /// Channel currently open in the details dialog, or `None` when closed.
    pub channel: Option<ChannelId>,
    /// Currently selected tab.
    pub tab: Tab,
    /// Active inline editor inside the About tab, if any.
    pub editing: Option<InlineEdit>,
    /// Active "Add people" picker inside the Members tab, if any.
    pub adding_members: Option<AddPeopleState>,
    /// Loaded members list for the Members tab.
    pub members: MembersList,
    /// Loaded files list for the Files tab.
    pub files: FilesList,
    /// Element key to refocus when the channel details dialog closes.
    pub return_focus: Option<&'static str>,
}

impl DetailsUi {
    /// Whether the channel details dialog is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.channel.is_some()
    }

    /// Closes the channel details dialog and invalidates any in-flight requests.
    pub fn close(&mut self) {
        let members_asked = self.members.asked + 1;
        let files_asked = self.files.asked + 1;
        *self = Self {
            members: MembersList { asked: members_asked, ..MembersList::default() },
            files: FilesList { asked: files_asked, ..FilesList::default() },
            ..Self::default()
        };
    }

    /// Closes the channel details dialog and returns keyboard focus to its trigger.
    pub fn close_with_focus(&mut self, tx: &mut Tx) {
        let target = self.return_focus.unwrap_or("channel-header-title");
        self.close();
        tx.focus(target, false);
    }

    /// Cancels an inner inline edit or the "Add people" picker on Escape, returning focus to its
    /// trigger button inside the dialog.
    ///
    /// Returns `true` when an inner sub-state consumed Escape so the dialog itself stays open.
    pub fn close_inner_escape(&mut self, tx: &mut Tx) -> bool {
        if let Some(editing) = self.editing.take() {
            let key = match editing.field {
                AboutField::Name => "details-edit-name",
                AboutField::Topic => "details-edit-topic",
                AboutField::Purpose => "details-edit-purpose",
            };
            tx.focus(key, false);
            return true;
        }
        if self.adding_members.take().is_some() {
            tx.focus("details-add-members", false);
            return true;
        }
        false
    }

    /// Removes `member` from local lists if a guest loses visibility of them.
    pub fn forget_member(&mut self, member: MemberId) {
        self.members.confirmed.retain(|id| *id != member);
        for edit in &mut self.members.pending {
            edit.members.retain(|id| *id != member);
        }
        self.members.reconcile();
        if let Some(adding) = &mut self.adding_members {
            adding.chosen.retain(|id| *id != member);
        }
    }

    /// Opens the dialog directly for `channel` on `tab`, for snapshots and demos.
    pub fn show_demo(&mut self, channel: ChannelId, tab: Tab) {
        self.close();
        self.channel = Some(channel);
        self.tab = tab;
    }

    /// Populates the Members tab list directly without making a network request, for snapshots.
    pub fn set_demo_members(&mut self, members: Vec<MemberId>) {
        self.members.confirmed = members;
        self.members.pending.clear();
        self.members.reconcile();
        self.members.loaded = true;
        self.members.busy = false;
        self.members.refreshing = false;
        self.members.stale = false;
    }

    /// Populates the Files tab list directly without making a network request, for snapshots.
    pub fn set_demo_files(&mut self, files: Vec<File>) {
        self.files.files = files;
        self.files.loaded = true;
        self.files.busy = false;
    }

    /// Opens the inline About editor for `field` pre-filled with `value`, for snapshots.
    pub fn show_demo_edit(&mut self, field: AboutField, value: &str) {
        let mut edit = TextEdit::new(value);
        edit.focused = true;
        self.editing = Some(InlineEdit { field, edit, error: None });
    }

    /// Opens the "Add people" picker inside Members with `chosen` checked, for snapshots.
    pub fn show_demo_add_members(&mut self, chosen: Vec<MemberId>) {
        self.adding_members = Some(AddPeopleState { chosen, ..AddPeopleState::default() });
    }
}

impl App {
    /// Opens channel details for the currently open channel on `tab`, loading that tab's data.
    pub fn open_channel_details(&mut self, tab: Tab) {
        self.open_channel_details_from(tab, "channel-header-title");
    }

    /// Opens channel details for the currently open channel on `tab`, returning focus to `trigger`
    /// when the dialog closes.
    pub fn open_channel_details_from(&mut self, tab: Tab, trigger: &'static str) {
        let Some(channel) = self.home.as_ref().and_then(Home::channel).map(|c| c.id) else { return };
        self.open_channel_details_for(channel, tab);
        self.details.return_focus = Some(trigger);
    }

    /// Opens channel details for a specific `channel` on `tab`.
    pub fn open_channel_details_for(&mut self, channel: ChannelId, tab: Tab) {
        if self.home.as_ref().is_none_or(|home| home.store.channel(channel).is_none()) {
            return;
        }
        let same_channel = self.details.channel == Some(channel);
        if !same_channel {
            self.details.close();
            self.details.channel = Some(channel);
            self.details.return_focus = Some("channel-header-title");
        }
        if let Some(home) = &mut self.home {
            home.message_menu = None;
            home.emoji_picker = None;
            home.attach.drop_hover = None;
        }
        self.profile.close_hover_card();
        self.close_group_card();
        self.profile.close_self_menu();
        self.select_details_tab(tab);
    }

    /// Switches the open channel details dialog to `tab` and triggers loading when empty.
    pub fn select_details_tab(&mut self, tab: Tab) {
        let Some(channel) = self.details.channel else { return };
        self.details.tab = tab;
        self.details.editing = None;
        self.details.adding_members = None;
        match tab {
            Tab::About | Tab::Settings => {}
            Tab::Members if !self.details.members.loaded && !self.details.members.busy => self.load_channel_members(channel),
            Tab::Members
                if self.details.members.stale
                    && !self.details.members.busy
                    && !self.details.members.refreshing
                    && !self.details.members.loading_more =>
            {
                self.refresh_channel_members(channel);
            }
            Tab::Members => {}
            Tab::Pins => {
                if self.home.as_ref().is_some_and(|home| !home.store.pins_loaded(channel)) {
                    self.load_pins(channel);
                }
                self.request_preview_images();
            }
            Tab::Files if !self.details.files.loaded && !self.details.files.busy => self.load_channel_files(channel, false),
            Tab::Files => {}
        }
    }

    /// Starts editing `field` in place inside the About tab and focuses its input.
    pub fn start_about_edit(&mut self, field: AboutField, tx: &mut Tx) {
        let Some(channel) = self.details.channel.and_then(|id| self.home.as_ref()?.store.channel(id)) else { return };
        let initial = match field {
            AboutField::Name => channel.channel.name.clone(),
            AboutField::Topic => channel.channel.topic.clone(),
            AboutField::Purpose => channel.channel.purpose.clone(),
        };
        let mut edit = TextEdit::new(initial);
        edit.focused = true;
        self.details.editing = Some(InlineEdit { field, edit, error: None });
        tx.focus_when_shown(INLINE_EDIT_FIELD, false);
    }

    /// Validates and saves the active inline About edit optimistically, undoing it on refusal.
    pub fn save_about_edit(&mut self) {
        let Some(channel_id) = self.details.channel else { return };
        let Some(editing) = &mut self.details.editing else { return };
        let field = editing.field;
        let raw = editing.edit.text.clone();

        let (request, patch) = match field {
            AboutField::Name => match normalize_name(&raw) {
                Ok(name) => (
                    Update { channel: channel_id, name: Some(name.clone()), topic: None, purpose: None },
                    ChannelPatch { name: Some(name), ..ChannelPatch::default() },
                ),
                Err(err) => {
                    editing.error = Some(err.message);
                    return;
                }
            },
            AboutField::Topic => {
                let trimmed = raw.trim().to_owned();
                if trimmed.chars().count() > MAX_TOPIC {
                    editing.error = Some(format!("Channel topics can be up to {MAX_TOPIC} characters."));
                    return;
                }
                (
                    Update { channel: channel_id, name: None, topic: Some(trimmed.clone()), purpose: None },
                    ChannelPatch { topic: Some(trimmed), ..ChannelPatch::default() },
                )
            }
            AboutField::Purpose => {
                let trimmed = raw.trim().to_owned();
                if trimmed.chars().count() > MAX_PURPOSE {
                    editing.error = Some(format!("Channel descriptions can be up to {MAX_PURPOSE} characters."));
                    return;
                }
                (
                    Update { channel: channel_id, name: None, topic: None, purpose: Some(trimmed.clone()) },
                    ChannelPatch { purpose: Some(trimmed), ..ChannelPatch::default() },
                )
            }
        };

        let Some(home) = &mut self.home else { return };
        let Some(current) = home.store.channel(channel_id).map(|e| &e.channel) else { return };
        let unchanged = patch.name.as_deref() == Some(current.name.as_str())
            || patch.topic.as_deref() == Some(current.topic.as_str())
            || patch.purpose.as_deref() == Some(current.purpose.as_str());
        if unchanged {
            self.details.editing = None;
            return;
        }
        let workspace = home.store.workspace().id;
        self.details.editing = None;
        crate::actions::channels::dispatch_update(self, request, patch, move |app, answer| {
            if let Err(error) = answer
                && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            {
                app.toast_error(error.message);
            }
        });
    }

    /// Loads the first page of `channels.members` for `channel` using the current search query.
    pub fn load_channel_members(&mut self, channel: ChannelId) {
        self.details.members.asked += 1;
        self.details.members.busy = true;
        self.details.members.refreshing = false;
        self.details.members.stale = false;
        self.details.members.loading_more = false;
        self.details.members.next = None;
        self.details.members.error = None;
        self.details.members.more_error = None;
        let asked = self.details.members.asked;
        let query = self.details.members.query.text.clone();
        crate::actions::channels::dispatch_members(self, Members { channel, query, after: None }, move |app, answer| {
            app.channel_members_loaded(channel, asked, false, false, answer);
        });
    }

    /// Quietly refreshes `channels.members` for `channel` while keeping the current list, scroll
    /// position, search query, and any in-flight optimistic edits intact.
    fn refresh_channel_members(&mut self, channel: ChannelId) {
        self.details.members.asked += 1;
        self.details.members.refreshing = true;
        self.details.members.stale = false;
        self.details.members.more_error = None;
        let asked = self.details.members.asked;
        let query = self.details.members.query.text.clone();
        crate::actions::channels::dispatch_members(self, Members { channel, query, after: None }, move |app, answer| {
            app.channel_members_loaded(channel, asked, false, true, answer);
        });
    }

    /// Marks the open Members list stale when membership changes for `channel`, coalescing bursts
    /// into at most one in-flight quiet refresh (and zero requests while another tab is shown).
    pub(crate) fn on_channel_membership_changed(&mut self, channel: ChannelId) {
        if self.details.channel != Some(channel) {
            return;
        }
        let m = &mut self.details.members;
        if !m.loaded && !m.busy && !m.refreshing {
            return;
        }
        if self.details.tab != Tab::Members || m.busy || m.refreshing || m.loading_more {
            m.stale = true;
            return;
        }
        self.refresh_channel_members(channel);
    }

    /// Loads the next page of `channels.members` when a cursor is available.
    pub fn load_more_channel_members(&mut self) {
        let Some(channel) = self.details.channel else { return };
        if self.details.members.busy || self.details.members.refreshing || self.details.members.loading_more {
            return;
        }
        let Some(after) = self.details.members.next.clone() else { return };
        self.details.members.loading_more = true;
        self.details.members.more_error = None;
        let asked = self.details.members.asked;
        let query = self.details.members.query.text.clone();
        crate::actions::channels::dispatch_members(self, Members { channel, query, after: Some(after) }, move |app, answer| {
            app.channel_members_loaded(channel, asked, true, false, answer);
        });
    }

    /// Stores a `channels.members` page when its channel and generation counter still match.
    fn channel_members_loaded(
        &mut self,
        channel: ChannelId,
        asked: u64,
        append: bool,
        quiet: bool,
        answer: Result<MembersOutput, ApiError>,
    ) {
        if self.details.channel != Some(channel) || self.details.members.asked != asked {
            return;
        }
        if append {
            self.details.members.loading_more = false;
        } else if quiet {
            self.details.members.refreshing = false;
        } else {
            self.details.members.busy = false;
        }
        match answer {
            Ok(page) => {
                self.details.members.loaded = true;
                if append {
                    for id in page.members {
                        if !self.details.members.confirmed.contains(&id) {
                            self.details.members.confirmed.push(id);
                        }
                    }
                } else {
                    self.details.members.confirmed = page.members;
                }
                self.details.members.reconcile();
                self.details.members.next = page.next;
                self.details.members.error = None;
                self.details.members.more_error = None;
            }
            Err(err) if append => self.details.members.more_error = Some(err.message),
            // Keep existing rows mounted if a quiet background refresh fails.
            Err(err) if !quiet || self.details.members.members.is_empty() => self.details.members.error = Some(err.message),
            Err(_) => {}
        }
        if self.details.members.stale
            && self.details.tab == Tab::Members
            && !self.details.members.busy
            && !self.details.members.refreshing
            && !self.details.members.loading_more
        {
            self.refresh_channel_members(channel);
        }
    }

    /// Opens the "Add people" picker inside the Members tab and focuses its search field.
    pub fn open_add_channel_members(&mut self, tx: &mut Tx) {
        self.details.adding_members = Some(AddPeopleState::default());
        tx.focus_when_shown(ADD_PEOPLE_SEARCH_FIELD, false);
    }

    /// Opens the "Add people" picker for the open channel, from the button at the start of its
    /// conversation. The focus goes back to that button when the dialog closes.
    pub fn add_people_to_open_channel(&mut self, tx: &mut Tx) {
        self.open_channel_details_from(Tab::Members, START_ADD_PEOPLE);
        self.open_add_channel_members(tx);
    }

    /// Opens the open channel's description for editing.
    ///
    /// The focus goes back to the channel's name when the dialog closes, because the button that led
    /// here is gone once there is a description.
    pub fn describe_open_channel(&mut self, tx: &mut Tx) {
        self.open_channel_details(Tab::About);
        self.start_about_edit(AboutField::Purpose, tx);
    }

    /// Answers Return in the "Add people" search: chooses the first match, or invites the chosen
    /// people when nothing is typed.
    fn submit_members_to_add(&mut self) {
        let Some(adding) = &self.details.adding_members else { return };
        // Nobody is listed until the channel's members are known, so there is no first match.
        if !self.details.members.loaded {
            return;
        }
        if adding.query.text.trim().is_empty() {
            self.invite_selected_members();
            return;
        }
        let existing = &self.details.members.members;
        let first = self.home.as_ref().and_then(|home| members_to_add(home, existing, &adding.query.text).first().map(|m| m.id));
        if let Some(id) = first
            && let Some(adding) = &mut self.details.adding_members
        {
            people::choose(&mut adding.chosen, &mut adding.query, id);
        }
    }

    /// Takes a person out of the choice from their chip, and goes back to the search field.
    fn remove_member_to_add(&mut self, tx: &mut Tx, member: MemberId) {
        if let Some(adding) = &mut self.details.adding_members {
            adding.chosen.retain(|id| *id != member);
        }
        // The chip that had the focus is gone, so the focus needs a new place.
        tx.focus(ADD_PEOPLE_SEARCH_FIELD, false);
    }

    /// Invites the members selected in [`DetailsUi::adding_members`] to the open channel.
    pub fn invite_selected_members(&mut self) {
        let Some(channel) = self.details.channel else { return };
        let Some(adding) = &self.details.adding_members else { return };
        if adding.busy || adding.chosen.is_empty() {
            return;
        }
        let chosen = adding.chosen.clone();
        let added_count = i64::try_from(chosen.len()).unwrap_or(0);
        let workspace = self.home.as_ref().map(|h| h.store.workspace().id);
        let channel_name = self.home.as_ref().and_then(|h| h.store.channel(channel)).map(|e| e.channel.name.clone());
        let pending_id = self.home.as_mut().and_then(|h| h.store.begin_channel_member_count(channel, added_count));

        // Optimistically layer chosen members onto the local list apart from confirmed rows so a
        // refusal always undoes them even if an unrelated `ChannelUpdated` arrives meanwhile.
        let edit_id = self.details.members.begin_pending(true, chosen.clone());
        self.details.adding_members = None;

        crate::actions::channels::dispatch_invite(self, channel, chosen, move |app, answer| {
            if app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
                return;
            }
            match answer {
                Ok(_) => {
                    if app.details.channel == Some(channel) {
                        app.details.members.finish_pending(edit_id);
                        app.on_channel_membership_changed(channel);
                    }
                    // If no `ChannelUpdated` arrived for this channel (for example because everyone we
                    // tried to add was already in it), refresh the channel's authoritative count so
                    // the optimistic bump never lingers one too high.
                    if let Some(pending_id) = pending_id {
                        let needs_reconcile = app.home.as_ref().is_some_and(|home| !home.store.is_pending_superseded(pending_id));
                        if needs_reconcile && let Some(name) = channel_name {
                            crate::actions::channels::dispatch_browse(
                                app,
                                Browse { query: name, ..Browse::default() },
                                move |app, browse_answer| {
                                    if app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
                                        return;
                                    }
                                    if let Some(home) = &mut app.home {
                                        let count = browse_answer.ok().and_then(|page| {
                                            page.channels
                                                .into_iter()
                                                .find(|entry| entry.channel.id == channel)
                                                .map(|entry| entry.channel.member_count)
                                        });
                                        home.store.finish_channel_member_count(pending_id, count);
                                    }
                                },
                            );
                        } else if let Some(home) = &mut app.home {
                            home.store.finish_channel_member_count(pending_id, None);
                        }
                    }
                }
                Err(error) => {
                    if let (Some(home), Some(id)) = (&mut app.home, pending_id) {
                        home.store.fail_pending(id);
                    }
                    if app.details.channel == Some(channel) {
                        app.details.members.fail_pending(edit_id);
                    }
                    app.toast_error(error.message);
                }
            }
        });
        self.changed();
    }

    /// Asks confirmation before removing `member` from `channel`, then removes them optimistically.
    pub fn ask_remove_member(&mut self, channel: ChannelId, member: MemberId) {
        self.ask_remove_member_with(channel, member, move |app| app.remove_channel_member(channel, member));
    }

    /// Shares the confirmation for removing a member with the composer.
    pub(crate) fn ask_remove_member_with(&mut self, channel: ChannelId, member: MemberId, confirmed: impl Fn(&mut App) + 'static) {
        let Some(home) = &self.home else { return };
        let Some(ch_name) = home.store.channel(channel).map(|e| e.channel.name.clone()) else { return };
        let who = home.member_name(member).to_owned();
        self.confirm = Some(Confirm::new(
            format!("Remove {who} from #{ch_name}?"),
            "They will lose access to this channel until someone adds them back.",
            "Remove",
            confirmed,
        ));
    }

    /// Optimistically removes `member` from `channel` via `channels.remove`, undoing on refusal.
    fn remove_channel_member(&mut self, channel: ChannelId, member: MemberId) {
        let workspace = self.home.as_ref().map(|h| h.store.workspace().id);
        let pending_id = self.home.as_mut().and_then(|h| h.store.begin_channel_member_count(channel, -1));
        let edit_id = self.details.members.begin_pending(false, vec![member]);
        crate::actions::channels::dispatch_remove_member(self, channel, member, move |app, answer| {
            if app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
                return;
            }
            match answer {
                Ok(_) => {
                    if let (Some(home), Some(id)) = (&mut app.home, pending_id) {
                        home.store.finish_channel_member_count(id, None);
                    }
                    if app.details.channel == Some(channel) {
                        app.details.members.finish_pending(edit_id);
                    }
                }
                Err(error) => {
                    if let (Some(home), Some(id)) = (&mut app.home, pending_id) {
                        home.store.fail_pending(id);
                    }
                    if app.details.channel == Some(channel) {
                        app.details.members.fail_pending(edit_id);
                    }
                    app.toast_error(error.message);
                }
            }
        });
        self.changed();
    }

    /// Optimistically unpins `message` in `channel` via the shared [`App::toggle_pin`] path.
    pub fn unpin_message(&mut self, channel: ChannelId, message: MessageId) {
        let pinned = self.home.as_ref().and_then(|home| home.store.pin_for(channel, message)).map(|pin| pin.message.clone());
        if let Some(msg) = pinned {
            self.toggle_pin(&msg);
        }
    }

    /// Loads a page of files shared in `channel` via `files.list`.
    pub fn load_channel_files(&mut self, channel: ChannelId, append: bool) {
        if append {
            if self.details.files.busy || self.details.files.loading_more {
                return;
            }
            if self.details.files.next.is_none() {
                return;
            }
            self.details.files.loading_more = true;
            self.details.files.more_error = None;
        } else {
            self.details.files.asked += 1;
            self.details.files.busy = true;
            self.details.files.loading_more = false;
            self.details.files.next = None;
            self.details.files.error = None;
            self.details.files.more_error = None;
        }
        let asked = self.details.files.asked;
        let after = if append { self.details.files.next } else { None };
        let request = file::List { channel: Some(channel), from: None, kind: None, query: None, after };
        crate::actions::files::dispatch_list(
            self,
            request,
            move |app| app.details.channel == Some(channel) && app.details.files.asked == asked,
            move |app, answer| {
                if app.details.channel != Some(channel) || app.details.files.asked != asked {
                    return;
                }
                if append {
                    app.details.files.loading_more = false;
                } else {
                    app.details.files.busy = false;
                }
                match answer {
                    Ok(page) => {
                        app.details.files.loaded = true;
                        let visible: Vec<File> = page
                            .files
                            .into_iter()
                            .filter(|item| app.home.as_ref().is_none_or(|home| !home.files.is_deleted(item.id)))
                            .collect();
                        if append {
                            for item in visible {
                                if app.details.files.files.iter().all(|known| known.id != item.id) {
                                    app.details.files.files.push(item);
                                }
                            }
                        } else {
                            app.details.files.files = visible;
                        }
                        app.details.files.next = page.next;
                        app.details.files.error = None;
                        app.details.files.more_error = None;
                    }
                    Err(error) if append => app.details.files.more_error = Some(error.message),
                    Err(error) => app.details.files.error = Some(error.message),
                }
            },
        );
    }

    /// Asks confirmation before leaving `channel` from the About tab.
    pub fn ask_leave_channel(&mut self, channel: ChannelId) {
        self.ask_leave_channel_with(channel, move |app| {
            app.details.close();
            app.leave_channel(channel);
        });
    }

    /// Shares the confirmation for leaving a channel with the composer.
    pub(crate) fn ask_leave_channel_with(&mut self, channel: ChannelId, confirmed: impl Fn(&mut App) + 'static) {
        let Some(ch) = self.home.as_ref().and_then(|h| h.store.channel(channel)).map(|e| e.channel.clone()) else { return };
        let body = if ch.kind == ChannelKind::Private {
            "You won't be able to see its messages again unless someone adds you back."
        } else {
            "You can rejoin a public channel at any time."
        };
        self.confirm = Some(Confirm::new(format!("Leave #{}?", ch.name), body, "Leave", confirmed));
    }

    /// Asks confirmation before making `channel` private, then applies it optimistically.
    pub fn ask_make_private(&mut self, channel: ChannelId) {
        let Some(name) = self.home.as_ref().and_then(|h| h.store.channel(channel)).map(|e| e.channel.name.clone()) else { return };
        self.confirm = Some(Confirm::new(
            format!("Make #{name} private?"),
            "Only current members keep access, and others will need an invitation to join. A private channel can't be made public again.",
            "Make private",
            move |app| app.make_channel_private(channel),
        ));
    }

    /// Optimistically converts `channel` to private via `channels.makePrivate`, undoing on refusal.
    fn make_channel_private(&mut self, channel: ChannelId) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        crate::actions::channels::dispatch_make_private(self, channel, move |app, answer| {
            if let Err(error) = answer
                && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            {
                app.toast_error(error.message);
            }
        });
    }

    /// Asks confirmation before archiving `channel`, then applies it optimistically.
    pub fn ask_archive_channel(&mut self, channel: ChannelId) {
        self.ask_archive_channel_with(channel, move |app| app.set_channel_archived(channel, true));
    }

    /// Shares the confirmation for archiving a channel with the composer.
    pub(crate) fn ask_archive_channel_with(&mut self, channel: ChannelId, confirmed: impl Fn(&mut App) + 'static) {
        let Some(name) = self.home.as_ref().and_then(|h| h.store.channel(channel)).map(|e| e.channel.name.clone()) else { return };
        self.confirm = Some(Confirm::new(
            format!("Archive #{name}?"),
            "Nobody will be able to post new messages or change channel settings. You can unarchive it later.",
            "Archive",
            confirmed,
        ));
    }

    /// Asks confirmation before unarchiving `channel`, then applies it optimistically.
    pub fn ask_unarchive_channel(&mut self, channel: ChannelId) {
        let Some(name) = self.home.as_ref().and_then(|h| h.store.channel(channel)).map(|e| e.channel.name.clone()) else { return };
        self.confirm = Some(Confirm::new(
            format!("Unarchive #{name}?"),
            "Members will be able to post messages and change channel settings again.",
            "Unarchive",
            move |app| app.set_channel_archived(channel, false),
        ));
    }

    /// Optimistically archives or unarchives `channel`, undoing with an error notice on refusal.
    fn set_channel_archived(&mut self, channel: ChannelId, archived: bool) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        crate::actions::channels::dispatch_set_archived(self, channel, archived, move |app, answer| {
            if let Err(error) = answer
                && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            {
                app.toast_error(error.message);
            }
        });
    }

    /// Asks confirmation before permanently deleting `channel` via `channels.delete`.
    pub fn ask_delete_channel(&mut self, channel: ChannelId) {
        let Some(home) = &self.home else { return };
        let workspace = home.store.workspace().id;
        let Some(name) = home.store.channel(channel).map(|e| e.channel.name.clone()) else { return };
        self.confirm = Some(Confirm::new(
            format!("Delete #{name}?"),
            "All messages, threads, pins, and reactions in this channel will be deleted permanently. This can't be undone.",
            "Delete channel",
            move |app| {
                app.details.close();
                crate::actions::channels::dispatch_delete(app, channel, move |app, answer| {
                    if app.home.as_ref().is_some_and(|h| h.store.workspace().id == workspace) {
                        app.report(answer);
                    }
                });
            },
        ));
    }
}

/// Computes which tabs should be shown for `channel` given `perms`.
fn visible_tabs(channel: &Channel, perms: Permissions) -> Vec<Tab> {
    let mut tabs = vec![Tab::About, Tab::Members, Tab::Pins, Tab::Files];
    let has_settings = !channel.kind.is_direct() && (perms.make_private || perms.archive || perms.unarchive || perms.delete);
    if has_settings {
        tabs.push(Tab::Settings);
    }
    tabs
}

/// Draws a wrapping horizontal tab bar when the dialog is narrow or text is scaled large,
/// keeping all tab labels readable with zero clipping.
fn compact_tabs(tabs: &[Tab], active: Tab, home: &Home, channel: &Channel, k: &Kit) -> El {
    tabs.iter().copied().fold(
        row()
            .key("details-tabs")
            .role("tablist")
            .label("Channel details tabs")
            .orientation(Orientation::Horizontal)
            .focus_group()
            .focus_group_axis(FocusGroupAxis::Horizontal)
            .focus_follows()
            .w_full()
            .px(16.0)
            .pb(10.0)
            .gap(6.0)
            .flex_wrap(),
        |bar, tab| {
            let selected = tab == active;
            let count = match tab {
                Tab::Members if channel.member_count > 0 => Some(channel.member_count.to_string()),
                Tab::Pins => home.store.pins(channel.id).filter(|p| !p.is_empty()).map(|p| p.len().to_string()),
                _ => None,
            };
            let mut item = row()
                .key(tab.key())
                .min_h(k.text_size(30.0))
                .px(10.0)
                .py(5.0)
                .gap(6.0)
                .center_y()
                .radius(k.radius.md)
                .role("tab")
                .label(tab.label())
                .focusable(true)
                .focus_selected(selected)
                .controls("details-tabpanel")
                .hover_fill(k.c.hover)
                .on_press(move |s: &mut App| s.select_details_tab(tab))
                .child(text(tab.label()).font(if selected { k.ty.ui_medium } else { k.ty.ui }).color(if selected {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }));
            if let Some(badge_text) = count {
                item = item.child(Badge::new(badge_text).variant(BadgeVariant::Subtle).build(k));
            }
            if selected {
                item = item.fill(k.c.layer_02);
            }
            bar.child(item)
        },
    )
}

/// Draws the channel details dialog into `ui.layer` when open.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let (Some(channel_id), Some(home)) = (app.details.channel, &app.home) else { return };
    let Some(entry) = home.store.channel(channel_id) else { return };
    let channel = &entry.channel;
    let me = home.store.me();
    let perms = Permissions::for_channel(me.role, me.id, channel, true);
    let k = ui.k;
    let compact = ui.prefs.density == Density::Compact;

    let width = (ui.width - 32.0).min(k.text_size(580.0).min(760.0));
    let height = (ui.height - 48.0).clamp(320.0, 560.0);

    let tabs = visible_tabs(channel, perms);
    let active_tab = if tabs.contains(&app.details.tab) { app.details.tab } else { Tab::About };
    let selected_idx = tabs.iter().position(|t| *t == active_tab).unwrap_or(0);

    // At large text scales or tight widths, use wrapping tabs so none of the five labels truncate.
    let tab_bar = if k.text_scale() > 1.25 || width < 600.0 {
        compact_tabs(&tabs, active_tab, home, channel, k)
    } else {
        let labels: Vec<&str> = tabs.iter().map(|t| t.label()).collect();
        let tabs_for_pick = tabs.clone();
        let mut seg = SegmentedControl::new(&labels, Some(selected_idx))
            .key("details-tabs")
            .label("Channel details tabs")
            .as_tabs()
            .width(None)
            .on_pick(move |s: &mut App, idx, _| {
                if let Some(&tab) = tabs_for_pick.get(idx) {
                    s.select_details_tab(tab);
                }
            });
        for (idx, &tab) in tabs.iter().enumerate() {
            seg = seg.segment_key(idx, tab.key()).controls(idx, "details-tabpanel");
            match tab {
                Tab::Members if channel.member_count > 0 => {
                    seg = seg.trailing(idx, Badge::new(channel.member_count.to_string()).variant(BadgeVariant::Subtle).build(k));
                }
                Tab::Pins => {
                    if let Some(pins) = home.store.pins(channel_id)
                        && !pins.is_empty()
                    {
                        seg = seg.trailing(idx, Badge::new(pins.len().to_string()).variant(BadgeVariant::Subtle).build(k));
                    }
                }
                _ => {}
            }
        }
        row().w_full().px(20.0).pb(if compact { 8.0 } else { 12.0 }).child(seg.build(k))
    };

    let panel_body = match active_tab {
        Tab::About => about_tab(app, home, channel, perms, k, compact),
        Tab::Members => members_tab(app, home, channel, perms, k, compact),
        Tab::Pins => pins_tab(app, home, channel, perms, k, compact),
        Tab::Files => files_tab(app, home, channel, k, compact),
        Tab::Settings => settings_tab(channel, perms, k, compact),
    };

    let title = if channel.kind.is_direct() {
        home.channel_title(channel)
    } else if channel.kind == ChannelKind::Private {
        format!("🔒 {}", channel.name)
    } else {
        format!("#{}", channel.name)
    };

    let mut content = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(tab_bar)
        .child(el().key("details-tabpanel").role("tabpanel").label(active_tab.label()).w_full().grow(1.0).min_h(0.0).child(panel_body));
    // Intercept Escape via `El::on_escape` while an inline edit or Add people picker is open so
    // it runs before modal dismissal even when a text field has focus, using `App::close_top`.
    if app.details.editing.is_some() || app.details.adding_members.is_some() {
        content = content.on_escape(|s: &mut App, tx: &mut Tx| {
            let _ = s.close_top(tx);
        });
    }

    let return_key = app.details.return_focus.unwrap_or("channel-header-title");
    Dialog::new("channel-details", title)
        .width(width)
        .height(height)
        .open(true)
        .focus_return(return_key)
        .on_close(|s: &mut App| s.details.close())
        .child(content)
        .build(k, &mut ui.layer);
}

/// Draws the About tab: name, topic, purpose (editable in place when allowed), creator, and leave.
fn about_tab(app: &App, home: &Home, channel: &Channel, perms: Permissions, k: &Kit, compact: bool) -> El {
    let pad = if compact { 14.0 } else { 20.0 };
    let gap = if compact { 8.0 } else { 12.0 };
    let mut sections = col().w_full().px(pad).pb(pad).gap(gap);

    if channel.archived || channel.is_default {
        let mut tags = row().key("details-about-tags").gap(6.0).center_y();
        if channel.archived {
            tags = tags.child(Badge::new("Archived").variant(BadgeVariant::Warning).build(k).key("details-tag-archived"));
        }
        if channel.is_default {
            tags = tags.child(Badge::new("Default channel").variant(BadgeVariant::Subtle).build(k).key("details-tag-default"));
        }
        sections = sections.child(tags);
    }

    if !channel.kind.is_direct() {
        let shown = format!("#{}", channel.name);
        sections = sections.child(about_card(
            app,
            k,
            AboutField::Name,
            "Channel name",
            &shown,
            "Give this channel a name",
            perms.rename,
            "details-edit-name",
        ));
    }

    sections = sections.child(about_card(
        app,
        k,
        AboutField::Topic,
        "Topic",
        &channel.topic,
        "Add a topic so everyone knows what's happening now",
        perms.edit_details,
        "details-edit-topic",
    ));

    sections = sections.child(about_card(
        app,
        k,
        AboutField::Purpose,
        "Description",
        &channel.purpose,
        "Describe what this channel is for",
        perms.edit_details,
        "details-edit-purpose",
    ));

    if home.channel().is_some_and(|ch| ch.id == channel.id) && home.can_manage_bookmarks() {
        sections = sections.child(
            row()
                .key("details-bookmarks")
                .w_full()
                .center_y()
                .gap(8.0)
                .child(text("Bookmarks").font(k.ty.ui_medium).color(k.c.text_base).grow(1.0))
                .child(
                    widgets::secondary(k, "Add bookmark", |s: &mut App, tx: &mut Tx| {
                        s.open_bookmark_form(None, false, "details-add-bookmark".into(), tx);
                    })
                    .key("details-add-bookmark"),
                ),
        );
    }

    let id = channel.id;
    sections = sections.child(
        widgets::secondary(k, "Channel lists", move |app: &mut App| {
            app.open_lists(crate::actions::lists::Open { channel: Some(id), ..Default::default() })
        })
        .key("channel-lists"),
    );
    let retention = crate::workspace_settings::retention_label(home, channel);
    sections = sections.child(
        col()
            .key("details-retention")
            .w_full()
            .padding(14.0)
            .gap(4.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(text("Message retention").font(k.ty.small_medium).color(k.c.text_muted))
            .child(text(retention).font(k.ty.ui).color(k.c.text_base).wrap()),
    );

    // Creator and creation date card.
    let created_date = time::date_long(channel.created_at, &app.zone);
    let creator_row = match channel.created_by {
        Some(creator_id) => {
            let who = home.member_name(creator_id).to_owned();
            row()
                .gap(4.0)
                .center_y()
                .flex_wrap()
                .child(
                    row()
                        .key("details-creator")
                        .px(4.0)
                        .ml(-4.0)
                        .radius(k.radius.sm)
                        .hover_fill(k.c.hover)
                        .role("button")
                        .label(format!("View {who}'s profile"))
                        .focusable(true)
                        .on_press(move |s: &mut App| {
                            s.details.close();
                            s.open_profile(creator_id);
                        })
                        .child(text(who).font(k.ty.ui_medium).color(k.c.text_accent)),
                )
                .child(text(format!("on {created_date}")).font(k.ty.ui).color(k.c.text_muted))
        }
        None => row().child(text(format!("Created with the workspace on {created_date}")).font(k.ty.ui).color(k.c.text_muted)),
    };
    sections = sections.child(
        col()
            .key("details-card-created")
            .w_full()
            .padding(14.0)
            .gap(4.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(text("Created by").font(k.ty.small_medium).color(k.c.text_muted))
            .child(creator_row),
    );

    if let Some(other) = home.other_person(channel) {
        let other_id = other.id;
        sections = sections.child(
            row().key("details-dm-profile-row").w_full().pt(4.0).child(
                widgets::secondary(k, &format!("View {}'s profile", other.display_name), move |s: &mut App| {
                    s.details.close();
                    s.open_profile(other_id);
                })
                .key("details-view-dm-profile"),
            ),
        );
    }

    if perms.leave {
        let id = channel.id;
        sections = sections.child(
            row().key("details-leave-row").w_full().pt(4.0).child(
                Button::new("Leave channel")
                    .variant(ButtonVariant::Danger)
                    .control_size(ControlSize::Regular)
                    .on_press(move |s: &mut App| s.ask_leave_channel(id))
                    .build(k)
                    .key("details-leave-channel"),
            ),
        );
    }

    widgets::scroll(k, "details-about-scroll", sections)
}

/// Draws one editable or read-only metadata card in the About tab.
#[expect(clippy::too_many_arguments, reason = "card display fields and permission flag")]
fn about_card(
    app: &App,
    k: &Kit,
    field: AboutField,
    heading: &str,
    value: &str,
    empty_hint: &str,
    editable: bool,
    edit_key: &'static str,
) -> El {
    let active_edit = app.details.editing.as_ref().filter(|e| e.field == field);
    let card_key = match field {
        AboutField::Name => "details-card-name",
        AboutField::Topic => "details-card-topic",
        AboutField::Purpose => "details-card-purpose",
    };
    let card = col().key(card_key).w_full().padding(14.0).gap(8.0).radius(k.radius.md).fill(k.c.layer_01).border(1.0, k.c.border_weak);

    if let Some(editing) = active_edit {
        let placeholder = match field {
            AboutField::Name => "launch-plans",
            AboutField::Topic => "Add a topic",
            AboutField::Purpose => "What this channel is for",
        };
        let input = TextInput::new(&editing.edit)
            .label(heading)
            .placeholder(placeholder)
            .width(None)
            .on_edit(|s: &mut App| s.details.editing.as_mut().map_or(&mut s.stray, |e| &mut e.edit))
            .on_change(|s: &mut App, _| {
                if let Some(e) = &mut s.details.editing {
                    e.error = None;
                }
            })
            .on_submit(|s: &mut App, _| s.save_about_edit())
            .build(k)
            .key(INLINE_EDIT_FIELD);

        let mut form = col()
            .key("about-edit")
            .w_full()
            .gap(8.0)
            .child(text(heading.to_owned()).font(k.ty.small_medium).color(k.c.text_muted))
            .child(input);

        // Live validation & formatting hint while editing.
        match field {
            AboutField::Name => {
                let raw = editing.edit.text.trim();
                let hint = if raw.is_empty() {
                    text(format!("Lowercase letters, numbers, hyphens and underscores, up to {MAX_NAME} characters."))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                } else {
                    match normalize_name(raw) {
                        Ok(norm) => text(format!("Will be saved as #{norm} · {}/{MAX_NAME}", norm.chars().count()))
                            .font(k.ty.small)
                            .color(k.c.text_muted),
                        Err(err) => text(err.message).font(k.ty.small).color(k.c.danger.fg),
                    }
                };
                form = form.child(hint.key("about-edit-hint"));
            }
            AboutField::Topic | AboutField::Purpose => {
                let max = if field == AboutField::Topic { MAX_TOPIC } else { MAX_PURPOSE };
                let count = editing.edit.text.trim().chars().count();
                form =
                    form.child(text(format!("{count}/{max} characters")).key("about-edit-hint").font(k.ty.small).color(if count > max {
                        k.c.danger.fg
                    } else {
                        k.c.text_muted
                    }));
            }
        }
        if let Some(error) = &editing.error {
            form = form.child(widgets::problem(k, error).key("about-edit-error"));
        }
        form = form.child(
            row()
                .key("about-edit-actions")
                .w_full()
                .gap(8.0)
                .justify_end()
                .child(widgets::quiet(k, "Cancel", |s: &mut App| s.details.editing = None).key("details-edit-cancel"))
                .child(widgets::primary(k, "Save", |s: &mut App| s.save_about_edit()).key("details-edit-save")),
        );
        card.child(form)
    } else {
        let mut head =
            row().w_full().center_y().child(text(heading.to_owned()).font(k.ty.small_medium).color(k.c.text_muted).grow(1.0).min_w(0.0));
        if editable {
            head = head.child(
                Button::new("Edit")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| s.start_about_edit(field, tx))
                    .build(k)
                    .key(edit_key),
            );
        }
        let body = if value.is_empty() {
            text(empty_hint.to_owned()).font(k.ty.ui).color(k.c.text_faint).wrap()
        } else {
            text(value.to_owned()).font(k.ty.ui).color(k.c.text_base).selectable(true).wrap()
        };
        card.child(col().key("about-view").w_full().gap(8.0).child(head).child(body))
    }
}

/// Draws the Members tab, or its inline "Add people" picker when active.
fn members_tab(app: &App, home: &Home, channel: &Channel, perms: Permissions, k: &Kit, compact: bool) -> El {
    if let Some(adding) = &app.details.adding_members {
        return add_members_view(app, home, channel, adding, k, compact);
    }
    let list = &app.details.members;
    let channel_id = channel.id;
    let me = home.store.me().id;
    let pad = if compact { 14.0 } else { 20.0 };

    let search = TextInput::new(&list.query)
        .label("Search members")
        .placeholder("Find members in this channel")
        .width(None)
        .on_edit(|s: &mut App| &mut s.details.members.query)
        .on_change(move |s: &mut App, _| s.load_channel_members(channel_id))
        .build(k)
        .key(MEMBERS_SEARCH_FIELD);

    let mut top =
        row().w_full().px(pad).pb(if compact { 8.0 } else { 12.0 }).gap(8.0).center_y().flex_wrap().child(search.grow(1.0).min_w(160.0));
    if perms.invite {
        top = top.child(
            Button::new("Add people")
                .icon(&icons::USER_PLUS)
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App, tx: &mut Tx| s.open_add_channel_members(tx))
                .build(k)
                .key("details-add-members"),
        );
    }

    let body =
        if let Some(error) = &list.error {
            let retry = widgets::secondary(k, "Try again", move |s: &mut App| s.load_channel_members(channel_id));
            widgets::empty(k, &icons::UNPLUG, "Couldn't load members", error, Some(retry))
        } else if list.busy && list.members.is_empty() {
            col().w_full().h_full().center().child(widgets::busy(k, "Loading members…"))
        } else if list.members.is_empty() {
            widgets::empty(k, &icons::USERS, "No matching members", "Try another name.", None)
        } else {
            let avatar_size = k.text_size(if compact { 28.0 } else { 32.0 }).min(42.0);
            let mut rows = col().w_full().px(12.0).pb(12.0).gap(if compact { 1.0 } else { 2.0 });
            for &member_id in &list.members {
                let Some(member) = home.store.member(member_id) else { continue };
                let active = home.store.is_active(member_id);
                let is_me = member_id == me;
                let full_sub =
                    (!member.full_name.is_empty() && member.full_name != member.display_name).then_some(member.full_name.as_str());
                let detail = [full_sub, (!member.title.is_empty()).then_some(member.title.as_str())]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");

                let avatar_slot = row()
                    .size(avatar_size, avatar_size)
                    .center()
                    .child(if member.deactivated {
                        avatar::member(k, member, avatar_size).opacity(0.5)
                    } else {
                        avatar::member(k, member, avatar_size)
                    })
                    .children((!member.deactivated && !member.bot).then(|| {
                        el().pin(None, None, Some(-2.0), Some(-2.0))
                            .padding(1.5)
                            .radius(6.0)
                            .fill(k.c.bg_base)
                            .child(avatar::presence(k, active))
                    }));

                let mut name_line = row()
                    .gap(6.0)
                    .center_y()
                    .min_w(0.0)
                    .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate());
                if member.bot {
                    name_line = name_line.child(widgets::app_badge(k));
                }
                if is_me {
                    name_line = name_line.child(text("(you)").font(k.ty.small).color(k.c.text_faint));
                }
                if !member.bot
                    && let Some(status) = member.active_status(app.now)
                    && let Some(badge) = emoji::status_badge(k, home, status, 13.0)
                {
                    name_line = name_line.child(badge);
                }
                if let Some(badge) = profile::role_badge(k, member) {
                    name_line = name_line.child(badge);
                }

                let profile_label = if member.bot {
                    format!("View {}'s profile, App", member.display_name)
                } else {
                    format!("View {}'s profile", member.display_name)
                };
                let info_btn =
                    row()
                        .key(format!("details-member-{member_id}"))
                        .grow(1.0)
                        .min_w(0.0)
                        .px(8.0)
                        .py(if compact { 4.0 } else { 6.0 })
                        .gap(10.0)
                        .center_y()
                        .radius(k.radius.md)
                        .hover_fill(k.c.hover)
                        .role("button")
                        .label(profile_label)
                        .focusable(true)
                        .on_press(move |s: &mut App| {
                            s.details.close();
                            s.open_profile(member_id);
                        })
                        .child(avatar_slot)
                        .child(
                            col().grow(1.0).min_w(0.0).gap(1.0).child(name_line).children(
                                (!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                            ),
                        );

                let mut line = row().key(format!("details-member-row-{member_id}")).w_full().gap(4.0).center_y().child(info_btn);
                if perms.remove && !is_me {
                    line = line.child(
                        Button::new("Remove")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App| s.ask_remove_member(channel_id, member_id))
                            .build(k)
                            .key(format!("details-remove-{member_id}")),
                    );
                }
                rows = rows.child(line);
            }

            if list.loading_more {
                rows = rows.child(row().key("details-members-tail").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
            } else if let Some(error) = &list.more_error {
                rows = rows.child(
                    row()
                        .key("details-members-tail")
                        .w_full()
                        .px(8.0)
                        .py(8.0)
                        .gap(8.0)
                        .center_y()
                        .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                        .child(widgets::secondary(k, "Try again", |s: &mut App| s.load_more_channel_members()).key("details-members-more")),
                );
            } else if list.next.is_some() {
                rows =
                    rows.child(row().key("details-members-tail").w_full().pt(8.0).center().child(
                        widgets::secondary(k, "Show more", |s: &mut App| s.load_more_channel_members()).key("details-members-more"),
                    ));
            }
            widgets::scroll(k, "details-members-scroll", rows)
        };

    col().key("details-members-view").w_full().h_full().min_h(0.0).child(top).child(el().w_full().grow(1.0).min_h(0.0).child(body))
}

/// The people who match `query` and can be added to a channel that has the `existing` members.
fn members_to_add<'a>(home: &'a Home, existing: &[MemberId], query: &str) -> Vec<&'a Member> {
    let me = home.store.me().id;
    people::matching(home, query, |member| member.id != me && !existing.contains(&member.id))
}

/// Draws the "Add people" picker sub-view inside the Members tab.
fn add_members_view(app: &App, home: &Home, channel: &Channel, adding: &AddPeopleState, k: &Kit, compact: bool) -> El {
    let candidates = members_to_add(home, &app.details.members.members, &adding.query.text);

    let search = TextInput::new(&adding.query)
        .label("Search people to add")
        .placeholder("Search people by name")
        .width(None)
        .on_edit(|s: &mut App| s.details.adding_members.as_mut().map_or(&mut s.stray, |a| &mut a.query))
        .on_submit(|s: &mut App, _| s.submit_members_to_add())
        .build(k)
        .key(ADD_PEOPLE_SEARCH_FIELD);

    let members = &app.details.members;
    let list = if !members.loaded {
        // Until then, nobody knows who is already in the channel, and the list would offer them too.
        if let Some(error) = &members.error {
            let channel_id = channel.id;
            let retry = widgets::secondary(k, "Try again", move |s: &mut App, tx: &mut Tx| {
                s.load_channel_members(channel_id);
                // This button goes away while the members load, so the focus needs a new place.
                tx.focus(ADD_PEOPLE_SEARCH_FIELD, false);
            })
            .key("details-add-retry");
            widgets::empty(k, &icons::UNPLUG, "Couldn't load people", error, Some(retry))
        } else {
            col().key("details-add-loading").w_full().h_full().center().child(widgets::busy(k, "Loading people…"))
        }
    } else if candidates.is_empty() {
        widgets::empty(k, &icons::USERS, "Nobody left to add", "Everyone matching your search is already in this channel.", None)
    } else {
        let mark_size = k.text_size(16.0).min(22.0);
        let avatar_size = k.text_size(28.0).min(36.0);
        let rows = candidates.iter().take(ADD_PEOPLE_SHOWN).fold(col().w_full().px(12.0).pb(12.0).gap(2.0), |col_el, member| {
            let id = member.id;
            let chosen = adding.chosen.contains(&id);
            let mark =
                if chosen { icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden() } else { el().size(mark_size, mark_size) };
            let name_row = row()
                .gap(6.0)
                .center_y()
                .min_w(0.0)
                .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .children(member.bot.then(|| widgets::app_badge(k)));
            let checkbox_label = if member.bot { format!("{}, App", member.display_name) } else { member.display_name.clone() };
            col_el.child(
                row()
                    .key(format!("details-add-candidate-{id}"))
                    .w_full()
                    .px(8.0)
                    .py(if compact { 4.0 } else { 6.0 })
                    .gap(10.0)
                    .center_y()
                    .radius(k.radius.md)
                    .hover_fill(k.c.hover)
                    .role("checkbox")
                    .label(checkbox_label)
                    .focusable(true)
                    .checked(chosen)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        let Some(adding) = &mut s.details.adding_members else { return };
                        let searched = people::toggle(&mut adding.chosen, &mut adding.query, id);
                        // Someone who goes down the list with the keyboard stays there.
                        if searched || !tx.focus_visible() {
                            tx.focus(ADD_PEOPLE_SEARCH_FIELD, false);
                        }
                    })
                    .child(avatar::member(k, member, avatar_size))
                    .child(
                        col().grow(1.0).min_w(0.0).child(name_row).children(
                            (!member.title.is_empty())
                                .then(|| text(member.title.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                        ),
                    )
                    .child(mark),
            )
        });
        widgets::scroll(k, "details-add-people-scroll", rows)
    };

    let submit_btn = match adding.chosen.len() {
        0 => text("Choose people to add").font(k.ty.ui).color(k.c.text_faint),
        1 => widgets::primary(k, "Add 1 person", |s: &mut App| s.invite_selected_members()).key("details-confirm-add"),
        n => widgets::primary(k, &format!("Add {n} people"), |s: &mut App| s.invite_selected_members()).key("details-confirm-add"),
    };

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(
            row()
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(8.0)
                .center_y()
                .child(
                    widgets::icon_button(k, &icons::ARROW_LEFT, "Back to members", |s: &mut App| s.details.adding_members = None)
                        .key("details-add-back"),
                )
                .child(text(format!("Add people to #{}", channel.name)).font(k.ty.ui_medium).color(k.c.text_base).truncate()),
        )
        .child(row().w_full().px(20.0).pb(10.0).child(search.grow(1.0)))
        .children(people::chips(k, home, &adding.chosen, App::remove_member_to_add))
        .child(el().w_full().grow(1.0).min_h(0.0).child(list))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .gap(8.0)
                .center_y()
                .justify_end()
                .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
                .child(widgets::quiet(k, "Cancel", |s: &mut App| s.details.adding_members = None).key("details-add-cancel"))
                .child(submit_btn),
        )
}

/// Draws the Pins tab with pinned messages, jump-to-message, and permission-checked unpin buttons.
fn pins_tab(app: &App, home: &Home, channel: &Channel, perms: Permissions, k: &Kit, compact: bool) -> El {
    let channel_id = channel.id;
    let me = home.store.me().id;
    let Some(pins) = home.store.pins(channel_id) else {
        if app.pins_load_failed(channel_id) {
            let retry = widgets::secondary(k, "Try again", move |s: &mut App| s.reload_pins(channel_id));
            return widgets::empty(k, &icons::UNPLUG, "Couldn't load pinned messages", "Try again in a moment.", Some(retry));
        }
        return col().w_full().h_full().center().child(widgets::busy(k, "Loading pinned messages…"));
    };
    if pins.is_empty() {
        return widgets::empty(
            k,
            &icons::PIN,
            "No pinned messages",
            "Pin important messages so everyone in this channel can find them quickly.",
            None,
        );
    }

    let pad = if compact { 14.0 } else { 20.0 };
    let rows = pins.iter().fold(col().w_full().px(pad).pb(pad).gap(if compact { 8.0 } else { 10.0 }), |list, pin| {
        let can_unpin = !channel.archived && (perms.edit_details || pin.pinned_by == me);
        list.child(pin_card(app, home, k, pin, can_unpin, compact))
    });
    widgets::scroll(k, "details-pins-scroll", rows)
}

/// Draws one pinned message card inside the Pins tab.
fn pin_card(app: &App, home: &Home, k: &Kit, pin: &Pin, can_unpin: bool, compact: bool) -> El {
    let msg = &pin.message;
    let author = msg.author;
    let pinner = home.member_name(pin.pinned_by).to_owned();
    let pinned_when = time::ago(pin.pinned_at, app.now, &app.zone);
    let posted = format!("{}, {}", time::date_long(msg.created_at, &app.zone), time::clock(msg.created_at, &app.zone));

    let face_size = k.text_size(24.0).min(32.0);
    let face = match home.store.member(author) {
        Some(m) => avatar::member(k, m, face_size),
        None => avatar::tile(k, author.0, "?", face_size),
    };
    let jump_link =
        MessageLink { workspace: home.store.workspace().id, channel: pin.channel, message: msg.id, thread: msg.thread, seq: Some(msg.seq) };
    let author_is_bot = home.store.member(author).is_some_and(|m| m.bot);
    let author_label = if author_is_bot {
        format!("View {}'s profile, App", home.member_name(author))
    } else {
        format!("View {}'s profile", home.member_name(author))
    };
    let mut header = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(face)
        .child(
            row()
                .px(3.0)
                .ml(-3.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.sm)
                .hover_fill(k.c.hover)
                .role("button")
                .label(author_label)
                .focusable(true)
                .on_press(move |s: &mut App| {
                    s.details.close();
                    s.open_profile(author);
                })
                .child(text(home.member_name(author).to_owned()).font(k.ty.ui_medium).color(k.c.text_base))
                .children(author_is_bot.then(|| widgets::app_badge(k))),
        )
        .children(home.store.member(author).and_then(|m| m.active_status(app.now)).and_then(|s| emoji::status_badge(k, home, s, 13.0)))
        .child(text(posted).font(k.ty.small).color(k.c.text_faint).grow(1.0).min_w(0.0).truncate())
        .child(
            Button::new("Jump")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    s.details.close();
                    s.open_message_link(jump_link, tx);
                })
                .build(k)
                .key(format!("details-pin-jump-{}", msg.id)),
        );

    if can_unpin {
        let (ch, msg_id) = (pin.channel, msg.id);
        header = header.child(
            Button::new("Unpin")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.unpin_message(ch, msg_id))
                .build(k)
                .key(format!("details-unpin-{msg_id}")),
        );
    }

    let mut card = col()
        .key(format!("details-pin-{}", msg.id))
        .w_full()
        .min_w(0.0)
        .padding(if compact { 12.0 } else { 14.0 })
        .gap(if compact { 6.0 } else { 8.0 })
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(header);

    if msg.deleted {
        card = card.child(text("This message was deleted.").font(k.ty.ui).color(k.c.text_faint));
    } else {
        if !msg.blocks.is_empty() {
            card = card.child(crate::ui::blocks::message(app, home, k, msg));
        } else if !msg.text.is_empty() {
            card = card.child(markup::message(k, home, msg));
        }
        if !msg.files.is_empty() {
            card = card.child(attach::message_files(k, &msg.files, compact));
        }
        if let Some(forwarded) = &msg.forwarded {
            card = card.child(pin_forwarded(app, home, k, forwarded, compact));
        }
        if let Some(previews) = link_preview::compact_cards(app, home, k, msg, "details-pin-preview", true) {
            card = card.child(previews);
        }
    }

    card.child(text(format!("Pinned by {pinner} {pinned_when}")).font(k.ty.small).color(k.c.text_muted))
}

/// Draws a compact forwarded-message snapshot inside a pinned message card.
fn pin_forwarded(app: &App, home: &Home, k: &Kit, forwarded: &Forwarded, compact: bool) -> El {
    let source = home.store.channel(forwarded.channel).map_or_else(
        || "Forwarded message".to_owned(),
        |entry| {
            let title = home.channel_title(&entry.channel);
            if entry.channel.kind.is_direct() { format!("Forwarded from {title}") } else { format!("Forwarded from #{title}") }
        },
    );
    let author = home.member_name(forwarded.author).to_owned();
    let author_is_bot = home.store.member(forwarded.author).is_some_and(|m| m.bot);
    let posted = format!("{}, {}", time::date_long(forwarded.created_at, &app.zone), time::clock(forwarded.created_at, &app.zone));

    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(if compact { 3.0 } else { 5.0 })
        .child(text(source).font(k.ty.small_medium).color(k.c.text_muted).truncate())
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .center_y()
                .child(text(author).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                .children(author_is_bot.then(|| widgets::app_badge(k)))
                .child(text(posted).font(k.ty.small).color(k.c.text_faint).truncate()),
        );
    if !forwarded.blocks.is_empty() {
        body = body.child(crate::ui::blocks::snapshot(app, home, k, &forwarded.blocks));
    } else if !forwarded.text.is_empty() {
        body = body.child(markup::view(k, home, &forwarded.text));
    }
    if !forwarded.files.is_empty() {
        body = body.child(attach::message_files(k, &forwarded.files, compact));
    }

    row()
        .key(format!("details-pin-forwarded-{}", forwarded.message))
        .w_full()
        .min_w(0.0)
        .px(if compact { 8.0 } else { 10.0 })
        .py(if compact { 6.0 } else { 8.0 })
        .gap(8.0)
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .border_sides([0.0, 0.0, 0.0, 3.0], k.c.border_strong)
        .child(body)
}

/// Draws the Files tab from `files.list` with name, size, uploader, and date.
fn files_tab(app: &App, home: &Home, channel: &Channel, k: &Kit, compact: bool) -> El {
    let channel_id = channel.id;
    let list = &app.details.files;
    if let Some(error) = &list.error
        && list.files.is_empty()
    {
        let retry = widgets::secondary(k, "Try again", move |s: &mut App| s.load_channel_files(channel_id, false));
        return widgets::empty(k, &icons::UNPLUG, "Couldn't load files", error, Some(retry));
    }
    if list.busy && list.files.is_empty() {
        return col().w_full().h_full().center().child(widgets::busy(k, "Loading files…"));
    }
    if list.files.is_empty() {
        return widgets::empty(k, &icons::FILE, "No files shared yet", "Files shared in this channel will appear here.", None);
    }

    let pad = if compact { 14.0 } else { 20.0 };
    let badge_side = k.text_size(if compact { 28.0 } else { 34.0 }).min(44.0);
    let icon_side = k.text_size(if compact { 15.0 } else { 17.0 }).min(22.0);
    let mut rows = list.files.iter().enumerate().fold(
        col().role("list").label("Shared files").w_full().px(pad).pb(pad).gap(if compact { 6.0 } else { 8.0 }),
        |col_el, (index, file)| {
            let who = home.member_name(file.uploaded_by);
            let when = time::ago(file.created_at, app.now, &app.zone);
            let size = format_bytes(u64::try_from(file.size).unwrap_or(0));
            let meta = format!("{size} · Shared by {who} {when}");
            let row_key = format!("details-file-{}", file.id);
            let return_key = row_key.clone();
            let thumb = if file.kind == file::FileKind::Image
                && let Some(crate::files::FileImageState::Ready(pixels)) = home.files.thumbs.state(file.id)
            {
                el().size(badge_side, badge_side)
                    .radius(k.radius.sm)
                    .pixels_fit(pixels, rune::SurfaceFit::Fill)
                    .border(1.0, k.c.border_weak)
                    .a11y_hidden()
            } else {
                row()
                    .size(badge_side, badge_side)
                    .center()
                    .radius(k.radius.sm)
                    .fill(k.c.layer_02)
                    .a11y_hidden()
                    .child(icon(crate::ui::files::icon_for_file(file), icon_side).color(k.c.icon_muted))
            };
            let dl_file = file.clone();
            col_el.child(
                row()
                    .key(row_key)
                    .role("listitem")
                    .label(format!("{}, {meta}", file.name))
                    .w_full()
                    .min_w(0.0)
                    .px(if compact { 10.0 } else { 12.0 })
                    .py(if compact { 7.0 } else { 9.0 })
                    .gap(10.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(
                        row()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(10.0)
                            .center_y()
                            .radius(k.radius.sm)
                            .hover_fill(k.c.hover)
                            .px(2.0)
                            .py(2.0)
                            .role("button")
                            .label(format!("Open {}, {meta}", file.name))
                            .focusable(true)
                            .press_on_return()
                            .on_press(move |s: &mut App, tx: &mut Tx| {
                                let items: Vec<crate::files::ViewerItem> = s
                                    .details
                                    .files
                                    .files
                                    .iter()
                                    .map(|f| crate::files::ViewerItem {
                                        file: f.clone(),
                                        origin: s.home.as_ref().and_then(|h| h.files.origin_for(f.id)),
                                        duration_secs: s.home.as_ref().and_then(|h| h.files.durations.get(&f.id).copied()),
                                    })
                                    .collect();
                                s.open_file_viewer_items(items, index, Some(return_key.clone()), tx);
                            })
                            .child(thumb)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(2.0)
                                    .child(text(file.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                                    .child(text(meta).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                            ),
                    )
                    .child(
                        Button::new("Download")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App| {
                                let origin = s.home.as_ref().and_then(|h| h.files.origin_for(dl_file.id));
                                s.download_workspace_file_from(dl_file.clone(), origin, false);
                            })
                            .build(k)
                            .key(format!("details-file-dl-{}", file.id)),
                    ),
            )
        },
    );

    if list.loading_more {
        rows = rows.child(row().w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
    } else if let Some(error) = &list.more_error {
        rows = rows.child(row().w_full().py(8.0).gap(8.0).center_y().child(widgets::problem(k, error).grow(1.0).min_w(0.0)).child(
            widgets::secondary(k, "Try again", move |s: &mut App| s.load_channel_files(channel_id, true)).key("details-files-more"),
        ));
    } else if list.next.is_some() {
        rows = rows.child(row().w_full().pt(4.0).center().child(
            widgets::secondary(k, "Show more", move |s: &mut App| s.load_channel_files(channel_id, true)).key("details-files-more"),
        ));
    }
    widgets::scroll(k, "details-files-scroll", rows)
}

/// Draws the Settings tab, showing only actions the server permits for this member and channel.
fn settings_tab(channel: &Channel, perms: Permissions, k: &Kit, compact: bool) -> El {
    let id = channel.id;
    let pad = if compact { 14.0 } else { 20.0 };
    let mut rows = col().w_full().px(pad).pb(pad).gap(if compact { 8.0 } else { 12.0 });

    if perms.make_private {
        rows = rows.child(setting_row(
            k,
            &icons::LOCK,
            "Make private",
            "Only current members keep access. A private channel can't be made public again.",
            widgets::secondary(k, "Make private", move |s: &mut App| s.ask_make_private(id)).key("details-make-private"),
            false,
        ));
    }

    if perms.archive {
        rows = rows.child(setting_row(
            k,
            &icons::ARCHIVE,
            "Archive channel",
            "Stop new messages while keeping the channel's history readable.",
            widgets::secondary(k, "Archive", move |s: &mut App| s.ask_archive_channel(id)).key("details-archive"),
            false,
        ));
    }

    if perms.unarchive {
        rows = rows.child(setting_row(
            k,
            &icons::ARCHIVE,
            "Unarchive channel",
            "Reopen this channel so members can post messages again.",
            widgets::primary(k, "Unarchive", move |s: &mut App| s.ask_unarchive_channel(id)).key("details-unarchive"),
            false,
        ));
    }

    if perms.delete {
        rows = rows.child(setting_row(
            k,
            &icons::TRASH,
            "Delete channel",
            "Permanently delete this channel and all of its messages, threads, pins, and reactions.",
            Button::new("Delete")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut App| s.ask_delete_channel(id))
                .build(k)
                .key("details-delete"),
            true,
        ));
    }

    widgets::scroll(k, "details-settings-scroll", rows)
}

/// Draws one action card inside the Settings tab.
fn setting_row(k: &Kit, glyph: &'static Icon, title: &str, detail: &str, action: El, danger: bool) -> El {
    let border = if danger { k.c.danger.border } else { k.c.border_weak };
    let icon_color = if danger { k.c.danger.icon } else { k.c.icon_muted };
    let title_color = if danger { k.c.danger.fg } else { k.c.text_base };
    row()
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, border)
        .child(icon(glyph, k.text_size(17.0).min(23.0)).color(icon_color).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .min_w(180.0)
                .gap(2.0)
                .child(text(title.to_owned()).font(k.ty.ui_medium).color(title_color))
                .child(text(detail.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap()),
        )
        .child(action)
}

#[cfg(test)]
mod tests {
    //! Unit tests for channel details helpers and permission-gated tab visibility.

    use rivet_core::samples;
    use rivet_core::workspace::Role;

    use super::*;

    /// Verifies the Settings tab is hidden for guests and default channels, and shown for admins.
    #[test]
    fn settings_tab_visibility_matches_server_permissions() {
        let mut ch = samples::channel();
        ch.id = ChannelId::new();
        ch.name = "launch".into();
        ch.member_count = 3;
        let me = MemberId::new();

        let guest = Permissions::for_channel(Role::Guest, me, &ch, true);
        assert!(!visible_tabs(&ch, guest).contains(&Tab::Settings));

        let member = Permissions::for_channel(Role::Member, me, &ch, true);
        assert!(!visible_tabs(&ch, member).contains(&Tab::Settings));

        let admin = Permissions::for_channel(Role::Admin, me, &ch, true);
        assert!(visible_tabs(&ch, admin).contains(&Tab::Settings));

        ch.is_default = true;
        let admin_default = Permissions::for_channel(Role::Admin, me, &ch, true);
        assert!(!visible_tabs(&ch, admin_default).contains(&Tab::Settings));
    }
}
