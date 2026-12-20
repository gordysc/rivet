//! A conversation: a channel's messages or a thread's, day by day, newest at the bottom.

use std::ops::Range;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::store::{Item, Store, Timeline};
use rivet_core::channel::{ChannelKind, Permissions};
use rivet_core::message::{Anchor, Message, MessageKind};
use rivet_core::pins::Pin;
use rivet_core::workspace::Role;
use rivet_core::{EventSeq, MemberId, MessageId};
use rune::{El, GrowthSpec, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, ScrollBar};
use uuid::Uuid;

use crate::app::{App, Connection, Home, Place};
use crate::pages::details::START_ADD_PEOPLE;
use crate::pages::forward;
use crate::pages::message_actions::{self, ActionContext, MenuAnchor};
use crate::pages::profile;
use crate::preferences::Density;
use crate::shortcuts;
use crate::ui::{Ui, attach, avatar, composer as ui_composer, emoji, link_preview, markup, time, widgets};
use crate::{icons, theme};

/// Messages from one person this close together share one face and name.
const GROUP_WITHIN: SignedDuration = SignedDuration::from_mins(5);
/// How much of the left edge faces and times take in comfortable layout.
const GUTTER: f32 = 36.0;
/// How much of the left edge timestamps take in compact layout.
const COMPACT_GUTTER: f32 = 58.0;

/// One line of the conversation's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    /// Where the conversation begins, or that older messages are on their way.
    Top,
    /// The day the messages below it were posted.
    Day(Date),
    /// What's below is new to the reader.
    New,
    /// Index in the private replies for this conversation.
    Private(usize),
    /// The timeline's item at this index. `lead` shows who wrote it.
    Item {
        /// Position inside [`Timeline::items`].
        index: usize,
        /// `true` to show the author's face, name, and time above the body.
        lead: bool,
    },
}

/// A row on screen that can hold pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    /// Index in [`Timeline::items`].
    Item(usize),
    /// Index in the private replies for this conversation.
    Private(usize),
}

/// What a conversation on show remembers.
#[derive(Debug, Default)]
pub struct Transcript {
    /// Channel or thread this transcript displays. `None` when the reader is in no channels.
    place: Option<Place>,
    /// Flattened display rows derived from the store's [`Timeline`].
    rows: Vec<Row>,
    /// The timeline's version that `rows` were made from.
    version: Option<(u64, u64)>,
    /// Where the line for new messages goes: the last message that the reader has seen.
    unread_after: Option<EventSeq>,
    /// `true` when `unread_after` was explicitly set by "Mark unread", allowing `Row::New` above
    /// the reader's own message as well.
    manual_unread: bool,
    /// Scrolled up from the newest message.
    away_from_end: bool,
    /// A `messages.history` page request is currently in flight for this transcript.
    loading: bool,
    /// Why the last page didn't load.
    failed: Option<String>,
    /// Bumped whenever `loading`, `failed`, or unread-marker state changes so virtualized rows
    /// recompute keys cleanly.
    load_version: u64,
    /// Message currently under the pointer, which reveals its floating action bar.
    hovered: Option<MessageId>,
    /// Message currently selected via keyboard navigation while the message list has focus.
    selected: Option<MessageId>,
    /// Whether the message list (or an action inside it) currently holds keyboard focus.
    list_focused: bool,
    /// Message highlighted temporarily after jumping to it from a `rivet://` link, with expiry.
    highlight: Option<(MessageId, Timestamp)>,
    /// Message waiting to be scrolled into view on the next layout pass after its page loads.
    pending_scroll: Option<MessageId>,
    /// Range of [`Self::rows`] indices currently visible in the scroll viewport, reported by Rune.
    visible_rows: Option<Range<usize>>,
}

impl Transcript {
    /// The conversation in a place. Messages after `unread_after` are marked as new.
    #[must_use]
    pub fn new(place: Place, unread_after: Option<EventSeq>) -> Self {
        Self { place: Some(place), unread_after, ..Self::default() }
    }

    /// No conversation, for someone who is in no channels.
    #[must_use]
    pub fn nowhere() -> Self {
        Self::default()
    }

    /// Where it is.
    #[must_use]
    pub fn place(&self) -> Option<Place> {
        self.place
    }

    /// Whether the newest message is in view.
    #[must_use]
    pub fn at_end(&self) -> bool {
        !self.away_from_end
    }

    /// Goes to the newest message, and forgets which were new: the reader has answered them.
    pub fn follow(&mut self) {
        self.away_from_end = false;
        self.unread_after = None;
        self.manual_unread = false;
        self.version = None;
        self.load_version = self.load_version.wrapping_add(1);
    }

    /// Returns the current `(unread_after, manual_unread)` marker state so a failed mark-unread
    /// call can restore it cleanly.
    #[must_use]
    pub fn unread_marker(&self) -> (Option<EventSeq>, bool) {
        (self.unread_after, self.manual_unread)
    }

    /// Places the "New" divider right after `after` as an explicit "Mark unread" action.
    pub fn set_manual_unread(&mut self, after: EventSeq) {
        self.unread_after = Some(after);
        self.manual_unread = true;
        self.version = None;
        self.load_version = self.load_version.wrapping_add(1);
    }

    /// Restores a previously saved unread marker after a failed `channels.markUnread` call.
    pub fn restore_unread_marker(&mut self, (unread_after, manual_unread): (Option<EventSeq>, bool)) {
        self.unread_after = unread_after;
        self.manual_unread = manual_unread;
        self.version = None;
        self.load_version = self.load_version.wrapping_add(1);
    }

    /// Notes that the reader is looking, before [`sync`](Self::sync) adds what just arrived. Messages
    /// that arrive under their eyes aren't marked as new. A line that's already on show stays, so that
    /// it doesn't vanish while they read below it.
    pub fn seen(&mut self, store: &Store) {
        // Without a version nothing has been drawn yet, so nothing has been seen.
        if self.version.is_none() || self.away_from_end || self.marks_new() || self.manual_unread {
            return;
        }
        let Some(timeline) = self.timeline(store).filter(|timeline| !timeline.more_after()) else { return };
        // Pending messages have no position yet, so this finds the newest one that the server knows.
        let newest = timeline.items().iter().rev().find_map(|item| match item {
            Item::Message(message) => Some(message.seq),
            Item::Pending { .. } => None,
        });
        // `max` keeps the line where it is if the newest message was deleted.
        self.unread_after = self.unread_after.max(newest);
    }

    /// Whether the line above new messages is on show.
    #[must_use]
    pub fn marks_new(&self) -> bool {
        self.rows.contains(&Row::New)
    }

    /// Puts the pointer over a message, which shows what can be done to it.
    pub fn hover(&mut self, message: MessageId) {
        self.hovered = Some(message);
    }

    /// Returns the keyboard-selected message ID, if any.
    #[must_use]
    pub fn selected(&self) -> Option<MessageId> {
        self.selected
    }

    /// Selects `message` for keyboard navigation (or clears selection when `None`).
    pub fn select(&mut self, message: Option<MessageId>) {
        self.selected = message;
    }

    /// Records whether this transcript's message list holds keyboard focus.
    pub fn set_list_focused(&mut self, focused: bool) {
        self.list_focused = focused;
    }

    /// Whether this transcript's message list currently holds keyboard focus.
    #[must_use]
    pub fn is_list_focused(&self) -> bool {
        self.list_focused
    }

    /// Temporarily highlights `message` until `until` and selects it for keyboard continuity.
    pub fn highlight_message(&mut self, message: MessageId, until: Timestamp) {
        self.highlight = Some((message, until));
        self.selected = Some(message);
    }

