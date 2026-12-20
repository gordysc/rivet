//! The Threads page (`Ctrl+Shift+T` / `Cmd+Shift+T`): all threads the member follows, unread
//! first, with each thread's root message, newest replies, new-reply badge, quick inline reply,
//! open-in-conversation action, and unfollow button.

use rivet_core::MessageId;
use rivet_core::message::Message;
use rivet_core::thread::ThreadEntry;
use rune::{El, Key, KeyEvent, Mods, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::{SidebarRow, Toolbar};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, ScrollBar, TextInput};

use crate::app::{App, Home, Place};
use crate::compose::ComposerTarget;
use crate::preferences::Density;
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, avatar, markup, time, widgets};
use crate::{icons, theme};

/// Sidebar row height matching the channel list.
const SIDEBAR_ROW_HEIGHT: f32 = 30.0;
/// Element key for the scrollable Threads list container.
pub const SCROLL_KEY: &str = "threads-scroll";
/// Element key for the keyboard-focusable Threads list.
pub const LIST_KEY: &str = "threads-list";

/// Stable element key for one thread card on the Threads page.
#[must_use]
pub fn card_key(root: MessageId) -> String {
    format!("thread-card-{root}")
}

/// Orders followed threads with unread threads first, then newest reply first within each group.
#[must_use]
pub fn ordered_threads(home: &Home) -> Vec<&ThreadEntry> {
    let mut entries = home.store.followed_threads();
    entries.sort_by(|a, b| {
        let a_unread = a.unread > 0;
        let b_unread = b.unread > 0;
        let a_seq = a.root.replies.as_ref().map_or(a.root.seq, |r| r.last_seq);
        let b_seq = b.root.replies.as_ref().map_or(b.root.seq, |r| r.last_seq);
        b_unread.cmp(&a_unread).then_with(|| b_seq.cmp(&a_seq)).then_with(|| b.root.id.cmp(&a.root.id))
    });
    entries
}

/// Draws the "Threads" destination row in the sidebar with an unread badge when followed threads
/// have unread replies.
#[must_use]
pub fn sidebar_row(_app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let count = home.store.unread_threads();
    let open = home.threads_page.open;
    let hint = shortcuts::hint(ShortcutId::Threads);

    let mut item = SidebarRow::new("Threads")
        .icon(&icons::MESSAGES)
        .height(k.text_size(SIDEBAR_ROW_HEIGHT))
        .selected(open)
        .on_select(|s: &mut App, tx: &mut Tx| s.open_threads(tx));

    if count > 0 {
        let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
        let pill_h = k.text_size(18.0);
        let pill = row()
            .key("threads-count")
            .h(pill_h)
            .min_w(pill_h)
            .px(5.0)
            .center()
            .radius(pill_h * 0.5)
            .fill(theme::tokens(k).copper)
            .child(text(label).font(k.text(TextStyle::new(11.0, 650.0))).color(k.c.white).a11y_hidden());
        item = item.trailing(pill);
    }

    let mut el = item.build(k).key("sidebar-threads").help(format!("Threads ({hint})"));
    if count > 0 {
        let desc = if count > 99 {
            "99+ unread threads".to_owned()
        } else if count == 1 {
            "1 unread thread".to_owned()
        } else {
            format!("{count} unread threads")
        };
        el = el.description(desc);
    }
    el
}

