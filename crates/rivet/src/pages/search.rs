//! Message, file, channel, and people search: full results page, docked results pane, filter
//! menus kept in lockstep with typed modifiers and removable chips, infinite scroll, and in-place
//! message jumping.

use jiff::SignedDuration;
use rivet_core::channel::{Channel, ChannelKind};
use rivet_core::search::{
    AuthorFilter, Day, Excerpt, FileHit, Files, Has, InFilter, Is, MAX_QUICK_PAGE, MessageHit, Messages, Query, Quick, Sort,
};
use rivet_core::workspace::Role;
use rivet_core::{EventSeq, MessageId};
use rune::{El, HasPopup, Key, Mods, ScrollSpec, TextEdit, TextHighlight, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::{Toolbar, toolbar_height};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem, ScrollBar, SegmentedControl, Spinner, TextInput,
};

use crate::actions::ReadTarget;
use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::find::{
    FilterChip, SEARCH_DEBOUNCE, SEARCH_PAGE, SearchMenu, SearchTab, SearchViewMode, apply_chip_to_text, chips_from_query,
    clear_filters_keep_terms, format_member_local_time, plain_terms, remove_chip_from_text, toggle_chip_in_text,
};
use crate::icons;
use crate::link::MessageLink;
use crate::pages::profile;
use crate::preferences::Density;
use crate::ui::{Ui, avatar, emoji, time, widgets};

/// Element key for the search query input.
pub const INPUT_KEY: &str = "search-query";
/// Element key for the scrollable results container.
pub const RESULTS_SCROLL_KEY: &str = "search-results-scroll";
/// Element key for the results list focus container.
pub const RESULTS_LIST_KEY: &str = "search-results-list";