    /// Returns the currently highlighted message ID at `now`, if still active.
    #[must_use]
    pub fn highlighted(&self, now: Timestamp) -> Option<MessageId> {
        self.highlight.and_then(|(id, until)| (until > now).then_some(id))
    }

    /// Clears the jump highlight once `now` reaches its expiry time.
    pub fn clear_expired_highlight(&mut self, now: Timestamp) {
        if self.highlight.is_some_and(|(_, until)| until <= now) {
            self.highlight = None;
        }
    }

    /// Schedules scrolling to `message` on the next layout pass once its row is present.
    pub fn request_scroll_to(&mut self, message: MessageId) {
        self.pending_scroll = Some(message);
    }

    /// Takes the pending scroll target if its message is loaded in `store`.
    pub fn take_ready_scroll(&mut self, store: &Store) -> Option<MessageId> {
        let id = self.pending_scroll?;
        let exists =
            self.timeline(store).is_some_and(|tl| tl.items().iter().any(|item| matches!(item, Item::Message(message) if message.id == id)));
        if exists {
            self.pending_scroll = None;
            Some(id)
        } else {
            None
        }
    }

    /// Moves [`Self::selected`] by `delta` (`-1` for previous, `+1` for next) among non-deleted
    /// text messages currently loaded in `store`.
    pub fn move_selection(&mut self, store: &Store, delta: isize) -> Option<MessageId> {
        let actionable = actionable_ids(self.timeline(store)?);
        if actionable.is_empty() {
            self.selected = None;
            return None;
        }
        let next = match self.selected.and_then(|cur| actionable.iter().position(|&id| id == cur)) {
            Some(index) => {
                let target = index.saturating_add_signed(delta).min(actionable.len() - 1);
                actionable[target]
            }
            None => {
                if delta < 0 {
                    actionable[actionable.len() - 1]
                } else {
                    actionable[0]
                }
            }
        };
        self.selected = Some(next);
        Some(next)
    }

    /// Selects the first (`end == false`) or last (`end == true`) actionable message in `store`.
    pub fn select_edge(&mut self, store: &Store, end: bool) -> Option<MessageId> {
        let actionable = actionable_ids(self.timeline(store)?);
        let picked = if end { actionable.last().copied() } else { actionable.first().copied() };
        self.selected = picked;
        picked
    }

    /// Whether nothing has been loaded, asked for or refused.
    #[must_use]
    pub fn wants_first_page(&self, store: &Store) -> bool {
        !self.loading && self.failed.is_none() && self.place.is_some() && self.timeline(store).is_none()
    }

    /// Whether the last history page request for this transcript failed.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.failed.is_some()
    }

    /// Notes that a page is on its way. `false` when one already is.
    pub fn start_loading(&mut self) -> bool {
        self.failed = None;
        self.load_version = self.load_version.wrapping_add(1);
        // `mem::replace` writes `true` and returns the previous flag in one step.
        !std::mem::replace(&mut self.loading, true)
    }

    /// Notes that a page came, or why it didn't.
    pub fn finish_loading(&mut self, failed: Option<String>) {
        self.loading = false;
        self.failed = failed;
        self.load_version = self.load_version.wrapping_add(1);
    }

    /// Clears a previous load failure so the transcript retries automatically when back online.
    pub fn clear_failed(&mut self) {
        if self.failed.take().is_some() {
            self.load_version = self.load_version.wrapping_add(1);
        }
    }

    /// Returns the loaded [`Timeline`] for this transcript from `store`, if any.
    ///
    /// The lifetime `'a` ties the returned reference to `store` rather than `self`.
    pub(crate) fn timeline<'a>(&self, store: &'a Store) -> Option<&'a Timeline> {
        let place = self.place?;
        place.thread.map_or_else(|| store.timeline(place.channel), |thread| store.thread(thread))
    }

    /// Records the visible slice of display rows reported by the virtual list, returning `true`
    /// when the range changed.
    pub fn set_visible_rows(&mut self, range: Range<usize>) -> bool {
        if self.visible_rows.as_ref() == Some(&range) {
            return false;
        }
        self.visible_rows = Some(range);
        true
    }

    /// The messages and private replies on screen, from the bottom up. Empty before the first layout.
    pub(crate) fn shown(&self) -> impl Iterator<Item = Shown> {
        let range = self.visible_rows.clone().unwrap_or_default();
        // The list can shrink between a layout and this call.
        let end = range.end.min(self.rows.len());
        self.rows[range.start.min(end)..end].iter().rev().filter_map(|row| match *row {
            Row::Item { index, .. } => Some(Shown::Item(index)),
            Row::Private(index) => Some(Shown::Private(index)),
            Row::Top | Row::Day(_) | Row::New => None,
        })
    }

    /// Maps the currently visible display-row slice to the corresponding [`Timeline::items`]
    /// index span, or `None` before the first layout pass or when no message rows are visible.
    #[must_use]
    pub fn visible_item_range(&self) -> Option<Range<usize>> {
        let range = self.visible_rows.as_ref()?;
        let len = self.rows.len();
        let start = range.start.min(len);
        let end = range.end.min(len);
        if start >= end {
            return None;
        }
        let mut first: Option<usize> = None;
        let mut last: Option<usize> = None;
        for row in &self.rows[start..end] {
            if let Row::Item { index, .. } = *row {
                first = Some(first.map_or(index, |cur| cur.min(index)));
                last = Some(last.map_or(index, |cur| cur.max(index)));
            }
        }
        first.zip(last).map(|(lo, hi)| lo..hi + 1)
    }

    /// Brings the rows up to date with the messages. Does nothing when no message has changed.
    pub fn sync(&mut self, store: &Store, zone: &TimeZone) {
        let Some(timeline) = self.timeline(store) else { return };
        let version = (timeline.version(), store.ephemeral_version());
        if self.version == Some(version) {
            return;
        }
        let Some(place) = self.place else { return };
        self.rows = rows(
            timeline.items(),
            store.ephemeral(place.channel, place.thread),
            self.unread_after,
            self.manual_unread,
            store.me().id,
            zone,
        );
        if self.rows.is_empty() {
            self.visible_rows = None;
        }
        self.version = Some(version);
    }
}

/// Collects the IDs of all confirmed, non-deleted text messages in `timeline`, oldest first.
fn actionable_ids(timeline: &Timeline) -> Vec<MessageId> {
    timeline
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(message) if !message.deleted && message.kind.is_user() => Some(message.id),
            _ => None,
        })
        .collect()
}

/// Who wrote an item, and when.
fn written(item: &Item, me: MemberId) -> (MemberId, Timestamp) {
    match item {
        Item::Message(message) => (message.author, message.created_at),
        Item::Pending { created_at, .. } => (me, *created_at),
    }
}

/// Whether an item is words someone wrote, rather than a note about what happened.
fn is_words(item: &Item) -> bool {
    !matches!(item, Item::Message(message) if !message.kind.is_user())
}

