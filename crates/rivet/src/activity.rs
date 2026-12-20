//! Workspace state and backend actions for the Activity page.

use std::collections::HashSet;

use rivet_core::activity::{ActivityFilter, ActivityItem, ActivityItemRef, DEFAULT_PAGE, List, ListOutput, MarkRead};
use rune::Tx;

use crate::app::{App, Place};

/// Workspace-scoped state for the Activity page.
#[derive(Debug, Default)]
pub struct ActivityPageState {
    /// Whether the Activity page currently replaces the main channel panel.
    pub open: bool,
    /// Element key to refocus when the Activity page closes.
    pub return_focus: Option<String>,
    /// Active category filter (`All`, `Mentions`, `Threads`, or `Reactions`).
    pub filter: ActivityFilter,
    /// Whether only unread items are shown.
    pub unread_only: bool,
    /// Loaded activity items for the current filter, newest first.
    pub items: Vec<ActivityItem>,
    /// Cursor for loading the next page, or `None` at the end.
    pub next: Option<String>,
    /// `true` while the initial page (or a filter reset) is loading.
    pub loading: bool,
    /// `true` while a silent background refresh of page 1 is in flight.
    pub refreshing: bool,
    /// `true` when an activity event arrived while a load or refresh was already in flight,
    /// queuing one silent follow-up refresh when the in-flight request completes.
    pub pending_refresh: bool,
    /// `true` while a subsequent page is loading on scroll or "Show more".
    pub loading_more: bool,
    /// Error message when loading the first page failed.
    pub error: Option<String>,
    /// Error message when loading a subsequent page failed.
    pub more_error: Option<String>,
    /// Currently selected row for keyboard movement (`Up`/`Down`/`Home`/`End`/`Enter`).
    pub selected: Option<ActivityItemRef>,
    /// Monotonic counter incremented on filter/reset loads so stale responses are ignored without
    /// canceling concurrent pagination during a background refresh.
    pub request_gen: u64,
}

impl ActivityPageState {
    /// Closes the Activity page without clearing the filter preference.
    pub fn close(&mut self) {
        self.open = false;
        self.selected = None;
        self.pending_refresh = false;
    }

    /// Merges a fresh page 1 into [`Self::items`] without losing already-loaded later pages,
    /// pagination cursor, or selection.
    pub fn merge_first_page(&mut self, page: ListOutput) {
        self.error = None;
        if page.next.is_none() {
            self.items = page.items;
            self.next = None;
            return;
        }
        let Some(cutoff) = page.items.last().map(|item| (item.seq, item.kind.as_str(), item.message)) else {
            self.items = page.items;
            self.next = page.next;
            return;
        };
        // Only stitch older loaded pages onto page 1 when the existing list overlaps the new head
        // window; if a full page of new items arrived while offline, replace so no gap forms.
        let has_overlap = self.items.iter().any(|old| (old.seq, old.kind.as_str(), old.message) >= cutoff);
        if !has_overlap {
            self.items = page.items;
            self.next = page.next;
            return;
        }
        let fresh_refs: HashSet<ActivityItemRef> = page.items.iter().map(ActivityItem::item_ref).collect();
        let mut merged = page.items;
        let mut kept_older = false;
        for old in std::mem::take(&mut self.items) {
            if fresh_refs.contains(&old.item_ref()) {
                continue;
            }
            let old_key = (old.seq, old.kind.as_str(), old.message);
            if old_key < cutoff {
                merged.push(old);
                kept_older = true;
            }
        }
        sort_items_desc(&mut merged);
        self.items = merged;
        if !kept_older {
            self.next = page.next;
        }
    }

    /// Keeps only rows the store still has and updates their excerpts, channels and read flags.
    pub fn sync_from_store(&mut self, store: &rivet_client::store::Store) {
        // The store applies edits, retention and access changes even without a loaded timeline.
        self.items.retain_mut(|item| {
            let Some(current) = store.activity_item(item.item_ref()) else { return false };
            if item != current {
                item.clone_from(current);
            }
            if let Some(entry) = store.channel(item.channel.id) {
                item.channel.clone_from(&entry.channel);
            } else if item.channel.kind != rivet_core::channel::ChannelKind::Public || store.me().role == rivet_core::workspace::Role::Guest
            {
                return false;
            }
            // A pending local delete can hide the message before the gateway confirms it.
            if store.find_message(item.channel.id, item.thread, item.message).is_some_and(|message| message.deleted) {
                return false;
            }
            !self.unread_only || item.unread
        });
        if let Some(sel) = self.selected
            && self.items.iter().all(|item| item.item_ref() != sel)
        {
            self.selected = None;
        }
    }
}