impl App {
    /// Opens Message search pre-scoped to the open conversation (`Ctrl+F` / `Cmd+F`).
    pub fn open_search_in_current_conversation(&mut self, tx: &mut Tx) {
        if !self.leave_canvas_tx(Self::open_search_in_current_conversation) {
            return;
        }
        let Some(home) = &self.home else { return };
        let scope = home.channel().and_then(|channel| match channel.kind {
            ChannelKind::Public | ChannelKind::Private => Some(InFilter::Channel { name: channel.name.clone() }.to_string()),
            ChannelKind::Dm => home.other_person(channel).map(|member| InFilter::Direct { name: member.display_name.clone() }.to_string()),
            ChannelKind::Group => None,
        });
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.browser.is_page() {
            self.browser.close();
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
        if self.search.return_focus.is_none() {
            self.search.return_focus = self.default_return_focus();
        }
        self.search.mode = Some(SearchViewMode::Page);
        self.search.menu = None;
        self.search.tab = SearchTab::Messages;
        if let Some(prefix) = scope {
            let text = format!("{prefix} ");
            self.search.query = TextEdit::new(text);
            self.search.clear_results();
        }
        tx.focus_when_shown(INPUT_KEY, false);
    }

    /// Opens Message search with `query` and immediately runs the search.
    pub fn open_search_with_query(&mut self, query: String, tx: &mut Tx) {
        let deferred = query.clone();
        if !self.leave_canvas_tx(move |s, tx| s.open_search_with_query(deferred.clone(), tx)) {
            return;
        }
        self.show_search_query(query);
        tx.focus_when_shown(INPUT_KEY, false);
    }

    /// Runs a query from a command or the search control.
    pub(crate) fn show_search_query(&mut self, query: String) {
        let deferred = query.clone();
        if !self.leave_canvas(move |s| s.show_search_query(deferred.clone())) {
            return;
        }
        if self.home.is_none() {
            return;
        }
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.browser.is_page() {
            self.browser.close();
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
        if self.search.return_focus.is_none() {
            self.search.return_focus = self.default_return_focus();
        }
        self.search.mode = Some(SearchViewMode::Page);
        self.search.menu = None;
        self.search.tab = SearchTab::Messages;
        self.search.query = TextEdit::new(query);
        self.submit_search();
    }

    /// Expands docked search results back into the full search page.
    pub fn expand_search_page(&mut self, tx: &mut Tx) {
        if self.search.is_open() {
            self.workspace_settings = None;
            self.inspector_over_utility = false;
            if self.file_browser.open {
                self.file_browser.close();
            }
            if let Some(home) = &mut self.home {
                home.later.open = false;
                home.later.schedule_menu = None;
                home.activity.close();
                home.threads_page.close();
            }
            self.search.mode = Some(SearchViewMode::Page);
            self.search.menu = None;
            tx.focus_when_shown(INPUT_KEY, false);
        }
    }

    /// Closes Message search (page or docked pane) and restores focus.
    pub fn close_search(&mut self, tx: &mut Tx) {
        let return_focus = self.search.return_focus.take();
        self.search.close();
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Schedules a debounced search after the search input text changes.
    pub fn search_query_changed(&mut self) {
        let parsed = Query::parse(&self.search.query.text);
        if parsed.is_empty() {
            self.search.clear_results();
            return;
        }
        let due = self.now.saturating_add(SEARCH_DEBOUNCE).unwrap_or(jiff::Timestamp::MAX);
        let debounce_gen = self.search.debounce.schedule(due);
        let delay = std::time::Duration::from_millis(SEARCH_DEBOUNCE.as_millis().max(0) as u64);
        self.backend.delay(delay, move |app| app.run_debounced_search(debounce_gen));
    }

    /// Fires the debounced search when `debounce_gen` has not already been consumed.
    pub(crate) fn run_debounced_search(&mut self, debounce_gen: u64) {
        if !self.search.is_open() || !self.search.debounce.take(debounce_gen) {
            return;
        }
        self.dispatch_search();
    }

    /// Runs the search immediately (for Enter, recent search click, filter toggle, or sort change)
    /// and saves non-empty queries in local recent searches.
    pub fn submit_search(&mut self) {
        self.search.debounce.cancel();
        let raw = self.search.query.text.trim().to_owned();
        if Query::parse(&raw).is_empty() {
            self.search.clear_results();
            return;
        }
        self.record_recent_search(&raw);
        self.dispatch_search();
    }

    /// Sends `search.messages`, `search.files`, and (when plain text terms exist) `search.quick`
    /// under one fresh generation so late answers from older queries are always discarded.
    pub(crate) fn dispatch_search(&mut self) {
        let raw = self.search.query.text.trim().to_owned();
        let parsed = Query::parse(&raw);
        if parsed.is_empty() || self.home.is_none() {
            self.search.clear_results();
            return;
        }

        self.search.request_gen = self.search.request_gen.wrapping_add(1);
        let generation = self.search.request_gen;
        self.search.submitted_query = raw.clone();
        self.search.selected = None;
        self.search.messages.start_fresh();
        self.search.files.start_fresh();
        self.search.quick_error = None;

        let zone = self.zone.iana_name().map(str::to_owned);
        let sort = self.search.sort;

        crate::actions::search::dispatch_messages(
            self,
            Messages { query: raw.clone(), zone: zone.clone(), sort, after: None, limit: Some(SEARCH_PAGE) },
            ReadTarget::Window,
            move |app| app.search.is_open() && app.search.request_gen == generation,
            move |app, answer| {
                if !app.search.is_open() || app.search.request_gen != generation {
                    return;
                }
                app.search.messages.loading = false;
                match answer {
                    Ok(page) => {
                        app.search.messages.hits = page.hits;
                        app.search.messages.next = page.next;
                        app.search.messages.error = None;
                    }
                    Err(error) => {
                        app.search.messages.hits.clear();
                        app.search.messages.next = None;
                        app.search.messages.error = Some(error.message);
                    }
                }
            },
        );

        crate::actions::search::dispatch_files(
            self,
            Files { query: raw, zone, sort, after: None, limit: Some(SEARCH_PAGE) },
            move |app| app.search.is_open() && app.search.request_gen == generation,
            move |app, answer| {
                if !app.search.is_open() || app.search.request_gen != generation {
                    return;
                }
                app.search.files.loading = false;
                match answer {
                    Ok(page) => {
                        app.search.files.hits = page.hits;
                        app.search.files.next = page.next;
                        app.search.files.error = None;
                    }
                    Err(error) => {
                        app.search.files.hits.clear();
                        app.search.files.next = None;
                        app.search.files.error = Some(error.message);
                    }
                }
            },
        );

        let terms = plain_terms(&parsed);
        if terms.trim().is_empty() {
            self.search.server_channels.clear();
            self.search.server_members.clear();
            self.search.quick_loading = false;
        } else {
            self.search.quick_loading = true;
            crate::actions::search::dispatch_quick(self, Quick { text: terms, limit: Some(MAX_QUICK_PAGE) }, move |app, answer| {
                if !app.search.is_open() || app.search.request_gen != generation {
                    return;
                }
                app.search.quick_loading = false;
                match answer {
                    Ok(output) => {
                        app.search.server_channels = output.channels;
                        app.search.server_members = output.members;
                        app.search.quick_error = None;
                    }
                    Err(error) => {
                        app.search.server_channels.clear();
                        app.search.server_members.clear();
                        app.search.quick_error = Some(error.message);
                    }
                }
            });
        }
    }

    /// Loads the next page of Messages or Files when scrolling near the end of results.
    pub fn load_more_search(&mut self) {
        if !self.search.is_open() || self.search.submitted_query.is_empty() {
            return;
        }
        let generation = self.search.request_gen;
        let query = self.search.submitted_query.clone();
        let zone = self.zone.iana_name().map(str::to_owned);
        let sort = self.search.sort;

        match self.search.tab {
            SearchTab::Messages => {
                if self.search.messages.loading || self.search.messages.loading_more || self.search.messages.more_error.is_some() {
                    return;
                }
                let Some(after) = self.search.messages.next.clone() else { return };
                self.search.messages.loading_more = true;
                crate::actions::search::dispatch_messages(
                    self,
                    Messages { query, zone, sort, after: Some(after), limit: Some(SEARCH_PAGE) },
                    ReadTarget::Window,
                    move |app| app.search.is_open() && app.search.request_gen == generation,
                    move |app, answer| {
                        if !app.search.is_open() || app.search.request_gen != generation {
                            return;
                        }
                        app.search.messages.loading_more = false;
                        match answer {
                            Ok(page) => {
                                for hit in page.hits {
                                    if app.search.messages.hits.iter().all(|old| old.message.id != hit.message.id) {
                                        app.search.messages.hits.push(hit);
                                    }
                                }
                                app.search.messages.next = page.next;
                                app.search.messages.more_error = None;
                            }
                            Err(error) => {
                                app.search.messages.more_error = Some(error.message);
                            }
                        }
                    },
                );
            }
            SearchTab::Files => {
                if self.search.files.loading || self.search.files.loading_more || self.search.files.more_error.is_some() {
                    return;
                }
                let Some(after) = self.search.files.next.clone() else { return };
                self.search.files.loading_more = true;
                crate::actions::search::dispatch_files(
                    self,
                    Files { query, zone, sort, after: Some(after), limit: Some(SEARCH_PAGE) },
                    move |app| app.search.is_open() && app.search.request_gen == generation,
                    move |app, answer| {
                        if !app.search.is_open() || app.search.request_gen != generation {
                            return;
                        }
                        app.search.files.loading_more = false;
                        match answer {
                            Ok(page) => {
                                for hit in page.hits {
                                    if app.search.files.hits.iter().all(|old| old.file.id != hit.file.id) {
                                        app.search.files.hits.push(hit);
                                    }
                                }
                                app.search.files.next = page.next;
                                app.search.files.more_error = None;
                            }
                            Err(error) => {
                                app.search.files.more_error = Some(error.message);
                            }
                        }
                    },
                );
            }
            SearchTab::Channels | SearchTab::People => {}
        }
    }

    /// Retries loading the next page after a pagination failure on the active tab.
    pub fn retry_more_search(&mut self) {
        match self.search.tab {
            SearchTab::Messages => self.search.messages.more_error = None,
            SearchTab::Files => self.search.files.more_error = None,
            SearchTab::Channels | SearchTab::People => return,
        }
        self.load_more_search();
    }

    /// Adds or toggles `chip` in the search query text and re-runs search immediately.
    pub fn toggle_search_filter(&mut self, chip: FilterChip) {
        let updated = toggle_chip_in_text(&self.search.query.text, chip);
        self.set_search_text_and_run(updated);
    }

    /// Applies `chip` (replacing conflicting date modifiers) and re-runs search immediately.
    pub fn set_search_filter(&mut self, chip: FilterChip) {
        let updated = apply_chip_to_text(&self.search.query.text, chip);
        self.set_search_text_and_run(updated);
    }

    /// Removes `chip` from the search query text and re-runs search (or clears if empty).
    pub fn remove_search_filter(&mut self, chip: &FilterChip) {
        let updated = remove_chip_from_text(&self.search.query.text, chip);
        self.set_search_text_and_run(updated);
    }

    /// Clears all date filters (`on:`, `after:`, `before:`) from the search query.
    pub fn clear_search_date_filters(&mut self) {
        let mut parsed = Query::parse(&self.search.query.text);
        parsed.on = None;
        parsed.after = None;
        parsed.before = None;
        self.set_search_text_and_run(parsed.to_string());
    }

    /// Clears all structured filters while keeping plain text terms.
    pub fn clear_all_search_filters(&mut self) {
        let updated = clear_filters_keep_terms(&self.search.query.text);
        self.set_search_text_and_run(updated);
    }

    /// Updates `search.query`, closes any open filter menu, and runs or clears search cleanly.
    fn set_search_text_and_run(&mut self, updated: String) {
        self.search.menu = None;
        self.search.query = TextEdit::new(updated.clone());
        if Query::parse(&updated).is_empty() {
            self.search.clear_results();
        } else {
            self.submit_search();
        }
    }

    /// Changes result sort order (`Relevance` or `Newest`) and re-runs the active search.
    pub fn set_search_sort(&mut self, sort: Sort) {
        self.search.menu = None;
        if self.search.sort == sort {
            return;
        }
        self.search.sort = sort;
        if !Query::parse(&self.search.query.text).is_empty() {
            self.dispatch_search();
        }
    }

    /// Switches the active search results tab and resets list selection.
    pub fn set_search_tab(&mut self, tab: SearchTab) {
        if self.search.tab != tab {
            self.search.tab = tab;
            self.search.selected = None;
            if tab == SearchTab::Messages {
                self.request_preview_images();
            }
        }
    }

    /// Prepares read-only preview when `channel` is an unjoined public channel, then jumps to
    /// `message` via [`App::open_message_link`].
    pub(crate) fn open_result_message(
        &mut self,
        channel: &Channel,
        message: MessageId,
        thread: Option<MessageId>,
        seq: Option<EventSeq>,
        tx: &mut Tx,
    ) {
        let Some(home) = &self.home else { return };
        let workspace = home.store.workspace().id;
        let joined = home.store.channel(channel.id).is_some();
        if !joined {
            if channel.kind == ChannelKind::Public && home.store.me().role > Role::Guest {
                self.enter_channel_preview(channel.clone());
            } else {
                self.toast_error("Join that channel first to open this message.");
                return;
            }
        }
        self.open_message_link(MessageLink { workspace, channel: channel.id, message, thread, seq }, tx);
    }

    /// Opens message hit at `index` in place while keeping search results docked beside it.
    pub fn open_search_message(&mut self, index: usize, tx: &mut Tx) {
        let Some(hit) = self.search.messages.hits.get(index).cloned() else { return };
        let query = self.search.submitted_query.clone();
        if !query.is_empty() {
            self.record_recent_search(&query);
        }
        self.profile.open = None;
        self.search.selected = Some(index);
        self.search.active_message = Some(hit.message.id);
        self.search.mode = Some(SearchViewMode::Docked);
        self.search.menu = None;
        self.pane.set_open(true);
        self.open_result_message(&hit.channel, hit.message.id, hit.message.thread, Some(hit.message.seq), tx);
    }

    /// Opens file hit at `index` by jumping to the message where it was shared, keeping search docked.
    pub fn open_search_file(&mut self, index: usize, tx: &mut Tx) {
        let Some(hit) = self.search.files.hits.get(index).cloned() else { return };
        let query = self.search.submitted_query.clone();
        if !query.is_empty() {
            self.record_recent_search(&query);
        }
        self.profile.open = None;
        self.search.selected = Some(index);
        self.search.active_message = Some(hit.message);
        self.search.mode = Some(SearchViewMode::Docked);
        self.search.menu = None;
        self.pane.set_open(true);
        self.open_result_message(&hit.channel, hit.message, hit.thread, hit.seq, tx);
    }

    /// Jumps directly to the previous (`delta == -1`) or next (`delta == 1`) message/file hit
    /// while keeping search results open.
    pub fn step_active_search_result(&mut self, delta: isize, tx: &mut Tx) {
        match self.search.tab {
            SearchTab::Messages => {
                let len = self.search.messages.hits.len();
                if len == 0 {
                    return;
                }
                let current = self
                    .search
                    .active_message
                    .and_then(|id| self.search.messages.hits.iter().position(|h| h.message.id == id))
                    .or(self.search.selected)
                    .unwrap_or(0);
                let next = current.saturating_add_signed(delta).min(len - 1);
                self.open_search_message(next, tx);
            }
            SearchTab::Files => {
                let len = self.search.files.hits.len();
                if len == 0 {
                    return;
                }
                let current = self
                    .search
                    .active_message
                    .and_then(|id| self.search.files.hits.iter().position(|h| h.message == id))
                    .or(self.search.selected)
                    .unwrap_or(0);
                let next = current.saturating_add_signed(delta).min(len - 1);
                self.open_search_file(next, tx);
            }
            SearchTab::Channels | SearchTab::People => {}
        }
    }

    /// Moves keyboard selection inside the active search results tab by `delta`.
    pub fn move_search_selection(&mut self, delta: isize, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let len = self.search.active_count(home);
        if len == 0 {
            self.search.selected = None;
            return;
        }
        let next = match self.search.selected {
            Some(cur) => cur.saturating_add_signed(delta).min(len - 1),
            None if delta < 0 => len - 1,
            None => 0,
        };
        self.search.selected = Some(next);
        tx.scroll_into_view_in(RESULTS_SCROLL_KEY, result_row_key(self.search.tab, next));
    }

    /// Moves keyboard selection inside the active search results tab to the first or last item.
    pub fn edge_search_selection(&mut self, end: bool, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let len = self.search.active_count(home);
        if len == 0 {
            self.search.selected = None;
            return;
        }
        let next = if end { len - 1 } else { 0 };
        self.search.selected = Some(next);
        tx.scroll_into_view_in(RESULTS_SCROLL_KEY, result_row_key(self.search.tab, next));
    }

    /// Activates the currently selected item in the active search results tab.
    pub fn activate_search_selection(&mut self, tx: &mut Tx) {
        let Some(idx) = self.search.selected else { return };
        match self.search.tab {
            SearchTab::Messages => self.open_search_message(idx, tx),
            SearchTab::Files => self.open_search_file(idx, tx),
            SearchTab::Channels => {
                let channel = self.home.as_ref().and_then(|home| self.search.channel_matches(home).get(idx).cloned());
                if let Some(qc) = channel {
                    self.search.close();
                    self.open_channel(qc.channel.id);
                }
            }
            SearchTab::People => {
                let member = self.home.as_ref().and_then(|home| self.search.member_matches(home).get(idx).cloned());
                if let Some(member) = member {
                    self.open_member_profile(member.id);
                }
            }
        }
    }
}

/// Stable element key for result row `index` in `tab`.
#[must_use]
pub fn result_row_key(tab: SearchTab, index: usize) -> String {
    let prefix = match tab {
        SearchTab::Messages => "search-msg",
        SearchTab::Files => "search-file",
        SearchTab::Channels => "search-chan",
        SearchTab::People => "search-person",
    };
    format!("{prefix}-{index}")
}

/// Builds the workspace toolbar when Message search is in full-page mode.
pub fn toolbar(app: &App, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let title = row()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::SEARCH, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("Search").key("page-title").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"));
    let close = widgets::icon_button(k, &icons::CLOSE, "Close search", |s: &mut App, tx: &mut Tx| s.close_search(tx)).key("search-close");
    let mut bar = Toolbar::new().leading(title);
    if app.search.is_loading() {
        bar = bar.trailing(row().key("search-toolbar-busy").h(k.text_size(28.0)).px(8.0).center_y().child(widgets::busy(k, "Searching…")));
    }
    bar.trailing(close)
}

/// Draws the full-page Message search view inside the main workspace panel.
pub fn page(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let header = search_controls(app, home, false, ui);
    let body = search_results_body(app, home, false, ui);
    col()
        .key("search-page")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(header)
        .child(body.grow(1.0).min_h(0.0))
}

/// Draws the docked Search results pane in the right-hand inspector beside the conversation.
pub fn docked(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let head = row()
        .w_full()
        .h(toolbar_height(k))
        .pl(16.0)
        .pr(10.0)
        .gap(6.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(text("Search results").font(k.text(TextStyle::new(15.0, 650.0))).color(k.c.text_base).role("heading").grow(1.0).min_w(0.0))
        .child(
            widgets::quiet(k, "Expand", |s: &mut App, tx: &mut Tx| s.expand_search_page(tx))
                .key("search-expand")
                .help("Open full search page"),
        )
        .child(
            widgets::icon_button(k, &icons::CLOSE, "Close search", |s: &mut App, tx: &mut Tx| s.close_search(tx))
                .key("search-docked-close"),
        );

    let controls = search_controls(app, home, true, ui);
    let body = search_results_body(app, home, true, ui);

    col().key("search-docked").w_full().h_full().min_h(0.0).pb(8.0).child(head).child(controls).child(body.grow(1.0).min_h(0.0))
}

/// Compact top strip shown above the conversation when search is docked in a narrow window so the
/// next or previous result remains one press away.
pub fn narrow_strip(app: &App, _home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let (pos, total) = match app.search.tab {
        SearchTab::Messages => {
            let total = app.search.messages.hits.len();
            let pos =
                app.search.active_message.and_then(|id| app.search.messages.hits.iter().position(|h| h.message.id == id)).map(|i| i + 1);
            (pos, total)
        }
        SearchTab::Files => {
            let total = app.search.files.hits.len();
            let pos = app.search.active_message.and_then(|id| app.search.files.hits.iter().position(|h| h.message == id)).map(|i| i + 1);
            (pos, total)
        }
        SearchTab::Channels | SearchTab::People => (None, 0),
    };
    let summary = match pos {
        Some(n) if total > 0 => format!("Search \"{}\" · {n} of {total}", app.search.submitted_query),
        _ => format!("Search \"{}\"", app.search.submitted_query),
    };
    row()
        .key("search-narrow-strip")
        .w_full()
        .px(16.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .role("region")
        .label("Search results navigation")
        .child(text(summary).font(k.ty.text_small_medium).color(k.c.text_base).truncate().grow(1.0).min_w(120.0))
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(
                    widgets::secondary(k, "Prev", |s: &mut App, tx: &mut Tx| s.step_active_search_result(-1, tx)).key("search-strip-prev"),
                )
                .child(
                    widgets::secondary(k, "Next", |s: &mut App, tx: &mut Tx| s.step_active_search_result(1, tx)).key("search-strip-next"),
                )
                .child(widgets::quiet(k, "Results", |s: &mut App, tx: &mut Tx| s.expand_search_page(tx)).key("search-strip-expand"))
                .child(widgets::icon_button(k, &icons::CLOSE, "Close search", |s: &mut App, tx: &mut Tx| s.close_search(tx))),
        )
}

/// Draws the search input, filter menus, removable chips, tabs with counts, and sort menu.
fn search_controls(app: &App, home: &Home, docked: bool, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let state = &app.search;
    let parsed = Query::parse(&state.query.text);
    let chips = chips_from_query(&parsed);
    let px = if docked { 12.0 } else { 20.0 };

    let input = TextInput::new(&state.query)
        .label("Search messages, files, channels, and people")
        .placeholder("Search messages, or try from:@name in:#channel has:file…")
        .width(None)
        .on_edit(|s: &mut App| &mut s.search.query)
        .on_change(|s: &mut App, _| s.search_query_changed())
        .on_submit(|s: &mut App, _| s.submit_search())
        .build(k)
        .key(INPUT_KEY)
        .landmark_entry()
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Down && event.mods == Mods::NONE {
                s.move_search_selection(1, tx);
                tx.focus(RESULTS_LIST_KEY, true);
                return true;
            }
            // A focused field would use the first Escape to drop its focus, and the page would stay.
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        });

    let slot_w = k.text_size(28.0);
    let input_trailing = if state.is_loading() {
        row()
            .key("search-input-spinner")
            .size(slot_w, slot_w)
            .center()
            .role("status")
            .label("Searching")
            .child(Spinner::new().size(k.text_size(14.0)).build(k))
    } else if !state.query.text.is_empty() {
        widgets::icon_button(k, &icons::CLOSE, "Clear search", |s: &mut App, tx: &mut Tx| {
            s.search.query = TextEdit::default();
            s.search.clear_results();
            tx.focus(INPUT_KEY, false);
        })
        .key("search-clear")
    } else {
        el().size(slot_w, slot_w)
    };

    let mut search_row = row().w_full().gap(8.0).center_y().child(input.grow(1.0).min_w(0.0)).child(input_trailing);
    if !docked {
        search_row = search_row.child(widgets::primary(k, "Search", |s: &mut App| s.submit_search()).key("search-submit"));
    }

    // Filter dropdown menus + sort selector.
    let from_menu = build_from_menu(app, home, &parsed, ui);
    let in_menu = build_in_menu(app, home, &parsed, ui);
    let date_menu = build_date_menu(app, &parsed, ui);
    let has_menu = build_has_menu(app, &parsed, ui);
    let sort_menu = build_sort_menu(app, ui);

    let filter_bar = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(from_menu)
        .child(in_menu)
        .child(date_menu)
        .child(has_menu)
        .child(el().grow(1.0).min_w(8.0))
        .child(sort_menu);

    // Removable filter chips kept in step with the query text.
    let chip_bar = (!chips.is_empty()).then(|| {
        let mut bar = row().key("search-chips").w_full().gap(6.0).center_y().flex_wrap().role("group").label("Active filters");
        for chip in &chips {
            bar = bar.child(removable_chip(k, chip));
        }
        if chips.len() > 1 {
            bar = bar.child(widgets::quiet(k, "Clear filters", |s: &mut App| s.clear_all_search_filters()).key("search-clear-filters"));
        }
        bar
    });

    // Category tabs with API counts. In the narrower docked pane, natural-width wrapping tabs keep
    // every label readable without equal-width ellipsis truncation.
    let tabs_el = if docked {
        let mut strip = row().key("search-tabs").w_full().gap(4.0).flex_wrap().role("tablist").label("Search result categories");
        for tab in SearchTab::ALL {
            let active = state.tab == tab;
            let count = state.tab_count(tab, home);
            let mut btn = row()
                .key(tab.key())
                .h(k.text_size(26.0))
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.sm)
                .hover_fill(k.c.hover)
                .role("tab")
                .a11y_selected(active)
                .label(match &count {
                    Some(c) => format!("{}, {c}", tab.label()),
                    None => tab.label().to_owned(),
                })
                .focusable(true)
                .on_press(move |s: &mut App| s.set_search_tab(tab))
                .child(
                    text(tab.label())
                        .font(if active { k.ty.text_small_medium } else { k.ty.text_small })
                        .color(if active { k.c.text_base } else { k.c.text_muted })
                        .a11y_hidden(),
                );
            if active {
                btn = btn.fill(k.c.layer_02).border(1.0, k.c.border_weak);
            }
            if let Some(c) = count {
                btn = btn.child(Badge::new(c).variant(BadgeVariant::Subtle).mono().build(k).a11y_hidden());
            }
            strip = strip.child(btn);
        }
        strip
    } else {
        let labels: [&str; 4] =
            [SearchTab::Messages.label(), SearchTab::Files.label(), SearchTab::Channels.label(), SearchTab::People.label()];
        let mut tabs = SegmentedControl::new(&labels, Some(state.tab.index()))
            .key("search-tabs")
            .label("Search result categories")
            .as_tabs()
            .fit()
            .scrolls(true)
            .on_pick(|s: &mut App, idx: usize, _| s.set_search_tab(SearchTab::from_index(idx)));
        for tab in SearchTab::ALL {
            tabs = tabs.segment_key(tab.index(), tab.key());
            if let Some(count) = state.tab_count(tab, home) {
                tabs = tabs.trailing(tab.index(), Badge::new(count).variant(BadgeVariant::Subtle).mono().build(k));
            }
        }
        row().w_full().child(tabs.build(k))
    };

    col()
        .w_full()
        .px(px)
        .py(if docked { 10.0 } else { 14.0 })
        .gap(if docked { 8.0 } else { 10.0 })
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(search_row)
        .child(filter_bar)
        .children(chip_bar)
        .child(tabs_el)
}

/// Builds a small compact filter button that opens one of [`SearchMenu`].
fn filter_trigger(k: &Kit, key: &'static str, label: &str, active: bool, open: bool, menu: SearchMenu) -> El {
    let variant = if active { ButtonVariant::Contrast } else { ButtonVariant::Neutral };
    let chevron_size = k.text_size(13.0);
    Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Small)
        .trailing_with(move |ink| icon(&icons::CHEVRON_DOWN, chevron_size).color(ink))
        .on_press(move |s: &mut App| {
            s.search.menu = if s.search.menu == Some(menu) { None } else { Some(menu) };
        })
        .build(k)
        .key(key)
        .has_popup(HasPopup::Menu)
        .expanded(open)
}

