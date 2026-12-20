//! Quick switcher (`Ctrl+K` / `Cmd+K`): instant store matches joined by debounced server results.

use rivet_core::search::{Files, Quick, Sort};
use rune::{El, Key, Mods, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Badge, BadgeVariant, Dialog, Keybind, Spinner, TextInput};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::find::{
    QUICK_DEBOUNCE, QUICK_FILE_LIMIT, QUICK_LIMIT, QuickItem, QuickItemId, QuickKind, effective_quick_selection, quick_items,
    step_quick_selection,
};
use crate::icons;
use crate::preferences::Density;
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, avatar, widgets};

/// Element key for the quick switcher's search input.
pub const INPUT_KEY: &str = "quick-switcher-input";
/// Element key for the quick switcher's scrollable results listbox.
pub const LIST_KEY: &str = "quick-switcher-list";

impl App {
    /// Opens the quick switcher immediately using local store data without any network call.
    pub fn open_quick_switcher(&mut self, return_focus: Option<String>, tx: &mut Tx) {
        if self.home.is_none() {
            return;
        }
        self.workspace_menu = false;
        self.quick_switcher.clear_server_results();
        self.quick_switcher.open = true;
        self.quick_switcher.query = TextEdit::default();
        self.quick_switcher.return_focus = return_focus.or_else(|| self.default_return_focus());
        if let Some(home) = &self.home {
            let items = quick_items(&self.quick_switcher, home);
            self.quick_switcher.selected = items.first().map(|item| item.id);
        }
        tx.focus_when_shown(INPUT_KEY, false);
    }

    /// Closes the quick switcher, cancels pending server answers, and restores focus.
    pub fn close_quick_switcher(&mut self, tx: &mut Tx) {
        let return_focus = self.quick_switcher.return_focus.take();
        self.quick_switcher.close();
        self.restore_focus(return_focus, tx);
    }

    /// Updates local selection and schedules a debounced server lookup after the query changes.
    pub fn quick_switcher_changed(&mut self) {
        let trimmed = self.quick_switcher.query.text.trim().to_owned();
        if trimmed.is_empty() {
            self.quick_switcher.clear_server_results();
            if let Some(home) = &self.home {
                let items = quick_items(&self.quick_switcher, home);
                self.quick_switcher.selected = effective_quick_selection(&items, self.quick_switcher.selected);
            }
            return;
        }

        // Invalidate any earlier in-flight responses for a previous query without clearing the
        // selection if the previously selected item still matches locally.
        self.quick_switcher.request_gen = self.quick_switcher.request_gen.wrapping_add(1);
        self.quick_switcher.server_channels.clear();
        self.quick_switcher.server_members.clear();
        self.quick_switcher.server_files.clear();
        self.quick_switcher.loading_quick = false;
        self.quick_switcher.loading_files = false;
        self.quick_switcher.error = None;

        if let Some(home) = &self.home {
            let items = quick_items(&self.quick_switcher, home);
            self.quick_switcher.selected = effective_quick_selection(&items, self.quick_switcher.selected);
        }

        let due = self.now.saturating_add(QUICK_DEBOUNCE).unwrap_or(jiff::Timestamp::MAX);
        let debounce_gen = self.quick_switcher.debounce.schedule(due);
        let delay = std::time::Duration::from_millis(QUICK_DEBOUNCE.as_millis().max(0) as u64);
        self.backend.delay(delay, move |app| app.run_debounced_quick_search(debounce_gen));
    }

    /// Fires `search.quick` and `search.files` when `debounce_gen` has not already been consumed.
    pub(crate) fn run_debounced_quick_search(&mut self, debounce_gen: u64) {
        if !self.quick_switcher.open || !self.quick_switcher.debounce.take(debounce_gen) {
            return;
        }
        self.dispatch_quick_search();
    }