impl App {
    /// Opens the Activity page, closing any other full-page view, flushing open drafts, and
    /// fetching the newest page of activity.
    pub fn open_activity(&mut self, tx: &mut Tx) {
        let open_places: Vec<Place> = self
            .home
            .as_ref()
            .map(|h| [h.transcript.place(), h.thread.as_ref().and_then(|t| t.place())].into_iter().flatten().collect())
            .unwrap_or_default();
        for place in open_places {
            self.flush_draft(place);
        }
        if self.home.is_none() {
            return;
        }
        self.close_utility_pages_except_activity();
        let return_focus = self.home.as_ref().and_then(|h| h.activity.return_focus.clone()).or_else(|| self.default_return_focus());
        let Some(home) = &mut self.home else { return };
        home.activity.open = true;
        home.activity.return_focus = return_focus;
        home.activity.selected = None;
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        self.load_activity();
        tx.focus_when_shown(crate::pages::activity::LIST_KEY, false);
        self.changed();
    }

    /// Closes the Activity page and restores keyboard focus to the prior control.
    pub fn close_activity(&mut self, tx: &mut Tx) {
        let return_focus = self.home.as_mut().and_then(|home| {
            home.activity.close();
            home.activity.return_focus.take()
        });
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Switches the Activity category filter and fetches a fresh first page.
    pub fn set_activity_filter(&mut self, filter: ActivityFilter) {
        let Some(home) = &mut self.home else { return };
        if home.activity.filter == filter && !home.activity.error.is_some() {
            return;
        }
        home.activity.filter = filter;
        home.activity.selected = None;
        self.load_activity();
    }

    /// Toggles the "Unread only" filter on the Activity page and reloads.
    pub fn toggle_activity_unread_only(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.activity.unread_only = !home.activity.unread_only;
        home.activity.selected = None;
        self.load_activity();
    }

    /// Resets Activity filters to `All` with read items shown and reloads.
    pub fn reset_activity_filters(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.activity.filter = ActivityFilter::All;
        home.activity.unread_only = false;
        home.activity.selected = None;
        self.load_activity();
    }

    /// Fetches the first page of activity for the current filter and unread toggle, resetting any
    /// previously loaded pages.
    pub fn load_activity(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.activity.request_gen = home.activity.request_gen.wrapping_add(1);
        let generation = home.activity.request_gen;
        let filter = home.activity.filter;
        let unread_only = home.activity.unread_only;
        home.activity.loading = true;
        home.activity.refreshing = false;
        home.activity.pending_refresh = false;
        home.activity.loading_more = false;
        home.activity.error = None;
        home.activity.more_error = None;

        self.backend.call(List { filter, unread_only, cursor: None, limit: Some(DEFAULT_PAGE) }, move |app, answer| {
            let follow_up = {
                let Some(home) = &mut app.home else { return };
                if home.activity.request_gen != generation {
                    return;
                }
                home.activity.loading = false;
                match answer {
                    Ok(page) => {
                        let replace = filter == ActivityFilter::All && !unread_only;
                        if !home.store.add_activity_page(&page, replace) {
                            if home.activity.open {
                                app.load_activity();
                            }
                            return;
                        }
                        home.activity.items = page.items;
                        home.activity.next = page.next;
                        home.activity.error = None;
                        home.activity.sync_from_store(&home.store);
                    }
                    Err(error) => {
                        home.activity.items.clear();
                        home.activity.next = None;
                        home.activity.error = Some(error.message);
                    }
                }
                if home.activity.pending_refresh && home.activity.open {
                    home.activity.pending_refresh = false;
                    true
                } else {
                    false
                }
            };
            if follow_up {
                app.refresh_activity();
            }
        });
    }

    /// Silently refreshes page 1 of activity in the background and merges it into loaded rows
    /// without showing the loading state or losing scrolled pages, cursor, or selection.
    ///
    /// If a load or refresh is already in flight, marks [`ActivityPageState::pending_refresh`] so
    /// one follow-up refresh runs as soon as it finishes.
    pub fn refresh_activity(&mut self) {
        let Some(home) = &mut self.home else { return };
        if !home.activity.open {
            return;
        }
        if home.activity.loading || home.activity.refreshing {
            home.activity.pending_refresh = true;
            return;
        }
        let generation = home.activity.request_gen;
        let filter = home.activity.filter;
        let unread_only = home.activity.unread_only;
        home.activity.refreshing = true;
        home.activity.pending_refresh = false;

        self.backend.call(List { filter, unread_only, cursor: None, limit: Some(DEFAULT_PAGE) }, move |app, answer| {
            let follow_up = {
                let Some(home) = &mut app.home else { return };
                if home.activity.request_gen != generation {
                    return;
                }
                home.activity.refreshing = false;
                match answer {
                    Ok(page) => {
                        if !home.store.add_activity_page(&page, false) {
                            app.refresh_activity();
                            return;
                        }
                        home.activity.merge_first_page(page);
                        home.activity.sync_from_store(&home.store);
                    }
                    Err(error) => {
                        if home.activity.items.is_empty() {
                            home.activity.error = Some(error.message);
                        }
                    }
                }
                if home.activity.pending_refresh && home.activity.open {
                    home.activity.pending_refresh = false;
                    true
                } else {
                    false
                }
            };
            if follow_up {
                app.refresh_activity();
            }
        });
    }

    /// Loads the next page of activity items when scrolling near the end or pressing "Show more".
    pub fn load_more_activity(&mut self) {
        let Some(home) = &mut self.home else { return };
        if !home.activity.open || home.activity.loading || home.activity.loading_more || home.activity.more_error.is_some() {
            return;
        }
        let Some(cursor) = home.activity.next.clone() else { return };
        let generation = home.activity.request_gen;
        let filter = home.activity.filter;
        let unread_only = home.activity.unread_only;
        home.activity.loading_more = true;

        self.backend.call(List { filter, unread_only, cursor: Some(cursor), limit: Some(DEFAULT_PAGE) }, move |app, answer| {
            let Some(home) = &mut app.home else { return };
            if home.activity.request_gen != generation {
                return;
            }
            home.activity.loading_more = false;
            match answer {
                Ok(page) => {
                    if !home.store.add_activity_page(&page, false) {
                        app.load_more_activity();
                        return;
                    }
                    for item in page.items {
                        let key = item.item_ref();
                        if home.activity.items.iter().all(|old| old.item_ref() != key) {
                            home.activity.items.push(item);
                        }
                    }
                    sort_items_desc(&mut home.activity.items);
                    home.activity.next = page.next;
                    home.activity.more_error = None;
                    home.activity.sync_from_store(&home.store);
                }
                Err(error) => {
                    home.activity.more_error = Some(error.message);
                }
            }
        });
    }

    /// Clears a pagination error and retries loading the next page of activity.
    pub fn retry_more_activity(&mut self) {
        if let Some(home) = &mut self.home {
            home.activity.more_error = None;
        }
        self.load_more_activity();
    }

    /// Marks one specific activity item as read on the server and updates local state immediately.
    pub fn mark_activity_item_read(&mut self, item_ref: ActivityItemRef) {
        if self.home.is_none() {
            return;
        }
        self.backend.call(MarkRead { seq: None, item: Some(item_ref) }, move |app, answer| match answer {
            Ok(output) => {
                if let Some(home) = &mut app.home {
                    home.store.apply_activity_mark_read(Some(item_ref), output);
                    home.activity.sync_from_store(&home.store);
                }
                app.changed();
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Marks every activity item up to the current workspace log position as read across devices.
    pub fn mark_all_activity_read(&mut self) {
        let Some(seq) = self.home.as_ref().map(|h| h.store.seq()) else { return };
        self.backend.call(MarkRead { seq: Some(seq), item: None }, move |app, answer| match answer {
            Ok(output) => {
                if let Some(home) = &mut app.home {
                    home.store.apply_activity_mark_read(None, output);
                    home.activity.sync_from_store(&home.store);
                }
                app.changed();
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Opens the conversation and message for one activity item, marking it read if still unread.
    pub fn open_activity_item(&mut self, item_ref: ActivityItemRef, tx: &mut Tx) {
        let item = self.home.as_ref().and_then(|h| h.activity.items.iter().find(|i| i.item_ref() == item_ref).cloned());
        let Some(item) = item else { return };
        if item.unread {
            self.mark_activity_item_read(item_ref);
        }
        if let Some(home) = &mut self.home {
            home.activity.close();
        }
        self.open_result_message(&item.channel, item.message, item.thread, Some(item.message_seq.unwrap_or(item.seq)), tx);
    }

    /// Reconciles the open Activity page after a gateway event changed activity state.
    pub(crate) fn on_activity_store_event(&mut self, changed: bool, reload: bool) {
        let should_refresh = if let Some(home) = &mut self.home {
            if changed {
                home.activity.sync_from_store(&home.store);
            }
            home.activity.open && reload
        } else {
            false
        };
        if should_refresh {
            self.refresh_activity();
        }
    }

    /// Closes every other full-page utility view when opening Activity.
    fn close_utility_pages_except_activity(&mut self) {
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        self.directory.close();
        if self.file_browser.open {
            self.file_browser.close();
        }
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.later.schedule_menu = None;
            home.threads_page.close();
        }
    }
}

/// Orders activity items newest first by `(seq, kind, message)` matching the server cursor order.
fn sort_items_desc(items: &mut Vec<ActivityItem>) {
    items.sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| b.kind.as_str().cmp(a.kind.as_str())).then_with(|| b.message.cmp(&a.message)));
    items.dedup_by(|a, b| a.item_ref() == b.item_ref());
}