/// Flattens `items` into display [`Row`]s with day dividers, author grouping, and one `New` line.
fn rows(
    items: &[Item],
    private: &[rivet_core::commands::EphemeralMessage],
    unread_after: Option<EventSeq>,
    manual_unread: bool,
    me: MemberId,
    zone: &TimeZone,
) -> Vec<Row> {
    let mut rows = vec![Row::Top];
    let mut day = None;
    let mut previous: Option<&Item> = None;
    let mut new_shown = false;
    let mut replies = private.iter().enumerate().peekable();
    // Merge by wall time without giving a private answer a server sequence number.
    for (index, item) in items.iter().enumerate() {
        let (author, at) = written(item, me);
        while let Some((i, reply)) = replies.next_if(|(_, reply)| reply.created_at < at) {
            let date = zone.to_datetime(reply.created_at).date();
            if day != Some(date) {
                rows.push(Row::Day(date));
                day = Some(date);
            }
            rows.push(Row::Private(i));
            previous = None;
        }
        let date = zone.to_datetime(at).date();
        let mut lead = true;
        if day != Some(date) {
            day = Some(date);
            rows.push(Row::Day(date));
        } else if let Some(previous) = previous {
            let (last_author, last_at) = written(previous, me);
            let close = at.duration_since(last_at) < GROUP_WITHIN;
            lead = !(close && last_author == author && is_words(previous) && is_words(item));
        }
        if !new_shown
            && let (Some(read), Item::Message(message)) = (unread_after, item)
            && message.seq > read
            && (manual_unread || message.author != me)
            // Someone who joins or leaves isn't news, so it doesn't count as unread either.
            && is_words(item)
        {
            new_shown = true;
            lead = true;
            rows.push(Row::New);
        }
        rows.push(Row::Item { index, lead });
        previous = Some(item);
    }
    for (i, reply) in replies {
        let date = zone.to_datetime(reply.created_at).date();
        if day != Some(date) {
            rows.push(Row::Day(date));
            day = Some(date);
        }
        rows.push(Row::Private(i));
    }
    rows
}

/// A conversation, filling its parent. `key` tells the channel's from the thread's.
pub fn view(home: &Home, transcript: &Transcript, ui: &Ui<'_>, key: &'static str) -> El {
    let k = ui.k;
    let Some(place) = transcript.place else {
        return nowhere(home, k);
    };
    let Some(timeline) = transcript.timeline(&home.store) else {
        return match &transcript.failed {
            Some(reason) => {
                let retry = widgets::secondary(k, "Try again", move |s: &mut App| {
                    let _ = s.load(place, Anchor::Latest);
                });
                widgets::empty(k, &icons::UNPLUG, "Couldn't load messages", reason, Some(retry))
            }
            None => col().key("loading").w_full().h_full().center().child(widgets::busy(k, "Loading messages…")),
        };
    };
    let more_after = timeline.more_after();
    // Clone `k` so the `'static` `virtual_rows` render closure can own a `Kit` by value.
    let kit = k.clone();
    let window_height = ui.height;
    let compact = ui.prefs.density == Density::Compact;
    let estimated_row = k.text_size(if compact { 32.0 } else { 48.0 });
    let list_label = list_a11y_label(home, place);
    let active_descendant = transcript.selected.map(message_inner_key);
    let mut rows = col()
        .key(focus_key(place))
        .focusable(true)
        .no_focus_ring()
        .landmark_entry()
        .role("list")
        .label(list_label)
        .selection_group(true)
        .w_full()
        .pb(12.0)
        .growth(GrowthSpec::default())
        .on_focus_within_change(move |s: &mut App, focused, _| {
            if let Some(home) = &mut s.home {
                if focused {
                    for draft in home.drafts.values_mut() {
                        draft.focused = false;
                    }
                }
                let store_ref = &home.store;
                let selected_init = if focused {
                    home.transcript_ref_at(place).and_then(|tr| tr.timeline(store_ref)).and_then(|tl| actionable_ids(tl).last().copied())
                } else {
                    None
                };
                if let Some(tr) = home.transcript_at(place) {
                    tr.list_focused = focused;
                    if focused && tr.selected.is_none() {
                        tr.selected = selected_init;
                    }
                }
            }
        })
        .on_key(move |s: &mut App, event, tx| handle_list_key(s, place, event, tx))
        .virtual_rows(
            transcript.rows.len(),
            estimated_row,
            move |s: &App, i| row_key(s, place, i).into(),
            move |s: &App, i| row_at(s, &kit, place, i, window_height),
        )
        // Include appearance, load state, preview states, file cache state, preference flags, and
        // custom emoji changes so virtual rows redraw immediately.
        .virtual_rows_version((
            (transcript.version, home.blocks.version),
            transcript.rows.len(),
            transcript.load_version,
            home.store.expansions_version(),
            home.link_previews.version(),
            home.files.version(),
            home.store.emoji_version(),
            home.emoji_images.version(),
            theme::tokens(k).reduced_motion,
            k.dark,
            ui.prefs,
            // A new description, name or role changes the first row and nothing else here.
            Start::of(home, place),
        ))
        .on_visible_rows(move |s: &mut App, range| {
            let changed = s.home.as_mut().and_then(|home| home.transcript_at(place)).is_some_and(|tr| tr.set_visible_rows(range));
            if !changed {
                return false;
            }
            s.request_preview_images();
            let before = s.home.as_ref().map(|h| h.files.version());
            s.request_file_previews();
            s.home.as_ref().map(|h| h.files.version()) != before
        });
    if let Some(active) = active_descendant {
        rows = rows.active_descendant(active);
    }
    let list = col()
        .key(list_key(place))
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: !more_after })
        .scroll_anchor()
        .on_layout_tx(move |s: &mut App, _, tx| drain_pending_scroll(s, place, tx))
        .on_near_top_if(600.0, move |s: &mut App, near| {
            // Do not auto-retry while an older-history error is shown; the reader uses Try again.
            if near && !s.home.as_ref().and_then(|home| home.transcript_ref_at(place)).is_some_and(Transcript::has_failed) {
                s.load_older(place);
            }
            false
        })
        .on_scroll_tail_gap_if(80.0, move |s: &mut App, away| {
            if let Some(transcript) = s.home.as_mut().and_then(|home| home.transcript_at(place)) {
                transcript.away_from_end = away;
            }
            if !away {
                s.load_newer(place);
            }
            s.changed();
            true
        })
        .child(rows);
    let mut pane = el().key(key).w_full().h_full().min_h(0.0).child(ScrollBar::scroll_bar(list, k));
    if transcript.away_from_end || more_after {
        pane = pane.child(jump_to_end(k, place, more_after));
    }
    pane
}

/// Accessible label for the message list container (`role="list"`).
fn list_a11y_label(home: &Home, place: Place) -> String {
    if place.thread.is_some() {
        return "Replies in thread".to_owned();
    }
    match home.store.channel(place.channel) {
        Some(entry) if entry.channel.kind.is_direct() => {
            format!("Messages with {}", home.channel_title(&entry.channel))
        }
        Some(entry) => format!("Messages in #{}", entry.channel.name),
        None => "Messages".to_owned(),
    }
}

