//! People directory (`Ctrl+Shift+E` / `Cmd+Shift+E`): search workspace members, filter by role,
//! see title, status and local time, and open a profile or direct message.

use rivet_core::MemberId;
use rivet_core::member::Member;
use rune::{El, Key, Mods, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::Toolbar;
use rune_kit::{Badge, BadgeVariant, SegmentedControl, TextInput};

use crate::app::{App, Home};
use crate::find::{RoleFilter, filter_people, format_member_local_time};
use crate::icons;
use crate::pages::profile;
use crate::preferences::Density;
use crate::ui::{Ui, avatar, emoji, widgets};

/// Element key for the directory search input.
pub const INPUT_KEY: &str = "directory-query";
/// Element key for the scrollable directory list.
pub const SCROLL_KEY: &str = "directory-scroll";
/// Element key for the keyboard-focusable directory listbox.
pub const LIST_KEY: &str = "directory-list";

impl App {
    /// Opens the People directory page (`Ctrl+Shift+E` / `Cmd+Shift+E`).
    pub fn open_directory(&mut self, tx: &mut Tx) {
        if self.home.is_none() {
            return;
        }
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.later.schedule_menu = None;
        }
        if self.directory.return_focus.is_none() {
            self.directory.return_focus = self.default_return_focus();
        }
        self.directory.open = true;
        self.directory.selected = None;
        tx.focus_when_shown(INPUT_KEY, false);
    }

    /// Closes the People directory page and restores focus.
    pub fn close_directory(&mut self, tx: &mut Tx) {
        let return_focus = self.directory.return_focus.take();
        self.directory.close();
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Sets the active role filter in the People directory.
    pub fn set_directory_role(&mut self, role: RoleFilter) {
        if self.directory.role != role {
            self.directory.role = role;
            self.directory.selected = None;
        }
    }

    /// Moves keyboard selection inside the People directory by `delta`.
    pub fn move_directory_selection(&mut self, delta: isize, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let people = filter_people(home.store.members(), &self.directory.query.text, self.directory.role, self.now);
        if people.is_empty() {
            self.directory.selected = None;
            return;
        }
        let next = match self.directory.selected.and_then(|id| people.iter().position(|m| m.id == id)) {
            Some(cur) => people[cur.saturating_add_signed(delta).min(people.len() - 1)].id,
            None if delta < 0 => people[people.len() - 1].id,
            None => people[0].id,
        };
        self.directory.selected = Some(next);
        tx.scroll_into_view_in(SCROLL_KEY, member_row_key(next));
    }

    /// Jumps keyboard selection in the People directory to the first or last visible person.
    pub fn edge_directory_selection(&mut self, end: bool, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let people = filter_people(home.store.members(), &self.directory.query.text, self.directory.role, self.now);
        let picked = if end { people.last() } else { people.first() }.map(|m| m.id);
        self.directory.selected = picked;
        if let Some(id) = picked {
            tx.scroll_into_view_in(SCROLL_KEY, member_row_key(id));
        }
    }

    /// Opens the selected member's profile via [`App::open_member_profile`].
    pub fn activate_directory_selection(&mut self) {
        let picked = self.home.as_ref().and_then(|home| {
            let people = filter_people(home.store.members(), &self.directory.query.text, self.directory.role, self.now);
            self.directory.selected.filter(|id| people.iter().any(|m| m.id == *id)).or_else(|| people.first().map(|m| m.id))
        });
        if let Some(id) = picked {
            self.open_member_profile(id);
        }
    }
}

/// Stable element key for a member row in the People directory.
#[must_use]
pub fn member_row_key(id: MemberId) -> String {
    format!("directory-member-{id}")
}

/// Builds the workspace toolbar when the People directory page is active.
pub fn toolbar(_app: &App, home: &Home, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let active_total = home.store.members().filter(|m| !m.deactivated).count();
    let count_text = if active_total == 1 { "1 person".to_owned() } else { format!("{active_total} people") };
    let title = row()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::USERS, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("People").key("page-title").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"))
        .child(text(count_text).font(k.ty.ui).color(k.c.text_muted));
    Toolbar::new().leading(title).trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close people directory", |s: &mut App, tx: &mut Tx| s.close_directory(tx))
            .key("directory-close"),
    )
}