/// Builds the `From` author filter menu (`from:me`, `from:@name`).
fn build_from_menu(app: &App, home: &Home, parsed: &Query, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let open = app.search.menu == Some(SearchMenu::From);
    let trigger = filter_trigger(k, "search-filter-from", "From", !parsed.from.is_empty(), open, SearchMenu::From);
    let mut menu = Menu::new("search-menu-from")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(200.0))
        .on_close(|s: &mut App| {
            if s.search.menu == Some(SearchMenu::From) {
                s.search.menu = None;
            }
        })
        .item(
            MenuItem::new("Me (from:me)")
                .key("filter-from-me")
                .checked(parsed.from.contains(&AuthorFilter::Me))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::From(AuthorFilter::Me))),
        )
        .separator();

    let mut members: Vec<_> = home.store.members().filter(|m| !m.deactivated).collect();
    members.sort_by_cached_key(|m| m.display_name.to_lowercase());
    for member in members.into_iter().take(15) {
        let filter = AuthorFilter::Member { name: member.display_name.clone() };
        let checked = parsed.from.contains(&filter);
        menu = menu.item(
            MenuItem::new(format!("@{}", member.display_name))
                .key(format!("filter-from-{}", member.id))
                .checked(checked)
                .on_select(move |s: &mut App| s.toggle_search_filter(FilterChip::From(filter.clone()))),
        );
    }
    menu.build(k, &mut ui.layer)
}

