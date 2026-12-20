//! Workspace state and backend actions for the Threads page.

use rivet_core::thread::{DEFAULT_PAGE, Get, List, MarkRead, Unfollow};
use rivet_core::{ChannelId, EventSeq, MessageId};
use rune::Tx;

use crate::app::{App, Place};

/// Workspace-scoped state for the Threads page.
#[derive(Debug, Default)]
pub struct ThreadsPageState {
    /// Whether the Threads page currently replaces the main channel panel.
    pub open: bool,
    /// Element key to refocus when the Threads page closes.
    pub return_focus: Option<String>,
    /// `true` while the first `threads.list` page is loading.
    pub loading: bool,
    /// `true` while a silent background refresh of page 1 is in flight.
    pub refreshing: bool,
    /// `true` when a thread event or reconnect arrived while a load or refresh was already in
    /// flight, queuing one silent follow-up refresh when it finishes.
    pub pending_refresh: bool,
    /// `true` while a subsequent `threads.list` page is loading.
    pub loading_more: bool,
    /// Error message when loading the first page failed.
    pub error: Option<String>,
    /// Error message when loading a subsequent page failed.
    pub more_error: Option<String>,
    /// Currently selected thread root for keyboard navigation.
    pub selected: Option<MessageId>,
    /// Monotonic counter so late `threads.list` answers are ignored.
    pub request_gen: u64,
}

impl ThreadsPageState {
    /// Closes the Threads page.
    pub fn close(&mut self) {
        self.open = false;
        self.selected = None;
        self.pending_refresh = false;
    }
}

impl App {
    /// Opens the Threads page, closing any other full-page view, flushing open drafts, and
    /// fetching followed threads.
    pub fn open_threads(&mut self, tx: &mut Tx) {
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
        self.close_utility_pages_except_threads();
        let return_focus = self.home.as_ref().and_then(|h| h.threads_page.return_focus.clone()).or_else(|| self.default_return_focus());
        let Some(home) = &mut self.home else { return };
        home.threads_page.open = true;
        home.threads_page.return_focus = return_focus;
        home.threads_page.selected = None;
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        self.load_threads();
        tx.focus_when_shown(crate::pages::threads::LIST_KEY, false);
        self.changed();
    }