    /// Retries the server quick search immediately for the currently typed text.
    pub fn retry_quick_search(&mut self) {
        self.quick_switcher.debounce.cancel();
        self.dispatch_quick_search();
    }

    /// Sends `search.quick` and `search.files` for the current query under a fresh generation.
    pub(crate) fn dispatch_quick_search(&mut self) {
        let query = self.quick_switcher.query.text.trim().to_owned();
        if query.is_empty() || self.home.is_none() {
            return;
        }
        self.quick_switcher.request_gen = self.quick_switcher.request_gen.wrapping_add(1);
        let generation = self.quick_switcher.request_gen;
        self.quick_switcher.loading_quick = true;
        self.quick_switcher.loading_files = true;
        self.quick_switcher.error = None;

        let zone = self.zone.iana_name().map(str::to_owned);
        crate::actions::search::dispatch_quick(self, Quick { text: query.clone(), limit: Some(QUICK_LIMIT) }, move |app, answer| {
            if !app.quick_switcher.open || app.quick_switcher.request_gen != generation {
                return;
            }
            app.quick_switcher.loading_quick = false;
            match answer {
                Ok(output) => {
                    app.quick_switcher.server_channels = output.channels;
                    app.quick_switcher.server_members = output.members;
                    app.quick_switcher.error = None;
                    if let Some(home) = &app.home {
                        let items = quick_items(&app.quick_switcher, home);
                        // Preserve the reader's existing selection when server matches join.
                        app.quick_switcher.selected = effective_quick_selection(&items, app.quick_switcher.selected);
                    }
                }
                Err(error) => {
                    app.quick_switcher.error = Some(error.message);
                }
            }
        });

        crate::actions::search::dispatch_files(
            self,
            Files { query, zone, sort: Sort::Relevance, after: None, limit: Some(QUICK_FILE_LIMIT) },
            move |app| app.quick_switcher.open && app.quick_switcher.request_gen == generation,
            move |app, answer| {
                if !app.quick_switcher.open || app.quick_switcher.request_gen != generation {
                    return;
                }
                app.quick_switcher.loading_files = false;
                if let Ok(output) = answer {
                    app.quick_switcher.server_files = output.hits;
                    if let Some(home) = &app.home {
                        let items = quick_items(&app.quick_switcher, home);
                        app.quick_switcher.selected = effective_quick_selection(&items, app.quick_switcher.selected);
                    }
                }
            },
        );
    }

    /// Moves the quick switcher selection by `delta` and scrolls the selected option into view.
    pub fn quick_switcher_move(&mut self, delta: isize, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let items = quick_items(&self.quick_switcher, home);
        let next = step_quick_selection(&items, self.quick_switcher.selected, delta);
        self.quick_switcher.selected = next;
        if let Some(id) = next {
            tx.scroll_into_view_in(LIST_KEY, id.dom_key());
        }
    }

    /// Jumps quick switcher selection to the first (`end == false`) or last (`end == true`) item.
    pub fn quick_switcher_edge(&mut self, end: bool, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let items = quick_items(&self.quick_switcher, home);
        let picked = if end { items.last() } else { items.first() }.map(|item| item.id);
        self.quick_switcher.selected = picked;
        if let Some(id) = picked {
            tx.scroll_into_view_in(LIST_KEY, id.dom_key());
        }
    }

    /// Activates the currently selected item in the quick switcher.
    pub fn quick_switcher_submit(&mut self, tx: &mut Tx) {
        let selected = {
            let Some(home) = &self.home else { return };
            let items = quick_items(&self.quick_switcher, home);
            effective_quick_selection(&items, self.quick_switcher.selected)
        };
        if let Some(id) = selected {
            self.quick_switcher_activate(id, tx);
        }
    }

