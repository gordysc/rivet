//! Finding, joining and making channels, and choosing who to write to.

use rivet_core::channel::{Browse, BrowseEntry, BrowseOutput, Create};
use rivet_core::{ApiError, MemberId};
use rune::{El, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Dialog, Switch};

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
    /// Choosing who to write to.
    People,
}

/// The state of the dialogs that lead to a conversation.
#[derive(Default)]
pub struct Browser {
    /// Which dialog is currently shown, if any.
    open: Option<Open>,
    /// Filter text shared by the channel search and people picker dialogs.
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
    /// Members currently checked in the new-message dialog.
    chosen: Vec<MemberId>,
    /// Waiting on a search or create request.
    busy: bool,
    /// Waiting on a follow-up page of channel search results.
    loading_more: bool,
    /// Error message from the last failed dialog request.
    error: Option<String>,
    /// Error message when loading an additional page of channels failed.
    more_error: Option<String>,
}

impl Browser {
    /// Resets dialog fields, opens `open`, and schedules focus on [`FIRST_FIELD`].
    fn show(&mut self, open: Open, tx: &mut Tx) {
        *self = Self { open: Some(open), asked: self.asked + 1, ..Self::default() };
        tx.focus_when_shown(FIRST_FIELD, false);
    }

    /// Opens the list of channels. Follow it with [`App::search_channels`].
    pub fn find(&mut self, tx: &mut Tx) {
        self.show(Open::Find, tx);
    }

    /// Opens the form for a new channel.
    pub fn create(&mut self, tx: &mut Tx) {
        self.show(Open::Create, tx);
    }

    /// Opens the list of people to write to.
    pub fn people(&mut self, tx: &mut Tx) {
        self.show(Open::People, tx);
    }

    /// Closes whichever is open.
    pub fn close(&mut self) {
        *self = Self { asked: self.asked + 1, ..Self::default() };
    }

    /// Whether any channel or people dialog is open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Opens the list of channels, for snapshots.
    pub fn show_find(&mut self) {
        self.open = Some(Open::Find);
    }

    /// Opens the form for a new channel, for snapshots.
    pub fn show_create(&mut self) {
        self.open = Some(Open::Create);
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

    /// Makes the channel described in the form.
    fn create_channel(&mut self) {
        if self.browser.busy || self.browser.name.text.trim().is_empty() {
            return;
        }
        self.browser.busy = true;
        self.browser.error = None;
        let request =
            Create { name: self.browser.name.text.clone(), purpose: self.browser.purpose.text.clone(), private: self.browser.private };
        self.backend.call(request, |app, answer| {
            app.browser.busy = false;
            match answer {
                Ok(entry) => app.entered(Ok(entry.channel.id)),
                Err(error) => app.browser.error = Some(error.message),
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
        Open::Find => ("Find a channel", find(app, ui)),
        Open::Create => ("Make a channel", create(app, ui)),
        Open::People => ("New message", people(app, home, ui)),
    };
    Dialog::new("browse", title)
        .width(520.0)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.browser.close())
        .child(body)
        .build(ui.k, &mut ui.layer);
}

/// Draws the "Find a channel" search input, scrollable result list, and footer.
fn find(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let first_found = browser.found.first().map(|entry| format!("found-{}", entry.channel.id));
    let field = rune_kit::TextInput::new(&browser.query)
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
    col().w_full().child(row().w_full().px(20.0).pb(12.0).child(field.grow(1.0))).child(el().w_full().h(list_height(ui)).child(list)).child(
        dialogs::footer(
            widgets::quiet(k, "Close", |s: &mut App| s.browser.close()),
            widgets::secondary(k, "Make a channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx)),
        ),
    )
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

/// Draws the "Make a channel" form with name, purpose, privacy switch, and footer.
fn create(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let browser = &app.browser;
    let submit = |s: &mut App, _: &mut Tx| s.create_channel();
    let mut form = col()
        .w_full()
        .px(20.0)
        .gap(16.0)
        .child(widgets::field(k, &browser.name, "Name", "launch-plans", |s| &mut s.browser.name, submit).key(FIRST_FIELD))
        .child(widgets::field(k, &browser.purpose, "Purpose", "What it's for (optional)", |s| &mut s.browser.purpose, submit))
        .child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("Private").font(k.ty.ui_medium).color(k.c.text_base))
                        .child(text("Only people added to it can find or read it.").font(k.ty.text_small).color(k.c.text_muted).wrap()),
                )
                .child(
                    Switch::new(browser.private)
                        .label("Private")
                        .hide_label()
                        .on_toggle(|s: &mut App| s.browser.private = !s.browser.private)
                        .build(k),
                ),
        );
    if let Some(error) = &browser.error {
        form = form.child(widgets::problem(k, error));
    }
    col().w_full().child(form).child(dialogs::footer(
        widgets::quiet(k, "Cancel", |s: &mut App| s.browser.close()),
        if browser.busy { widgets::busy(k, "Making it…") } else { widgets::primary(k, "Make channel", |s: &mut App| s.create_channel()) },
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
    let field = rune_kit::TextInput::new(&browser.query)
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
    col().w_full().child(row().w_full().px(20.0).pb(12.0).child(field.grow(1.0))).child(el().w_full().h(list_height(ui)).child(list)).child(
        dialogs::footer(widgets::quiet(k, "Cancel", |s: &mut App| s.browser.close()), row().min_h(k.text_size(32.0)).center_y().child(go)),
    )
}