/// Builds the workspace toolbar when the Threads page is active.
#[must_use]
pub fn toolbar(_app: &App, home: &Home, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let state = &home.threads_page;
    let unread = home.store.unread_threads();
    let has_entries = !home.store.followed_threads().is_empty();
    let subtitle = if state.loading && !has_entries {
        Some("Loading…".to_owned())
    } else if state.error.is_some() && !has_entries {
        None
    } else if unread == 0 {
        Some("All caught up".to_owned())
    } else if unread > 99 {
        Some("99+ unread".to_owned())
    } else if unread == 1 {
        Some("1 unread".to_owned())
    } else {
        Some(format!("{unread} unread"))
    };

    let mut title = row()
        .gap(8.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(icon(&icons::MESSAGES, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(
            text("Threads")
                .key("page-title")
                .font(k.text(TextStyle::new(16.0, 650.0)))
                .color(k.c.text_base)
                .role("heading")
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(sub) = subtitle {
        title = title.child(text(sub).font(k.ty.ui).color(k.c.text_muted).truncate());
    }

    Toolbar::new().leading(title).trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close threads", |s: &mut App, tx: &mut Tx| s.close_threads(tx)).key("threads-close"),
    )
}

/// Draws the full-page Threads view: unread threads first, then read threads, with scroll paging.
#[must_use]
pub fn view(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let state = &home.threads_page;
    let compact = ui.prefs.density == Density::Compact;
    let entries = ordered_threads(home);

    let body = if let Some(error) = &state.error
        && entries.is_empty()
    {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.load_threads()).key("threads-retry");
        widgets::empty(k, &icons::UNPLUG, "Couldn't load threads", error, Some(retry))
    } else if state.loading && entries.is_empty() {
        col().key("threads-loading").w_full().h_full().center().child(widgets::busy(k, "Loading threads…"))
    } else if entries.is_empty() {
        widgets::empty(k, &icons::MESSAGES, "No followed threads", "Threads you start, reply to, or follow appear here.", None)
    } else {
        let mut list = col()
            .key(LIST_KEY)
            .role("list")
            .label("Followed threads")
            .focusable(true)
            .no_focus_ring()
            .landmark_entry()
            .w_full()
            .max_w(820.0)
            .gap(if compact { 10.0 } else { 14.0 })
            .pb(20.0)
            .on_key(handle_list_key);

        let has_unread = entries.iter().any(|e| e.unread > 0);
        let has_read = entries.iter().any(|e| e.unread == 0);
        let mut shown_read_heading = false;

        if has_unread {
            list = list.child(section_label(k, "Unread", "threads-section-unread"));
        }

        for entry in &entries {
            if has_unread && has_read && !shown_read_heading && entry.unread == 0 {
                shown_read_heading = true;
                list = list.child(section_label(k, "Earlier", "threads-section-earlier"));
            }
            let selected = state.selected == Some(entry.root.id);
            list = list.child(thread_card(app, home, entry, selected, compact, k));
        }

        if state.loading_more {
            list = list.child(row().key("threads-more-busy").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
        } else if let Some(error) = &state.more_error {
            list = list.child(
                row()
                    .key("threads-more-error")
                    .w_full()
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                    .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_more_threads()).key("threads-more-retry")),
            );
        } else if home.store.threads_next().is_some() {
            list = list.child(
                row()
                    .key("threads-more-tail")
                    .w_full()
                    .py(8.0)
                    .center()
                    .child(widgets::secondary(k, "Show more", |s: &mut App| s.load_more_threads()).key("threads-load-more")),
            );
        }

        let scroller = col()
            .key(SCROLL_KEY)
            .w_full()
            .h_full()
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: false })
            .on_scroll_tail_gap_if(160.0, |s: &mut App, away| {
                if !away {
                    s.load_more_threads();
                }
                false
            })
            .child(col().w_full().px(20.0).pt(14.0).child(list));
        ScrollBar::scroll_bar(scroller, k)
    };

    col()
        .key("threads-page")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        })
        .child(body)
}

/// Subtle uppercase-free section divider between unread and read threads.
fn section_label(k: &Kit, label: &str, key: &'static str) -> El {
    row().key(key).w_full().pt(4.0).pb(2.0).child(text(label.to_owned()).font(k.ty.text_small_medium).color(k.c.text_muted).role("heading"))
}