    /// Activates quick-switcher item `id`: opens a channel, opens or starts a DM, jumps to a
    /// file's message in place, or runs full message search for the typed text.
    pub fn quick_switcher_activate(&mut self, id: QuickItemId, tx: &mut Tx) {
        let item = {
            let Some(home) = &self.home else { return };
            quick_items(&self.quick_switcher, home).into_iter().find(|entry| entry.id == id)
        };
        let Some(item) = item else { return };
        self.quick_switcher.close();
        match item.kind {
            QuickKind::Channel { channel, .. } | QuickKind::Direct { channel, .. } => {
                self.open_channel(channel.id);
                if let Some(home) = &self.home
                    && let Some(place) = home.transcript.place()
                {
                    tx.focus_when_shown(crate::pages::composer::composer_key(place), false);
                }
            }
            QuickKind::Member { member, .. } => {
                if member.bot {
                    self.open_member_profile(member.id);
                } else {
                    self.open_or_start_direct(member.id);
                }
            }
            QuickKind::File { channel, message, thread, seq, .. } => {
                self.open_result_message(&channel, message, thread, seq, tx);
            }
            QuickKind::SearchMessages { query } => {
                self.open_search_with_query(query, tx);
            }
        }
    }
}

/// Draws the quick switcher modal into `ui.layer` when open.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    if !app.quick_switcher.open {
        return;
    }
    let k = ui.k;
    let state = &app.quick_switcher;
    let items = quick_items(state, home);
    let selected = effective_quick_selection(&items, state.selected);
    let active_key = selected.map(QuickItemId::dom_key);
    let query_empty = state.query.text.trim().is_empty();
    let compact = ui.prefs.density == Density::Compact;

    // Input with combobox semantics and active-descendant tracking on the inner editable node
    // so screen readers announce the selected option as the reader moves with arrow keys.
    let mut input = TextInput::new(&state.query)
        .label("Jump to a channel, person, or file")
        .placeholder("Jump to a channel, person, or file…")
        .width(None)
        .active_descendant(active_key.clone())
        .on_edit(|s: &mut App| &mut s.quick_switcher.query)
        .on_change(|s: &mut App, _| s.quick_switcher_changed())
        .on_submit(|s: &mut App, tx| s.quick_switcher_submit(tx))
        .build(k)
        .key(INPUT_KEY)
        .role("combobox")
        .expanded(true)
        .controls(LIST_KEY)
        .on_key_preview(move |s: &mut App, event, tx| match event.key {
            Key::Down if event.mods == Mods::NONE => {
                s.quick_switcher_move(1, tx);
                true
            }
            Key::Up if event.mods == Mods::NONE => {
                s.quick_switcher_move(-1, tx);
                true
            }
            Key::Home if event.mods.ctrl || query_empty => {
                s.quick_switcher_edge(false, tx);
                true
            }
            Key::End if event.mods.ctrl || query_empty => {
                s.quick_switcher_edge(true, tx);
                true
            }
            Key::Escape if event.mods == Mods::NONE => {
                s.close_quick_switcher(tx);
                true
            }
            _ => false,
        });
    if let Some(active) = active_key {
        input = input.active_descendant(active);
    }

    // Reserve a fixed-width trailing slot for the loading spinner or clear button so typing never
    // shifts layout horizontally or vertically.
    let slot_w = k.text_size(28.0);
    let trailing = if state.is_loading() {
        row()
            .key("quick-loading")
            .size(slot_w, slot_w)
            .center()
            .role("status")
            .label("Searching")
            .child(Spinner::new().size(k.text_size(14.0)).build(k))
    } else if !state.query.text.is_empty() {
        widgets::icon_button(k, &icons::CLOSE, "Clear", |s: &mut App, tx: &mut Tx| {
            s.quick_switcher.query = TextEdit::default();
            s.quick_switcher_changed();
            tx.focus(INPUT_KEY, false);
        })
        .key("quick-clear")
    } else {
        el().size(slot_w, slot_w)
    };

    let search_bar = row()
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(10.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(icon(&icons::SEARCH, k.text_size(17.0).min(24.0)).color(k.c.icon_muted).a11y_hidden())
        .child(input.grow(1.0).min_w(0.0))
        .child(trailing);

    // Optional inline error banner when server quick search fails; store matches stay usable below.
    let error_banner = state.error.as_ref().map(|reason| {
        row()
            .key("quick-error")
            .w_full()
            .px(16.0)
            .py(8.0)
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .fill(k.c.layer_01)
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
            .child(widgets::problem(k, reason).grow(1.0).min_w(0.0))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_quick_search()).key("quick-retry"))
    });

    let list_body = build_list(home, state, &items, selected, compact, ui);
    let max_list_h = (ui.height - 200.0).clamp(160.0, 360.0);

    let footer = row()
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .fill(k.c.layer_01)
        .child(
            row()
                .gap(6.0)
                .center_y()
                .grow(1.0)
                .min_w(140.0)
                .flex_wrap()
                .child(
                    widgets::quiet(k, "Browse channels", |s: &mut App, tx: &mut Tx| {
                        s.quick_switcher.close();
                        s.open_channel_browser(tx);
                    })
                    .key("quick-open-browser"),
                )
                .child(
                    widgets::quiet(k, "People", |s: &mut App, tx: &mut Tx| {
                        s.quick_switcher.close();
                        s.open_directory(tx);
                    })
                    .key("quick-open-directory"),
                )
                .child(
                    widgets::quiet(k, "Files", |s: &mut App, tx: &mut Tx| {
                        s.quick_switcher.close();
                        s.open_file_browser(tx);
                    })
                    .key("quick-open-files"),
                )
                .children(
                    crate::workspace_settings::allowed(home, app.now)
                        .then(|| widgets::quiet(k, "Workspace settings", App::open_workspace_settings).key("quick-open-settings")),
                ),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(Keybind::new(&["↑↓"]).build(k))
                .child(text("Move").font(k.ty.text_small).color(k.c.text_muted))
                .child(Keybind::new(&["↵"]).build(k))
                .child(text("Open").font(k.ty.text_small).color(k.c.text_muted))
                .child(Keybind::new(&["Esc"]).build(k))
                .child(text("Close").font(k.ty.text_small).color(k.c.text_muted)),
        );

    let body = col().w_full().child(search_bar).children(error_banner).child(el().w_full().h(max_list_h).child(list_body)).child(footer);

    let dialog_width = (ui.width - 32.0).clamp(320.0, 560.0);
    Dialog::new("quick-switcher", "Quick switcher")
        .header(false)
        .body_padded(false)
        .body_scrollable(false)
        .width(dialog_width)
        .fit()
        .open(true)
        .on_close_tx(|s: &mut App, tx: &mut Tx| s.close_quick_switcher(tx))
        .child(body)
        .build(k, &mut ui.layer);
}