/// Handles keyboard navigation and single-key message actions while the message list has focus.
fn handle_list_key(app: &mut App, place: Place, event: &KeyEvent, tx: &mut Tx) -> bool {
    // Single-key shortcuts and list navigation must never fire while typing or while an overlay
    // owns the keyboard.
    if tx.text_focused() || app.has_blocking_dialog() || app.workspace_menu || app.profile.self_menu {
        return false;
    }
    let overlay_open = app.home.as_ref().is_some_and(|home| {
        home.editing.is_some()
            || home.message_menu.is_some()
            || home.emoji_picker.is_some()
            || home.later.schedule_menu.is_some()
            || home.sidebar.dialog.is_some()
            || home.sidebar.menu.is_some()
            || home.files.viewer.is_some()
    });
    if overlay_open {
        return false;
    }

    if shortcuts::is_message_menu_key(event) {
        return open_menu_on_selected(app, place);
    }

    let plain = !event.mods.cmd && !event.mods.ctrl && !event.mods.alt && !event.mods.logo;
    if plain {
        match event.key {
            Key::Up => {
                return move_list_selection(app, place, -1, tx);
            }
            Key::Down => {
                return move_list_selection(app, place, 1, tx);
            }
            Key::Home => {
                return jump_list_edge(app, place, false, tx);
            }
            Key::End => {
                return jump_list_edge(app, place, true, tx);
            }
            Key::Escape => {
                if app.close_top(tx) {
                    return true;
                }
                if let Some(home) = &mut app.home {
                    if let Some(tr) = home.transcript_at(place) {
                        tr.selected = None;
                        tr.list_focused = false;
                    }
                    home.focus(place);
                }
                tx.focus(crate::pages::composer::composer_key(place), false);
                return true;
            }
            _ => {}
        }
    }

    // Single-key message actions (E edit, R react, T thread, A save, P pin, U mark unread, etc.).
    let Some(spec) = message_actions::action_for_key(event) else {
        return false;
    };
    let target = app.home.as_ref().and_then(|home| {
        let tr = home.transcript_ref_at(place)?;
        let selected = tr.selected?;
        let message = home.store.find_message(place.channel, place.thread, selected)?;
        let ctx = ActionContext { home, place, message };
        (spec.available)(&ctx).then(|| message.clone())
    });
    let Some(message) = target else {
        return false;
    };
    (spec.run)(app, place, &message, tx);
    true
}

/// Moves selection in `place` by `delta` and scrolls the newly selected message into view.
fn move_list_selection(app: &mut App, place: Place, delta: isize, tx: &mut Tx) -> bool {
    let picked = app.home.as_mut().and_then(|home| {
        let store = &home.store;
        // Borrow `transcript` or `thread` separately from `home.store` via an explicit match.
        let tr = if home.transcript.place == Some(place) {
            &mut home.transcript
        } else {
            home.thread.as_mut().filter(|t| t.place == Some(place))?
        };
        tr.hovered = None;
        tr.list_focused = true;
        tr.move_selection(store, delta)
    });
    if let Some(id) = picked {
        tx.scroll_into_view_in(list_key(place), row_dom_key(id));
        return true;
    }
    false
}

/// Selects the oldest (`end == false`) or newest (`end == true`) actionable message in `place`.
fn jump_list_edge(app: &mut App, place: Place, end: bool, tx: &mut Tx) -> bool {
    let picked = app.home.as_mut().and_then(|home| {
        let store = &home.store;
        let tr = if home.transcript.place == Some(place) {
            &mut home.transcript
        } else {
            home.thread.as_mut().filter(|t| t.place == Some(place))?
        };
        tr.hovered = None;
        tr.list_focused = true;
        tr.select_edge(store, end)
    });
    if let Some(id) = picked {
        tx.scroll_into_view_in(list_key(place), row_dom_key(id));
        return true;
    }
    false
}

/// Opens the message context menu anchored to the currently selected message in `place`.
fn open_menu_on_selected(app: &mut App, place: Place) -> bool {
    let selected = app.home.as_ref().and_then(|home| {
        let tr = home.transcript_ref_at(place)?;
        let id = tr.selected?;
        let message = home.store.find_message(place.channel, place.thread, id)?;
        (!message.deleted && message.kind.is_user()).then_some(id)
    });
    let Some(id) = selected else {
        return false;
    };
    app.open_message_menu(place, id, MenuAnchor::Toolbar);
    true
}

/// Drains any pending post-load scroll target for `place`, centering the message in the list.
fn drain_pending_scroll(app: &mut App, place: Place, tx: &mut Tx) {
    let target = app.home.as_mut().and_then(|home| {
        let store = &home.store;
        let tr = if home.transcript.place == Some(place) {
            &mut home.transcript
        } else {
            home.thread.as_mut().filter(|t| t.place == Some(place))?
        };
        tr.take_ready_scroll(store)
    });
    match target {
        Some(id) => tx.scroll_center_in(list_key(place), row_dom_key(id)),
        None => tx.live_only(),
    }
}

/// Draws the floating "Newest messages" button pinned to the bottom-right corner.
fn jump_to_end(k: &Kit, place: Place, reload_latest: bool) -> El {
    let height = k.text_size(32.0);
    row()
        .key("jump")
        .pin(None, None, Some(20.0), Some(12.0))
        .h(height)
        .px(14.0)
        .gap(6.0)
        .center_y()
        .radius(height * 0.5)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_base)
        .shadow(4.0, 16.0, k.c.black.alpha(0.16))
        .role("button")
        .label("Jump to newest messages")
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if reload_latest {
                if let Some(tr) = s.home.as_mut().and_then(|home| home.transcript_at(place)) {
                    tr.follow();
                }
                s.load(place, Anchor::Latest);
            } else {
                tx.scroll_to_bottom(list_key(place));
                s.changed();
            }
        })
        .child(icon(&icons::ARROW_DOWN, k.text_size(14.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("Newest messages").font(k.ty.text_small_medium).color(k.c.text_base))
}

/// Element key for the focusable message list in `place`.
///
/// Stable across channel switches so F6 landmark navigation and menu focus return target the same
/// list node.
#[must_use]
pub(crate) fn focus_key(place: Place) -> &'static str {
    if place.thread.is_some() { "thread-rows" } else { "transcript-rows" }
}

/// Element key for the scrollable message list in `place`.
///
/// Differs for each conversation so each opens at its end and scroll/focus commands target it
/// unambiguously.
#[must_use]
pub(crate) fn list_key(place: Place) -> String {
    match place.thread {
        Some(thread) => format!("thread-{thread}"),
        None => format!("channel-{}", place.channel),
    }
}

/// Virtual row key assigned by [`El::virtual_rows`] for confirmed message `id`.
#[must_use]
pub(crate) fn row_dom_key(id: MessageId) -> String {
    format!("m-{id}")
}

/// Inner element key placed one level below the virtual row for confirmed message `id`.
#[must_use]
pub(crate) fn message_inner_key(id: MessageId) -> String {
    format!("msg-{id}")
}

/// The conversation in a place and the messages in it, for building one row.
fn at(app: &App, place: Place) -> Option<(&Home, &Transcript, &[Item])> {
    let home = app.home.as_ref()?;
    let transcript = [Some(&home.transcript), home.thread.as_ref()].into_iter().flatten().find(|t| t.place == Some(place))?;
    Some((home, transcript, transcript.timeline(&home.store)?.items()))
}

/// Returns a stable element key for row `i`, using message IDs for confirmed items and nonces for pending ones.
fn row_key(app: &App, place: Place, i: usize) -> String {
    let Some((home, transcript, items)) = at(app, place) else { return i.to_string() };
    match transcript.rows.get(i) {
        Some(Row::Top) => "top".into(),
        Some(Row::Day(date)) => format!("day-{date}"),
        Some(Row::New) => "new".into(),
        Some(Row::Private(index)) => {
            home.store.ephemeral(place.channel, place.thread).get(*index).map_or_else(|| i.to_string(), |m| format!("private-{}", m.id))
        }
        Some(Row::Item { index, .. }) => match items.get(*index) {
            Some(Item::Message(message)) => row_dom_key(message.id),
            Some(Item::Pending { nonce, .. }) => format!("p-{nonce}"),
            None => i.to_string(),
        },
        None => i.to_string(),
    }
}