/// Draws one followed-thread card: header, root message, recent replies, inline reply field, and
/// actions.
fn thread_card(app: &App, home: &Home, entry: &ThreadEntry, selected: bool, compact: bool, k: &Kit) -> El {
    let root_id = entry.root.id;
    let channel_id = entry.channel.id;
    let place = Place { channel: channel_id, thread: Some(root_id) };
    let total_replies = entry.root.replies.as_ref().map_or(entry.replies.len() as i64, |r| r.count);
    let hidden_count = total_replies.saturating_sub(entry.replies.len() as i64);
    let last_seq = entry.root.replies.as_ref().map_or(entry.root.seq, |r| r.last_seq);
    let channel_label = if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { entry.channel.name.clone() };

    // Card header: channel badge, new-reply pill, total replies, and actions.
    let mut header_left = row().grow(1.0).min_w(0.0).gap(8.0).center_y().flex_wrap().child(
        row()
            .gap(5.0)
            .center_y()
            .child(icon(widgets::channel_icon(entry.channel.kind), k.text_size(13.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text(channel_label).font(k.ty.text_small_medium).color(k.c.text_base).truncate()),
    );

    if entry.unread > 0 {
        let new_label = if entry.has_mention { format!("{} new · @", entry.unread) } else { format!("{} new", entry.unread) };
        let pill_h = k.text_size(20.0);
        header_left = header_left.child(
            row()
                .key(format!("thread-new-{root_id}"))
                .h(pill_h)
                .px(7.0)
                .center()
                .radius(pill_h * 0.5)
                .fill(theme::tokens(k).copper)
                .child(text(new_label).font(k.text(TextStyle::new(11.0, 650.0))).color(k.c.white)),
        );
    }

    let replies_label = if total_replies == 1 { "1 reply".to_owned() } else { format!("{total_replies} replies") };
    header_left = header_left.child(text(replies_label).font(k.ty.small).color(k.c.text_muted));

    let mut header_actions = row().gap(4.0).center_y().flex_wrap();
    if entry.unread > 0 {
        header_actions = header_actions.child(
            Button::new("Mark read")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .icon(&icons::CHECK)
                .on_press(move |s: &mut App| s.mark_thread_read(channel_id, root_id, last_seq))
                .build(k)
                .key(format!("thread-mark-read-{root_id}")),
        );
    }
    header_actions = header_actions
        .child(
            Button::new("Open")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&icons::EXTERNAL)
                .on_press(move |s: &mut App, tx: &mut Tx| s.open_followed_thread(root_id, tx))
                .build(k)
                .key(format!("thread-open-{root_id}")),
        )
        .child(
            Button::new("Unfollow")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.unfollow_thread(channel_id, root_id))
                .build(k)
                .key(format!("thread-unfollow-{root_id}")),
        );

    let header = row()
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .pb(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(header_left)
        .child(header_actions);

    let root_view = message_snippet(app, home, &entry.root, true, false, compact, k);

    let mut replies_col = col().w_full().min_w(0.0).gap(if compact { 6.0 } else { 8.0 });
    if hidden_count > 0 {
        let earlier = if hidden_count == 1 { "View 1 earlier reply".to_owned() } else { format!("View {hidden_count} earlier replies") };
        replies_col = replies_col.child(
            row().pl(12.0).child(
                Button::new(earlier)
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| s.open_followed_thread(root_id, tx))
                    .build(k)
                    .key(format!("thread-earlier-{root_id}")),
            ),
        );
    }

    for reply in &entry.replies {
        let is_new = entry.unread > 0 && reply.seq > entry.last_read && reply.author != home.store.me().id;
        replies_col = replies_col.child(message_snippet(app, home, reply, false, is_new, compact, k));
    }

    let can_reply = home.store.channel(channel_id).is_some_and(|e| !e.channel.archived);
    let reply_bar = if can_reply {
        let draft = home.drafts.get(&place);
        let empty_draft = rune::TextEdit::default();
        let edit_ref = draft.unwrap_or(&empty_draft);
        let has_text = !edit_ref.text.trim().is_empty();
        let input = TextInput::new(edit_ref)
            .label("Reply in thread")
            .placeholder("Reply…")
            .width(None)
            .on_edit(move |s: &mut App| s.draft(place))
            .on_change(move |s: &mut App, _| s.composer_changed(ComposerTarget::Place(place)))
            .on_submit(move |s: &mut App, _| s.send(place))
            .build(k)
            .key(format!("thread-reply-input-{root_id}"))
            .on_key_preview(|s: &mut App, event, tx| {
                if event.key == Key::Escape && event.mods == Mods::NONE {
                    return s.close_top(tx);
                }
                false
            });
        let send_btn = Button::new("Reply")
            .variant(if has_text { ButtonVariant::Contrast } else { ButtonVariant::Neutral })
            .control_size(ControlSize::Small)
            .icon(&icons::SEND)
            .on_press(move |s: &mut App| s.send(place))
            .build(k)
            .key(format!("thread-reply-send-{root_id}"));
        Some(
            row()
                .w_full()
                .min_w(0.0)
                .pt(8.0)
                .gap(8.0)
                .center_y()
                .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
                .child(input.grow(1.0).min_w(0.0))
                .child(send_btn),
        )
    } else {
        None
    };

    let fill = if selected { k.c.layer_02 } else { k.c.bg_base };
    let border = if selected { k.c.border_focus } else { k.c.border_weak };

    let mut inner = col()
        .w_full()
        .min_w(0.0)
        .padding(if compact { 12.0 } else { 14.0 })
        .gap(if compact { 8.0 } else { 10.0 })
        .child(header)
        .child(root_view)
        .child(replies_col);

    if let Some(bar) = reply_bar {
        inner = inner.child(bar);
    }

    let mut card = el()
        .key(card_key(root_id))
        .role("listitem")
        .w_full()
        .min_w(0.0)
        .radius(k.radius.lg)
        .fill(fill)
        .border(1.0, border)
        .clip_rounded(k.radius.lg);
    if entry.unread > 0 {
        card = card.child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(theme::tokens(k).copper));
    }
    card.child(inner)
}