/// Builds the scrollable quick-switcher listbox, including empty-state guidance when only the
/// fallback "Search messages" row matches.
fn build_list(
    home: &Home,
    state: &crate::find::QuickSwitcherState,
    items: &[QuickItem],
    selected: Option<QuickItemId>,
    compact: bool,
    ui: &Ui<'_>,
) -> El {
    let k = ui.k;
    let query = state.query.text.trim();
    if items.is_empty() {
        return widgets::empty(k, &icons::SEARCH, "No recent conversations", "Type a channel, person, or file name.", None);
    }

    let mut list = col().w_full().px(8.0).py(8.0).gap(2.0).role("listbox").label("Quick switcher results");
    if query.is_empty() {
        list = list.child(section_heading(k, "Recent and unread"));
    } else {
        let only_search_row = items.len() == 1 && matches!(items[0].id, QuickItemId::SearchMessages);
        if only_search_row && !state.is_loading() {
            list = list.child(
                row()
                    .key("quick-no-matches")
                    .w_full()
                    .px(10.0)
                    .py(10.0)
                    .child(text(format!("No channels, people or files match \"{query}\".")).font(k.ty.ui).color(k.c.text_muted).wrap()),
            );
        }
    }

    let mut shown_server_header = false;
    for item in items {
        if item.from_server && !shown_server_header {
            shown_server_header = true;
            list = list.child(section_heading(k, "More in workspace"));
        }
        if matches!(item.id, QuickItemId::SearchMessages) && items.len() > 1 {
            list = list.child(el().w_full().h(1.0).my(4.0).fill(k.c.border_weak));
        }
        list = list.child(item_row(home, item, selected == Some(item.id), compact, ui));
    }

    widgets::scroll(k, LIST_KEY, list)
}

