//! User groups: the floating group card and the workspace groups management dialog.

use std::collections::{HashMap, HashSet};

use rivet_core::channel::{Browse, BrowseOutput, Channel, ChannelKind};
use rivet_core::group::{Create, Disable, Enable, Group, Members, MembersOutput, SetMembers, Update, normalize_handle};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, ChannelId, EventSeq, GroupId, MemberId};
use rune::{El, Key, Mods, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, TextInput};

use crate::app::{App, Home};
use crate::ui::{Ui, avatar, dialogs, emoji, settings, widgets};
use crate::{icons, theme};

/// Maximum people rendered at once in the member picker before typing narrows the list.
const PEOPLE_SHOWN: usize = 60;
/// Width of the workspace groups manager dialog at regular window sizes.
const MANAGER_WIDTH: f32 = 680.0;
/// Width of the floating group card dialog.
const CARD_WIDTH: f32 = 420.0;

/// Workspace-scoped UI state for the group card and the groups management dialog.
#[derive(Default)]
pub struct GroupsState {
    /// Floating card opened when clicking a `@group` mention or inspecting a group.
    pub card: Option<GroupCard>,
    /// Modal dialog for listing, creating, editing, and managing user groups.
    pub manager: Option<GroupsManager>,
    /// Cached names of public channels the current member hasn't joined, learned from
    /// `channels.browse`, so default channels appear on cards, rows, and pre-save notices.
    pub channel_names: HashMap<ChannelId, String>,
    /// Monotonic generation counter to identify opened editors and ignore stale answers.
    request_id: u64,
    /// Generation counter for background missing-channel-name lookups.
    channel_lookup_request: u64,
}

impl GroupsState {
    /// Whether either the group card or the management dialog is open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.card.is_some() || self.manager.is_some()
    }

    /// Removes a hidden member from any open member-picker or card list after `MemberRemoved`.
    pub fn forget_member(&mut self, member: MemberId) {
        if let Some(card) = &mut self.card {
            card.members.retain(|id| *id != member);
        }
        if let Some(manager) = &mut self.manager
            && let ManagerMode::Members(editor) = &mut manager.mode
        {
            editor.chosen.retain(|id| *id != member);
            editor.initial.retain(|id| *id != member);
        }
    }

    /// Opens the group card with preloaded members, for demo scenes and snapshots.
    pub fn show_card_demo(&mut self, group: GroupId, members: Vec<MemberId>) {
        self.card = Some(GroupCard { group, members, next: None, loading: false, loading_more: false, error: None, request: 0 });
    }

    /// Opens the groups list dialog with an optional search query, for demo scenes and snapshots.
    pub fn show_list_demo(&mut self, query: &str) {
        self.manager = Some(GroupsManager { query: TextEdit::new(query), mode: ManagerMode::List });
    }

    /// Opens the group create/edit form prefilled with fields and optional handle error, for demo scenes.
    pub fn show_form_demo(
        &mut self,
        editing: Option<GroupId>,
        name: &str,
        handle: &str,
        description: &str,
        default_channels: Vec<ChannelId>,
        handle_error: Option<&str>,
    ) {
        let mut form = GroupForm::new(editing, name, handle, description, default_channels);
        form.handle_error = handle_error.map(str::to_owned);
        self.manager = Some(GroupsManager { query: TextEdit::default(), mode: ManagerMode::Form(Box::new(form)) });
    }

    /// Opens the group members editor with preloaded members, for demo scenes and snapshots.
    pub fn show_members_demo(&mut self, group: GroupId, initial: Vec<MemberId>, chosen: Vec<MemberId>) {
        let editor = MembersEditor {
            editor_id: 0,
            group,
            query: TextEdit::default(),
            initial,
            chosen,
            loaded: true,
            loading: false,
            saving: false,
            error: None,
            request: 0,
        };
        self.manager = Some(GroupsManager { query: TextEdit::default(), mode: ManagerMode::Members(Box::new(editor)) });
    }
}

/// Floating card showing one user group's details and members.
#[derive(Clone, Debug)]
pub struct GroupCard {
    /// Group being inspected.
    pub group: GroupId,
    /// Loaded visible member IDs of this group.
    pub members: Vec<MemberId>,
    /// Cursor for loading another page of members, if more exist.
    pub next: Option<String>,
    /// Initial `groups.members` request is in flight.
    pub loading: bool,
    /// Follow-up `groups.members` page request is in flight.
    pub loading_more: bool,
    /// Error from the last failed `groups.members` call.
    pub error: Option<String>,
    /// Generation ID matching the active `groups.members` request.
    request: u64,
}

/// State of the "User groups" modal dialog.
pub struct GroupsManager {
    /// Live search query filtering the groups list.
    pub query: TextEdit,
    /// Active view inside the dialog: list, create/edit form, or member editor.
    pub mode: ManagerMode,
}

/// Active screen inside [`GroupsManager`].
pub enum ManagerMode {
    /// Searchable list of active groups with disabled groups separated below.
    List,
    /// Form to create a new group or edit an existing one.
    Form(Box<GroupForm>),
    /// Checklist to add or remove members of an existing group.
    Members(Box<MembersEditor>),
}

/// State of the create/edit user group form.
pub struct GroupForm {
    /// Unique identifier for this opened form instance, so late save answers never alter another.
    editor_id: u64,
    /// `Some(id)` when editing an existing group, `None` when creating a new one.
    pub editing: Option<GroupId>,
    /// Display name input.
    pub name: TextEdit,
    /// Handle input (without `@`).
    pub handle: TextEdit,
    /// Optional description input.
    pub description: TextEdit,
    /// Filter input for the default public channels picker.
    pub channel_query: TextEdit,
    /// Selected default public channel IDs.
    pub default_channels: Vec<ChannelId>,
    /// Public channels loaded from `channels.browse` for the active search (including unjoined).
    pub browsed_channels: Vec<Channel>,
    /// Pagination cursor for loading another page of `channels.browse` results, if more exist.
    pub channels_next: Option<String>,
    /// Whether the initial page of `channels.browse` for the current query is in flight.
    pub loading_channels: bool,
    /// Whether a follow-up page of `channels.browse` is in flight.
    pub loading_more_channels: bool,
    /// Error from the last failed `channels.browse` request, if any.
    pub channels_load_error: Option<String>,
    /// Inline validation or server error shown next to the Name field.
    pub name_error: Option<String>,
    /// Inline validation or server error shown next to the Handle field.
    pub handle_error: Option<String>,
    /// Inline validation or server error shown next to the Description field.
    pub description_error: Option<String>,
    /// Inline validation or server error shown next to the Default channels picker.
    pub channels_error: Option<String>,
    /// General server error that doesn't belong to one specific field.
    pub error: Option<String>,
    /// Whether `groups.create` or `groups.update` is currently in flight.
    pub busy: bool,
    /// Generation ID matching the active `channels.browse` search.
    browse_request: u64,
}

impl GroupForm {
    /// Creates a new form prefilled with the given group attributes.
    fn new(editing: Option<GroupId>, name: &str, handle: &str, description: &str, default_channels: Vec<ChannelId>) -> Self {
        Self {
            editor_id: 0,
            editing,
            name: TextEdit::new(name),
            handle: TextEdit::new(handle),
            description: TextEdit::new(description),
            channel_query: TextEdit::default(),
            default_channels,
            browsed_channels: Vec::new(),
            channels_next: None,
            loading_channels: false,
            loading_more_channels: false,
            channels_load_error: None,
            name_error: None,
            handle_error: None,
            description_error: None,
            channels_error: None,
            error: None,
            busy: false,
            browse_request: 0,
        }
    }

    /// Clears every field-level and form-level error before submitting.
    fn clear_errors(&mut self) {
        self.name_error = None;
        self.handle_error = None;
        self.description_error = None;
        self.channels_error = None;
        self.error = None;
    }

    /// Places a server error message beside the field it refers to.
    fn apply_server_error(&mut self, error: &ApiError) {
        self.clear_errors();
        let lower = error.message.to_ascii_lowercase();
        if lower.contains("handle")
            || lower.contains("reserved")
            || lower.contains("already a group called")
            || lower.contains("already uses @")
        {
            self.handle_error = Some(error.message.clone());
        } else if lower.contains("group a name") || lower.contains("group name") {
            self.name_error = Some(error.message.clone());
        } else if lower.contains("description") {
            self.description_error = Some(error.message.clone());
        } else if lower.contains("channel") {
            self.channels_error = Some(error.message.clone());
        } else {
            self.error = Some(error.message.clone());
        }
    }
}

