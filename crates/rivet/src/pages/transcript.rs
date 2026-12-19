//! A conversation: a channel's messages or a thread's, day by day, newest at the bottom.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::store::{Item, Store, Timeline};
use rivet_core::message::{Message, MessageKind};
use rivet_core::{EventSeq, MemberId, MessageId};
use rune::{El, GrowthSpec, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, ScrollBar};
use uuid::Uuid;

use crate::app::{App, Home, Place};
use crate::preferences::Density;
use crate::ui::{Ui, avatar, composer as ui_composer, emoji, markup, time, widgets};
use crate::{icons, theme};

/// Messages from one person this close together share one face and name.
const GROUP_WITHIN: SignedDuration = SignedDuration::from_mins(5);
/// How much of the left edge faces and times take in comfortable layout.
const GUTTER: f32 = 36.0;
/// How much of the left edge timestamps take in compact layout.
const COMPACT_GUTTER: f32 = 58.0;
/// Offered beside every message.
const QUICK_REACTIONS: [&str; 3] = ["+1", "heart", "tada"];

/// One line of the conversation's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    /// Where the conversation begins, or that older messages are on their way.
    Top,
    /// The day the messages below it were posted.
    Day(Date),
    /// What's below is new to the reader.
    New,
    /// The timeline's item at this index. `lead` shows who wrote it.
    Item {
        /// Position inside [`Timeline::items`].
        index: usize,
        /// `true` to show the author's face, name, and time above the body.
        lead: bool,
    },
}

/// What a conversation on show remembers.
#[derive(Debug, Default)]
pub struct Transcript {
    /// Channel or thread this transcript displays. `None` when the reader is in no channels.
    place: Option<Place>,
    /// Flattened display rows derived from the store's [`Timeline`].
    rows: Vec<Row>,
    /// The timeline's version that `rows` were made from.
    version: Option<u64>,
    /// Where the line for new messages goes: the last message that the reader has seen.
    unread_after: Option<EventSeq>,
    /// Scrolled up from the newest message.
    away_from_end: bool,
    /// A `messages.history` page request is currently in flight for this transcript.
    loading: bool,
    /// Why the last page didn't load.
    failed: Option<String>,
    /// Bumped whenever `loading` or `failed` changes so virtualized `Row::Top` redraws.
    load_version: u64,
    /// Message currently under the pointer, which reveals its floating action bar.
    hovered: Option<MessageId>,
    /// Message currently holding keyboard focus, which also reveals its floating action bar.
    focused: Option<MessageId>,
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
        self.version = None;
    }

    /// Notes that the reader is looking, before [`sync`](Self::sync) adds what just arrived. Messages
    /// that arrive under their eyes aren't marked as new. A line that's already on show stays, so that
    /// it doesn't vanish while they read below it.
    pub fn seen(&mut self, store: &Store) {
        // Without a version nothing has been drawn yet, so nothing has been seen.
        if self.version.is_none() || self.away_from_end || self.marks_new() {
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

    /// Returns the loaded [`Timeline`] for this transcript from `store`, if any.
    ///
    /// The lifetime `'a` ties the returned reference to `store` rather than `self`.
    fn timeline<'a>(&self, store: &'a Store) -> Option<&'a Timeline> {
        let place = self.place?;
        place.thread.map_or_else(|| store.timeline(place.channel), |thread| store.thread(thread))
    }

    /// Brings the rows up to date with the messages. Does nothing when no message has changed.
    pub fn sync(&mut self, store: &Store, zone: &TimeZone) {
        let Some(timeline) = self.timeline(store) else { return };
        let version = timeline.version();
        if self.version == Some(version) {
            return;
        }
        self.rows = rows(timeline.items(), self.unread_after, store.me().id, zone);
        self.version = Some(version);
    }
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
    !matches!(item, Item::Message(message) if message.kind != MessageKind::Text)
}