/// Draws a small muted section heading inside the quick switcher list.
fn section_heading(k: &rune_kit::Kit, title: &str) -> El {
    row().w_full().px(10.0).pt(4.0).pb(2.0).child(text(title.to_owned()).font(k.ty.text_small_medium).color(k.c.text_muted))
}

/// Draws one selectable option row inside the quick switcher listbox.
fn item_row(home: &Home, item: &QuickItem, is_selected: bool, compact: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = item.id;
    let py = if compact { 5.0 } else { 7.0 };
    let avatar_size = k.text_size(if compact { 20.0 } else { 24.0 }).min(32.0);
    let icon_size = k.text_size(16.0).min(22.0);

    let (leading, title, detail, trailing, a11y_label, bold) = match &item.kind {
        QuickKind::Channel { channel, joined, unread, mentions, muted } => {
            let leading = row()
                .size(avatar_size, avatar_size)
                .center()
                .child(icon(widgets::channel_icon(channel.kind), icon_size).color(if *unread { k.c.text_base } else { k.c.icon_muted }))
                .a11y_hidden();
            let detail = if !channel.purpose.is_empty() {
                channel.purpose.clone()
            } else if channel.member_count == 1 {
                "1 member".to_owned()
            } else {
                format!("{} members", channel.member_count)
            };
            let trailing = if *mentions > 0 && !*muted {
                Some(widgets::badge(k, *mentions))
            } else if !*joined {
                Some(Badge::new("Join").variant(BadgeVariant::Subtle).build(k))
            } else if *unread {
                Some(Badge::new("Unread").variant(BadgeVariant::Accent).build(k))
            } else {
                None
            };
            let label = format!("#{}{}", channel.name, if *joined { "" } else { ", not joined" });
            (leading, channel.name.clone(), detail, trailing, label, *unread)
        }
        QuickKind::Direct { channel, member, active, unread, mentions, muted } => {
            let name = home.channel_title(channel);
            let leading = match member {
                Some(person) => row()
                    .size(avatar_size, avatar_size)
                    .center()
                    .child(avatar::member(k, person, avatar_size))
                    .child(
                        el().pin(None, None, Some(-2.0), Some(-2.0))
                            .padding(1.5)
                            .radius(6.0)
                            .fill(k.c.bg_base)
                            .child(avatar::presence(k, *active)),
                    )
                    .a11y_hidden(),
                None => row()
                    .size(avatar_size, avatar_size)
                    .radius(6.0)
                    .center()
                    .fill(k.c.layer_03)
                    .child(text(channel.dm_members.len().saturating_sub(1).to_string()).font(k.ty.text_small_medium).color(k.c.text_base))
                    .a11y_hidden(),
            };
            let detail = member.as_ref().map(|m| m.title.clone()).unwrap_or_else(|| "Group direct message".to_owned());
            let trailing = if *mentions > 0 && !*muted {
                Some(widgets::badge(k, *mentions))
            } else if *unread {
                Some(Badge::new("Unread").variant(BadgeVariant::Accent).build(k))
            } else {
                None
            };
            let label = format!("{name}, direct message");
            (leading, name, detail, trailing, label, *unread)
        }
        QuickKind::Member { member, active } => {
            let leading = row()
                .size(avatar_size, avatar_size)
                .center()
                .child(avatar::member(k, member, avatar_size))
                .children((!member.bot).then(|| {
                    el().pin(None, None, Some(-2.0), Some(-2.0))
                        .padding(1.5)
                        .radius(6.0)
                        .fill(k.c.bg_base)
                        .child(avatar::presence(k, *active))
                }))
                .a11y_hidden();
            let detail = if !member.title.is_empty() {
                member.title.clone()
            } else if !member.bot && member.full_name != member.display_name {
                member.full_name.clone()
            } else {
                String::new()
            };
            let trailing = Some(text(if member.bot { "Profile" } else { "Message" }).font(k.ty.text_small).color(k.c.text_muted));
            let label = if member.bot { format!("{}, App", member.display_name) } else { format!("{}, person", member.display_name) };
            (leading, member.display_name.clone(), detail, trailing, label, false)
        }
        QuickKind::File { file, channel, .. } => {
            let leading =
                row().size(avatar_size, avatar_size).center().child(icon(&icons::FILE, icon_size).color(k.c.icon_muted)).a11y_hidden();
            let ch_label = if channel.kind.is_direct() { home.channel_title(channel) } else { format!("#{}", channel.name) };
            let detail = format!("{} · {}", ch_label, format_bytes(u64::try_from(file.size).unwrap_or(0)));
            let trailing = Some(Badge::new("File").variant(BadgeVariant::Neutral).build(k));
            let label = format!("{}, file in {ch_label}", file.name);
            (leading, file.name.clone(), detail, trailing, label, false)
        }
        QuickKind::SearchMessages { query } => {
            let leading =
                row().size(avatar_size, avatar_size).center().child(icon(&icons::SEARCH, icon_size).color(k.c.text_accent)).a11y_hidden();
            let title = format!("Search messages for \"{query}\"");
            let detail = format!("Search all messages and files ({})", shortcuts::hint(ShortcutId::SearchConversation));
            let trailing = Some(Keybind::new(&["↵"]).build(k));
            (leading, title.clone(), detail, trailing, title, true)
        }
    };

    let is_bot_member = matches!(&item.kind, QuickKind::Member { member, .. } if member.bot);
    let title_font = if bold { k.text(TextStyle::new(14.0, 650.0)) } else { k.ty.ui_medium };
    let title_color = if matches!(item.kind, QuickKind::SearchMessages { .. }) { k.c.text_accent } else { k.c.text_base };

    let title_el = if is_bot_member {
        row().gap(6.0).center_y().min_w(0.0).child(text(title).font(title_font).color(title_color).truncate()).child(widgets::app_badge(k))
    } else {
        text(title).font(title_font).color(title_color).truncate()
    };
    let mut content = col().grow(1.0).min_w(0.0).gap(1.0).child(title_el);
    if !detail.is_empty() {
        content = content.child(text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate());
    }

    let mut base = row()
        .key(id.dom_key())
        .w_full()
        .px(10.0)
        .py(py)
        .gap(10.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("option")
        .label(a11y_label)
        .a11y_selected(is_selected)
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| s.quick_switcher_activate(id, tx))
        .on_key(move |s: &mut App, event, tx| match event.key {
            Key::Down if event.mods == Mods::NONE => {
                s.quick_switcher_move(1, tx);
                true
            }
            Key::Up if event.mods == Mods::NONE => {
                s.quick_switcher_move(-1, tx);
                true
            }
            Key::Home if event.mods == Mods::NONE => {
                s.quick_switcher_edge(false, tx);
                true
            }
            Key::End if event.mods == Mods::NONE => {
                s.quick_switcher_edge(true, tx);
                true
            }
            _ => false,
        })
        .child(leading)
        .child(content);
    if is_selected {
        base = base.fill(k.c.layer_02);
    }
    if let Some(end) = trailing {
        base = base.child(end);
    }
    base
}