/// Builds the `In` channel and DM filter menu (`in:#channel`, `in:@name`).
fn build_in_menu(app: &App, home: &Home, parsed: &Query, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let open = app.search.menu == Some(SearchMenu::In);
    let trigger = filter_trigger(k, "search-filter-in", "In", !parsed.r#in.is_empty(), open, SearchMenu::In);
    let mut menu = Menu::new("search-menu-in").trigger(trigger).open(open).min_width(k.text_size(210.0)).on_close(|s: &mut App| {
        if s.search.menu == Some(SearchMenu::In) {
            s.search.menu = None;
        }
    });

    let mut named: Vec<_> = home.store.channels().filter(|e| !e.channel.kind.is_direct()).collect();
    named.sort_by(|a, b| a.channel.name.cmp(&b.channel.name));
    for entry in named.into_iter().take(15) {
        let filter = InFilter::Channel { name: entry.channel.name.clone() };
        let checked = parsed.r#in.contains(&filter);
        menu = menu.item(
            MenuItem::new(format!("#{}", entry.channel.name))
                .key(format!("filter-in-{}", entry.channel.id))
                .checked(checked)
                .on_select(move |s: &mut App| s.toggle_search_filter(FilterChip::In(filter.clone()))),
        );
    }
    let dms: Vec<_> =
        home.store.channels().filter(|e| e.channel.kind == ChannelKind::Dm).filter_map(|e| home.other_person(&e.channel)).take(8).collect();
    if !dms.is_empty() {
        menu = menu.separator();
        for person in dms {
            let filter = InFilter::Direct { name: person.display_name.clone() };
            let checked = parsed.r#in.contains(&filter);
            menu = menu.item(
                MenuItem::new(format!("@{}", person.display_name))
                    .key(format!("filter-in-dm-{}", person.id))
                    .checked(checked)
                    .on_select(move |s: &mut App| s.toggle_search_filter(FilterChip::In(filter.clone()))),
            );
        }
    }
    menu.build(k, &mut ui.layer)
}

/// Builds the `Date` filter menu (`on:today`, `on:yesterday`, past 7/30 days, `before:today`).
fn build_date_menu(app: &App, parsed: &Query, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let open = app.search.menu == Some(SearchMenu::Date);
    let has_date = parsed.on.is_some() || parsed.after.is_some() || parsed.before.is_some();
    let trigger = filter_trigger(k, "search-filter-date", "Date", has_date, open, SearchMenu::Date);

    let week_ago = app.now.saturating_sub(SignedDuration::from_hours(24 * 7)).map(|ts| app.zone.to_datetime(ts).date()).ok();
    let month_ago = app.now.saturating_sub(SignedDuration::from_hours(24 * 30)).map(|ts| app.zone.to_datetime(ts).date()).ok();

    let mut menu = Menu::new("search-menu-date")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(200.0))
        .on_close(|s: &mut App| {
            if s.search.menu == Some(SearchMenu::Date) {
                s.search.menu = None;
            }
        })
        .item(
            MenuItem::new("Today (on:today)")
                .key("filter-date-today")
                .checked(parsed.on == Some(Day::Today))
                .on_select(|s: &mut App| s.set_search_filter(FilterChip::On(Day::Today))),
        )
        .item(
            MenuItem::new("Yesterday (on:yesterday)")
                .key("filter-date-yesterday")
                .checked(parsed.on == Some(Day::Yesterday))
                .on_select(|s: &mut App| s.set_search_filter(FilterChip::On(Day::Yesterday))),
        );
    if let Some(d) = week_ago {
        let day = Day::Date(d);
        menu = menu.item(
            MenuItem::new(format!("Past 7 days (after:{d})"))
                .key("filter-date-week")
                .checked(parsed.after == Some(day))
                .on_select(move |s: &mut App| s.set_search_filter(FilterChip::After(day))),
        );
    }
    if let Some(d) = month_ago {
        let day = Day::Date(d);
        menu = menu.item(
            MenuItem::new(format!("Past 30 days (after:{d})"))
                .key("filter-date-month")
                .checked(parsed.after == Some(day))
                .on_select(move |s: &mut App| s.set_search_filter(FilterChip::After(day))),
        );
    }
    menu = menu.item(
        MenuItem::new("Before today (before:today)")
            .key("filter-date-before-today")
            .checked(parsed.before == Some(Day::Today))
            .on_select(|s: &mut App| s.set_search_filter(FilterChip::Before(Day::Today))),
    );
    if has_date {
        menu = menu
            .separator()
            .item(MenuItem::new("Clear date").key("filter-date-clear").on_select(|s: &mut App| s.clear_search_date_filters()));
    }
    menu.build(k, &mut ui.layer)
}