/// State of the group members checklist editor.
pub struct MembersEditor {
    /// Unique identifier for this opened editor instance, so late save answers never alter another.
    editor_id: u64,
    /// Group whose members are being changed.
    pub group: GroupId,
    /// Search input filtering workspace members.
    pub query: TextEdit,
    /// Member IDs loaded from the server before local edits.
    pub initial: Vec<MemberId>,
    /// Member IDs currently checked in the editor.
    pub chosen: Vec<MemberId>,
    /// Whether every page of `groups.members` loaded without error; saving stays blocked until true.
    pub loaded: bool,
    /// Whether initial `groups.members` pages are currently in flight.
    pub loading: bool,
    /// Whether `groups.setMembers` is currently in flight.
    pub saving: bool,
    /// Error from loading or saving members.
    pub error: Option<String>,
    /// Generation ID matching the active `groups.members` fetch.
    request: u64,
}

impl App {
    /// Opens the floating group card for `group` and loads its visible members from the server.
    pub fn open_group_card(&mut self, group: GroupId) {
        self.workspace_menu = false;
        self.profile.close_hover_card();
        self.profile.close_self_menu();
        let (request, known, default_channels) = {
            let Some(home) = &mut self.home else { return };
            home.message_menu = None;
            home.emoji_picker = None;
            home.later.schedule_menu = None;
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let request = home.groups.request_id;
            let default_channels = home.store.group(group).map(|g| g.default_channels.clone()).unwrap_or_default();
            let known = home.store.group(group).is_some();
            home.groups.card =
                Some(GroupCard { group, members: Vec::new(), next: None, loading: known, loading_more: false, error: None, request });
            (request, known, default_channels)
        };
        if known {
            self.fetch_card_members(group, request, None);
            self.ensure_default_channel_names(&default_channels);
        }
    }

    /// Closes the floating group card.
    pub fn close_group_card(&mut self) {
        if let Some(home) = &mut self.home {
            home.groups.card = None;
        }
    }

    /// Closes the group card (and any open groups dialog beneath it) and opens `member`'s profile
    /// pane.
    pub fn open_member_from_group_card(&mut self, member: MemberId) {
        if let Some(home) = &mut self.home {
            home.groups.card = None;
            home.groups.manager = None;
        }
        self.open_profile(member);
    }

    /// Opens the "User groups" management dialog on the searchable groups list.
    pub fn open_groups(&mut self) {
        self.workspace_menu = false;
        self.profile.close_hover_card();
        self.profile.close_self_menu();
        let default_channels = {
            let Some(home) = &mut self.home else { return };
            home.message_menu = None;
            home.emoji_picker = None;
            home.later.schedule_menu = None;
            home.attach.drop_hover = None;
            home.groups.card = None;
            let mut query = TextEdit::default();
            query.focused = true;
            home.groups.manager = Some(GroupsManager { query, mode: ManagerMode::List });
            home.store.groups().flat_map(|g| g.default_channels.iter().copied()).collect::<Vec<_>>()
        };
        self.ensure_default_channel_names(&default_channels);
    }

    /// Closes the "User groups" management dialog.
    pub fn close_groups(&mut self) {
        if let Some(home) = &mut self.home {
            home.groups.manager = None;
        }
    }

    /// Steps back from a Form or Members sub-view inside the "User groups" dialog to the list.
    ///
    /// Returns `true` when a sub-view consumed Escape.
    pub(crate) fn close_groups_manager_subview(&mut self, tx: &mut Tx) -> bool {
        let Some(home) = &mut self.home else { return false };
        let Some(manager) = &mut home.groups.manager else { return false };
        if matches!(manager.mode, ManagerMode::List) {
            return false;
        }
        manager.mode = ManagerMode::List;
        tx.focus_when_shown("groups-search", false);
        true
    }

    /// Handles Escape for the modal "User groups" dialog (closing a group card opened over it
    /// first, then stepping back from a sub-view, then closing the dialog).
    ///
    /// Returns `true` when the manager dialog consumed Escape.
    pub(crate) fn close_groups_manager_top(&mut self, tx: &mut Tx) -> bool {
        let Some(home) = &mut self.home else { return false };
        if home.groups.manager.is_none() {
            return false;
        }
        if home.groups.card.take().is_some() {
            return true;
        }
        if self.close_groups_manager_subview(tx) {
            return true;
        }
        if let Some(home) = &mut self.home {
            home.groups.manager = None;
        }
        tx.focus("workspace", false);
        true
    }

    /// Closes a standalone group card opened from a message mention (when the groups dialog is
    /// not open). Returns `true` when a card closed.
    pub(crate) fn close_standalone_group_card(&mut self) -> bool {
        let Some(home) = &mut self.home else { return false };
        home.groups.manager.is_none() && home.groups.card.take().is_some()
    }

    /// Switches the groups manager to the Create Group form.
    pub fn open_create_group(&mut self, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        if !home.store.can_manage_groups() {
            return;
        }
        home.groups.card = None;
        home.groups.request_id = home.groups.request_id.wrapping_add(1);
        let editor_id = home.groups.request_id;
        home.groups.request_id = home.groups.request_id.wrapping_add(1);
        let browse_request = home.groups.request_id;
        let mut form = GroupForm::new(None, "", "", "", Vec::new());
        form.editor_id = editor_id;
        form.loading_channels = true;
        form.browse_request = browse_request;
        let manager = home.groups.manager.get_or_insert_with(|| GroupsManager { query: TextEdit::default(), mode: ManagerMode::List });
        manager.mode = ManagerMode::Form(Box::new(form));
        tx.focus_when_shown("group-form-name", false);
        self.fetch_form_public_channels(browse_request, String::new(), None);
    }

    /// Switches the groups manager to the Edit Group form for `group_id`.
    pub fn open_edit_group(&mut self, group_id: GroupId, tx: &mut Tx) {
        let (browse_request, default_channels) = {
            let Some(home) = &mut self.home else { return };
            if !home.store.can_manage_groups() {
                return;
            }
            let Some(group) = home.store.group(group_id).cloned() else { return };
            if group.disabled {
                return;
            }
            home.groups.card = None;
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let editor_id = home.groups.request_id;
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let browse_request = home.groups.request_id;
            let default_channels = group.default_channels.clone();
            let mut form = GroupForm::new(Some(group.id), &group.name, &group.handle, &group.description, group.default_channels);
            form.editor_id = editor_id;
            form.loading_channels = true;
            form.browse_request = browse_request;
            let manager = home.groups.manager.get_or_insert_with(|| GroupsManager { query: TextEdit::default(), mode: ManagerMode::List });
            manager.mode = ManagerMode::Form(Box::new(form));
            (browse_request, default_channels)
        };
        tx.focus_when_shown("group-form-name", false);
        self.fetch_form_public_channels(browse_request, String::new(), None);
        self.ensure_default_channel_names(&default_channels);
    }

    /// Switches the groups manager to the Members editor for `group_id` and loads current members.
    pub fn open_group_members(&mut self, group_id: GroupId, tx: &mut Tx) {
        let (request, default_channels) = {
            let Some(home) = &mut self.home else { return };
            if !home.store.can_manage_groups() {
                return;
            }
            let Some(group) = home.store.group(group_id) else { return };
            if group.disabled {
                return;
            }
            let default_channels = group.default_channels.clone();
            home.groups.card = None;
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let editor_id = home.groups.request_id;
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let request = home.groups.request_id;
            let editor = MembersEditor {
                editor_id,
                group: group_id,
                query: TextEdit::default(),
                initial: Vec::new(),
                chosen: Vec::new(),
                loaded: false,
                loading: true,
                saving: false,
                error: None,
                request,
            };
            let manager = home.groups.manager.get_or_insert_with(|| GroupsManager { query: TextEdit::default(), mode: ManagerMode::List });
            manager.mode = ManagerMode::Members(Box::new(editor));
            (request, default_channels)
        };
        tx.focus_when_shown("group-members-search", false);
        self.fetch_editor_members(group_id, request, None);
        self.ensure_default_channel_names(&default_channels);
    }

    /// Returns from a form or members sub-view back to the searchable groups list.
    pub fn back_to_groups_list(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
        {
            manager.mode = ManagerMode::List;
            tx.focus_when_shown("groups-search", false);
        }
    }

    /// Fetches one page of members for the open [`GroupCard`].
    fn fetch_card_members(&mut self, group: GroupId, request: u64, after: Option<String>) {
        let append = after.is_some();
        self.backend.call(Members { group, query: String::new(), after }, move |app, answer| {
            app.apply_card_members(request, append, answer);
        });
    }

    /// Loads the next page of members in the open [`GroupCard`].
    pub fn more_card_members(&mut self) {
        let Some(home) = &mut self.home else { return };
        let Some(card) = &mut home.groups.card else { return };
        if card.loading || card.loading_more {
            return;
        }
        let Some(after) = card.next.clone() else { return };
        card.loading_more = true;
        card.error = None;
        let (group, request) = (card.group, card.request);
        self.fetch_card_members(group, request, Some(after));
    }