/// Renders the virtualized row at index `i` for `place`.
fn row_at(app: &App, k: &Kit, place: Place, i: usize, window_height: f32) -> El {
    let Some((home, transcript, items)) = at(app, place) else { return el() };
    let compact = app.preferences.density == Density::Compact;
    match transcript.rows.get(i) {
        Some(Row::Top) => top(home, transcript, k, place),
        Some(Row::Day(date)) => {
            divider(k, &time::day(*date, app.zone.to_datetime(app.now).date()), k.c.text_muted, k.c.border_weak, compact)
        }
        Some(Row::Private(index)) => {
            home.store.ephemeral(place.channel, place.thread).get(*index).map_or_else(el, |m| crate::ui::blocks::private(app, home, k, m))
        }
        Some(Row::New) => divider(k, "New", k.c.text_accent, k.c.text_accent.alpha(0.5), compact),
        Some(Row::Item { index, lead }) => match items.get(*index) {
            Some(Item::Message(message)) if !message.kind.is_user() => note(app, home, k, message),
            Some(Item::Message(message)) => {
                view_message(app, home, transcript, k, MessageRow { place, message, lead: *lead, window_height })
            }
            Some(Item::Pending { nonce, text, created_at, failed }) => {
                let failed = failed.as_ref().map(|error| error.message.as_str());
                pending(app, home, k, place, &Pending { nonce: *nonce, text, at: *created_at, failed, lead: *lead })
            }
            None => el(),
        },
        None => el(),
    }
}

/// What the first row of a conversation says, and what the reader can do from there.
///
/// The list keeps rows it has drawn until its version changes. This is drawn and is also part of that
/// version, hence `Hash`, so the row can't show an old description or a button that's no longer allowed.
#[derive(Debug, Hash)]
struct Start {
    /// The kind of channel, for its icon.
    kind: ChannelKind,
    /// The channel's name, or who is in the direct message.
    title: String,
    /// The channel's description, or a sentence that stands in for it.
    detail: String,
    /// Whether the reader can add people to the channel.
    can_invite: bool,
    /// Whether the channel has no description and the reader can write one.
    can_describe: bool,
}

impl Start {
    /// Describes the start of the conversation at `place`, or `None` in a thread, which has no heading.
    fn of(home: &Home, place: Place) -> Option<Self> {
        if place.thread.is_some() {
            return None;
        }
        let channel = home.channel()?;
        let title = home.channel_title(channel);
        let detail = if channel.kind.is_direct() {
            "This is the start of your conversation. Only the people in it can read it.".to_owned()
        } else if channel.purpose.is_empty() {
            format!("This is the start of #{title}.")
        } else {
            channel.purpose.clone()
        };
        // A preview shows a channel that isn't in the store yet. It offers to join, and nothing else.
        let joined = home.store.channel(channel.id).is_some();
        let me = home.store.me();
        let may = Permissions::for_channel(me.role, me.id, channel, joined);
        Some(Self {
            kind: channel.kind,
            title,
            detail,
            can_invite: joined && may.invite,
            can_describe: joined && may.edit_details && !channel.kind.is_direct() && channel.purpose.is_empty(),
        })
    }
}

/// The start of the conversation, or a sign that there's more above.
fn top(home: &Home, transcript: &Transcript, k: &Kit, place: Place) -> El {
    let more = transcript.timeline(&home.store).is_some_and(Timeline::more_before);
    if more {
        // The list gives its own key to the outermost element of each row, so these rows keep theirs
        // one level down, where a test can find them.
        if let Some(reason) = &transcript.failed {
            let failed = row()
                .key("older-failed")
                .w_full()
                .px(20.0)
                .py(12.0)
                .gap(10.0)
                .flex_wrap()
                .center()
                .role("alert")
                .child(icon(&icons::ALERT, k.text_size(15.0)).color(k.c.danger.icon).a11y_hidden())
                .child(
                    text(format!("Couldn't load older messages. {reason}")).font(k.ty.ui).color(k.c.danger.fg).wrap().shrink().min_w(0.0),
                )
                .child(
                    widgets::secondary(k, "Try again", move |s: &mut App| s.load_older(place)).key("retry-older").focus_group_item(false),
                );
            return col().w_full().no_scroll_anchor().child(failed);
        }
        let loading = row().key("older-loading").w_full().h(k.text_size(48.0)).center().child(widgets::busy(k, "Loading older messages…"));
        return col().w_full().no_scroll_anchor().child(loading);
    }
    let Some(start) = Start::of(home, place) else { return el().h(12.0) };
    let badge_size = k.text_size(44.0).min(58.0);
    let mut head = col()
        .w_full()
        .px(20.0)
        .pt(40.0)
        .pb(20.0)
        .gap(6.0)
        .child(
            row()
                .size(badge_size, badge_size)
                .mb(6.0)
                .radius(12.0)
                .center()
                .fill(k.c.layer_02)
                .a11y_hidden()
                .child(icon(widgets::channel_icon(start.kind), k.text_size(22.0).min(30.0)).color(k.c.icon_base)),
        )
        .child(text(start.title).font(k.text(widgets::TITLE)).color(k.c.text_base).role("heading").wrap())
        .child(text(start.detail).font(k.ty.body).color(k.c.text_muted).wrap());
    if start.can_invite || start.can_describe {
        // The arrow keys move between messages in this list, so Tab reaches these buttons instead.
        head = head.child(
            row()
                .pt(8.0)
                .gap(8.0)
                .flex_wrap()
                .children(start.can_invite.then(|| {
                    Button::new("Add people")
                        .icon(&icons::USER_PLUS)
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut App, tx: &mut Tx| s.add_people_to_open_channel(tx))
                        .build(k)
                        .key(START_ADD_PEOPLE)
                        .focus_group_item(false)
                }))
                .children(start.can_describe.then(|| {
                    widgets::secondary(k, "Add a description", |s: &mut App, tx: &mut Tx| s.describe_open_channel(tx))
                        .key("start-describe")
                        .focus_group_item(false)
                })),
        );
    }
    head
}