/// Builds the `Has` / `Is` filter menu (`has:link`, `has:file`, `has:reaction`, `is:thread`, emoji).
fn build_has_menu(app: &App, parsed: &Query, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let open = app.search.menu == Some(SearchMenu::Has);
    let active = !parsed.has.is_empty() || !parsed.is.is_empty();
    let trigger = filter_trigger(k, "search-filter-has", "Has", active, open, SearchMenu::Has);
    Menu::new("search-menu-has")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(210.0))
        .on_close(|s: &mut App| {
            if s.search.menu == Some(SearchMenu::Has) {
                s.search.menu = None;
            }
        })
        .item(
            MenuItem::new("Link (has:link)")
                .key("filter-has-link")
                .checked(parsed.has.contains(&Has::Link))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Has(Has::Link))),
        )
        .item(
            MenuItem::new("File (has:file)")
                .key("filter-has-file")
                .checked(parsed.has.contains(&Has::File))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Has(Has::File))),
        )
        .item(
            MenuItem::new("Reaction (has:reaction)")
                .key("filter-has-reaction")
                .checked(parsed.has.contains(&Has::Reaction))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Has(Has::Reaction))),
        )
        .item(
            MenuItem::new("In a thread (is:thread)")
                .key("filter-is-thread")
                .checked(parsed.is.contains(&Is::Thread))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Is(Is::Thread))),
        )
        .separator()
        .item(
            MenuItem::new("Reaction :+1:")
                .key("filter-has-thumbs")
                .checked(parsed.has.contains(&Has::Emoji("+1".into())))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Has(Has::Emoji("+1".into())))),
        )
        .item(
            MenuItem::new("Reaction :tada:")
                .key("filter-has-tada")
                .checked(parsed.has.contains(&Has::Emoji("tada".into())))
                .on_select(|s: &mut App| s.toggle_search_filter(FilterChip::Has(Has::Emoji("tada".into())))),
        )
        .build(k, &mut ui.layer)
}

/// Builds the sort menu (`Most relevant` vs `Newest`).
fn build_sort_menu(app: &App, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let open = app.search.menu == Some(SearchMenu::Sort);
    let label = match app.search.sort {
        Sort::Relevance => "Sort: Most relevant",
        Sort::Newest => "Sort: Newest",
    };
    let trigger = filter_trigger(k, "search-sort", label, false, open, SearchMenu::Sort);
    Menu::new("search-menu-sort")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(180.0))
        .on_close(|s: &mut App| {
            if s.search.menu == Some(SearchMenu::Sort) {
                s.search.menu = None;
            }
        })
        .item(
            MenuItem::new("Most relevant")
                .key("sort-relevance")
                .checked(app.search.sort == Sort::Relevance)
                .on_select(|s: &mut App| s.set_search_sort(Sort::Relevance)),
        )
        .item(
            MenuItem::new("Newest")
                .key("sort-newest")
                .checked(app.search.sort == Sort::Newest)
                .on_select(|s: &mut App| s.set_search_sort(Sort::Newest)),
        )
        .build(k, &mut ui.layer)
}