    /// Retries loading members for the open [`GroupCard`] after an error.
    fn retry_card_members(&mut self) {
        let Some(home) = &mut self.home else { return };
        let Some(card) = &mut home.groups.card else { return };
        home.groups.request_id = home.groups.request_id.wrapping_add(1);
        let request = home.groups.request_id;
        card.request = request;
        card.members.clear();
        card.next = None;
        card.loading = true;
        card.loading_more = false;
        card.error = None;
        let group = card.group;
        self.fetch_card_members(group, request, None);
    }

    /// Folds a `groups.members` response into the open [`GroupCard`].
    fn apply_card_members(&mut self, request: u64, append: bool, answer: Result<MembersOutput, ApiError>) {
        let Some(home) = &mut self.home else { return };
        let Some(card) = &mut home.groups.card else { return };
        if card.request != request {
            return;
        }
        card.loading = false;
        card.loading_more = false;
        match answer {
            Ok(page) => {
                if append {
                    for id in page.members {
                        if !card.members.contains(&id) {
                            card.members.push(id);
                        }
                    }
                } else {
                    card.members = page.members;
                }
                card.next = page.next;
                card.error = None;
            }
            Err(error) => card.error = Some(error.message),
        }
    }

    /// Sends the current channel filter text to `channels.browse` for the open [`GroupForm`].
    pub fn search_form_public_channels(&mut self) {
        let (browse_request, query) = {
            let Some(home) = &mut self.home else { return };
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let browse_request = home.groups.request_id;
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Form(form) = &mut manager.mode else { return };
            form.channels_error = None;
            form.error = None;
            form.browse_request = browse_request;
            form.loading_channels = true;
            form.loading_more_channels = false;
            form.channels_next = None;
            form.channels_load_error = None;
            (browse_request, form.channel_query.text.trim().to_owned())
        };
        self.fetch_form_public_channels(browse_request, query, None);
    }