/// Draws what someone sees who is in no conversation at all, with the ways into one.
fn nowhere(home: &Home, k: &Kit) -> El {
    let title = "You aren't in any channels";
    // Guests can't look for channels or make them, so a button would only lead to a refusal.
    if home.store.me().role == Role::Guest {
        return widgets::empty(k, &icons::HASH, title, "Ask someone in the workspace to add you to one.", None);
    }
    let can_make = home.store.can_create_channels();
    let detail = if can_make { "Find one to join, or make your own." } else { "Find one to join." };
    let actions = row()
        .gap(8.0)
        .flex_wrap()
        .center()
        .child(widgets::primary(k, "Browse channels", |s: &mut App, tx: &mut Tx| s.open_channel_browser(tx)).key("nowhere-browse"))
        .children(
            can_make
                .then(|| widgets::secondary(k, "Make a channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx)).key("nowhere-create")),
        );
    widgets::empty(k, &icons::HASH, title, detail, Some(actions))
}

/// Draws a horizontal rule interrupted by a centered heading `label`.
fn divider(k: &Kit, label: &str, ink: rune::Color, line: rune::Color, compact: bool) -> El {
    let rule = || el().h(1.0).grow(1.0).fill(line);
    row()
        .w_full()
        .h(k.text_size(if compact { 26.0 } else { 36.0 }))
        .px(20.0)
        .gap(12.0)
        .center_y()
        .child(rule())
        .child(text(label.to_owned()).font(k.ty.text_small_medium).color(ink).role("heading"))
        .child(rule())
}

/// Something that happened, quietly.
fn note(app: &App, home: &Home, k: &Kit, message: &Message) -> El {
    let compact = app.preferences.density == Density::Compact;
    let who = home.member_name(message.author);
    let what = match message.kind {
        MessageKind::Joined => "joined".to_owned(),
        MessageKind::Left => "left".to_owned(),
        MessageKind::Text | MessageKind::Action | MessageKind::Notice => home.plain(&message.text),
    };
    let clock = time::clock(message.created_at, &app.zone);
    let gutter = if compact { k.text_size(COMPACT_GUTTER) } else { GUTTER };
    row()
        .w_full()
        .px(20.0)
        .py(if compact { 2.0 } else { 4.0 })
        .gap(if compact { 10.0 } else { 12.0 })
        .center_y()
        .child(if compact { text(clock.clone()).font(k.ty.small).color(k.c.text_faint).w(gutter).truncate() } else { el().w(gutter) })
        .child(text(format!("{who} {what}")).font(k.ty.ui).color(k.c.text_muted).wrap().shrink().min_w(0.0))
        .children((!compact).then(|| text(clock).font(k.ty.small).color(k.c.text_faint)))
}

/// Layout metadata for one message row's avatar, header, and vertical padding in [`frame`].
///
/// Borrows `row_id` for lifetime `'a` so callers can key author triggers without allocating twice.
struct MessageFrame<'a> {
    /// The body already includes the author on an action line.
    action: bool,
    /// Stable row identifier used to key the author avatar and name triggers.
    row_id: &'a str,
    /// Author of the message.
    author: MemberId,
    /// When the message was posted.
    at: Timestamp,
    /// `true` to draw the avatar, display name, and timestamp above the body.
    lead: bool,
    /// `true` when eyebrow marks ("Pinned by …" / "Saved for later") appear directly above.
    has_marks: bool,
}

/// The face, name and time above someone's words, or a compact timestamp column without avatars.
fn frame(app: &App, home: &Home, k: &Kit, meta: MessageFrame<'_>, body: El) -> El {
    let compact = app.preferences.density == Density::Compact;
    let clock = time::clock(meta.at, &app.zone);
    if compact {
        let gutter = k.text_size(COMPACT_GUTTER);
        let side = row().w(gutter).pt(k.text_size(3.0)).child(text(clock).font(k.ty.small).color(k.c.text_faint).truncate());
        let mut content = col().grow(1.0).min_w(0.0).gap(1.0);
        if meta.lead && !meta.action {
            content = content.child(profile::author_name(home, k, meta.author, true, format!("msg-author-{}", meta.row_id)));
        }
        let top_pad = if meta.has_marks {
            2.0
        } else if meta.lead {
            5.0
        } else {
            1.0
        };
        let bottom_pad = if meta.has_marks { 4.0 } else { 1.0 };
        return row().w_full().px(20.0).pt(top_pad).pb(bottom_pad).gap(10.0).items_start().child(side).child(content.child(body));
    }
    let side = if meta.lead {
        profile::author_avatar(home, k, meta.author, GUTTER, format!("msg-avatar-{}", meta.row_id))
    } else {
        el().w(GUTTER)
    };
    let mut content = col().grow(1.0).min_w(0.0).gap(2.0);
    if meta.action {
        let line = row()
            .w_full()
            .gap(8.0)
            .items_start()
            .child(el().grow(1.0).min_w(0.0).child(body))
            .child(text(clock).font(k.ty.small).color(k.c.text_faint));
        return row().w_full().px(20.0).py(6.0).gap(12.0).center_y().child(side).child(line.grow(1.0).min_w(0.0));
    }
    if meta.lead {
        let author_status = home.store.member(meta.author).and_then(|member| member.active_status(app.now));
        let mut header = row().gap(8.0).flex_wrap().center_y().min_w(0.0).child(profile::author_name(
            home,
            k,
            meta.author,
            false,
            format!("msg-author-{}", meta.row_id),
        ));
        if let Some(status) = author_status
            && let Some(badge) = emoji::status_badge(k, home, status, 14.0)
        {
            header = header.child(badge);
        }
        header = header.child(text(clock).font(k.ty.small).color(k.c.text_faint));
        content = content.child(header);
    }
    let top_pad = if meta.has_marks {
        3.0
    } else if meta.lead {
        10.0
    } else {
        2.0
    };
    let bottom_pad = if meta.has_marks { 6.0 } else { 3.0 };
    row().w_full().px(20.0).pt(top_pad).pb(bottom_pad).gap(12.0).items_start().child(side).child(content.child(body))
}

/// Per-row parameters for [`view_message`].
///
/// Borrows `message` for lifetime `'a` to avoid cloning inside virtual row rendering.
struct MessageRow<'a> {
    /// Channel or thread containing this message.
    place: Place,
    /// Confirmed message to draw.
    message: &'a Message,
    /// Whether to show author avatar, name, and timestamp above the body.
    lead: bool,
    /// Current window height, used to size the inline editor when editing this message.
    window_height: f32,
}

/// Chooses the single message in `place` that may display the floating hover toolbar right now, so
/// toolbar keys such as `"message-menu-trigger"` and `"message-react"` never collide across rows.
fn active_toolbar_target(home: &Home, transcript: &Transcript, place: Place) -> Option<MessageId> {
    if home.editing.is_some() {
        return None;
    }
    if let Some(picker) = &home.emoji_picker
        && let Some((picker_place, picker_msg)) = picker.reaction_target()
        && picker_place == place
    {
        return Some(picker_msg);
    }
    if let Some(menu) = &home.message_menu
        && menu.place == place
    {
        return Some(menu.message);
    }
    if let Some(hovered) = transcript.hovered {
        return Some(hovered);
    }
    if transcript.list_focused {
        return transcript.selected;
    }
    None
}

/// Builds a concise accessible summary for screen readers announcing a message row.
fn accessible_message_label(app: &App, home: &Home, message: &Message, pin: Option<&Pin>, saved: bool) -> String {
    let author = home.member_name(message.author);
    let clock = time::clock(message.created_at, &app.zone);
    let mut parts = Vec::new();
    if message.deleted {
        parts.push(format!("{author} at {clock}: This message was deleted."));
    } else {
        let plain = home.plain(&message.text);
        let edited = if message.edited_at.is_some() { " (edited)" } else { "" };
        let files = match message.files.as_slice() {
            [] => String::new(),
            [one] => format!("1 attachment: {}", one.name),
            many => format!("{} attachments", many.len()),
        };
        match (plain.is_empty(), files.is_empty()) {
            (false, true) => parts.push(format!("{author} at {clock}: {plain}{edited}")),
            (true, false) => parts.push(format!("{author} at {clock}: {files}{edited}")),
            (false, false) => parts.push(format!("{author} at {clock}: {plain} ({files}){edited}")),
            (true, true) => parts.push(format!("{author} at {clock}:{edited}")),
        }
        if let Some(forwarded) = &message.forwarded {
            parts.push(format!("Forwarded from {}", home.member_name(forwarded.author)));
        }
    }
    if let Some(pin) = pin {
        parts.push(format!("Pinned by {}", home.member_name(pin.pinned_by)));
    }
    if saved {
        parts.push("Saved for later".to_owned());
    }
    if !message.reactions.is_empty() {
        let count = message.reactions.len();
        parts.push(if count == 1 { "1 reaction".to_owned() } else { format!("{count} reactions") });
    }
    if let Some(replies) = &message.replies {
        parts.push(if replies.count == 1 { "1 reply".to_owned() } else { format!("{} replies", replies.count) });
    }
    parts.join(". ")
}