/// Draws one removable filter chip that removes its modifier from the query on press or Delete.
fn removable_chip(k: &Kit, chip: &FilterChip) -> El {
    let chip_for_press = chip.clone();
    let chip_for_key = chip.clone();
    let label = chip.label();
    row()
        .key(chip.dom_key())
        .h(k.text_size(24.0))
        .px(8.0)
        .gap(5.0)
        .center_y()
        .radius(k.text_size(12.0))
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("Remove filter {label}"))
        .focusable(true)
        .on_press(move |s: &mut App| s.remove_search_filter(&chip_for_press))
        .on_key(move |s: &mut App, event, _| {
            if matches!(event.key, Key::Delete | Key::Backspace) {
                s.remove_search_filter(&chip_for_key);
                return true;
            }
            false
        })
        .child(text(label).font(k.ty.text_small_medium).color(k.c.text_base).a11y_hidden())
        .child(icon(&icons::CLOSE, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
}

/// Draws the body of Message search: recent searches when empty, or the active tab's results.
fn search_results_body(app: &App, home: &Home, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let state = &app.search;
    if state.submitted_query.is_empty() {
        return recent_and_tips(app, docked, ui);
    }

    match state.tab {
        SearchTab::Messages => messages_tab(app, home, docked, ui),
        SearchTab::Files => files_tab(app, home, docked, ui),
        SearchTab::Channels => channels_tab(app, home, docked, ui),
        SearchTab::People => people_tab(app, home, docked, ui),
    }
    .role("tabpanel")
    .label(format!("{} results", state.tab.label()))
    .bg(k.c.bg_base)
}

/// Helper extension keeping panel construction concise.
trait PanelBg {
    /// Returns `self` unchanged; panels already sit on the main panel surface.
    fn bg(self, _color: rune::Color) -> Self;
}

impl PanelBg for El {
    fn bg(self, _color: rune::Color) -> Self {
        self
    }
}

/// Draws recent local searches (with individual delete and Clear all) plus filter tips.
fn recent_and_tips(app: &App, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let recent = app.recent_searches();
    let px = if docked { 12.0 } else { 20.0 };
    let mut body = col().w_full().max_w(720.0).px(px).py(16.0).gap(16.0);

    if !recent.is_empty() {
        let mut section = col().w_full().gap(6.0).child(
            row()
                .w_full()
                .center_y()
                .child(text("Recent searches").font(k.ty.text_small_medium).color(k.c.text_muted).grow(1.0))
                .child(widgets::quiet(k, "Clear recent", |s: &mut App| s.clear_recent_searches()).key("search-clear-recent")),
        );
        let mut list = col().w_full().gap(2.0).role("list").label("Recent searches");
        for (i, query) in recent.iter().enumerate() {
            let run_q = query.clone();
            let del_q = query.clone();
            list = list.child(
                row()
                    .key(format!("recent-search-{i}"))
                    .w_full()
                    .px(10.0)
                    .py(7.0)
                    .gap(10.0)
                    .center_y()
                    .radius(k.radius.md)
                    .hover_fill(k.c.hover)
                    .role("listitem")
                    .child(
                        row()
                            .key(format!("recent-search-run-{i}"))
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(10.0)
                            .center_y()
                            .role("button")
                            .label(format!("Search for {query}"))
                            .focusable(true)
                            .on_press(move |s: &mut App, tx: &mut Tx| s.open_search_with_query(run_q.clone(), tx))
                            .child(icon(&icons::CLOCK, k.text_size(15.0)).color(k.c.icon_muted).a11y_hidden())
                            .child(text(query.clone()).font(k.ty.ui).color(k.c.text_base).truncate()),
                    )
                    .child(
                        widgets::icon_button(k, &icons::CLOSE, "Remove recent search", move |s: &mut App| {
                            s.remove_recent_search(&del_q);
                        })
                        .key(format!("recent-search-remove-{i}")),
                    ),
            );
        }
        section = section.child(list);
        body = body.child(section);
    }

    let tips = [
        ("from:@name or from:me", "Messages by one person"),
        ("in:#channel or in:@name", "Limit to one conversation"),
        ("has:link  has:file  has:reaction", "Messages with links, files, or reactions"),
        ("before:2026-06-10  after:yesterday  on:today", "Narrow by date"),
        ("is:thread  \"exact phrase\"  -word", "Threads, phrases, and exclusions"),
    ];
    let mut tips_col = col().w_full().gap(6.0).child(text("Filter tips").font(k.ty.text_small_medium).color(k.c.text_muted));
    for (syntax, desc) in tips {
        tips_col = tips_col.child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .flex_wrap()
                .child(Badge::new(syntax).variant(BadgeVariant::Subtle).mono().build(k))
                .child(text(desc).font(k.ty.text_small).color(k.c.text_muted)),
        );
    }
    body = body.child(tips_col);

    widgets::scroll(k, RESULTS_SCROLL_KEY, body)
}

/// Draws the Messages tab results, loading/error/empty states, and scroll-to-load-more pagination.
fn messages_tab(app: &App, home: &Home, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let res = &app.search.messages;
    if let Some(error) = &res.error {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.submit_search()).key("search-retry");
        return widgets::empty(k, &icons::UNPLUG, "Couldn't search messages", error, Some(retry));
    }
    if res.hits.is_empty() && res.loading {
        return col().key("search-loading").w_full().h_full().center().child(widgets::busy(k, "Searching messages…"));
    }
    if res.hits.is_empty() {
        return no_results_empty(app, "No messages match your search", ui);
    }

    let compact = ui.prefs.density == Density::Compact;
    let px = if docked { 10.0 } else { 20.0 };
    let mut list = results_focus_container(app, SearchTab::Messages, px, compact);
    for (index, hit) in res.hits.iter().enumerate() {
        let style = HitCardStyle {
            index,
            selected: app.search.selected == Some(index),
            active: app.search.active_message == Some(hit.message.id),
            compact,
        };
        list = list.child(message_hit_card(app, home, hit, style, ui));
    }
    list = append_pagination_footer(k, list, res.loading_more, res.more_error.as_deref(), res.next.is_some());
    scroll_results(k, list)
}

/// Draws the Files tab results, loading/error/empty states, and scroll-to-load-more pagination.
fn files_tab(app: &App, home: &Home, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let res = &app.search.files;
    if let Some(error) = &res.error {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.submit_search()).key("search-retry");
        return widgets::empty(k, &icons::UNPLUG, "Couldn't search files", error, Some(retry));
    }
    if res.hits.is_empty() && res.loading {
        return col().key("search-loading").w_full().h_full().center().child(widgets::busy(k, "Searching files…"));
    }
    if res.hits.is_empty() {
        return no_results_empty(app, "No files match your search", ui);
    }

    let compact = ui.prefs.density == Density::Compact;
    let px = if docked { 10.0 } else { 20.0 };
    let mut list = results_focus_container(app, SearchTab::Files, px, compact);
    for (index, hit) in res.hits.iter().enumerate() {
        let style = HitCardStyle {
            index,
            selected: app.search.selected == Some(index),
            active: app.search.active_message == Some(hit.message),
            compact,
        };
        list = list.child(file_hit_card(app, home, hit, style, ui));
    }
    list = append_pagination_footer(k, list, res.loading_more, res.more_error.as_deref(), res.next.is_some());
    scroll_results(k, list)
}

/// Draws the Channels tab results.
fn channels_tab(app: &App, home: &Home, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    if let Some(error) = &app.search.quick_error {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.submit_search()).key("search-retry");
        return widgets::empty(k, &icons::UNPLUG, "Couldn't search channels", error, Some(retry));
    }
    let channels = app.search.channel_matches(home);
    if channels.is_empty() && app.search.quick_loading {
        return col().key("search-loading").w_full().h_full().center().child(widgets::busy(k, "Searching channels…"));
    }
    if channels.is_empty() {
        return no_results_empty(app, "No channels match your search", ui);
    }

    let compact = ui.prefs.density == Density::Compact;
    let px = if docked { 10.0 } else { 20.0 };
    let mut list = results_focus_container(app, SearchTab::Channels, px, compact);
    for (index, qc) in channels.iter().enumerate() {
        let ch = &qc.channel;
        let id = ch.id;
        let selected = app.search.selected == Some(index);
        let members = if ch.member_count == 1 { "1 member".to_owned() } else { format!("{} members", ch.member_count) };
        let detail = if ch.purpose.is_empty() { members } else { format!("{members} · {}", ch.purpose) };
        let mut card = row()
            .key(result_row_key(SearchTab::Channels, index))
            .w_full()
            .px(12.0)
            .py(if compact { 7.0 } else { 10.0 })
            .gap(10.0)
            .center_y()
            .radius(k.radius.md)
            .border(1.0, k.c.border_weak)
            .hover_fill(k.c.hover)
            .role("option")
            .a11y_selected(selected)
            .label(format!("#{}", ch.name))
            .focusable(true)
            .on_press(move |s: &mut App| {
                s.search.close();
                s.open_channel(id);
            })
            .child(icon(widgets::channel_icon(ch.kind), k.text_size(17.0).min(24.0)).color(k.c.icon_muted).a11y_hidden())
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(text(ch.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                    .child(text(detail).font(k.ty.text_small).color(k.c.text_muted).truncate()),
            )
            .child(
                Badge::new(if qc.joined { "Joined" } else { "Join" })
                    .variant(if qc.joined { BadgeVariant::Subtle } else { BadgeVariant::Accent })
                    .build(k),
            );
        if selected {
            card = card.fill(k.c.layer_02);
        }
        list = list.child(card);
    }
    scroll_results(k, list)
}