    /// Loads the next page of `channels.browse` results for the open [`GroupForm`].
    pub fn more_form_public_channels(&mut self) {
        let (browse_request, query, after) = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Form(form) = &mut manager.mode else { return };
            if form.loading_channels || form.loading_more_channels {
                return;
            }
            let Some(after) = form.channels_next.clone() else { return };
            form.loading_more_channels = true;
            form.channels_load_error = None;
            (form.browse_request, form.channel_query.text.trim().to_owned(), after)
        };
        self.fetch_form_public_channels(browse_request, query, Some(after));
    }

    /// Fetches one page of public channels via `channels.browse` for the form's default-channel
    /// picker, ignoring answers that arrive after a newer search started.
    fn fetch_form_public_channels(&mut self, browse_request: u64, query: String, after: Option<String>) {
        let append = after.is_some();
        self.backend.call(Browse { query, after, ..Browse::default() }, move |app, answer| {
            app.apply_form_public_channels(browse_request, append, answer);
        });
    }

    /// Folds a `channels.browse` response into [`GroupForm`] and the shared channel-name cache.
    fn apply_form_public_channels(&mut self, browse_request: u64, append: bool, answer: Result<BrowseOutput, ApiError>) {
        let Some(home) = &mut self.home else { return };
        if let Ok(output) = &answer {
            for entry in &output.channels {
                home.groups.channel_names.insert(entry.channel.id, entry.channel.name.clone());
            }
        }
        let Some(manager) = &mut home.groups.manager else { return };
        let ManagerMode::Form(form) = &mut manager.mode else { return };
        if form.browse_request != browse_request {
            return;
        }
        if append {
            form.loading_more_channels = false;
        } else {
            form.loading_channels = false;
        }
        match answer {
            Ok(output) => {
                let page: Vec<Channel> =
                    output.channels.into_iter().map(|e| e.channel).filter(|c| c.kind == ChannelKind::Public && !c.archived).collect();
                if append {
                    for channel in page {
                        if form.browsed_channels.iter().all(|known| known.id != channel.id) {
                            form.browsed_channels.push(channel);
                        }
                    }
                } else {
                    form.browsed_channels = page;
                }
                form.channels_next = output.next;
                form.channels_load_error = None;
            }
            Err(error) => {
                form.channels_load_error = Some(error.message);
            }
        }
    }

    /// Fetches names via `channels.browse` for any default channel IDs in `channel_ids` that the
    /// current member has not joined and hasn't cached yet.
    fn ensure_default_channel_names(&mut self, channel_ids: &[ChannelId]) {
        let (request, missing) = {
            let Some(home) = &mut self.home else { return };
            let missing: HashSet<ChannelId> =
                channel_ids.iter().copied().filter(|&cid| resolve_channel_name(home, cid).is_none()).collect();
            if missing.is_empty() {
                return;
            }
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let request = home.groups.request_id;
            home.groups.channel_lookup_request = request;
            (request, missing)
        };
        self.fetch_missing_channel_names(missing, request, None);
    }

    /// Walks pages of `channels.browse` until every ID in `missing` is resolved or no pages remain.
    fn fetch_missing_channel_names(&mut self, mut missing: HashSet<ChannelId>, request: u64, after: Option<String>) {
        self.backend.call(Browse { after, ..Browse::default() }, move |app, answer| {
            let next = {
                let Some(home) = &mut app.home else { return };
                let Ok(output) = answer else { return };
                for entry in output.channels {
                    missing.remove(&entry.channel.id);
                    home.groups.channel_names.insert(entry.channel.id, entry.channel.name);
                }
                if home.groups.channel_lookup_request != request || missing.is_empty() { None } else { output.next }
            };
            if let Some(after) = next {
                app.fetch_missing_channel_names(missing, request, Some(after));
            }
        });
    }

    /// Fetches every page of members for the open [`MembersEditor`].
    fn fetch_editor_members(&mut self, group: GroupId, request: u64, after: Option<String>) {
        self.backend.call(Members { group, query: String::new(), after }, move |app, answer| {
            app.apply_editor_members(group, request, answer);
        });
    }

    /// Restarts loading every page of `groups.members` for the open [`MembersEditor`] after an error.
    pub fn retry_editor_members(&mut self) {
        let (group, request) = {
            let Some(home) = &mut self.home else { return };
            home.groups.request_id = home.groups.request_id.wrapping_add(1);
            let request = home.groups.request_id;
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Members(editor) = &mut manager.mode else { return };
            if editor.loading || editor.saving {
                return;
            }
            editor.request = request;
            editor.initial.clear();
            editor.chosen.clear();
            editor.loaded = false;
            editor.loading = true;
            editor.error = None;
            (editor.group, request)
        };
        self.fetch_editor_members(group, request, None);
    }

    /// Appends one page of `groups.members` into [`MembersEditor`] and fetches the next page if present.
    fn apply_editor_members(&mut self, group: GroupId, request: u64, answer: Result<MembersOutput, ApiError>) {
        let next = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Members(editor) = &mut manager.mode else { return };
            if editor.request != request {
                return;
            }
            match answer {
                Ok(page) => {
                    for id in page.members {
                        if !editor.initial.contains(&id) {
                            editor.initial.push(id);
                        }
                        if !editor.chosen.contains(&id) {
                            editor.chosen.push(id);
                        }
                    }
                    if page.next.is_none() {
                        editor.loaded = true;
                        editor.loading = false;
                        editor.error = None;
                    }
                    page.next
                }
                Err(error) => {
                    editor.loaded = false;
                    editor.loading = false;
                    editor.error = Some(error.message);
                    None
                }
            }
        };
        if let Some(after) = next {
            self.fetch_editor_members(group, request, Some(after));
        }
    }

    /// Validates and submits the open create/edit [`GroupForm`].
    pub fn submit_group_form(&mut self) {
        enum Call {
            Create(Create),
            Update(Update),
        }
        let (editor_id, since, call) = {
            let Some(home) = &mut self.home else { return };
            let since = home.store.seq();
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Form(form) = &mut manager.mode else { return };
            if form.busy {
                return;
            }
            form.clear_errors();
            let name = form.name.text.trim().to_owned();
            if name.is_empty() {
                form.name_error = Some("Give the group a name.".into());
            }
            let handle = match normalize_handle(&form.handle.text) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    form.handle_error = Some(error.message);
                    None
                }
            };
            let description = form.description.text.trim().to_owned();
            if form.name_error.is_some() || form.handle_error.is_some() {
                return;
            }
            let Some(handle) = handle else { return };
            form.busy = true;
            let editor_id = form.editor_id;
            let default_channels = form.default_channels.clone();
            let call = match form.editing {
                None => Call::Create(Create { name, handle, description, default_channels, members: Vec::new() }),
                Some(group) => Call::Update(Update {
                    group,
                    name: Some(name),
                    handle: Some(handle),
                    description: Some(description),
                    default_channels: Some(default_channels),
                }),
            };
            (editor_id, since, call)
        };

        match call {
            Call::Create(req) => {
                self.backend.call(req, move |app, answer| app.finish_group_form(editor_id, true, since, answer));
            }
            Call::Update(req) => {
                self.backend.call(req, move |app, answer| app.finish_group_form(editor_id, false, since, answer));
            }
        }
    }

    /// Handles the server answer for `groups.create` or `groups.update`, touching the open form
    /// only when its `editor_id` still matches.
    fn finish_group_form(&mut self, editor_id: u64, created: bool, since: EventSeq, answer: Result<Group, ApiError>) {
        match answer {
            Ok(group) => {
                let handle = group.handle.clone();
                if let Some(home) = &mut self.home {
                    home.store.upsert_group(group, since);
                    if let Some(manager) = &mut home.groups.manager
                        && matches!(&manager.mode, ManagerMode::Form(form) if form.editor_id == editor_id)
                    {
                        manager.mode = ManagerMode::List;
                    }
                }
                let notice = if created { format!("Created @{handle}.") } else { format!("Saved @{handle}.") };
                self.toast(notice);
                self.changed();
            }
            Err(error) => {
                if let Some(home) = &mut self.home
                    && let Some(manager) = &mut home.groups.manager
                    && let ManagerMode::Form(form) = &mut manager.mode
                    && form.editor_id == editor_id
                {
                    form.busy = false;
                    form.apply_server_error(&error);
                }
            }
        }
    }

    /// Saves the checked members in the open [`MembersEditor`] via `groups.setMembers`.
    pub fn save_group_members(&mut self) {
        let (editor_id, since, req) = {
            let Some(home) = &mut self.home else { return };
            let since = home.store.seq();
            let Some(manager) = &mut home.groups.manager else { return };
            let ManagerMode::Members(editor) = &mut manager.mode else { return };
            if !editor.loaded || editor.loading || editor.saving {
                return;
            }
            editor.saving = true;
            editor.error = None;
            (editor.editor_id, since, SetMembers { group: editor.group, members: editor.chosen.clone() })
        };
        let group_id = req.group;
        let saved_members = req.members.clone();
        self.backend.call(req, move |app, answer| {
            app.finish_group_members(editor_id, group_id, saved_members, since, answer);
        });
    }

    /// Handles the server answer for `groups.setMembers`, touching the open editor only when its
    /// `editor_id` still matches.
    fn finish_group_members(
        &mut self,
        editor_id: u64,
        group_id: GroupId,
        saved_members: Vec<MemberId>,
        since: EventSeq,
        answer: Result<Group, ApiError>,
    ) {
        match answer {
            Ok(group) => {
                let handle = group.handle.clone();
                if let Some(home) = &mut self.home {
                    home.store.upsert_group(group, since);
                    if let Some(card) = &mut home.groups.card
                        && card.group == group_id
                    {
                        card.members = saved_members;
                        card.next = None;
                    }
                    if let Some(manager) = &mut home.groups.manager
                        && matches!(&manager.mode, ManagerMode::Members(editor) if editor.editor_id == editor_id)
                    {
                        manager.mode = ManagerMode::List;
                    }
                }
                self.toast(format!("Updated members of @{handle}."));
                self.changed();
            }
            Err(error) => {
                if let Some(home) = &mut self.home
                    && let Some(manager) = &mut home.groups.manager
                    && let ManagerMode::Members(editor) = &mut manager.mode
                    && editor.editor_id == editor_id
                {
                    editor.saving = false;
                    editor.error = Some(error.message);
                }
            }
        }
    }

    /// Optimistically disables or enables `group_id` via `Store::begin_group_disabled`, rolling
    /// back with [`Store::fail_pending`](rivet_client::store::Store::fail_pending) if the server
    /// refuses.
    pub fn set_group_disabled(&mut self, group_id: GroupId, disabled: bool) {
        let pending = {
            let Some(home) = &mut self.home else { return };
            if !home.store.can_manage_groups() {
                return;
            }
            home.store.begin_group_disabled(group_id, disabled)
        };
        let Some(pending) = pending else { return };
        if disabled {
            self.backend.call(Disable { group: group_id }, move |app, answer| {
                app.finish_group_disabled_call(pending, true, answer);
            });
        } else {
            self.backend.call(Enable { group: group_id }, move |app, answer| {
                app.finish_group_disabled_call(pending, false, answer);
            });
        }
    }

    /// Settles or rolls back an optimistic disable/enable request.
    fn finish_group_disabled_call(&mut self, pending: rivet_client::store::PendingId, disabled: bool, answer: Result<Group, ApiError>) {
        match answer {
            Ok(group) => {
                let handle = group.handle.clone();
                if let Some(home) = &mut self.home {
                    home.store.finish_group_disabled(pending, group);
                }
                let notice = if disabled { format!("Disabled @{handle}.") } else { format!("Enabled @{handle}.") };
                self.toast(notice);
                self.changed();
            }
            Err(error) => {
                if let Some(home) = &mut self.home {
                    home.store.fail_pending(pending);
                }
                self.toast_error(error.message);
            }
        }
    }

    /// Mutable access to the groups manager search field.
    fn groups_search_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
        {
            return &mut manager.query;
        }
        &mut self.stray
    }

    /// Mutable access to a field inside the active [`GroupForm`].
    fn group_form_mut(&mut self, field: FormField) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
            && let ManagerMode::Form(form) = &mut manager.mode
        {
            return match field {
                FormField::Name => &mut form.name,
                FormField::Handle => &mut form.handle,
                FormField::Description => &mut form.description,
                FormField::ChannelQuery => &mut form.channel_query,
            };
        }
        &mut self.stray
    }

    /// Clears the inline error on `field` as soon as the user edits it.
    fn clear_form_field_error(&mut self, field: FormField) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
            && let ManagerMode::Form(form) = &mut manager.mode
        {
            match field {
                FormField::Name => form.name_error = None,
                FormField::Handle => form.handle_error = None,
                FormField::Description => form.description_error = None,
                FormField::ChannelQuery => form.channels_error = None,
            }
            form.error = None;
        }
    }

    /// Toggles `channel` in the active [`GroupForm`]'s default channels list.
    fn toggle_form_channel(&mut self, channel: ChannelId) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
            && let ManagerMode::Form(form) = &mut manager.mode
        {
            form.channels_error = None;
            match form.default_channels.iter().position(|&id| id == channel) {
                Some(idx) => {
                    form.default_channels.remove(idx);
                }
                None => form.default_channels.push(channel),
            }
        }
    }

    /// Mutable access to the member picker search field.
    fn members_search_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
            && let ManagerMode::Members(editor) = &mut manager.mode
        {
            return &mut editor.query;
        }
        &mut self.stray
    }

    /// Toggles `member` in the active [`MembersEditor`]'s checked member list.
    fn toggle_editor_member(&mut self, member: MemberId) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.groups.manager
            && let ManagerMode::Members(editor) = &mut manager.mode
        {
            editor.error = None;
            match editor.chosen.iter().position(|&id| id == member) {
                Some(idx) => {
                    editor.chosen.remove(idx);
                }
                None => editor.chosen.push(member),
            }
        }
    }
}

/// Identifies one editable text field inside [`GroupForm`].
#[derive(Clone, Copy)]
enum FormField {
    /// Display name field.
    Name,
    /// Mention handle field.
    Handle,
    /// Optional description field.
    Description,
    /// Default-channel filter field.
    ChannelQuery,
}

/// Draws a standalone group card opened from a message mention (when the groups management dialog
/// is not open), layered alongside member hover cards below modal dialogs.
pub fn standalone_card_view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    if home.groups.manager.is_none()
        && let Some(card) = &home.groups.card
    {
        card_dialog(app, home, card, ui);
    }
}

/// Draws the workspace "User groups" management dialog, plus any group card opened from inside
/// it on top of the dialog.
pub fn manager_view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    if let Some(manager) = &home.groups.manager {
        manager_dialog(app, home, manager, ui);
        if let Some(card) = &home.groups.card {
            card_dialog(app, home, card, ui);
        }
    }
}

/// Formats a singular or plural member count string (such as `"1 member"` or `"3 members"`).
fn member_count_text(count: i64) -> String {
    if count == 1 { "1 member".to_owned() } else { format!("{count} members") }
}

/// Resolves `channel`'s name from joined channels in [`Home::store`] or the cached
/// `channels.browse` lookup table for unjoined public channels.
fn resolve_channel_name(home: &Home, channel: ChannelId) -> Option<&str> {
    home.store
        .channel(channel)
        .map(|entry| entry.channel.name.as_str())
        .or_else(|| home.groups.channel_names.get(&channel).map(String::as_str))
}

