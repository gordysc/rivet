//! Finding, joining and making channels, adding people after creating, and choosing who to write to.

use rivet_core::channel::{Browse, BrowseEntry, BrowseOutput, ChannelKind, Create, Invite, MAX_NAME, MAX_PURPOSE, normalize_name};
use rivet_core::{ApiError, ChannelId, MemberId};
use rune::{El, Icon, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Dialog, Kit, TextInput};

use crate::app::{App, Home};
use crate::icons;
use crate::ui::{Ui, avatar, dialogs, widgets};

/// More people than this won't be listed at once; typing finds the rest.
const PEOPLE_SHOWN: usize = 50;
/// The field that has the caret when a dialog opens.
const FIRST_FIELD: &str = "browse-first";

/// Which dialog is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    /// Every channel the reader may join.
    Find,
    /// Making a channel.
    Create,
    /// Adding people straight after creating a channel.
    AddPeople,
    /// Choosing who to write to.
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

/// The state of the dialogs that lead to a conversation.
#[derive(Default)]
pub struct Browser {
    /// Which dialog is currently shown, if any.
    open: Option<Open>,
    /// Filter text shared by channel search, add-people, and new-message dialogs.
    query: TextEdit,
    /// Channels returned by the latest `channels.browse` request.
    found: Vec<BrowseEntry>,
    /// Cursor for loading the next page of channels, or `None` at the end of results.
    next: Option<String>,
    /// Counts searches, so that a slow answer can't replace a newer one.
    asked: u64,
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
    /// Error message from the last failed dialog request.
    error: Option<String>,
    /// Error message when loading an additional page of channels failed.
    more_error: Option<String>,
    /// Element key to refocus when this dialog closes.
    return_focus: Option<&'static str>,
}

impl Browser {
    /// Whether any channel or people dialog is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Resets dialog fields, opens `open`, records `return_focus`, and schedules focus on [`FIRST_FIELD`].
    fn show(&mut self, open: Open, return_focus: &'static str, tx: &mut Tx) {
        *self = Self { open: Some(open), asked: self.asked + 1, return_focus: Some(return_focus), ..Self::default() };
        tx.focus_when_shown(FIRST_FIELD, false);
    }

    /// Opens the list of channels. Follow it with [`App::search_channels`].
    pub fn find(&mut self, tx: &mut Tx) {
        self.show(Open::Find, "find", tx);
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
        let return_focus = self.return_focus;
        *self = Self {
            open: Some(Open::AddPeople),
            asked: self.asked + 1,
            created: Some(CreatedChannel { id, name, private }),
            return_focus,
            ..Self::default()
        };
    }

    /// Closes whichever is open.
    pub fn close(&mut self) {
        *self = Self { asked: self.asked + 1, ..Self::default() };
    }

    /// Closes whichever dialog is open and returns keyboard focus to its trigger.
    pub fn close_with_focus(&mut self, tx: &mut Tx) {
        let target = self.return_focus;
        self.close();
        if let Some(key) = target {
            tx.focus(key, false);
        }
    }

    /// Opens the list of channels, for snapshots.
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

    /// Shows channels that were found, for snapshots.
    pub fn show_found(&mut self, found: Vec<BrowseEntry>) {
        self.found = found;
        self.busy = false;
    }