/// Renders either the root message or one indented reply inside a thread card.
fn message_snippet(app: &App, home: &Home, message: &Message, is_root: bool, is_new: bool, compact: bool, k: &Kit) -> El {
    let author_name = home.member_name(message.author);
    let author_member = home.store.member(message.author);
    let is_bot = author_member.is_some_and(|m| m.bot);
    let avatar_size = k.text_size(if is_root { 26.0 } else { 20.0 }).min(34.0);
    let face = match author_member {
        Some(member) => avatar::member(k, member, avatar_size),
        None => avatar::tile(k, message.author.0, author_name, avatar_size),
    };
    let when = time::ago(message.created_at, app.now, &app.zone);

    let mut head = row().w_full().min_w(0.0).gap(6.0).center_y().flex_wrap().children(
        (message.deleted || message.kind != rivet_core::message::MessageKind::Action)
            .then(|| text(author_name.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).truncate()),
    );
    if is_bot {
        head = head.child(widgets::app_badge(k));
    }
    head = head.child(text(when).font(k.ty.small).color(k.c.text_faint));
    if is_new {
        head = head.child(text("New").font(k.ty.small_medium).color(k.c.text_accent));
    }

    let mut body = col().grow(1.0).min_w(0.0).gap(3.0).child(head);
    if message.deleted {
        body = body.child(text("This message was deleted.").font(k.ty.ui).color(k.c.text_muted));
    } else {
        if !message.blocks.is_empty() {
            body = body.child(crate::ui::blocks::message(app, home, k, message));
        } else if !message.text.is_empty() {
            body = body.child(markup::message(k, home, message));
        }
        if !message.files.is_empty() {
            let count = message.files.len();
            let note = if count == 1 { "1 file attached".to_owned() } else { format!("{count} files attached") };
            body = body.child(
                row()
                    .gap(5.0)
                    .center_y()
                    .child(icon(&icons::PAPERCLIP, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text(note).font(k.ty.small).color(k.c.text_muted)),
            );
        }
    }

    let content = row().w_full().min_w(0.0).gap(if compact { 8.0 } else { 10.0 }).items_start().child(face).child(body);
    if is_root {
        content
    } else {
        let bar_color = if is_new { theme::tokens(k).copper } else { k.c.border_weak };
        let mut wrap = row()
            .w_full()
            .min_w(0.0)
            .pl(12.0)
            .py(if compact { 4.0 } else { 5.0 })
            .radius(k.radius.sm)
            .border_sides([0.0, 0.0, 0.0, 2.0], bar_color);
        if is_new {
            wrap = wrap.fill(theme::tokens(k).mention);
        }
        wrap.child(content)
    }
}

/// Keyboard navigation inside the Threads list (`Up`, `Down`, `Home`, `End`, `Enter`).
fn handle_list_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.mods != Mods::NONE {
        return false;
    }
    let Some(home) = &app.home else { return false };
    let ids: Vec<MessageId> = ordered_threads(home).into_iter().map(|e| e.root.id).collect();
    if ids.is_empty() {
        return false;
    }
    let current = home.threads_page.selected.and_then(|sel| ids.iter().position(|&id| id == sel));
    match event.key {
        Key::Down => {
            let next = current.map_or(0, |i| (i + 1).min(ids.len() - 1));
            let id = ids[next];
            if let Some(home) = &mut app.home {
                home.threads_page.selected = Some(id);
            }
            tx.scroll_into_view_in(SCROLL_KEY, card_key(id));
            true
        }
        Key::Up => {
            let prev = current.map_or(ids.len() - 1, |i| i.saturating_sub(1));
            let id = ids[prev];
            if let Some(home) = &mut app.home {
                home.threads_page.selected = Some(id);
            }
            tx.scroll_into_view_in(SCROLL_KEY, card_key(id));
            true
        }
        Key::Home => {
            let id = ids[0];
            if let Some(home) = &mut app.home {
                home.threads_page.selected = Some(id);
            }
            tx.scroll_into_view_in(SCROLL_KEY, card_key(id));
            true
        }
        Key::End => {
            let id = ids[ids.len() - 1];
            if let Some(home) = &mut app.home {
                home.threads_page.selected = Some(id);
            }
            tx.scroll_into_view_in(SCROLL_KEY, card_key(id));
            true
        }
        Key::Enter => {
            let idx = current.unwrap_or(0);
            app.open_followed_thread(ids[idx], tx);
            true
        }
        _ => false,
    }
}