/// Builds the pre-save default-channel auto-join notice shown in the members editor for `group`,
/// including names of public default channels the manager has not joined yet.
#[must_use]
pub fn default_channels_notice_text(home: &Home, group: &Group) -> Option<String> {
    if group.default_channels.is_empty() {
        return None;
    }
    let mut names = Vec::new();
    let mut unknown = 0usize;
    for &cid in &group.default_channels {
        match resolve_channel_name(home, cid) {
            Some(name) => names.push(name.to_owned()),
            None => unknown += 1,
        }
    }
    let copy = if names.is_empty() {
        "Adding a member also joins them to this group's default channels. Guests aren't added to channels, and removing someone leaves them in those channels.".to_owned()
    } else if unknown > 0 {
        let suffix = if unknown == 1 { "1 other default channel".to_owned() } else { format!("{unknown} other default channels") };
        format!(
            "Adding a member also joins them to {} and {suffix}. Guests aren't added to channels, and removing someone leaves them in those channels.",
            join_channel_names(&names)
        )
    } else {
        format!(
            "Adding a member also joins them to {}. Guests aren't added to channels, and removing someone leaves them in those channels.",
            join_channel_names(&names)
        )
    };
    Some(copy)
}

/// Formats a list of channel names as `"#a"`, `"#a and #b"`, or `"#a, #b and #c"`.
fn join_channel_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => format!("#{a}"),
        [a, b] => format!("#{a} and #{b}"),
        [rest @ .., last] => {
            let head = rest.iter().map(|name| format!("#{name}")).collect::<Vec<_>>().join(", ");
            format!("{head} and #{last}")
        }
    }
}

/// Draws a small pill badge (such as `"Disabled"` or `"You're in this group"`).
fn pill_badge(k: &Kit, label: &str, fill: rune::Color, ink: rune::Color) -> El {
    row()
        .px(8.0)
        .py(2.0)
        .radius(999.0)
        .fill(fill)
        .center_y()
        .child(text(label.to_owned()).font(k.text(TextStyle::new(11.5, 600.0))).color(ink))
}