/// Draws the People tab results.
fn people_tab(app: &App, home: &Home, docked: bool, ui: &Ui<'_>) -> El {
    let k = ui.k;
    if let Some(error) = &app.search.quick_error {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.submit_search()).key("search-retry");
        return widgets::empty(k, &icons::UNPLUG, "Couldn't search people", error, Some(retry));
    }
    let members = app.search.member_matches(home);
    if members.is_empty() && app.search.quick_loading {
        return col().key("search-loading").w_full().h_full().center().child(widgets::busy(k, "Searching people…"));
    }
    if members.is_empty() {
        return no_results_empty(app, "No people match your search", ui);
    }

    let compact = ui.prefs.density == Density::Compact;
    let px = if docked { 10.0 } else { 20.0 };
    let mut list = results_focus_container(app, SearchTab::People, px, compact);
    for (index, member) in members.iter().enumerate() {
        let id = member.id;
        let selected = app.search.selected == Some(index);
        let active = home.store.is_active(id);
        let avatar_size = k.text_size(if compact { 28.0 } else { 34.0 }).min(44.0);
        let mut meta_parts: Vec<String> = Vec::new();
        if !member.title.is_empty() {
            meta_parts.push(member.title.clone());
        }
        if !member.bot
            && let Some(local) = format_member_local_time(member, app.now)
        {
            meta_parts.push(local);
        }
        let status_el = (!member.bot)
            .then(|| member.active_status(app.now))
            .flatten()
            .and_then(|st| emoji::status_row(k, home, st, 13.5, k.c.text_muted));

        let mut info = col().grow(1.0).min_w(0.0).gap(2.0).child(
            row()
                .gap(6.0)
                .center_y()
                .flex_wrap()
                .child(text(member.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .children(member.bot.then(|| widgets::app_badge(k)))
                .children(profile::role_badge(k, member)),
        );
        if !meta_parts.is_empty() {
            info = info.child(text(meta_parts.join(" · ")).font(k.ty.text_small).color(k.c.text_muted).truncate());
        }
        if let Some(st) = status_el {
            info = info.child(st);
        }

        let card_label = if member.bot {
            format!("{}, App", member.display_name)
        } else {
            format!("{}, {}", member.display_name, profile::role_label(member.role))
        };
        let avatar_box = row()
            .size(avatar_size, avatar_size)
            .center()
            .child(profile::author_avatar(home, k, id, avatar_size, format!("search-person-avatar-{index}")))
            .children((!member.bot).then(|| {
                el().pin(None, None, Some(-2.0), Some(-2.0))
                    .padding(1.5)
                    .radius(6.0)
                    .fill(k.c.bg_base)
                    .child(avatar::presence(k, active))
                    .a11y_hidden()
            }));
        let action_btn = if member.bot {
            widgets::secondary(k, "Profile", move |s: &mut App| s.open_member_profile(id))
        } else {
            widgets::secondary(k, "Message", move |s: &mut App| {
                s.search.close();
                s.open_or_start_direct(id);
            })
        };
        let mut card = row()
            .key(result_row_key(SearchTab::People, index))
            .w_full()
            .px(12.0)
            .py(if compact { 7.0 } else { 10.0 })
            .gap(10.0)
            .center_y()
            .radius(k.radius.md)
            .border(1.0, k.c.border_weak)
            .hover_fill(k.c.hover)
            .role("option")
            .a11y_selected(selected)
            .label(card_label)
            .focusable(true)
            .on_press(move |s: &mut App| s.open_member_profile(id))
            .child(avatar_box)
            .child(info)
            .child(action_btn);
        if selected {
            card = card.fill(k.c.layer_02);
        }
        list = list.child(card);
    }
    scroll_results(k, list)
}

/// Builds the keyboard-navigable results container with `listbox` role and `active_descendant`.
fn results_focus_container(app: &App, tab: SearchTab, px: f32, compact: bool) -> El {
    let mut list = col()
        .key(RESULTS_LIST_KEY)
        .w_full()
        .max_w(820.0)
        .px(px)
        .py(if compact { 8.0 } else { 12.0 })
        .gap(if compact { 6.0 } else { 8.0 })
        .focusable(true)
        .no_focus_ring()
        .role("listbox")
        .label(format!("{} results", tab.label()))
        .on_key(|s: &mut App, event, tx| match event.key {
            Key::Down if event.mods == Mods::NONE => {
                s.move_search_selection(1, tx);
                true
            }
            Key::Up if event.mods == Mods::NONE => {
                s.move_search_selection(-1, tx);
                true
            }
            Key::Home if event.mods == Mods::NONE => {
                s.edge_search_selection(false, tx);
                true
            }
            Key::End if event.mods == Mods::NONE => {
                s.edge_search_selection(true, tx);
                true
            }
            Key::Enter if event.mods == Mods::NONE => {
                s.activate_search_selection(tx);
                true
            }
            _ => false,
        });
    if let Some(idx) = app.search.selected {
        list = list.active_descendant(result_row_key(tab, idx));
    }
    list
}

/// Wraps a results column in a scroll container that loads the next page when nearing the bottom.
fn scroll_results(k: &Kit, body: El) -> El {
    let scroller = col()
        .key(RESULTS_SCROLL_KEY)
        .w_full()
        .h_full()
        .min_h(0.0)
        .items_center()
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_tail_gap_if(160.0, |s: &mut App, away| {
            if !away {
                s.load_more_search();
            }
            false
        })
        .child(body);
    ScrollBar::scroll_bar(scroller, k)
}

/// Appends the reserved pagination footer (`Loading more…`, retry error, or `Show more` fallback).
fn append_pagination_footer(k: &Kit, mut list: El, loading_more: bool, more_error: Option<&str>, has_more: bool) -> El {
    if loading_more {
        list = list.child(row().key("search-more-loading").w_full().h(k.text_size(36.0)).center().child(widgets::busy(k, "Loading more…")));
    } else if let Some(error) = more_error {
        list = list.child(
            row()
                .key("search-more-error")
                .w_full()
                .px(8.0)
                .py(8.0)
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_more_search()).key("search-more-retry")),
        );
    } else if has_more {
        list = list.child(
            row()
                .key("search-load-more")
                .w_full()
                .h(k.text_size(36.0))
                .center()
                .child(widgets::secondary(k, "Show more", |s: &mut App| s.load_more_search()).key("search-load-more-button")),
        );
    }
    list
}

/// Draws a helpful empty state when nothing matches, offering to clear filters when any are set.
fn no_results_empty(app: &App, title: &str, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let parsed = Query::parse(&app.search.query.text);
    let has_filters = parsed.filter_count() > 0;
    let detail = if has_filters {
        "Try removing a filter or searching with different words."
    } else {
        "Try different words or check your spelling."
    };
    let action = has_filters
        .then(|| widgets::secondary(k, "Clear filters", |s: &mut App| s.clear_all_search_filters()).key("search-empty-clear-filters"));
    widgets::empty(k, &icons::SEARCH, title, detail, action)
}