/// Draws the subtle eyebrow marks shown above a pinned, saved, or broadcast-reply message.
fn status_marks(home: &Home, k: &Kit, place: Place, message: &Message, pin: Option<&Pin>, saved: bool, compact: bool) -> Option<El> {
    let broadcast_root = (place.thread.is_none() && message.broadcast).then_some(message.thread).flatten();
    if pin.is_none() && !saved && broadcast_root.is_none() {
        return None;
    }
    let id = message.id;
    let left_pad = if compact { 20.0 + k.text_size(COMPACT_GUTTER) + 10.0 } else { 20.0 + GUTTER + 12.0 };
    let icon_size = k.text_size(12.0);
    let mut marks = row().w_full().pl(left_pad).pr(20.0).pt(if compact { 4.0 } else { 8.0 }).gap(8.0).center_y().flex_wrap();
    let mut need_dot = false;
    let dot = || text("·").font(k.ty.small).color(k.c.text_faint).a11y_hidden();

    if let Some(pin) = pin {
        let pinner = home.member_name(pin.pinned_by);
        marks = marks.child(
            row()
                .key(format!("pin-mark-{id}"))
                .gap(4.0)
                .center_y()
                .child(icon(&icons::PIN, icon_size).color(k.c.text_muted).a11y_hidden())
                .child(text(format!("Pinned by {pinner}")).font(k.ty.text_small_medium).color(k.c.text_muted)),
        );
        need_dot = true;
    }
    if saved {
        if need_dot {
            marks = marks.child(dot());
        }
        marks = marks.child(
            row()
                .key(format!("saved-mark-{id}"))
                .gap(4.0)
                .center_y()
                .child(icon(&icons::BOOKMARK, icon_size).color(k.c.text_accent).a11y_hidden())
                .child(text("Saved for later").font(k.ty.text_small_medium).color(k.c.text_accent)),
        );
        need_dot = true;
    }
    if let Some(root) = broadcast_root {
        if need_dot {
            marks = marks.child(dot());
        }
        marks = marks.child(
            row()
                .key(format!("broadcast-mark-{id}"))
                .gap(4.0)
                .center_y()
                .radius(k.radius.sm)
                .hover_fill(k.c.hover)
                .role("button")
                .label("View thread for this broadcast reply")
                .focusable(true)
                .on_press(move |s: &mut App| s.open_thread(root))
                .child(icon(&icons::REPLY, icon_size).color(k.c.text_muted).a11y_hidden())
                .child(text("Replied to a thread").font(k.ty.text_small_medium).color(k.c.text_muted).a11y_hidden()),
        );
    }
    Some(marks)
}

/// Draws one confirmed text message, including its editor, files, pinned/saved marks, reactions,
/// thread summary, keyboard focus indicator, right-click menu trigger, and hover action bar.
fn view_message(app: &App, home: &Home, transcript: &Transcript, k: &Kit, row_data: MessageRow<'_>) -> El {
    let MessageRow { place, message, lead, window_height } = row_data;
    let compact = app.preferences.density == Density::Compact;
    let id = message.id;
    let is_editing = home.editing.as_ref().is_some_and(|editing| editing.message == id);
    let pin = (!message.deleted).then(|| home.store.pin_for(message.channel, id)).flatten();
    let is_saved = !message.deleted && home.store.is_saved(id);
    let actionable = !message.deleted && message.kind.is_user();

    let mut body = col().w_full().min_w(0.0).gap(if compact { 3.0 } else { 6.0 });
    if let Some(editing) = home.editing.as_ref().filter(|editing| editing.message == id) {
        body = body.child(ui_composer::edit_view(k, home.toolbar_visible, editing, window_height, &app.preferences));
    } else if message.deleted {
        body = body.child(text("This message was deleted.").font(k.ty.body).color(k.c.text_faint));
    } else {
        if !message.blocks.is_empty() {
            body = body.child(crate::ui::blocks::message(app, home, k, message));
        } else if !message.text.is_empty() {
            body = body.child(markup::message(k, home, message));
        }
        if let Some(forwarded) = &message.forwarded {
            body = body.child(forward::card(app, home, k, forwarded, compact));
        }
        if !message.files.is_empty() {
            body = body.child(crate::ui::files::message_files(
                home,
                k,
                &message.files,
                crate::ui::files::MessageContext {
                    channel: place.channel,
                    thread: place.thread,
                    origin: Some(crate::files::FileOrigin::from_message(message)),
                    key_prefix: "msg",
                    compact,
                },
            ));
        }
        if let Some(previews) = link_preview::view(app, home, k, message, compact) {
            body = body.child(previews);
        }
        if message.edited_at.is_some() {
            body = body.child(text("Edited").font(k.ty.small).color(k.c.text_faint));
        }
    }
    if !message.reactions.is_empty() {
        body = body.child(reactions(home, k, place, message, compact));
    }
    if let Some(replies) = message.replies.as_ref().filter(|_| place.thread.is_none()) {
        body = body.child(thread_summary(app, home, k, id, replies));
    }

    let me = home.store.me().id;
    let calls = !message.deleted && rivet_core::markup::mentions(&message.text).includes(me) && message.author != me;
    let hovered = transcript.hovered == Some(id);
    let selected = transcript.selected == Some(id);
    let highlighted = transcript.highlighted(app.now) == Some(id);
    let menu_on_row = home.message_menu.as_ref().is_some_and(|menu| menu.place == place && menu.message == id);
    let picker_on_row = home.emoji_picker.as_ref().is_some_and(|picker| picker.is_reaction_on(place, id));
    let show_bar = actionable && !is_editing && active_toolbar_target(home, transcript, place) == Some(id);
    let list_selected = selected && transcript.list_focused && home.editing.is_none();

    let mut content = col().w_full();
    let marks = status_marks(home, k, place, message, pin, is_saved, compact);
    let has_marks = marks.is_some();
    if let Some(marks) = marks {
        content = content.child(marks);
    }
    let row_id = id.to_string();
    content = content.child(frame(
        app,
        home,
        k,
        MessageFrame {
            action: message.kind == MessageKind::Action && !message.deleted && !is_editing,
            row_id: &row_id,
            author: message.author,
            at: message.created_at,
            lead,
            has_marks,
        },
        body,
    ));

    // Keys on virtual rows must sit one level below the outermost element so the list's own row
    // key does not overwrite them.
    let mut inner = el()
        .key(message_inner_key(id))
        .w_full()
        .role("listitem")
        .label(accessible_message_label(app, home, message, pin, is_saved))
        .child(content);

    if highlighted {
        inner = inner
            .child(el().key(format!("highlight-bar-{id}")).pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(theme::tokens(k).copper));
    } else if list_selected {
        inner = inner.child(el().key(format!("focus-bar-{id}")).pin(Some(0.0), Some(0.0), None, Some(0.0)).w(2.0).fill(k.c.border_focus));
    }

    if actionable && !is_editing {
        inner = inner.on_secondary_press(move |s: &mut App, point, _| {
            if let Some(tr) = s.home.as_mut().and_then(|home| home.transcript_at(place)) {
                tr.selected = Some(id);
            }
            s.open_message_menu(place, id, MenuAnchor::Point(point.x, point.y));
        });
    }

    let mut shown = el().w_full().child(inner).on_hover_change(move |s: &mut App, inside, _| {
        if let Some(transcript) = s.home.as_mut().and_then(|home| home.transcript_at(place))
            && (inside || transcript.hovered == Some(id))
        {
            transcript.hovered = inside.then_some(id);
        }
    });

    if highlighted {
        shown = shown.fill(theme::tokens(k).highlight);
    } else if calls {
        shown = shown.fill(theme::tokens(k).mention);
    } else if pin.is_some() {
        shown = shown.fill(theme::tokens(k).pinned);
    } else if hovered || menu_on_row || picker_on_row || list_selected {
        shown = shown.fill(k.c.layer_01);
    }

    if show_bar {
        shown = shown.child(message_actions::hover_bar(home, k, place, message));
    }
    shown
}