/// Draws the full-page People directory inside the main workspace panel.
pub fn view(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let state = &app.directory;
    let compact = ui.prefs.density == Density::Compact;
    let people = filter_people(home.store.members(), &state.query.text, state.role, app.now);

    let input = TextInput::new(&state.query)
        .label("Search people")
        .placeholder("Search by name, title, or status…")
        .width(None)
        .on_edit(|s: &mut App| &mut s.directory.query)
        .on_change(|s: &mut App, _| s.directory.selected = None)
        .on_submit(|s: &mut App, _| s.activate_directory_selection())
        .build(k)
        .key(INPUT_KEY)
        .landmark_entry()
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Down && event.mods == Mods::NONE {
                s.move_directory_selection(1, tx);
                tx.focus(LIST_KEY, true);
                return true;
            }
            // A focused field would use the first Escape to drop its focus, and the page would stay.
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        });

    let slot_w = k.text_size(28.0);
    let trailing = if !state.query.text.is_empty() {
        widgets::icon_button(k, &icons::CLOSE, "Clear", |s: &mut App, tx: &mut Tx| {
            s.directory.query = TextEdit::default();
            s.directory.selected = None;
            tx.focus(INPUT_KEY, false);
        })
        .key("directory-clear")
    } else {
        el().size(slot_w, slot_w)
    };

    // Role filter tabs with live counts matching the current search text.
    let role_labels: Vec<&str> = RoleFilter::ALL.iter().map(|r| r.label()).collect();
    let role_idx = RoleFilter::ALL.iter().position(|r| *r == state.role).unwrap_or(0);
    let mut role_tabs = SegmentedControl::new(&role_labels, Some(role_idx))
        .key("directory-roles")
        .label("Filter by role")
        .as_tabs()
        .fit()
        .scrolls(true)
        .on_pick(|s: &mut App, idx: usize, _| {
            if let Some(role) = RoleFilter::ALL.get(idx).copied() {
                s.set_directory_role(role);
            }
        });
    for (i, role) in RoleFilter::ALL.iter().enumerate() {
        let count = filter_people(home.store.members(), &state.query.text, *role, app.now).len();
        role_tabs =
            role_tabs.segment_key(i, role.key()).trailing(i, Badge::new(count.to_string()).variant(BadgeVariant::Subtle).mono().build(k));
    }

    let controls = col()
        .w_full()
        .px(20.0)
        .py(14.0)
        .gap(10.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(row().w_full().gap(8.0).center_y().child(input.grow(1.0).min_w(0.0)).child(trailing))
        .child(row().w_full().child(role_tabs.build(k)));

    let list = if people.is_empty() {
        let has_filter = state.role != RoleFilter::All || !state.query.text.trim().is_empty();
        let action = has_filter.then(|| {
            widgets::secondary(k, "Show everyone", |s: &mut App| {
                s.directory.query = TextEdit::default();
                s.directory.role = RoleFilter::All;
                s.directory.selected = None;
            })
            .key("directory-reset-filters")
        });
        widgets::empty(k, &icons::USERS, "No people match", "Try another name, title, or role.", action)
    } else {
        let mut rows = col()
            .key(LIST_KEY)
            .w_full()
            .max_w(860.0)
            .px(20.0)
            .py(12.0)
            .gap(if compact { 4.0 } else { 8.0 })
            .focusable(true)
            .no_focus_ring()
            .role("listbox")
            .label("Workspace people")
            .on_key(|s: &mut App, event, tx| match event.key {
                Key::Down if event.mods == Mods::NONE => {
                    s.move_directory_selection(1, tx);
                    true
                }
                Key::Up if event.mods == Mods::NONE => {
                    s.move_directory_selection(-1, tx);
                    true
                }
                Key::Home if event.mods == Mods::NONE => {
                    s.edge_directory_selection(false, tx);
                    true
                }
                Key::End if event.mods == Mods::NONE => {
                    s.edge_directory_selection(true, tx);
                    true
                }
                Key::Enter if event.mods == Mods::NONE => {
                    s.activate_directory_selection();
                    true
                }
                _ => false,
            });
        if let Some(sel) = state.selected {
            rows = rows.active_descendant(member_row_key(sel));
        }
        for member in people {
            let selected = state.selected == Some(member.id);
            rows = rows.child(person_row(app, home, member, selected, compact, ui));
        }
        widgets::scroll(k, SCROLL_KEY, rows)
    };

    col()
        .key("people-directory")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(controls)
        .child(list.grow(1.0).min_h(0.0))
}