/// Visual state of one message or file search result card.
#[derive(Clone, Copy)]
struct HitCardStyle {
    /// Zero-based index inside the active tab's hit list.
    index: usize,
    /// `true` when highlighted by keyboard navigation.
    selected: bool,
    /// `true` when this result is currently opened in place beside the results list.
    active: bool,
    /// `true` when compact density is enabled.
    compact: bool,
}

/// Draws one matching message hit card with conversation, author, time, and highlighted excerpt.
fn message_hit_card(app: &App, home: &Home, hit: &MessageHit, style: HitCardStyle, ui: &Ui<'_>) -> El {
    let HitCardStyle { index, selected, active, compact } = style;
    let k = ui.k;
    let ch = &hit.channel;
    let display_conv = if ch.kind.is_direct() { home.channel_title(ch) } else { ch.name.clone() };
    let spoken_conv = if ch.kind.is_direct() { display_conv.clone() } else { format!("#{display_conv}") };
    let author_name = home.member_name(hit.message.author).to_owned();
    let author_is_bot = home.store.member(hit.message.author).is_some_and(|m| m.bot);
    let spoken_author = if author_is_bot { format!("{author_name} (App)") } else { author_name };
    let when = format_hit_time(hit.message.created_at, app.now, &app.zone);
    let avatar_size = k.text_size(if compact { 20.0 } else { 24.0 }).min(32.0);

    let mut header = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(icon(widgets::channel_icon(ch.kind), k.text_size(14.0).min(20.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(display_conv).font(k.ty.text_small_medium).color(k.c.text_muted).truncate())
        .child(text("·").font(k.ty.text_small).color(k.c.text_faint).a11y_hidden())
        .child(text(when.clone()).font(k.ty.text_small).color(k.c.text_muted));
    if hit.message.thread.is_some() {
        header = header.child(Badge::new("Thread reply").variant(BadgeVariant::Subtle).build(k));
    } else if let Some(replies) = &hit.message.replies
        && replies.count > 0
    {
        let label = if replies.count == 1 { "1 reply".to_owned() } else { format!("{} replies", replies.count) };
        header = header.child(Badge::new(label).variant(BadgeVariant::Subtle).build(k));
    }
    if !hit.message.files.is_empty() {
        let count = hit.message.files.len();
        let label = if count == 1 { "1 file".to_owned() } else { format!("{count} files") };
        header = header.child(Badge::new(label).variant(BadgeVariant::Neutral).icon(&icons::FILE).build(k));
    }

    let mut author_row = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(profile::author_avatar(home, k, hit.message.author, avatar_size, format!("search-hit-avatar-{index}")))
        .child(profile::author_name(home, k, hit.message.author, compact, format!("search-hit-author-{index}")));
    if let Some(status) = home.store.member(hit.message.author).and_then(|member| member.active_status(app.now))
        && let Some(badge) = emoji::status_badge(k, home, status, 13.0)
    {
        author_row = author_row.child(badge);
    }

    let mut excerpt = hit.excerpt.clone();
    if hit.message.kind == rivet_core::message::MessageKind::Action {
        let prefix = format!("{} ", home.member_name(hit.message.author));
        excerpt.text.insert_str(0, &prefix);
        for mark in &mut excerpt.highlights {
            mark.start += prefix.len();
            mark.end += prefix.len();
        }
    }
    let excerpt_el = emoji::attach_inline_images(highlighted_excerpt(k, &excerpt, k.ty.body), k, home, &excerpt.text, 16.0);

    let mut card = col()
        .key(result_row_key(SearchTab::Messages, index))
        .w_full()
        .px(12.0)
        .py(if compact { 8.0 } else { 10.0 })
        .gap(if compact { 4.0 } else { 6.0 })
        .radius(k.radius.md)
        .border(1.0, if active { k.c.text_accent } else { k.c.border_weak })
        .hover_fill(k.c.hover)
        .role("option")
        .a11y_selected(selected || active)
        .label(format!("{spoken_author} in {spoken_conv}, {when}: {}", hit.excerpt.text))
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| s.open_search_message(index, tx))
        .child(header)
        .children((hit.message.kind != rivet_core::message::MessageKind::Action).then_some(author_row));
    if !hit.message.blocks.is_empty() {
        card = card.child(crate::ui::blocks::message(app, home, k, &hit.message));
    } else if !hit.excerpt.text.trim().is_empty() {
        card = card.child(excerpt_el);
    }
    if let Some(forwarded) = &hit.message.forwarded {
        card = card.child(crate::pages::forward::compact_card(app, home, k, forwarded, compact));
    }
    if let Some(previews) =
        crate::ui::link_preview::compact_cards(app, home, k, &hit.message, &format!("search-hit-preview-{index}"), false)
    {
        card = card.child(previews);
    }
    if active {
        card = card.fill(crate::theme::tokens(k).highlight);
    } else if selected {
        card = card.fill(k.c.layer_02);
    }
    card
}

/// Draws one matching shared file hit card with highlighted filename, channel, uploader, and size.
fn file_hit_card(app: &App, home: &Home, hit: &FileHit, style: HitCardStyle, ui: &Ui<'_>) -> El {
    let HitCardStyle { index, selected, active, compact } = style;
    let k = ui.k;
    let ch = &hit.channel;
    let conv_name = if ch.kind.is_direct() { home.channel_title(ch) } else { format!("#{}", ch.name) };
    let uploader = home.member_name(hit.file.uploaded_by);
    let when = format_hit_time(hit.file.created_at, app.now, &app.zone);
    let meta = format!("{conv_name} · {uploader} · {} · {when}", format_bytes(u64::try_from(hit.file.size).unwrap_or(0)));
    let name_el = highlighted_excerpt(k, &hit.excerpt, k.ty.ui_medium);

    let mut card = row()
        .key(result_row_key(SearchTab::Files, index))
        .w_full()
        .px(12.0)
        .py(if compact { 7.0 } else { 10.0 })
        .gap(10.0)
        .center_y()
        .radius(k.radius.md)
        .border(1.0, if active { k.c.text_accent } else { k.c.border_weak })
        .hover_fill(k.c.hover)
        .role("option")
        .a11y_selected(selected || active)
        .label(format!("{}, {meta}", hit.file.name))
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| s.open_search_file(index, tx))
        .child(
            row()
                .size(k.text_size(32.0).min(42.0), k.text_size(32.0).min(42.0))
                .radius(k.radius.md)
                .fill(k.c.layer_02)
                .center()
                .child(icon(crate::ui::files::icon_for_file(&hit.file), k.text_size(17.0).min(24.0)).color(k.c.icon_muted))
                .a11y_hidden(),
        )
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(name_el).child(text(meta).font(k.ty.text_small).color(k.c.text_muted).truncate()));
    if active {
        card = card.fill(crate::theme::tokens(k).highlight);
    } else if selected {
        card = card.fill(k.c.layer_02);
    }
    card
}

/// Renders an [`Excerpt`] literally with theme-aware match highlights on every valid byte span.
fn highlighted_excerpt(k: &Kit, excerpt: &Excerpt, font: TextStyle) -> El {
    let highlights: Vec<TextHighlight> = excerpt
        .highlights
        .iter()
        .filter(|h| {
            h.start < h.end && h.end <= excerpt.text.len() && excerpt.text.is_char_boundary(h.start) && excerpt.text.is_char_boundary(h.end)
        })
        .map(|h| k.find_highlight(h.start..h.end, false))
        .collect();
    let el = text(excerpt.text.clone()).font(font).color(k.c.text_base).wrap();
    if highlights.is_empty() { el } else { el.text_highlights(highlights) }
}

/// Formats a search hit timestamp with day and clock time in `zone`.
fn format_hit_time(at: jiff::Timestamp, now: jiff::Timestamp, zone: &jiff::tz::TimeZone) -> String {
    let date = zone.to_datetime(at).date();
    let today = zone.to_datetime(now).date();
    let clock = time::clock(at, zone);
    if date == today { format!("Today at {clock}") } else { format!("{} at {clock}", time::day(date, today)) }
}