/// Draws the wrapping row of reaction pills under `message`, highlighting the reader's own and
/// formatting tooltips with `"You"` first and `"and N others"` for crowds.
fn reactions(home: &Home, k: &Kit, place: Place, message: &Message, compact: bool) -> El {
    let me = home.store.me();
    let pill_h = k.text_size(if compact { 22.0 } else { 26.0 });
    let can_react = !message.deleted
        && home.store.channel(place.channel).is_some_and(|entry| Permissions::for_channel(me.role, me.id, &entry.channel, true).post);
    let mut line = message.reactions.iter().fold(row().gap(4.0).flex_wrap().center_y(), |line, reaction| {
        let mine = reaction.members.contains(&me.id);
        let tooltip = message_actions::format_reaction_tooltip(home, reaction);
        let (target, name) = (message.clone(), reaction.emoji.clone());
        let mut pill = row()
            .key(format!("r-{}", reaction.emoji))
            .h(pill_h)
            .px(8.0)
            .gap(5.0)
            .center_y()
            .radius(pill_h * 0.5)
            .fill(if mine { k.c.text_accent.alpha(0.14) } else { k.c.layer_02 })
            .border(1.0, if mine { k.c.text_accent.alpha(0.6) } else { k.c.layer_02 })
            .role("button")
            .label(tooltip.clone())
            .help(tooltip)
            .child(emoji::view(k, home, &reaction.emoji, 14.0))
            .child(
                text(reaction.members.len().to_string())
                    .font(k.ty.text_small_medium)
                    .color(if mine { k.c.text_accent } else { k.c.text_muted })
                    .a11y_hidden(),
            );
        if can_react {
            pill = pill.hover(k.c.hover).focusable(true).on_press(move |s: &mut App| s.toggle_reaction(&target, &name));
        }
        line.child(pill)
    });
    if can_react {
        let id = message.id;
        let anchor_key = format!("add-reaction-{id}");
        let anchor_for_press = anchor_key.clone();
        line = line.child(
            row()
                .key(anchor_key)
                .size(pill_h, pill_h)
                .radius(pill_h * 0.5)
                .center()
                .fill(k.c.layer_02)
                .hover_fill(k.c.hover)
                .role("button")
                .label("Add reaction")
                .help("Add reaction")
                .focusable(true)
                .on_press(move |s: &mut App, tx: &mut Tx| s.open_reaction_picker(place, id, anchor_for_press.clone(), tx))
                .child(icon(&icons::SMILE, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden()),
        );
    }
    line
}

/// Draws the clickable reply-count bar under a thread root message.
fn thread_summary(app: &App, home: &Home, k: &Kit, id: MessageId, replies: &rivet_core::message::ThreadSummary) -> El {
    let count = if replies.count == 1 { "1 reply".to_owned() } else { format!("{} replies", replies.count) };
    let last = format!("Last reply {}", time::ago(replies.last_at, app.now, &app.zone));
    let faces = replies
        .members
        .iter()
        .filter_map(|id| home.store.member(*id))
        .fold(row().gap(3.0), |faces, member| faces.child(avatar::member(k, member, k.text_size(22.0).min(30.0))));
    row()
        .key("thread")
        .self_start()
        .py(4.0)
        .px(6.0)
        .ml(-6.0)
        .gap(8.0)
        .flex_wrap()
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.layer_02)
        .role("button")
        .label(format!("Open thread, {count}, {last}"))
        .focusable(true)
        .on_press(move |s: &mut App| s.open_thread(id))
        .child(faces)
        .child(text(count).font(k.ty.ui_medium).color(k.c.text_accent).a11y_hidden())
        .child(text(last).font(k.ty.text_small).color(k.c.text_faint).a11y_hidden())
}

/// A message on its way, or one that didn't get there.
///
/// Borrows `text` and `failed` from [`Item::Pending`] for lifetime `'a` to avoid cloning.
struct Pending<'a> {
    /// Client nonce identifying this optimistic send.
    nonce: Uuid,
    /// Escaped message text waiting to be confirmed.
    text: &'a str,
    /// Local timestamp when sending started.
    at: Timestamp,
    /// Failure message if sending failed, `None` while still in flight.
    failed: Option<&'a str>,
    /// `true` to show the author's face, name, and time above this item.
    lead: bool,
}

/// Draws a pending or failed optimistic message, with Retry and Discard actions on failure.
fn pending(app: &App, home: &Home, k: &Kit, place: Place, message: &Pending<'_>) -> El {
    let compact = app.preferences.density == Density::Compact;
    let pending_files = home.attach.pending_files(message.nonce);
    let pending = home.store.pending_send(message.nonce);
    let action = pending.as_ref().is_some_and(|p| p.kind == rivet_core::message::PostKind::Action);
    let cached_file_count = if pending_files.is_empty() { pending.map_or(0, |pending| pending.files.len()) } else { 0 };
    let missing_files = home.store.pending_missing_files(message.nonce);
    let mut body = col().w_full().min_w(0.0).gap(if compact { 3.0 } else { 6.0 });
    let mut content = col().w_full().min_w(0.0).gap(if compact { 3.0 } else { 6.0 });
    if !message.text.is_empty() {
        content = content.child(if action {
            markup::action(k, home, home.member_name(home.store.me().id), message.text)
        } else {
            markup::view(k, home, message.text)
        });
    }
    if !pending_files.is_empty() {
        content = content.child(attach::message_files(k, pending_files, compact));
    } else if cached_file_count > 0 {
        let label = if cached_file_count == 1 { "1 attached file".to_owned() } else { format!("{cached_file_count} attached files") };
        content = content.child(text(label).font(k.ty.text_small).color(k.c.text_muted));
    }
    match message.failed {
        None => {
            body = body.child(content.opacity(0.6));
            if home.connection != Connection::Online {
                body = body.child(text("Waiting to send").font(k.ty.small).color(k.c.text_faint));
            }
        }
        Some(reason) => {
            let (nonce, again) = (message.nonce, message.text.to_owned());
            let mut status = row()
                .gap(8.0)
                .flex_wrap()
                .center_y()
                .child(icon(&icons::ALERT, k.text_size(14.0)).color(k.c.danger.icon).a11y_hidden())
                .child(text(format!("Not sent. {reason}")).font(k.ty.text_small).color(k.c.danger.fg).wrap().shrink().min_w(0.0));
            if !missing_files {
                status = status
                    .child(widgets::quiet(k, "Try again", move |s: &mut App| s.retry(place, nonce, again.clone())).focus_group_item(false));
            }
            status = status.child(widgets::quiet(k, "Discard", move |s: &mut App| s.discard(nonce)).focus_group_item(false));
            body = body.child(content).child(status);
        }
    }
    let row_id = message.nonce.to_string();
    frame(
        app,
        home,
        k,
        MessageFrame { action, row_id: &row_id, author: home.store.me().id, at: message.at, lead: message.lead, has_marks: false },
        body,
    )
}