/// Flattens `items` into display [`Row`]s with day dividers, author grouping, and one `New` line.
fn rows(items: &[Item], unread_after: Option<EventSeq>, me: MemberId, zone: &TimeZone) -> Vec<Row> {
    let mut rows = vec![Row::Top];
    let mut day = None;
    let mut previous: Option<&Item> = None;
    let mut new_shown = false;
    for (index, item) in items.iter().enumerate() {
        let (author, at) = written(item, me);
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
            && message.author != me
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
    rows
}

/// A conversation, filling its parent. `key` tells the channel's from the thread's.
pub fn view(home: &Home, transcript: &Transcript, ui: &Ui<'_>, key: &'static str) -> El {
    let k = ui.k;
    let Some(place) = transcript.place else {
        return widgets::empty(k, &icons::HASH, "You aren't in any channels", "Find one to join, or make your own.", None);
    };
    if transcript.timeline(&home.store).is_none() {
        return match &transcript.failed {
            Some(reason) => {
                let retry = widgets::secondary(k, "Try again", move |s: &mut App| s.load(place, rivet_core::message::Anchor::Latest));
                widgets::empty(k, &icons::UNPLUG, "Couldn't load messages", reason, Some(retry))
            }
            None => col().key("loading").w_full().h_full().center().child(widgets::busy(k, "Loading messages…")),
        };
    }
    // Clone `k` so the `'static` `virtual_rows` render closure can own a `Kit` by value.
    let kit = k.clone();
    let window_height = ui.height;
    let compact = ui.prefs.density == Density::Compact;
    let estimated_row = k.text_size(if compact { 32.0 } else { 48.0 });
    let list_label = if place.thread.is_some() { "Thread messages" } else { "Messages" };
    let rows = col()
        .key(format!("{key}-rows"))
        .role("list")
        .label(list_label)
        .focus_group()
        .focus_group_memory(true)
        .landmark_entry()
        .w_full()
        .pb(12.0)
        .growth(GrowthSpec::default())
        .virtual_rows(
            transcript.rows.len(),
            estimated_row,
            move |s: &App, i| row_key(s, place, i).into(),
            move |s: &App, i| row_at(s, &kit, place, i, window_height),
        )
        // Include appearance, load state, and preference flags so virtual rows redraw immediately.
        .virtual_rows_version((transcript.version, transcript.rows.len(), transcript.load_version, k.dark, ui.prefs));
    let list = col()
        .key(list_key(place))
        .w_full()
        .h_full()
        .min_h(0.0)
        .selection_group(true)
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_anchor()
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
            s.changed();
            true
        })
        .child(rows);
    let mut pane = el().key(key).w_full().h_full().min_h(0.0).child(ScrollBar::scroll_bar(list, k));
    if transcript.away_from_end {
        pane = pane.child(jump_to_end(k, place));
    }
    pane
}