/// Draws the floating group card dialog.
fn card_dialog(app: &App, home: &Home, card: &GroupCard, ui: &mut Ui<'_>) {
    let k = ui.k;
    let width = (ui.width - 32.0).min(CARD_WIDTH);
    let can_manage = home.store.can_manage_groups();

    let Some(group) = home.store.group(card.group) else {
        let body = col()
            .w_full()
            .px(20.0)
            .pb(8.0)
            .gap(8.0)
            .child(text("This user group isn't available in this workspace.").font(k.ty.ui).color(k.c.text_muted).wrap());
        Dialog::new("group-card", "Unknown group")
            .width(width)
            .fit()
            .open(true)
            .on_close(|s: &mut App| s.close_group_card())
            .child(body)
            .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App| s.close_group_card()).key("group-card-close")))
            .build(k, &mut ui.layer);
        return;
    };

    let group_id = group.id;
    let me = home.store.me().id;
    let is_member = card.members.contains(&me);
    let membership_known = !card.loading && (is_member || card.next.is_none());

    let icon_box = row()
        .size(k.text_size(36.0), k.text_size(36.0))
        .radius(k.radius.md)
        .center()
        .fill(if group.disabled { k.c.layer_02 } else { k.c.text_accent.alpha(0.14) })
        .a11y_hidden()
        .child(icon(&icons::USERS, k.text_size(18.0)).color(if group.disabled { k.c.icon_muted } else { k.c.text_accent }));

    let mut badges = row().gap(6.0).flex_wrap().center_y();
    if group.disabled {
        badges = badges.child(pill_badge(k, "Disabled", k.c.danger.bg, k.c.danger.fg));
    }
    if membership_known {
        if is_member {
            badges = badges.child(pill_badge(k, "You're in this group", theme::tokens(k).mention, k.c.text_accent));
        } else {
            badges = badges.child(pill_badge(k, "Not a member", k.c.layer_02, k.c.text_muted));
        }
    }

    let identity = row().w_full().gap(12.0).items_start().child(icon_box).child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(text(group.name.clone()).font(k.ty.body_medium).color(k.c.text_base).wrap())
            .child(
                text(format!("@{} · {}", group.handle, member_count_text(group.member_count)))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .truncate(),
            )
            .children((group.disabled || membership_known).then_some(row().pt(2.0).child(badges))),
    );

    let mut content = col().w_full().px(20.0).gap(12.0).child(identity);

    if group.disabled {
        let mut banner = row()
            .key("group-card-disabled-notice")
            .w_full()
            .px(12.0)
            .py(10.0)
            .gap(10.0)
            .items_start()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .role("status")
            .child(icon(&icons::INFO, k.text_size(15.0)).color(k.c.icon_muted).a11y_hidden())
            .child(
                text("This group is disabled. Its members aren't notified when it's mentioned.")
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .wrap()
                    .grow(1.0)
                    .min_w(0.0),
            );
        if can_manage {
            banner = banner.child(
                Button::new("Enable")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.set_group_disabled(group_id, false))
                    .build(k)
                    .key("group-card-enable"),
            );
        }
        content = content.child(banner);
    }

    if !group.description.is_empty() {
        content = content.child(text(group.description.clone()).font(k.ty.ui).color(k.c.text_base).wrap());
    }

    let channel_chips: Vec<(ChannelId, String)> =
        group.default_channels.iter().filter_map(|&cid| resolve_channel_name(home, cid).map(|name| (cid, name.to_owned()))).collect();
    if !channel_chips.is_empty() {
        let chips = channel_chips.into_iter().fold(row().w_full().gap(6.0).flex_wrap(), |wrap, (cid, name)| {
            wrap.child(
                row()
                    .key(format!("group-card-channel-{cid}"))
                    .px(8.0)
                    .py(3.0)
                    .gap(4.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .hover_fill(k.c.hover)
                    .role("button")
                    .label(format!("Open #{name}"))
                    .focusable(true)
                    .press_on_return()
                    .on_press(move |s: &mut App| {
                        s.close_group_card();
                        s.close_groups();
                        s.open_channel(cid);
                    })
                    .child(icon(&icons::HASH, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text(name).font(k.ty.text_small_medium).color(k.c.text_base)),
            )
        });
        content = content
            .child(col().w_full().gap(6.0).child(text("Default channels").font(k.ty.text_small_medium).color(k.c.text_muted)).child(chips));
    }

    content = content.child(settings::divider(k));

    let members_heading = row()
        .w_full()
        .center_y()
        .child(text(format!("Members ({})", group.member_count)).font(k.ty.text_small_medium).color(k.c.text_muted));

    let list_h = (ui.height - 360.0).clamp(110.0, 200.0);
    let members_body = if card.loading && card.members.is_empty() {
        col().w_full().h(list_h).center().child(widgets::busy(k, "Loading members…"))
    } else if let Some(error) = &card.error
        && card.members.is_empty()
    {
        col()
            .w_full()
            .py(12.0)
            .gap(8.0)
            .child(widgets::problem(k, error))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_card_members()).key("group-card-retry"))
    } else if card.members.is_empty() {
        col().w_full().py(12.0).child(text("No members in this group yet.").font(k.ty.text_small).color(k.c.text_muted))
    } else {
        let mut rows = col().w_full().gap(2.0).role("list").label(format!("Members of {}", group.name)).focus_group();
        for &member_id in &card.members {
            let member = home.store.member(member_id);
            let display_name = home.member_name(member_id).to_owned();
            let is_me = member_id == me;
            let active = home.store.is_active(member_id);
            let detail = member
                .map(|m| {
                    let full = Some(m.full_name.as_str()).filter(|f| *f != m.display_name);
                    [full, Some(m.title.as_str())].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
                })
                .unwrap_or_default();
            let avatar_size = k.text_size(26.0).min(34.0);
            let face = match member {
                Some(m) => avatar::member(k, m, avatar_size),
                None => avatar::tile(k, member_id.0, &display_name, avatar_size),
            };
            let is_bot = member.is_some_and(|m| m.bot);
            let leading = row().size(avatar_size, avatar_size).center().child(face).children((!is_bot).then(|| {
                el().pin(None, None, Some(-2.0), Some(-2.0))
                    .padding(1.5)
                    .radius(6.0)
                    .fill(theme::tokens(k).raised)
                    .child(avatar::presence(k, active))
            }));
            let shown_name = if is_me { format!("{display_name} (you)") } else { display_name.clone() };
            let name_row = row()
                .gap(6.0)
                .center_y()
                .min_w(0.0)
                .child(text(shown_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .children(is_bot.then(|| widgets::app_badge(k)))
                .children(
                    member.filter(|m| !m.bot).and_then(|m| m.active_status(app.now)).and_then(|s| emoji::status_badge(k, home, s, 13.0)),
                );
            let a11y_label = match (is_bot, detail.is_empty()) {
                (true, true) => format!("View {shown_name}'s profile, App"),
                (true, false) => format!("View {shown_name}'s profile, App, {detail}"),
                (false, true) => format!("View {shown_name}'s profile"),
                (false, false) => format!("View {shown_name}'s profile, {detail}"),
            };
            rows =
                rows.child(
                    row()
                        .key(format!("group-card-member-{member_id}"))
                        .w_full()
                        .px(8.0)
                        .py(5.0)
                        .gap(10.0)
                        .center_y()
                        .radius(k.radius.md)
                        .hover_fill(k.c.hover)
                        .role("button")
                        .label(a11y_label)
                        .focusable(true)
                        .press_on_return()
                        .on_press(move |s: &mut App| s.open_member_from_group_card(member_id))
                        .child(leading)
                        .child(
                            col().grow(1.0).min_w(0.0).child(name_row).children(
                                (!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                            ),
                        ),
                );
        }
        if card.loading_more {
            rows = rows.child(row().w_full().py(8.0).center().child(widgets::busy(k, "Loading more…")));
        } else if let Some(error) = &card.error {
            rows = rows.child(row().w_full().py(6.0).child(widgets::problem(k, error)));
        } else if card.next.is_some() {
            rows = rows.child(row().w_full().pt(6.0).center().child(
                widgets::secondary(k, "Show more", |s: &mut App| s.more_card_members()).key("group-card-more").focus_group_item(false),
            ));
        }
        el().w_full().h(list_h).child(widgets::scroll(k, "group-card-members", rows))
    };

    content = content.child(members_heading).child(members_body);

    let close_btn = widgets::quiet(k, "Close", |s: &mut App| s.close_group_card()).key("group-card-close");
    let footer_actions = if can_manage && !group.disabled {
        row()
            .gap(8.0)
            .flex_wrap()
            .child(
                widgets::secondary(k, "Members", move |s: &mut App, tx: &mut Tx| s.open_group_members(group_id, tx))
                    .key("group-card-edit-members"),
            )
            .child(widgets::primary(k, "Edit", move |s: &mut App, tx: &mut Tx| s.open_edit_group(group_id, tx)).key("group-card-edit"))
    } else if can_manage {
        widgets::secondary(k, "Manage groups", |s: &mut App| s.open_groups()).key("group-card-manage")
    } else {
        el()
    };

    Dialog::new("group-card", "User group")
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_group_card())
        .child(content)
        .child(settings::divider(k))
        .child(dialogs::footer(close_btn, footer_actions))
        .build(k, &mut ui.layer);
}

/// Draws the workspace "User groups" modal dialog (list, form, or member editor).
fn manager_dialog(app: &App, home: &Home, manager: &GroupsManager, ui: &mut Ui<'_>) {
    let k = ui.k;
    let width = (ui.width - 32.0).min(MANAGER_WIDTH);
    let height = (ui.height - 48.0).clamp(380.0, 620.0);

    let (title, body) = match &manager.mode {
        ManagerMode::List => ("User groups".to_owned(), list_view(home, manager, ui)),
        ManagerMode::Form(form) => {
            let title = match form.editing.and_then(|id| home.store.group(id)) {
                Some(group) => format!("Edit @{}", group.handle),
                None => "New user group".to_owned(),
            };
            (title, form_view(home, form, ui))
        }
        ManagerMode::Members(editor) => {
            let title = match home.store.group(editor.group) {
                Some(group) => format!("Members of @{}", group.handle),
                None => "Group members".to_owned(),
            };
            (title, members_view(app, home, editor, ui))
        }
    };

    Dialog::new("groups-dialog", title)
        .width(width)
        .height(height)
        .open(true)
        .focus_return("workspace")
        .on_key(|s: &mut App, ev: &rune::KeyEvent, tx: &mut Tx| ev.key == Key::Escape && s.close_groups_manager_subview(tx))
        .on_close(|s: &mut App| s.close_groups())
        .child(body)
        .build(k, &mut ui.layer);
}

/// Draws the searchable list of active and disabled user groups.
fn list_view(home: &Home, manager: &GroupsManager, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let can_manage = home.store.can_manage_groups();
    let query = manager.query.text.trim().to_ascii_lowercase();

    let mut active: Vec<&Group> = Vec::new();
    let mut disabled: Vec<&Group> = Vec::new();
    for group in home.store.groups() {
        let matches = query.is_empty()
            || group.name.to_ascii_lowercase().contains(&query)
            || group.handle.to_ascii_lowercase().contains(&query)
            || group.description.to_ascii_lowercase().contains(&query);
        if !matches {
            continue;
        }
        if group.disabled {
            disabled.push(group);
        } else {
            active.push(group);
        }
    }
    active.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.id.cmp(&b.id)));
    disabled.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.id.cmp(&b.id)));

    let first_key = active.first().or_else(|| disabled.first()).map(|g| format!("group-row-{}", g.id));
    let search = TextInput::new(&manager.query)
        .label("Search user groups")
        .placeholder("Search by name, handle, or description")
        .width(None)
        .on_edit(|s: &mut App| s.groups_search_mut())
        .build(k)
        .key("groups-search")
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == Key::Down
                && event.mods == Mods::default()
                && let Some(target) = &first_key
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });

    let total_groups = home.store.groups().len();
    let top_bar = (total_groups > 0).then(|| {
        let mut bar = row().w_full().px(20.0).pb(12.0).gap(10.0).center_y().flex_wrap().child(search.grow(1.0).min_w(180.0));
        if can_manage {
            bar = bar.child(widgets::primary(k, "New group", |s: &mut App, tx: &mut Tx| s.open_create_group(tx)).key("groups-new"));
        }
        bar
    });

    let readonly_banner = (!can_manage).then(|| {
        let note = if home.store.me().role == Role::Guest {
            "Guests can view user groups, but can't create or change them."
        } else {
            match home.store.settings().manage_groups {
                WhoCan::Members => "You can view user groups in this workspace.",
                WhoCan::Admins => "Only workspace admins can create or change user groups.",
                WhoCan::Owners => "Only workspace owners can create or change user groups.",
            }
        };
        row().key("groups-readonly-note").w_full().px(20.0).pb(10.0).child(
            row()
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .role("status")
                .child(icon(&icons::INFO, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(note).font(k.ty.text_small).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0)),
        )
    });

    let list_body = if total_groups == 0 {
        let detail = if can_manage {
            "Create a group like @design to mention a team and add new members to their default channels."
        } else {
            "User groups created by workspace admins will appear here."
        };
        let action = can_manage.then(|| {
            widgets::primary(k, "Create user group", |s: &mut App, tx: &mut Tx| s.open_create_group(tx)).key("groups-empty-create")
        });
        widgets::empty(k, &icons::USERS, "No user groups yet", detail, action)
    } else if active.is_empty() && disabled.is_empty() {
        widgets::empty(k, &icons::SEARCH, "No groups match", "Try another name, handle, or description.", None)
    } else {
        let mut sections = col().w_full().px(16.0).pb(16.0).gap(12.0);
        if !active.is_empty() {
            let mut active_list = col().w_full().gap(4.0).role("list").label("Active user groups").focus_group();
            for group in &active {
                active_list = active_list.child(group_list_row(home, group, can_manage, ui));
            }
            sections = sections.child(active_list);
        }
        if !disabled.is_empty() {
            if !active.is_empty() {
                sections = sections.child(settings::divider(k));
            }
            let heading = row()
                .key("groups-disabled-heading")
                .w_full()
                .px(6.0)
                .center_y()
                .gap(8.0)
                .child(text(format!("Disabled ({})", disabled.len())).font(k.ty.text_small_medium).color(k.c.text_muted))
                .child(
                    text("Can't be mentioned until enabled again")
                        .font(k.ty.text_small)
                        .color(k.c.text_faint)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                );
            let mut disabled_list = col().w_full().gap(4.0).role("list").label("Disabled user groups").focus_group();
            for group in &disabled {
                disabled_list = disabled_list.child(group_list_row(home, group, can_manage, ui));
            }
            sections = sections.child(col().w_full().gap(6.0).child(heading).child(disabled_list));
        }
        widgets::scroll(k, "groups-list-scroll", sections)
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .children(top_bar)
        .children(readonly_banner)
        .child(el().w_full().grow(1.0).min_h(0.0).child(list_body))
        .child(settings::divider(k))
        .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App| s.close_groups()).key("groups-close")))
}