/// Draws one member row with presence dot, role badge, title, status, local time, Profile, and Message.
fn person_row(app: &App, home: &Home, member: &Member, selected: bool, compact: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = member.id;
    let is_me = id == home.store.me().id;
    let active = home.store.is_active(id);
    let avatar_size = k.text_size(if compact { 30.0 } else { 38.0 }).min(48.0);

    let name_text = if is_me { format!("{} (you)", member.display_name) } else { member.display_name.clone() };

    let mut heading = row()
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(text(name_text).font(k.ty.ui_medium).color(k.c.text_base).truncate())
        .children(member.bot.then(|| widgets::app_badge(k)))
        .children(profile::role_badge(k, member));
    if !member.bot && member.full_name != member.display_name && !member.full_name.is_empty() {
        heading = heading.child(text(member.full_name.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
    }

    let mut meta_row = row().gap(10.0).center_y().flex_wrap();
    let mut has_meta = false;
    if !member.title.is_empty() {
        has_meta = true;
        meta_row = meta_row.child(text(member.title.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
    }
    if !member.bot
        && let Some(local) = format_member_local_time(member, app.now)
    {
        has_meta = true;
        meta_row = meta_row.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::CLOCK, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(local).font(k.ty.text_small).color(k.c.text_muted)),
        );
    }

    let status_el = (!member.bot).then(|| member.active_status(app.now)).flatten().and_then(|st| {
        let glyph = emoji::glyph(&st.emoji).unwrap_or("");
        let label = match (glyph.is_empty(), st.text.trim().is_empty()) {
            (true, true) => return None,
            (false, true) => glyph.to_owned(),
            (true, false) => st.text.clone(),
            (false, false) => format!("{glyph} {}", st.text),
        };
        Some(text(label).font(k.ty.text_small).color(k.c.text_base).truncate())
    });

    let mut details = col().grow(1.0).min_w(160.0).gap(2.0).child(heading);
    if has_meta {
        details = details.child(meta_row);
    }
    if let Some(st) = status_el {
        details = details.child(st);
    }

    let mut actions = row()
        .gap(6.0)
        .center_y()
        .child(widgets::quiet(k, "Profile", move |s: &mut App| s.open_member_profile(id)).key(format!("directory-profile-{id}")));
    if !member.bot {
        actions = actions.child(
            widgets::secondary(k, "Message", move |s: &mut App| {
                s.directory.close();
                s.open_or_start_direct(id);
            })
            .key(format!("directory-message-{id}")),
        );
    }

    let presence_label = if active { "active" } else { "away" };
    let a11y_label = if member.bot {
        format!("{}, App", member.display_name)
    } else {
        format!("{}, {}, {presence_label}", member.display_name, profile::role_label(member.role))
    };
    let avatar_wrap = row()
        .size(avatar_size, avatar_size)
        .center()
        .child(profile::author_avatar(home, k, id, avatar_size, format!("directory-avatar-{id}")))
        .children((!member.bot).then(|| {
            el().pin(None, None, Some(-2.0), Some(-2.0))
                .padding(1.5)
                .radius(6.0)
                .fill(k.c.bg_base)
                .child(avatar::presence(k, active))
                .a11y_hidden()
        }));
    let mut item = row()
        .key(member_row_key(id))
        .w_full()
        .px(12.0)
        .py(if compact { 8.0 } else { 10.0 })
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .role("option")
        .a11y_selected(selected)
        .label(a11y_label)
        .focusable(true)
        .on_press(move |s: &mut App| s.open_member_profile(id))
        .child(avatar_wrap)
        .child(details)
        .child(actions);
    if selected {
        item = item.fill(k.c.layer_02);
    }
    item
}
