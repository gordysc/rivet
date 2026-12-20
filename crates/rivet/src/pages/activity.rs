//! The Activity page (`Ctrl+Shift+M` / `Cmd+Shift+M`): mentions, followed-thread replies,
//! reactions to your messages, and channel invitations, with filters, unread-only toggle,
//! single/bulk mark-as-read, keyboard movement, and scroll pagination.

use rivet_core::activity::{ActivityFilter, ActivityItem, ActivityItemRef, ActivityKind, MentionKind};
use rune::{El, Key, KeyEvent, Mods, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::{SidebarRow, Toolbar};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, ScrollBar, SegmentedControl, SegmentedLook};

use crate::app::{App, Home};
use crate::preferences::Density;
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, avatar, emoji, time, widgets};
use crate::{icons, theme};

/// Sidebar row height matching the channel list.
const SIDEBAR_ROW_HEIGHT: f32 = 30.0;
/// Element key for the scrollable Activity list container.
pub const SCROLL_KEY: &str = "activity-scroll";
/// Element key for the keyboard-focusable Activity rows list.
pub const LIST_KEY: &str = "activity-list";

/// Ordered filter segments shown in the Activity header.
const FILTERS: &[(&str, &str, ActivityFilter)] = &[
    ("All", "activity-filter-all", ActivityFilter::All),
    ("Mentions", "activity-filter-mentions", ActivityFilter::Mentions),
    ("Threads", "activity-filter-threads", ActivityFilter::Threads),
    ("Reactions", "activity-filter-reactions", ActivityFilter::Reactions),
];

/// Stable element key for one row in the Activity feed.
#[must_use]
pub fn row_key(item: ActivityItemRef) -> String {
    format!("activity-row-{}-{}", item.kind.as_str(), item.message)
}

/// Draws the "Activity" destination row in the sidebar with an unread badge when unread items exist.
#[must_use]
pub fn sidebar_row(_app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let count = home.store.unread_activity();
    let open = home.activity.open;
    let hint = shortcuts::hint(ShortcutId::Activity);

    let mut item = SidebarRow::new("Activity")
        .icon(&icons::BELL)
        .height(k.text_size(SIDEBAR_ROW_HEIGHT))
        .selected(open)
        .on_select(|s: &mut App, tx: &mut Tx| s.open_activity(tx));

    if count > 0 {
        let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
        let pill_h = k.text_size(18.0);
        let pill = row()
            .key("activity-count")
            .label(label.clone())
            .h(pill_h)
            .min_w(pill_h)
            .px(5.0)
            .center()
            .radius(pill_h * 0.5)
            .fill(theme::tokens(k).copper)
            .child(text(label).font(k.text(TextStyle::new(11.0, 650.0))).color(k.c.white).a11y_hidden());
        item = item.trailing(pill);
    }

    let mut el = item.build(k).key("sidebar-activity").help(format!("Activity ({hint})"));
    if count > 0 {
        let desc = if count > 99 {
            "99+ unread activity items".to_owned()
        } else if count == 1 {
            "1 unread activity item".to_owned()
        } else {
            format!("{count} unread activity items")
        };
        el = el.description(desc);
    }
    el
}