/// Draws one row in the active or disabled section of [`list_view`].
fn group_list_row(home: &Home, group: &Group, can_manage: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = group.id;
    let disabled = group.disabled;

    let channel_names: Vec<String> =
        group.default_channels.iter().filter_map(|&cid| resolve_channel_name(home, cid).map(str::to_owned)).collect();
    let mut meta_parts = vec![format!("@{}", group.handle), member_count_text(group.member_count)];
    if !channel_names.is_empty() {
        meta_parts.push(join_channel_names(&channel_names));
    }
    let meta = meta_parts.join(" · ");

    let icon_box = row()
        .size(k.text_size(32.0), k.text_size(32.0))
        .radius(k.radius.md)
        .center()
        .fill(if disabled { k.c.layer_02 } else { k.c.text_accent.alpha(0.12) })
        .a11y_hidden()
        .child(icon(&icons::USERS, k.text_size(16.0)).color(if disabled { k.c.icon_muted } else { k.c.text_accent }));

    let mut title_row = row().gap(8.0).center_y().flex_wrap().child(
        text(group.name.clone()).font(k.ty.ui_medium).color(if disabled { k.c.text_muted } else { k.c.text_base }).truncate().min_w(0.0),
    );
    if disabled {
        title_row = title_row.child(pill_badge(k, "Disabled", k.c.layer_02, k.c.text_muted));
    }

    let info = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(title_row)
        .child(text(meta).font(k.ty.text_small).color(k.c.text_muted).truncate())
        .children(
            (!group.description.is_empty()).then(|| text(group.description.clone()).font(k.ty.text_small).color(k.c.text_faint).truncate()),
        );

    let inspect = row()
        .key(format!("group-row-{id}"))
        .grow(1.0)
        .min_w(0.0)
        .gap(12.0)
        .center_y()
        .px(4.0)
        .py(2.0)
        .radius(k.radius.sm)
        .role("listitem")
        .label(format!("{}, @{}{}", group.name, group.handle, if disabled { ", disabled" } else { "" }))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App| s.open_group_card(id))
        .child(icon_box)
        .child(info);

    let mut container = row()
        .w_full()
        .px(8.0)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .border(1.0, k.c.border_weak)
        .fill(if disabled { k.c.layer_01 } else { rune::Color::TRANSPARENT })
        .hover_fill(k.c.hover)
        .child(inspect);

    if can_manage {
        let mut actions = row().gap(4.0).center_y().flex_wrap();
        if disabled {
            actions = actions.child(
                Button::new("Enable")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.set_group_disabled(id, false))
                    .build(k)
                    .key(format!("group-enable-{id}"))
                    .focus_group_item(false),
            );
        } else {
            actions = actions
                .child(
                    Button::new("Members")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App, tx: &mut Tx| s.open_group_members(id, tx))
                        .build(k)
                        .key(format!("group-members-{id}"))
                        .focus_group_item(false),
                )
                .child(
                    Button::new("Edit")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App, tx: &mut Tx| s.open_edit_group(id, tx))
                        .build(k)
                        .key(format!("group-edit-{id}"))
                        .focus_group_item(false),
                )
                .child(
                    Button::new("Disable")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App| s.set_group_disabled(id, true))
                        .build(k)
                        .key(format!("group-disable-{id}"))
                        .focus_group_item(false),
                );
        }
        container = container.child(actions);
    }

    container
}

/// Draws a flush-aligned "Back to groups" button with a left arrow icon.
fn back_to_list_bar(k: &Kit) -> El {
    row().w_full().px(14.0).pb(8.0).center_y().child(
        row()
            .key("groups-back")
            .px(6.0)
            .py(4.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .role("button")
            .label("Back to groups")
            .focusable(true)
            .press_on_return()
            .on_press(|s: &mut App, tx: &mut Tx| s.back_to_groups_list(tx))
            .child(icon(&icons::ARROW_LEFT, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text("Back to groups").font(k.ty.text_small_medium).color(k.c.text_muted)),
    )
}

/// Draws the create/edit user group form with per-field errors and default public channel picker.
fn form_view(home: &Home, form: &GroupForm, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let submit = |s: &mut App, _: &mut Tx| s.submit_group_form();

    let back_bar = back_to_list_bar(k);

    let name_field = labelled_field(
        k,
        "Name",
        TextInput::new(&form.name)
            .label("Group name")
            .placeholder("Design")
            .width(None)
            .on_edit(|s: &mut App| s.group_form_mut(FormField::Name))
            .on_change(|s: &mut App, _| s.clear_form_field_error(FormField::Name))
            .on_submit(submit)
            .build(k)
            .key("group-form-name"),
        None,
        form.name_error.as_deref(),
        "group-form-name-error",
    );

    let handle_field = labelled_field(
        k,
        "Handle",
        TextInput::new(&form.handle)
            .label("Group handle")
            .placeholder("design")
            .width(None)
            .on_edit(|s: &mut App| s.group_form_mut(FormField::Handle))
            .on_change(|s: &mut App, _| s.clear_form_field_error(FormField::Handle))
            .on_submit(submit)
            .build(k)
            .key("group-form-handle"),
        Some("People type @handle to mention this group. Lowercase letters, numbers, hyphens, underscores and dots."),
        form.handle_error.as_deref(),
        "group-form-handle-error",
    );

    let description_field = labelled_field(
        k,
        "Description",
        TextInput::new(&form.description)
            .label("Group description")
            .placeholder("What this group works on (optional)")
            .width(None)
            .on_edit(|s: &mut App| s.group_form_mut(FormField::Description))
            .on_change(|s: &mut App, _| s.clear_form_field_error(FormField::Description))
            .on_submit(submit)
            .build(k)
            .key("group-form-description"),
        None,
        form.description_error.as_deref(),
        "group-form-description-error",
    );

    // Combine joined public channels from `Store` with any additional public channels from `channels.browse`.
    let mut public_channels: Vec<Channel> = Vec::new();
    let mut seen = HashSet::new();
    for entry in home.store.channels() {
        if entry.channel.kind == ChannelKind::Public && !entry.channel.archived && seen.insert(entry.channel.id) {
            public_channels.push(entry.channel.clone());
        }
    }
    for ch in &form.browsed_channels {
        if ch.kind == ChannelKind::Public && !ch.archived && seen.insert(ch.id) {
            public_channels.push(ch.clone());
        }
    }
    public_channels.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let channel_query = form.channel_query.text.trim().to_ascii_lowercase();
    let filtered_channels: Vec<&Channel> = public_channels
        .iter()
        .filter(|ch| {
            channel_query.is_empty()
                || ch.name.to_ascii_lowercase().contains(&channel_query)
                || ch.purpose.to_ascii_lowercase().contains(&channel_query)
        })
        .collect();

    let channel_search = TextInput::new(&form.channel_query)
        .label("Filter default channels")
        .placeholder("Filter public channels")
        .width(None)
        .on_edit(|s: &mut App| s.group_form_mut(FormField::ChannelQuery))
        .on_change(|s: &mut App, _| s.search_form_public_channels())
        .build(k)
        .key("group-form-channel-search");

    let channel_list = if form.loading_channels && filtered_channels.is_empty() {
        row().w_full().px(10.0).py(12.0).center().child(widgets::busy(k, "Loading public channels…"))
    } else if filtered_channels.is_empty()
        && let Some(err) = &form.channels_load_error
    {
        col()
            .w_full()
            .px(10.0)
            .py(10.0)
            .gap(8.0)
            .child(widgets::problem(k, err))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.search_form_public_channels()).key("group-form-channels-retry"))
    } else if filtered_channels.is_empty() {
        row().w_full().px(10.0).py(10.0).child(text("No matching public channels.").font(k.ty.text_small).color(k.c.text_muted))
    } else {
        let mut rows = col().w_full().gap(1.0).padding(4.0).role("list").label("Default public channels").focus_group();
        for ch in &filtered_channels {
            let cid = ch.id;
            let chosen = form.default_channels.contains(&cid);
            let mark_size = k.text_size(15.0).min(20.0);
            let mark =
                if chosen { icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden() } else { el().size(mark_size, mark_size) };
            rows = rows.child(
                row()
                    .key(format!("group-form-channel-{cid}"))
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .hover_fill(k.c.hover)
                    .role("checkbox")
                    .label(format!("#{}", ch.name))
                    .checked(chosen)
                    .focusable(true)
                    .press_on_return()
                    .on_press(move |s: &mut App| s.toggle_form_channel(cid))
                    .child(icon(&icons::HASH, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(
                        text(ch.name.clone())
                            .font(if chosen { k.ty.ui_medium } else { k.ty.ui })
                            .color(k.c.text_base)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(mark),
            );
        }
        el().w_full().h(132.0).child(widgets::scroll(k, "group-form-channels-scroll", rows))
    };

    let selected_note = if form.default_channels.is_empty() {
        "Default channels".to_owned()
    } else {
        format!("Default channels ({} selected)", form.default_channels.len())
    };
    let channel_pager = if form.loading_more_channels {
        Some(widgets::busy(k, "Loading more…"))
    } else if form.channels_load_error.is_some() && !filtered_channels.is_empty() {
        Some(
            Button::new("Try again")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.more_form_public_channels())
                .build(k)
                .key("group-form-channels-retry"),
        )
    } else if form.channels_next.is_some() {
        Some(
            Button::new("Show more")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.more_form_public_channels())
                .build(k)
                .key("group-form-channels-more"),
        )
    } else {
        None
    };
    let channels_header = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(text(selected_note).font(k.ty.text_small_medium).color(k.c.text_base).grow(1.0).min_w(0.0))
        .children(channel_pager);
    let mut channels_block = col()
        .w_full()
        .gap(6.0)
        .child(channels_header)
        .child(
            text("Full members added to this group join these public channels automatically. Guests are never added to channels.")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(channel_search)
        .child(el().w_full().radius(k.radius.md).border(1.0, k.c.border_weak).fill(k.c.layer_01).child(channel_list));
    if !filtered_channels.is_empty()
        && let Some(err) = &form.channels_load_error
    {
        channels_block = channels_block.child(widgets::problem(k, err));
    }
    if let Some(error) = &form.channels_error {
        channels_block = channels_block.child(el().key("group-form-channels-error").w_full().child(widgets::problem(k, error)));
    }

    let mut fields =
        col().w_full().px(20.0).pb(16.0).gap(14.0).child(name_field).child(handle_field).child(description_field).child(channels_block);
    if let Some(error) = &form.error {
        fields = fields.child(el().key("group-form-error").w_full().child(widgets::problem(k, error)));
    }

    let is_edit = form.editing.is_some();
    let act = if form.busy {
        widgets::busy(k, if is_edit { "Saving…" } else { "Creating…" })
    } else {
        widgets::primary(k, if is_edit { "Save changes" } else { "Create group" }, |s: &mut App| s.submit_group_form())
            .key("group-form-submit")
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(back_bar)
        .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::scroll(k, "group-form-scroll", fields)))
        .child(settings::divider(k))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.back_to_groups_list(tx)).key("group-form-cancel"),
            act,
        ))
}