/// Draws the floating "Newest messages" button pinned to the bottom-right corner.
fn jump_to_end(k: &Kit, place: Place) -> El {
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
        .on_press(move |s: &mut App, tx: &mut rune::Tx| {
            tx.scroll_to_bottom(list_key(place));
            s.changed();
        })
        .child(icon(&icons::ARROW_DOWN, k.text_size(14.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("Newest messages").font(k.ty.text_small_medium).color(k.c.text_base))
}

/// Differs for each conversation, so that each opens at its end.
fn list_key(place: Place) -> String {
    match place.thread {
        Some(thread) => format!("thread-{thread}"),
        None => format!("channel-{}", place.channel),
    }
}

/// The conversation in a place and the messages in it, for building one row.
fn at(app: &App, place: Place) -> Option<(&Home, &Transcript, &[Item])> {
    let home = app.home.as_ref()?;
    let transcript = [Some(&home.transcript), home.thread.as_ref()].into_iter().flatten().find(|t| t.place == Some(place))?;
    Some((home, transcript, transcript.timeline(&home.store)?.items()))
}

/// Returns a stable element key for row `i`, using message IDs for confirmed items and nonces for pending ones.
fn row_key(app: &App, place: Place, i: usize) -> String {
    let Some((_, transcript, items)) = at(app, place) else { return i.to_string() };
    match transcript.rows.get(i) {
        Some(Row::Top) => "top".into(),
        Some(Row::Day(date)) => format!("day-{date}"),
        Some(Row::New) => "new".into(),
        Some(Row::Item { index, .. }) => match items.get(*index) {
            Some(Item::Message(message)) => format!("m-{}", message.id),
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
        Some(Row::New) => divider(k, "New", k.c.text_accent, k.c.text_accent.alpha(0.5), compact),
        Some(Row::Item { index, lead }) => match items.get(*index) {
            Some(Item::Message(message)) if message.kind != MessageKind::Text => note(app, home, k, message),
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
    if place.thread.is_some() {
        return el().h(12.0);
    }
    let Some(channel) = home.channel() else { return el() };
    let title = home.channel_title(channel);
    let direct = channel.kind.is_direct();
    let detail = if direct {
        "This is the start of your conversation. Only the people in it can read it.".to_owned()
    } else if channel.purpose.is_empty() {
        format!("This is the start of #{title}.")
    } else {
        channel.purpose.clone()
    };
    let badge_size = k.text_size(44.0).min(58.0);
    col()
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
                .child(icon(widgets::channel_icon(channel.kind), k.text_size(22.0).min(30.0)).color(k.c.icon_base)),
        )
        .child(text(title).font(k.text(widgets::TITLE)).color(k.c.text_base).role("heading").wrap())
        .child(text(detail).font(k.ty.body).color(k.c.text_muted).wrap())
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
        MessageKind::Text | MessageKind::Notice => home.plain(&message.text),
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

/// The face, name and time above someone's words, or a compact timestamp column without avatars.
fn frame(app: &App, home: &Home, k: &Kit, author: MemberId, at: Timestamp, lead: bool, body: El) -> El {
    let compact = app.preferences.density == Density::Compact;
    let clock = time::clock(at, &app.zone);
    if compact {
        let gutter = k.text_size(COMPACT_GUTTER);
        let side = row().w(gutter).pt(k.text_size(3.0)).child(text(clock).font(k.ty.small).color(k.c.text_faint).truncate());
        let mut content = col().grow(1.0).min_w(0.0).gap(1.0);
        if lead {
            content = content
                .child(text(home.member_name(author).to_owned()).font(k.text(TextStyle::new(14.0, 650.0))).color(k.c.text_base).truncate());
        }
        return row()
            .w_full()
            .px(20.0)
            .pt(if lead { 5.0 } else { 1.0 })
            .pb(1.0)
            .gap(10.0)
            .items_start()
            .child(side)
            .child(content.child(body));
    }
    let side = if lead {
        match home.store.member(author) {
            Some(member) => avatar::member(k, member, GUTTER),
            None => avatar::tile(k, author.0, "?", GUTTER),
        }
    } else {
        el().w(GUTTER)
    };
    let mut content = col().grow(1.0).min_w(0.0).gap(2.0);
    if lead {
        content = content.child(
            row()
                .gap(8.0)
                .flex_wrap()
                .center_y()
                .min_w(0.0)
                .child(text(home.member_name(author).to_owned()).font(k.text(TextStyle::new(15.0, 650.0))).color(k.c.text_base).truncate())
                .child(text(clock).font(k.ty.small).color(k.c.text_faint)),
        );
    }
    row().w_full().px(20.0).pt(if lead { 10.0 } else { 2.0 }).pb(2.0).gap(12.0).items_start().child(side).child(content.child(body))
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

/// Builds a concise accessible summary of `message` for screen readers.
fn message_label(app: &App, home: &Home, message: &Message) -> String {
    let who = home.member_name(message.author);
    let clock = time::clock(message.created_at, &app.zone);
    if message.deleted {
        return format!("{who}, {clock}: Deleted message");
    }
    let plain = home.plain(&message.text);
    let edited = if message.edited_at.is_some() { " (edited)" } else { "" };
    format!("{who}, {clock}: {plain}{edited}")
}

/// Draws one confirmed text message, including its editor, reactions, thread summary, and hover bar.
fn view_message(app: &App, home: &Home, transcript: &Transcript, k: &Kit, row: MessageRow<'_>) -> El {
    let MessageRow { place, message, lead, window_height } = row;
    let compact = app.preferences.density == Density::Compact;
    let id = message.id;
    let is_editing = home.editing.as_ref().is_some_and(|editing| editing.message == id);
    let mut body = col().w_full().min_w(0.0).gap(if compact { 3.0 } else { 6.0 });
    if let Some(editing) = home.editing.as_ref().filter(|editing| editing.message == id) {
        body = body.child(ui_composer::edit_view(k, home.toolbar_visible, editing, window_height, compact));
    } else if message.deleted {
        body = body.child(text("This message was deleted.").font(k.ty.body).color(k.c.text_faint));
    } else {
        body = body.child(markup::view(k, home, &message.text));
        if message.edited_at.is_some() {
            body = body.child(text("Edited").font(k.ty.small).color(k.c.text_faint));
        }
    }
    if !message.reactions.is_empty() {
        body = body.child(reactions(home, k, message, compact));
    }
    if let Some(replies) = message.replies.as_ref().filter(|_| place.thread.is_none()) {
        body = body.child(thread_summary(app, home, k, id, replies));
    }
    let me = home.store.me().id;
    let calls = rivet_core::markup::mentions(&message.text).includes(me) && message.author != me;
    let hovered = transcript.hovered == Some(id);
    let focused = transcript.focused == Some(id);
    let mut shown = el()
        .w_full()
        .role("listitem")
        .label(message_label(app, home, message))
        .focusable(true)
        .keyboard_focus_only()
        .focus_ring(2.0, -2.0, k.c.border_focus)
        .child(frame(app, home, k, message.author, message.created_at, lead, body))
        .on_hover_change(move |s: &mut App, inside, _| {
            if let Some(transcript) = s.home.as_mut().and_then(|home| home.transcript_at(place))
                && (inside || transcript.hovered == Some(id))
            {
                transcript.hovered = inside.then_some(id);
            }
        })
        .on_focus_within_change(move |s: &mut App, within, _| {
            if let Some(transcript) = s.home.as_mut().and_then(|home| home.transcript_at(place))
                && (within || transcript.focused == Some(id))
            {
                transcript.focused = within.then_some(id);
            }
        });
    if calls {
        shown = shown.fill(theme::tokens(k).mention);
    } else if hovered || focused {
        shown = shown.fill(k.c.layer_01);
    }
    if (hovered || focused) && !message.deleted && !is_editing {
        shown = shown.child(actions(home, k, place, message));
    }
    shown
}

/// What can be done to the message under the pointer or keyboard focus.
fn actions(home: &Home, k: &Kit, place: Place, message: &Message) -> El {
    // `Box<dyn Fn>` erases each closure's unique type so `button` can take any action closure.
    let button = |glyph, help: &str, act: Box<dyn Fn(&mut App, &mut Tx)>| {
        widgets::icon_button(k, glyph, help, move |s: &mut App, tx: &mut Tx| act(s, tx)).focus_group_item(false)
    };
    let mut bar = row()
        .key("actions")
        .role("toolbar")
        .label("Message actions")
        .padding(2.0)
        .gap(1.0)
        .center_y()
        .radius(k.radius.md)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_base)
        .shadow(2.0, 8.0, k.c.black.alpha(0.10));
    let btn_size = k.text_size(28.0);
    for name in QUICK_REACTIONS {
        let target = message.clone();
        bar = bar.child(
            row()
                .key(name)
                .size(btn_size, btn_size)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("button")
                .label(format!("React with {name}"))
                .help(format!("React with :{name}:"))
                .focusable(true)
                .focus_group_item(false)
                .on_press(move |s: &mut App| s.toggle_reaction(&target, name))
                .child(text(emoji::glyph(name).unwrap_or(name)).font(k.text(TextStyle::new(15.0, 400.0))).a11y_hidden()),
        );
    }
    let id = message.id;
    if place.thread.is_none() {
        bar = bar.child(button(&icons::REPLY, "Reply in thread", Box::new(move |s, _| s.open_thread(id))).key("message-reply"));
    }
    if message.author == home.store.me().id {
        let target = message.clone();
        bar = bar.child(
            button(
                &icons::PENCIL,
                "Edit",
                Box::new(move |s, tx| {
                    s.start_editing(place, &target);
                    tx.focus_when_shown("edit-field", false);
                }),
            )
            .key("message-edit"),
        );
    }
    if message.author == home.store.me().id || home.store.me().role >= rivet_core::workspace::Role::Admin {
        bar = bar.child(button(&icons::TRASH, "Delete", Box::new(move |s, _| s.ask_to_delete(id))).key("message-delete"));
    }
    bar.pin(None, Some(-14.0), Some(20.0), None)
}

/// Draws the wrapping row of reaction pills under `message`, highlighting the reader's own.
fn reactions(home: &Home, k: &Kit, message: &Message, compact: bool) -> El {
    let me = home.store.me().id;
    let pill_h = k.text_size(if compact { 22.0 } else { 26.0 });
    message.reactions.iter().fold(row().gap(4.0).flex_wrap(), |line, reaction| {
        let mine = reaction.members.contains(&me);
        let names: Vec<&str> = reaction.members.iter().map(|id| if *id == me { "You" } else { home.member_name(*id) }).collect();
        let shown = emoji::glyph(&reaction.emoji).map_or_else(|| format!(":{}:", reaction.emoji), str::to_owned);
        let (target, name) = (message.clone(), reaction.emoji.clone());
        line.child(
            row()
                .key(format!("r-{}", reaction.emoji))
                .h(pill_h)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(pill_h * 0.5)
                .fill(if mine { k.c.text_accent.alpha(0.14) } else { k.c.layer_02 })
                .border(1.0, if mine { k.c.text_accent.alpha(0.6) } else { k.c.layer_02 })
                .hover(k.c.hover)
                .role("button")
                .label(format!("{}, {}", reaction.emoji, names.len()))
                .help(format!("{} reacted with :{}:", names.join(", "), reaction.emoji))
                .focusable(true)
                .focus_group_item(false)
                .on_press(move |s: &mut App| s.toggle_reaction(&target, &name))
                .child(text(shown).font(k.text(TextStyle::new(14.0, 400.0))).a11y_hidden())
                .child(
                    text(names.len().to_string())
                        .font(k.ty.text_small_medium)
                        .color(if mine { k.c.text_accent } else { k.c.text_muted })
                        .a11y_hidden(),
                ),
        )
    })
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
        .label(format!("{count}, {last}"))
        .focusable(true)
        .focus_group_item(false)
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
    let words = markup::view(k, home, message.text);
    let mut body = col().w_full().min_w(0.0).gap(if compact { 3.0 } else { 6.0 });
    match message.failed {
        None => body = body.child(words.opacity(0.6)),
        Some(reason) => {
            let (nonce, again) = (message.nonce, message.text.to_owned());
            body = body.child(words).child(
                row()
                    .gap(8.0)
                    .flex_wrap()
                    .center_y()
                    .child(icon(&icons::ALERT, k.text_size(14.0)).color(k.c.danger.icon).a11y_hidden())
                    .child(text(format!("Not sent. {reason}")).font(k.ty.text_small).color(k.c.danger.fg).wrap().shrink().min_w(0.0))
                    .child(widgets::quiet(k, "Try again", move |s: &mut App| s.retry(place, nonce, again.clone())).focus_group_item(false))
                    .child(widgets::quiet(k, "Discard", move |s: &mut App| s.discard(nonce)).focus_group_item(false)),
            );
        }
    }
    frame(app, home, k, home.store.me().id, message.at, message.lead, body)
}