/// Builds the workspace toolbar when the Activity page is active.
#[must_use]
pub fn toolbar(_app: &App, home: &Home, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let state = &home.activity;
    let unread = home.store.unread_activity();
    let subtitle = if state.loading && state.items.is_empty() {
        Some("Loading…".to_owned())
    } else if state.error.is_some() && state.items.is_empty() {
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
        .child(icon(&icons::BELL, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(
            text("Activity")
                .key("page-title")
                .font(k.text(TextStyle::new(16.0, 650.0)))
                .color(k.c.text_base)
                .role("heading")
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(sub) = subtitle {
        title = title.child(text(sub.clone()).key("activity-subtitle").label(sub).font(k.ty.ui).color(k.c.text_muted).truncate());
    }

    let mut bar = Toolbar::new().leading(title);
    if unread > 0 {
        bar = bar.trailing(
            Button::new("Mark all as read")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&icons::CHECK)
                .on_press(|s: &mut App| s.mark_all_activity_read())
                .build(k)
                .key("activity-mark-all-read"),
        );
    }
    bar.trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close activity", |s: &mut App, tx: &mut Tx| s.close_activity(tx)).key("activity-close"),
    )
}

/// Draws the full-page Activity view: filter tabs, unread-only toggle, and scrollable feed.
#[must_use]
pub fn view(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let state = &home.activity;
    let compact = ui.prefs.density == Density::Compact;

    let labels: Vec<&str> = FILTERS.iter().map(|(label, _, _)| *label).collect();
    let active_idx = FILTERS.iter().position(|(_, _, f)| *f == state.filter).unwrap_or(0);
    let mut tabs = SegmentedControl::new(&labels, Some(active_idx))
        .key("activity-filters")
        .label("Activity filters")
        .as_tabs()
        .fit()
        .scrolls(true)
        .look(tabs_look(k))
        .on_pick(|s: &mut App, idx: usize, _| {
            if let Some((_, _, filter)) = FILTERS.get(idx) {
                s.set_activity_filter(*filter);
            }
        });
    for (i, (_, seg_key, _)) in FILTERS.iter().enumerate() {
        tabs = tabs.segment_key(i, *seg_key).controls(i, "activity-panel");
    }

    let unread_only = state.unread_only;
    let unread_chip = row()
        .key("activity-unread-only")
        .h(k.text_size(28.0))
        .px(10.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(if unread_only { theme::tokens(k).mention } else { k.c.layer_02 })
        .border(1.0, if unread_only { k.c.border_focus } else { k.c.border_weak })
        .hover_fill(k.c.hover)
        .role("button")
        .label(if unread_only { "Unread only, active" } else { "Unread only" })
        .focusable(true)
        .press_on_return()
        .on_press(|s: &mut App| s.toggle_activity_unread_only())
        .child(icon(&icons::FILTER, k.text_size(13.0)).color(if unread_only { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden())
        .child(
            text("Unread only").font(k.ty.text_small_medium).color(if unread_only { k.c.text_accent } else { k.c.text_base }).a11y_hidden(),
        );

    let header = row()
        .key("activity-header")
        .w_full()
        .min_w(0.0)
        .px(20.0)
        .py(12.0)
        .gap(10.0)
        .center_y()
        .flex_wrap()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(tabs.build(k).shrink().min_w(0.0))
        .child(unread_chip);

    let body = if let Some(error) = &state.error
        && state.items.is_empty()
    {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.load_activity()).key("activity-retry");
        widgets::empty(k, &icons::UNPLUG, "Couldn't load activity", error, Some(retry))
    } else if state.loading && state.items.is_empty() {
        col().key("activity-loading").w_full().h_full().center().child(widgets::busy(k, "Loading activity…"))
    } else if state.items.is_empty() {
        let (title, detail, action) = if state.unread_only {
            (
                "All caught up",
                "You have no unread activity matching this filter.",
                Some(widgets::secondary(k, "Show all", |s: &mut App| s.reset_activity_filters()).key("activity-show-all")),
            )
        } else {
            match state.filter {
                ActivityFilter::All => (
                    "No activity yet",
                    "Mentions, replies in followed threads, reactions to your messages, and channel invitations appear here.",
                    None,
                ),
                ActivityFilter::Mentions => {
                    ("No mentions yet", "Direct mentions, user-group mentions, and @here or @channel messages appear here.", None)
                }
                ActivityFilter::Threads => ("No thread replies yet", "New replies in threads you follow appear here.", None),
                ActivityFilter::Reactions => ("No reactions yet", "When colleagues react to your messages, they appear here.", None),
            }
        };
        widgets::empty(k, &icons::BELL, title, detail, action)
    } else {
        let mut list = col()
            .key(LIST_KEY)
            .role("list")
            .label("Activity feed")
            .focusable(true)
            .no_focus_ring()
            .landmark_entry()
            .w_full()
            .max_w(820.0)
            .gap(if compact { 6.0 } else { 8.0 })
            .pb(20.0)
            .on_key(handle_list_key);

        for item in &state.items {
            let selected = state.selected == Some(item.item_ref());
            list = list.child(activity_row(app, home, item, selected, compact, k));
        }

        if state.loading_more {
            list = list.child(row().key("activity-more-busy").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
        } else if let Some(error) = &state.more_error {
            list = list.child(
                row()
                    .key("activity-more-error")
                    .w_full()
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                    .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_more_activity()).key("activity-more-retry")),
            );
        } else if state.next.is_some() {
            list = list.child(
                row()
                    .key("activity-more-tail")
                    .w_full()
                    .py(8.0)
                    .center()
                    .child(widgets::secondary(k, "Show more", |s: &mut App| s.load_more_activity()).key("activity-load-more")),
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
                    s.load_more_activity();
                }
                false
            })
            .child(col().w_full().px(20.0).pt(14.0).child(list));
        ScrollBar::scroll_bar(scroller, k)
    };

    col()
        .key("activity-page")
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
        .child(header)
        .child(col().key("activity-panel").role("tabpanel").w_full().grow(1.0).min_h(0.0).child(body))
}

/// Recessed segmented-tab look matching the Later page for crisp contrast in both themes.
fn tabs_look(k: &Kit) -> SegmentedLook {
    SegmentedLook {
        track_fill: if k.dark { k.c.bg_deep } else { k.c.layer_01 },
        track_border_width: 1.0,
        track_border_color: k.c.border_weak,
        indicator_fill: theme::tokens(k).raised,
        indicator_border_width: 1.0,
        indicator_border_color: if k.dark { k.c.border_strong } else { k.c.border_base },
        active_ink: k.c.text_base,
        inactive_ink: k.c.text_muted,
        flat: true,
    }
}

/// Draws one activity feed card with avatar, summary line, channel, time, excerpt, reactions, and
/// mark-as-read action.
fn activity_row(app: &App, home: &Home, item: &ActivityItem, selected: bool, compact: bool, k: &Kit) -> El {
    let item_ref = item.item_ref();
    let key = row_key(item_ref);
    let actor_name = home.member_name(item.actor);
    let actor_member = home.store.member(item.actor);
    let is_bot = actor_member.is_some_and(|m| m.bot);
    let channel_name = if item.channel.kind.is_direct() { home.channel_title(&item.channel) } else { item.channel.name.clone() };
    let channel_label = if item.channel.kind.is_direct() { channel_name.clone() } else { format!("#{channel_name}") };
    let summary = describe_activity(home, item, actor_name, &channel_label);
    let when = time::ago(item.created_at, app.now, &app.zone);
    let avatar_size = k.text_size(if compact { 28.0 } else { 32.0 }).min(40.0);

    let face = match actor_member {
        Some(member) => avatar::member(k, member, avatar_size),
        None => avatar::tile(k, item.actor.0, actor_name, avatar_size),
    };

    let kind_icon = match item.kind {
        ActivityKind::Mention => &icons::AT,
        ActivityKind::ThreadReply => &icons::MESSAGES,
        ActivityKind::Reaction => &icons::SMILE,
        ActivityKind::ChannelInvite => &icons::USER_PLUS,
    };

    let mut meta_line = row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(icon(kind_icon, k.text_size(13.0)).color(if item.unread { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden())
        .child(
            text(summary.clone())
                .font(if item.unread { k.ty.ui_medium } else { k.ty.ui })
                .color(k.c.text_base)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if is_bot {
        meta_line = meta_line.child(widgets::app_badge(k));
    }

    let channel_chip = row()
        .gap(4.0)
        .center_y()
        .child(icon(widgets::channel_icon(item.channel.kind), k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(channel_name).font(k.ty.text_small_medium).color(k.c.text_muted).truncate());

    let mut sub_line = row()
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(channel_chip)
        .child(text(when.clone()).font(k.ty.small).color(k.c.text_faint));
    if item.unread {
        sub_line = sub_line.child(el().size(7.0, 7.0).radius(3.5).fill(theme::tokens(k).copper).a11y_hidden());
    }

    let mut content = col().grow(1.0).min_w(0.0).gap(4.0).child(meta_line).child(sub_line);

    if item.kind == ActivityKind::Reaction && !item.reactions.is_empty() {
        let mut pills = row().w_full().gap(6.0).flex_wrap().center_y();
        for reaction in &item.reactions {
            let count = reaction.members.len();
            let mut pill = row()
                .h(k.text_size(22.0))
                .px(7.0)
                .gap(4.0)
                .center_y()
                .radius(k.radius.sm)
                .fill(k.c.layer_02)
                .border(1.0, k.c.border_weak)
                .child(emoji::view(k, home, &reaction.emoji, 13.0));
            if count > 1 {
                pill = pill.child(text(count.to_string()).font(k.ty.small_medium).color(k.c.text_muted));
            }
            pills = pills.child(pill);
        }
        content = content.child(pills);
    }

    if item.kind != ActivityKind::ChannelInvite {
        let excerpt_plain = home.plain(&item.excerpt);
        let snippet = if !excerpt_plain.is_empty() {
            excerpt_plain
        } else if item.file_count == 1 {
            "Shared 1 file".to_owned()
        } else if item.file_count > 1 {
            format!("Shared {} files", item.file_count)
        } else {
            String::new()
        };
        if !snippet.is_empty() {
            content = content.child(text(snippet).font(k.ty.ui).color(k.c.text_muted).wrap());
        }
    }

    let open_trigger = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(12.0)
        .items_start()
        .radius(k.radius.sm)
        .role("button")
        .label(format!("{summary}, {channel_label}, {when}"))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| s.open_activity_item(item_ref, tx))
        .child(face)
        .child(content);

    let mut outer_row = row()
        .w_full()
        .min_w(0.0)
        .px(if compact { 12.0 } else { 14.0 })
        .py(if compact { 8.0 } else { 11.0 })
        .gap(10.0)
        .items_start()
        .child(open_trigger);

    if item.unread {
        let mark_key = format!("activity-read-{}-{}", item_ref.kind.as_str(), item_ref.message);
        outer_row = outer_row.child(
            Button::new("Mark read")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .icon(&icons::CHECK)
                .on_press(move |s: &mut App| s.mark_activity_item_read(item_ref))
                .build(k)
                .key(mark_key),
        );
    }

    let fill = if selected {
        k.c.layer_02
    } else if item.unread {
        k.c.layer_01
    } else {
        k.c.bg_base
    };
    let border = if selected { k.c.border_focus } else { k.c.border_weak };

    let mut card = el()
        .key(key)
        .role("listitem")
        .w_full()
        .min_w(0.0)
        .radius(k.radius.lg)
        .fill(fill)
        .hover_fill(k.c.hover)
        .border(1.0, border)
        .clip_rounded(k.radius.lg);
    if item.unread {
        card = card.child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(theme::tokens(k).copper));
    }
    card.child(outer_row)
}

/// Formats the plain-English summary sentence for one [`ActivityItem`].
fn describe_activity(home: &Home, item: &ActivityItem, actor: &str, channel_label: &str) -> String {
    match item.kind {
        ActivityKind::Mention => match item.mention {
            Some(MentionKind::Group { group: Some(gid) }) => match home.store.group(gid) {
                Some(group) => format!("{actor} mentioned @{}", group.handle),
                None => format!("{actor} mentioned your group"),
            },
            Some(MentionKind::Group { group: None }) => format!("{actor} mentioned your group"),
            Some(MentionKind::Here) => format!("{actor} mentioned @here"),
            Some(MentionKind::Channel) => format!("{actor} mentioned @channel"),
            Some(MentionKind::Everyone) => format!("{actor} mentioned @everyone"),
            Some(MentionKind::Direct) | None => format!("{actor} mentioned you"),
        },
        ActivityKind::ThreadReply => format!("{actor} replied in a thread you follow"),
        ActivityKind::Reaction => {
            let mut others: Vec<rivet_core::MemberId> = Vec::new();
            for reaction in &item.reactions {
                for &mid in &reaction.members {
                    if mid != item.actor && !others.contains(&mid) {
                        others.push(mid);
                    }
                }
            }
            match others.len() {
                0 => format!("{actor} reacted to your message"),
                1 => format!("{actor} and {} reacted to your message", home.member_name(others[0])),
                n => format!("{actor} and {n} others reacted to your message"),
            }
        }
        ActivityKind::ChannelInvite => format!("{actor} invited you to {channel_label}"),
    }
}

/// Keyboard navigation inside the Activity list (`Up`, `Down`, `Home`, `End`, `Enter`).
fn handle_list_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.mods != Mods::NONE {
        return false;
    }
    let Some(home) = &mut app.home else { return false };
    let items = &home.activity.items;
    if items.is_empty() {
        return false;
    }
    let current = home.activity.selected.and_then(|sel| items.iter().position(|item| item.item_ref() == sel));
    match event.key {
        Key::Down => {
            let next = current.map_or(0, |i| (i + 1).min(items.len() - 1));
            let key = items[next].item_ref();
            home.activity.selected = Some(key);
            tx.scroll_into_view_in(SCROLL_KEY, row_key(key));
            true
        }
        Key::Up => {
            let prev = current.map_or(items.len() - 1, |i| i.saturating_sub(1));
            let key = items[prev].item_ref();
            home.activity.selected = Some(key);
            tx.scroll_into_view_in(SCROLL_KEY, row_key(key));
            true
        }
        Key::Home => {
            let key = items[0].item_ref();
            home.activity.selected = Some(key);
            tx.scroll_into_view_in(SCROLL_KEY, row_key(key));
            true
        }
        Key::End => {
            let key = items[items.len() - 1].item_ref();
            home.activity.selected = Some(key);
            tx.scroll_into_view_in(SCROLL_KEY, row_key(key));
            true
        }
        Key::Enter => {
            let idx = current.unwrap_or(0);
            let key = items[idx].item_ref();
            app.open_activity_item(key, tx);
            true
        }
        _ => false,
    }
}