/// Stacks a field label, control, optional helper text, and optional inline field error.
fn labelled_field(k: &Kit, label: &str, control: El, help: Option<&str>, error: Option<&str>, error_key: &'static str) -> El {
    let mut stack = col().w_full().gap(5.0).child(text(label.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base)).child(control);
    if let Some(help) = help {
        stack = stack.child(text(help.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap());
    }
    if let Some(error) = error {
        stack = stack.child(el().key(error_key).w_full().child(widgets::problem(k, error)));
    }
    stack
}

/// Draws the group member editor with search, checkboxes, and a clear pre-save default-channels notice.
fn members_view(app: &App, home: &Home, editor: &MembersEditor, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let group = home.store.group(editor.group);

    let back_bar = back_to_list_bar(k);

    // Always explain default-channel auto-join clearly BEFORE the person clicks Save.
    let default_channel_notice = group.and_then(|g| default_channels_notice_text(home, g)).map(|copy| {
        row().key("group-members-default-channels-note").w_full().px(20.0).pb(10.0).child(
            row()
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(10.0)
                .items_start()
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .role("status")
                .label(copy.clone())
                .child(icon(&icons::INFO, k.text_size(15.0)).color(k.c.text_accent).a11y_hidden())
                .child(text(copy).font(k.ty.text_small).color(k.c.text_base).wrap().grow(1.0).min_w(0.0)),
        )
    });

    let query = editor.query.text.trim().to_ascii_lowercase();
    let mut candidates: Vec<_> = home
        .store
        .members()
        .filter(|m| !m.deactivated)
        .filter(|m| {
            query.is_empty()
                || m.display_name.to_ascii_lowercase().contains(&query)
                || m.full_name.to_ascii_lowercase().contains(&query)
                || m.title.to_ascii_lowercase().contains(&query)
        })
        .collect();
    candidates.sort_by_cached_key(|m| (!editor.chosen.contains(&m.id), m.display_name.to_ascii_lowercase(), m.id));

    let first_member = candidates.first().map(|m| format!("group-member-pick-{}", m.id));
    let search = TextInput::new(&editor.query)
        .label("Search people")
        .placeholder("Search by name or title")
        .width(None)
        .on_edit(|s: &mut App| s.members_search_mut())
        .build(k)
        .key("group-members-search")
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == Key::Down
                && event.mods == Mods::default()
                && let Some(target) = &first_member
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });

    let added_count = editor.chosen.iter().filter(|id| !editor.initial.contains(id)).count();
    let removed_count = editor.initial.iter().filter(|id| !editor.chosen.contains(id)).count();
    let mut summary = format!("{} selected", editor.chosen.len());
    if added_count > 0 {
        summary.push_str(&format!(" · +{added_count} added"));
    }
    if removed_count > 0 {
        summary.push_str(&format!(" · -{removed_count} removed"));
    }

    let list_body = if editor.loading {
        col().w_full().h_full().center().child(widgets::busy(k, "Loading current members…"))
    } else if !editor.loaded {
        let reason = editor.error.as_deref().unwrap_or("Couldn't load the full member list.");
        col()
            .w_full()
            .h_full()
            .px(20.0)
            .center()
            .gap(10.0)
            .child(el().key("group-members-load-error").child(widgets::problem(k, reason)))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_editor_members()).key("group-members-retry"))
    } else if candidates.is_empty() {
        widgets::empty(k, &icons::SEARCH, "No people match", "Try another name.", None)
    } else {
        let mut rows = col().w_full().px(16.0).pb(12.0).gap(2.0).role("list").label("Workspace members").focus_group();
        for member in candidates.into_iter().take(PEOPLE_SHOWN) {
            let mid = member.id;
            let chosen = editor.chosen.contains(&mid);
            let full = Some(member.full_name.as_str()).filter(|f| *f != member.display_name);
            let role_note = (member.role == Role::Guest).then_some("Guest");
            let detail = [full, Some(member.title.as_str()), role_note]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let mark_size = k.text_size(16.0).min(22.0);
            let mark =
                if chosen { icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden() } else { el().size(mark_size, mark_size) };
            let name_row = row()
                .gap(6.0)
                .center_y()
                .min_w(0.0)
                .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .children(member.bot.then(|| widgets::app_badge(k)))
                .children(
                    (!member.bot).then(|| member.active_status(app.now)).flatten().and_then(|s| emoji::status_badge(k, home, s, 13.0)),
                );
            let checkbox_label = if member.bot { format!("{}, App", member.display_name) } else { member.display_name.clone() };
            rows =
                rows.child(
                    row()
                        .key(format!("group-member-pick-{mid}"))
                        .w_full()
                        .px(8.0)
                        .py(6.0)
                        .gap(12.0)
                        .center_y()
                        .radius(k.radius.md)
                        .hover_fill(k.c.hover)
                        .role("checkbox")
                        .label(checkbox_label)
                        .checked(chosen)
                        .focusable(true)
                        .press_on_return()
                        .on_press(move |s: &mut App| s.toggle_editor_member(mid))
                        .child(avatar::member(k, member, k.text_size(28.0).min(36.0)))
                        .child(
                            col().grow(1.0).min_w(0.0).child(name_row).children(
                                (!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                            ),
                        )
                        .child(mark),
                );
        }
        widgets::scroll(k, "group-members-scroll", rows)
    };

    let error_row = editor
        .loaded
        .then_some(editor.error.as_deref())
        .flatten()
        .map(|err| row().key("group-members-error").w_full().px(20.0).pt(8.0).child(widgets::problem(k, err)));

    let save_btn = if editor.saving {
        widgets::busy(k, "Saving…")
    } else if editor.loading || !editor.loaded {
        Button::new("Save members")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .disabled(true)
            .build(k)
            .key("group-members-save")
    } else {
        widgets::primary(k, "Save members", |s: &mut App| s.save_group_members()).key("group-members-save")
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(back_bar)
        .children(default_channel_notice)
        .child(
            row()
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(10.0)
                .center_y()
                .flex_wrap()
                .child(search.grow(1.0).min_w(180.0))
                .child(text(summary).font(k.ty.text_small).color(k.c.text_muted)),
        )
        .child(el().w_full().grow(1.0).min_h(0.0).child(list_body))
        .children(error_row)
        .child(settings::divider(k))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.back_to_groups_list(tx)).key("group-members-cancel"),
            save_btn,
        ))
}