    /// Channels currently loaded in the "Find a channel" list.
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
    /// Looks for the channels that match what's typed.
    pub fn search_channels(&mut self) {
        self.browser.asked += 1;
        self.browser.busy = true;
        self.browser.loading_more = false;
        self.browser.next = None;
        self.browser.more_error = None;
        let asked = self.browser.asked;
        let query = self.browser.query.text.clone();
        self.backend.call(Browse { query, after: None }, move |app, answer| app.channels_found(asked, false, answer));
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
        self.backend.call(Browse { query, after: Some(after) }, move |app, answer| app.channels_found(asked, true, answer));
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
        self.backend.call(request, move |app, answer| {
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
        self.backend.call(Invite { channel: created.id, members }, move |app, answer| {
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

    /// Opens a direct message with the members currently selected in [`App::browser`].
    fn write_to_chosen(&mut self) {
        let members = self.browser.chosen.clone();
        if !members.is_empty() {
            self.open_direct(members);
        }
    }
}

/// Room for a list in a dialog, which leaves the dialog's other parts in view in a low window.
fn list_height(ui: &Ui<'_>) -> f32 {
    (ui.height - 240.0).clamp(160.0, 340.0)
}

/// The open dialog, if there is one.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let (Some(open), Some(home)) = (app.browser.open, &app.home) else { return };
    let (title, body) = match open {
        Open::Find => ("Find a channel".into(), find(app, ui)),
        Open::Create => ("Make a channel".into(), create(app, ui)),
        Open::AddPeople => {
            let name = app.browser.created.as_ref().map_or("channel", |c| c.name.as_str());
            (format!("Add people to #{name}"), add_people(app, home, ui))
        }
        Open::People => ("New message".into(), people(app, home, ui)),
    };
    let width = (ui.width - 32.0).min(ui.k.text_size(520.0).min(680.0));
    let mut dialog = Dialog::new("browse", title).width(width).fit().open(true).on_close(|s: &mut App| s.browser.close());
    if let Some(target) = app.browser.return_focus {
        dialog = dialog.focus_return(target);
    }
    dialog.child(body).build(ui.k, &mut ui.layer);
}

/// Draws the "Find a channel" search input, scrollable result list, and footer.
fn find(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let first_found = browser.found.first().map(|entry| format!("found-{}", entry.channel.id));
    let field = TextInput::new(&browser.query)
        .label("Search channels")
        .placeholder("Search by name or purpose")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_change(|s: &mut App, _| s.search_channels())
        .on_submit(|s: &mut App, _| {
            if let Some(first) = s.browser.found.first() {
                let id = first.channel.id;
                s.browser.close();
                s.open_channel(id);
            }
        })
        .build(k)
        .key(FIRST_FIELD)
        .on_key_preview(move |_: &mut App, event, tx| {
            // Down from the search box moves keyboard focus straight into the result list.
            if event.key == rune::Key::Down
                && event.mods == rune::Mods::default()
                && let Some(target) = &first_found
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });
    let list = if let Some(error) = &browser.error {
        widgets::empty(k, &icons::UNPLUG, "Couldn't look for channels", error, None)
    } else if browser.found.is_empty() && browser.busy {
        col().w_full().h_full().center().child(widgets::busy(k, "Looking…"))
    } else if browser.found.is_empty() {
        widgets::empty(k, &icons::HASH, "No channels found", "Try another word, or make the channel yourself.", None)
    } else {
        let mut rows = browser
            .found
            .iter()
            .fold(col().w_full().gap(1.0).px(12.0).pb(12.0).role("list").label("Channels").focus_group(), |list, entry| {
                list.child(found(entry, ui))
            });
        if browser.loading_more {
            rows = rows.child(row().key("more-loading").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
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
                    .child(
                        widgets::secondary(k, "Try again", |s: &mut App| s.more_channels())
                            .key("load-more-channels")
                            .focus_group_item(false),
                    ),
            );
        } else if browser.next.is_some() {
            rows = rows.child(row().key("more-channels").w_full().pt(8.0).center().child(
                widgets::secondary(k, "Show more", |s: &mut App| s.more_channels()).key("load-more-channels").focus_group_item(false),
            ));
        }
        widgets::scroll(k, "found", rows)
    };
    let can_create = app.home.as_ref().is_some_and(|h| h.store.me().role >= rivet_core::workspace::Role::Member);
    let action = if can_create {
        widgets::secondary(k, "Make a channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx)).key("find-make-channel")
    } else {
        el()
    };
    col()
        .key("browse-find")
        .w_full()
        .child(row().w_full().px(20.0).pb(12.0).child(field.grow(1.0)))
        .child(el().w_full().h(list_height(ui)).child(list))
        .child(dialogs::footer(widgets::quiet(k, "Close", |s: &mut App| s.browser.close()), action))
}

/// Draws one channel row in the "Find a channel" search results.
fn found(entry: &BrowseEntry, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let channel = &entry.channel;
    let id = channel.id;
    let people = if channel.member_count == 1 { "1 member".to_owned() } else { format!("{} members", channel.member_count) };
    let detail = if channel.purpose.is_empty() { people } else { format!("{people} · {}", channel.purpose) };
    row()
        .key(format!("found-{id}"))
        .w_full()
        .px(8.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("listitem")
        .label(format!("{}{}", channel.name, if entry.joined { "" } else { ", join" }))
        .focusable(true)
        .on_press(move |s: &mut App| {
            s.browser.close();
            s.open_channel(id);
        })
        .child(icon(widgets::channel_icon(channel.kind), k.text_size(17.0).min(24.0)).color(k.c.icon_muted).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(channel.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        )
        .child(text(if entry.joined { "Joined" } else { "Join" }).font(k.ty.text_small_medium).color(if entry.joined {
            k.c.text_faint
        } else {
            k.c.text_accent
        }))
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
        widgets::quiet(k, "Cancel", |s: &mut App| s.browser.close()).key("create-cancel"),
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

/// Draws the follow-up "Add people" step straight after creating a channel.
fn add_people(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let compact = ui.prefs.density == crate::preferences::Density::Compact;
    let browser = &app.browser;
    let private = browser.created.as_ref().is_some_and(|c| c.private);
    let subtitle = if private {
        "Only people you invite can find or read this private channel."
    } else {
        "Add teammates now, or skip and let anyone join whenever they like."
    };

    let query = browser.query.text.trim().to_lowercase();
    let me = home.store.me().id;
    let mut matching: Vec<_> = home
        .store
        .members()
        .filter(|member| !member.deactivated && member.id != me)
        .filter(|member| member.display_name.to_lowercase().contains(&query) || member.full_name.to_lowercase().contains(&query))
        .collect();
    matching.sort_by_cached_key(|member| (member.display_name.to_lowercase(), member.id));

    let first_add = matching.first().map(|member| format!("add-person-{}", member.id));
    let field = TextInput::new(&browser.query)
        .label("Search people")
        .placeholder("Search people to add")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_submit(|s: &mut App, _| s.add_chosen_to_created())
        .build(k)
        .key(FIRST_FIELD)
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == rune::Key::Down
                && event.mods == rune::Mods::default()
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
        let rows = matching.iter().take(PEOPLE_SHOWN).fold(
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
                        .label(member.display_name.clone())
                        .focusable(true)
                        .checked(chosen)
                        .on_press(move |s: &mut App, tx: &mut Tx| {
                            if !tx.focus_visible() {
                                tx.focus(FIRST_FIELD, false);
                            }
                            let chosen = &mut s.browser.chosen;
                            match chosen.iter().position(|other| *other == id) {
                                Some(at) => drop(chosen.remove(at)),
                                None => chosen.push(id),
                            }
                        })
                        .child(avatar::member(k, member, k.text_size(28.0).min(36.0)))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                                .children(
                                    (!detail.is_empty()).then(|| text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
                                ),
                        )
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
        .child(el().w_full().h(list_height(ui)).child(list));
    if let Some(error) = &browser.error {
        body = body.child(row().key("add-people-error").w_full().px(20.0).pt(8.0).child(widgets::problem(k, error)));
    }
    body.child(dialogs::footer(
        widgets::quiet(k, "Skip for now", |s: &mut App| s.browser.close()).key("create-skip-add"),
        row().h(32.0).center_y().child(go),
    ))
}

/// The people whose name has what's typed, the reader last, as writing to oneself is rarer.
fn people(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let query = browser.query.text.trim().to_lowercase();
    let me = home.store.me().id;
    let mut matching: Vec<_> = home
        .store
        .members()
        .filter(|member| !member.deactivated)
        .filter(|member| member.display_name.to_lowercase().contains(&query) || member.full_name.to_lowercase().contains(&query))
        .collect();
    // `sort_by_cached_key` lowercases each display name once rather than on every comparison.
    matching.sort_by_cached_key(|member| (member.id == me, member.display_name.to_lowercase(), member.id));
    let first_person = matching.first().map(|member| format!("person-{}", member.id));
    let field = TextInput::new(&browser.query)
        .label("Search people")
        .placeholder("Search by name")
        .width(None)
        .on_edit(|s: &mut App| &mut s.browser.query)
        .on_submit(|s: &mut App, _| s.write_to_chosen())
        .build(k)
        .key(FIRST_FIELD)
        .on_key_preview(move |_: &mut App, event, tx| {
            if event.key == rune::Key::Down
                && event.mods == rune::Mods::default()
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
                        let chosen = &mut s.browser.chosen;
                        match chosen.iter().position(|other| *other == id) {
                            // `drop` discards the removed ID so both match arms evaluate to `()`.
                            Some(at) => drop(chosen.remove(at)),
                            None => chosen.push(id),
                        }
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
        .child(el().w_full().h(list_height(ui)).child(list))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", |s: &mut App| s.browser.close()),
            row().min_h(k.text_size(32.0)).center_y().child(go),
        ))
}