    /// Closes the Threads page and restores keyboard focus to the prior control.
    pub fn close_threads(&mut self, tx: &mut Tx) {
        let return_focus = self.home.as_mut().and_then(|home| {
            home.threads_page.close();
            home.threads_page.return_focus.take()
        });
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Fetches the first page of followed threads from `threads.list`.
    pub fn load_threads(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.threads_page.request_gen = home.threads_page.request_gen.wrapping_add(1);
        let generation = home.threads_page.request_gen;
        home.threads_page.loading = true;
        home.threads_page.refreshing = false;
        home.threads_page.pending_refresh = false;
        home.threads_page.loading_more = false;
        home.threads_page.error = None;
        home.threads_page.more_error = None;

        let request = List { cursor: None, limit: Some(DEFAULT_PAGE) };
        self.backend.call(request.clone(), move |app, answer| {
            let follow_up = {
                let Some(home) = &mut app.home else { return };
                if home.threads_page.request_gen != generation {
                    return;
                }
                home.threads_page.loading = false;
                match answer {
                    Ok(page) => {
                        home.store.add_threads_page(request, page);
                        home.threads_page.error = None;
                        if let Some(sel) = home.threads_page.selected
                            && home.store.followed_thread(sel).is_none()
                        {
                            home.threads_page.selected = None;
                        }
                    }
                    Err(error) => {
                        home.threads_page.error = Some(error.message);
                    }
                }
                if home.threads_page.pending_refresh && home.threads_page.open {
                    home.threads_page.pending_refresh = false;
                    true
                } else {
                    false
                }
            };
            if follow_up {
                app.refresh_threads();
            }
        });
    }

    /// Silently refreshes page 1 of followed threads in the background without showing the loading
    /// state or losing already-loaded later pages, cursor, or selection.
    ///
    /// If a load or refresh is already in flight, marks [`ThreadsPageState::pending_refresh`] so
    /// one follow-up refresh runs once it finishes.
    pub fn refresh_threads(&mut self) {
        let Some(home) = &mut self.home else { return };
        if !home.threads_page.open {
            return;
        }
        if home.threads_page.loading || home.threads_page.refreshing {
            home.threads_page.pending_refresh = true;
            return;
        }
        let generation = home.threads_page.request_gen;
        home.threads_page.refreshing = true;
        home.threads_page.pending_refresh = false;

        let request = List { cursor: None, limit: Some(DEFAULT_PAGE) };
        self.backend.call(request.clone(), move |app, answer| {
            let follow_up = {
                let Some(home) = &mut app.home else { return };
                if home.threads_page.request_gen != generation {
                    return;
                }
                home.threads_page.refreshing = false;
                match answer {
                    Ok(page) => {
                        home.store.add_threads_page(request, page);
                        home.threads_page.error = None;
                        if let Some(sel) = home.threads_page.selected
                            && home.store.followed_thread(sel).is_none()
                        {
                            home.threads_page.selected = None;
                        }
                    }
                    Err(error) => {
                        if home.store.followed_threads().is_empty() {
                            home.threads_page.error = Some(error.message);
                        }
                    }
                }
                if home.threads_page.pending_refresh && home.threads_page.open {
                    home.threads_page.pending_refresh = false;
                    true
                } else {
                    false
                }
            };
            if follow_up {
                app.refresh_threads();
            }
        });
    }

    /// Reconciles the open Threads page after a gateway event changed followed-thread state.
    pub(crate) fn on_threads_store_event(&mut self) {
        let Some(home) = &mut self.home else { return };
        if !home.threads_page.open {
            return;
        }
        if let Some(sel) = home.threads_page.selected
            && home.store.followed_thread(sel).is_none()
        {
            home.threads_page.selected = None;
        }
        if home.threads_page.loading || home.threads_page.refreshing {
            home.threads_page.pending_refresh = true;
        }
    }

    /// Loads the next page of followed threads when scrolling near the end or pressing "Show more".
    pub fn load_more_threads(&mut self) {
        let Some(home) = &mut self.home else { return };
        if !home.threads_page.open || home.threads_page.loading || home.threads_page.loading_more || home.threads_page.more_error.is_some()
        {
            return;
        }
        let Some(cursor) = home.store.threads_next().map(str::to_owned) else { return };
        let generation = home.threads_page.request_gen;
        home.threads_page.loading_more = true;

        let request = List { cursor: Some(cursor), limit: Some(DEFAULT_PAGE) };
        self.backend.call(request.clone(), move |app, answer| {
            let Some(home) = &mut app.home else { return };
            if home.threads_page.request_gen != generation {
                return;
            }
            home.threads_page.loading_more = false;
            match answer {
                Ok(page) => {
                    home.store.add_threads_page(request, page);
                    home.threads_page.more_error = None;
                }
                Err(error) => {
                    home.threads_page.more_error = Some(error.message);
                }
            }
        });
    }

    /// Clears a pagination error and retries loading the next page of followed threads.
    pub fn retry_more_threads(&mut self) {
        if let Some(home) = &mut self.home {
            home.threads_page.more_error = None;
        }
        self.load_more_threads();
    }

    /// Reloads one stale followed thread via `threads.get` when the store flags it.
    pub(crate) fn reload_stale_thread(&mut self, channel: ChannelId, thread: MessageId) {
        if self.home.is_none() {
            return;
        }
        self.backend.call(Get { channel, thread }, move |app, answer| {
            if let Ok(output) = answer
                && let Some(home) = &mut app.home
            {
                home.store.add_thread(channel, thread, output);
            }
        });
    }

    /// Marks `thread` read up to `seq` via `threads.markRead`.
    pub fn mark_thread_read(&mut self, channel: ChannelId, thread: MessageId, seq: EventSeq) {
        if self.home.is_none() {
            return;
        }
        self.backend.call(MarkRead { channel, thread, seq }, move |app, answer| {
            if let Err(error) = answer {
                app.toast_error(error.message);
            }
        });
    }

    /// Unfollows `thread` via `threads.unfollow`, removing it from the Threads page.
    pub fn unfollow_thread(&mut self, channel: ChannelId, thread: MessageId) {
        if self.home.is_none() {
            return;
        }
        self.backend.call(Unfollow { channel, thread }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home
                    && home.threads_page.selected == Some(thread)
                {
                    home.threads_page.selected = None;
                }
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Opens `thread` in its channel's thread pane and marks its latest reply read if unread.
    pub fn open_followed_thread(&mut self, thread: MessageId, tx: &mut Tx) {
        let entry = self.home.as_ref().and_then(|h| h.store.followed_thread(thread).cloned());
        let Some(entry) = entry else { return };
        if entry.unread > 0
            && let Some(last_seq) = entry.root.replies.as_ref().map(|r| r.last_seq)
        {
            self.mark_thread_read(entry.channel.id, thread, last_seq);
        }
        if let Some(home) = &mut self.home {
            home.threads_page.close();
        }
        let target_msg = entry.replies.last().map_or(entry.root.id, |r| r.id);
        let target_seq = entry.replies.last().map_or(entry.root.seq, |r| r.seq);
        self.open_result_message(&entry.channel, target_msg, Some(entry.root.id), Some(target_seq), tx);
    }

    /// Closes every other full-page utility view when opening Threads.
    fn close_utility_pages_except_threads(&mut self) {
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
        self.workspace_settings = None;
        if self.file_browser.open {
            self.file_browser.close();
        }
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.later.schedule_menu = None;
            home.activity.close();
        }
    }
}
