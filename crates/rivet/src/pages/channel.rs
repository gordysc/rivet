//! The open channel: its conversation, and the thread beside it.

use rivet_core::channel::ChannelKind;
use rune::{El, TextStyle, col, el, icon, row, text};
use rune_kit::shell::toolbar_height;

use crate::app::{App, Home};
use crate::pages::{composer, details, profile, search, transcript};
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, attach, avatar, composer as ui_composer, emoji, widgets};
use crate::{cache, icons};

/// The channel's name and topic, for the toolbar. Clicking the name opens channel details.
pub fn title(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let Some(channel) = home.channel() else { return row() };
    let channel_title = home.channel_title(channel);
    let other = home.other_person(channel);
    let details_hint = shortcuts::hint(ShortcutId::ChannelDetails);
    let mut name_btn = row()
        .key("channel-header-title")
        .h(k.text_size(32.0))
        .px(6.0)
        .ml(-6.0)
        .gap(7.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{channel_title}, open channel details"))
        .help(format!("Channel details ({details_hint})"))
        .focusable(true)
        .on_press(|s: &mut App| s.open_channel_details(details::Tab::About))
        .child(match other {
            Some(member) => avatar::member(k, member, k.text_size(22.0).min(30.0)),
            None => icon(widgets::channel_icon(channel.kind), k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden(),
        })
        .child(
            text(channel_title)
                .key("page-title")
                .font(k.text(TextStyle::new(16.0, 650.0)))
                .color(k.c.text_base)
                .role("heading")
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(status) = other.and_then(|member| member.active_status(app.now))
        && let Some(badge) = emoji::status_badge(k, home, status, 15.0)
    {
        name_btn = name_btn.child(badge.key("page-status"));
    }
    name_btn = name_btn.child(icon(&icons::CHEVRON_DOWN, k.text_size(13.0).min(18.0)).color(k.c.icon_muted).a11y_hidden());
    if channel.archived {
        name_btn = name_btn.child(text("Archived").font(k.ty.small_medium).color(k.c.text_muted));
    }
    let mut line = row().gap(8.0).center_y().shrink().min_w(0.0).child(name_btn);
    if !channel.topic.is_empty() {
        // High shrink weight lets the topic give way before the channel name truncates.
        line = line.child(
            text(channel.topic.clone()).key("page-topic").font(k.ty.ui).color(k.c.text_muted).truncate().shrink_by(1000.0).min_w(0.0),
        );
    }
    line
}

/// The buttons at the toolbar's end: search, member count (for channels), and the reader's own avatar menu.
pub fn actions(app: &App, home: &Home, ui: &mut Ui<'_>) -> Vec<El> {
    let k = ui.k;
    let mut out = Vec::new();
    if let Some(channel) = home.channel() {
        let id = channel.id;
        out.push(widgets::icon_button(k, &icons::FILE_TEXT, "Canvas", move |s: &mut App| s.channel_canvas(id)).key("channel-canvas"));
    }
    if home.channel().is_some() {
        let search_help = format!("Search in conversation ({})", shortcuts::hint(ShortcutId::SearchConversation));
        out.push(
            widgets::icon_button(k, &icons::SEARCH, &search_help, |s: &mut App, tx: &mut rune::Tx| {
                s.open_search_in_current_conversation(tx);
            })
            .key("toolbar-search"),
        );
    }
    if let Some(channel) = home.channel().filter(|channel| !channel.kind.is_direct()) {
        let people = if home.is_previewing() {
            row()
                .key("people")
                .h(k.text_size(28.0))
                .px(8.0)
                .gap(6.0)
                .center_y()
                .role("status")
                .label(format!("{} members", channel.member_count))
                .child(icon(&icons::USERS, k.text_size(15.0).min(21.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(channel.member_count.to_string()).font(k.ty.text_small_medium).color(k.c.text_muted).a11y_hidden())
        } else {
            row()
                .key("people")
                .h(k.text_size(28.0))
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(k.radius.md)
                .hover_fill(k.c.hover)
                .role("button")
                .label(format!("{} members, view channel members", channel.member_count))
                .help("View channel members")
                .focusable(true)
                .on_press(|s: &mut App| s.open_channel_details_from(details::Tab::Members, "people"))
                .child(icon(&icons::USERS, k.text_size(15.0).min(21.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(channel.member_count.to_string()).font(k.ty.text_small_medium).color(k.c.text_muted).a11y_hidden())
        };
        out.push(people);
    }
    // Public previews have no details dialog. Admins can still add the first bookmark.
    if home.is_previewing() && home.can_manage_bookmarks() && home.links().is_empty() {
        out.push(super::bookmarks::add_button(k, "preview-add-bookmark"));
    }
    out.push(profile::self_menu(app, home, ui));
    out
}

/// The conversation and its composer (or a preview bar when inspecting an unjoined public channel).
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>, cx: &rune::Cx<App>) -> El {
    let mut page = col()
        .key("channel")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], ui.k.c.border_weak)
        // Re-check read state when the channel mounts or changes size (for example after closing a sidebar).
        .on_layout(|s: &mut App, _| s.changed());
    if !home.links().is_empty() {
        let width = cx.layout_size("channel").map_or(ui.width, |size| size[0]);
        page = page.child(super::bookmarks::bar(home, ui, width));
    }
    if let Some(notice) = cache::offline_status_line(home, app.now, &app.zone) {
        page = page.child(offline_banner(ui, notice));
    }
    if app.search.is_docked() && !app.docked_search_fits_beside(ui.width) {
        page = page.child(search::narrow_strip(app, home, ui));
    }
    page = page.child(transcript::view(home, &home.transcript, ui, "transcript").grow(1.0).min_h(0.0));
    if home.is_previewing() {
        page = page.child(preview_bar(home, ui));
    } else if let Some(place) = home.transcript.place() {
        ui_composer::edit_overlay(app, home, place, ui);
        page = page
            .child(composer::view(app, home, place, ui))
            .on_drop_files(move |s: &mut App, paths, _| s.attach_paths(place, paths))
            .on_drop_hover(move |s: &mut App, over, _| s.set_drop_hover(place, over));
        if home.attach.drop_hover == Some(place) {
            let dest = home.channel().map_or_else(
                || "this conversation".to_owned(),
                |channel| {
                    let title = home.channel_title(channel);
                    if channel.kind.is_direct() { title } else { format!("#{title}") }
                },
            );
            page = page.child(attach::drop_overlay(ui.k, &format!("Into {dest}"), "channel-drop-overlay"));
        }
    }
    page
}

/// Read-only bottom banner shown while previewing an unjoined public channel.
fn preview_bar(home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let Some(channel) = home.previewing.as_ref() else { return row().key("preview-bar") };
    let id = channel.id;
    let name = channel.name.clone();
    let count = if channel.member_count == 1 { "1 member".to_owned() } else { format!("{} members", channel.member_count) };
    let subtitle = if channel.purpose.is_empty() { count } else { format!("{count} · {}", channel.purpose) };
    let mut actions = row().gap(8.0).center_y().flex_wrap();
    actions = actions
        .child(widgets::secondary(k, "Back to channels", |s: &mut App, tx: &mut rune::Tx| s.exit_preview(true, tx)).key("preview-back"));
    if !channel.archived && channel.kind == ChannelKind::Public {
        actions = actions.child(widgets::primary(k, "Join channel", move |s: &mut App| s.open_channel(id)).key("preview-join"));
    }
    row()
        .key("preview-bar")
        .w_full()
        .px(20.0)
        .py(12.0)
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .role("region")
        .label(format!("Previewing #{name}"))
        .child(
            col()
                .grow(1.0)
                .min_w(160.0)
                .gap(2.0)
                .child(text(format!("You're previewing #{name}")).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(subtitle).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        )
        .child(actions)
}

/// The open thread, for the pane on the right.
pub fn thread(app: &App, home: &Home, ui: &mut Ui<'_>) -> Option<El> {
    let k = ui.k;
    let thread = home.thread.as_ref()?;
    let place = thread.place()?;
    let channel = home.channel().map(|channel| home.channel_title(channel)).unwrap_or_default();
    let mut head = row()
        .w_full()
        .h(toolbar_height(k))
        .pl(20.0)
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(text("Thread").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"))
        .child(text(channel).font(k.ty.ui).color(k.c.text_muted).truncate().grow(1.0).min_w(0.0));
    if app.search.is_docked() {
        head = head.child(
            widgets::quiet(k, "Results", |s: &mut App| s.close_thread()).key("thread-back-to-search").help("Return to search results"),
        );
    }
    head = head.child(widgets::icon_button(k, &icons::CLOSE, "Close thread", |s: &mut App| s.close_thread()).key("close-thread"));
    let list = transcript::view(home, thread, ui, "thread").grow(1.0).min_h(0.0);
    ui_composer::edit_overlay(app, home, place, ui);
    let compose = composer::view(app, home, place, ui);
    let mut pane = col()
        .key("thread-pane")
        .w_full()
        .h_full()
        .min_h(0.0)
        // Keeps its composer level with the channel's, whose panel ends above the window's edge.
        .pb(8.0)
        .on_drop_files(move |s: &mut App, paths, _| s.attach_paths(place, paths))
        .on_drop_hover(move |s: &mut App, over, _| s.set_drop_hover(place, over))
        .child(head)
        .child(list)
        .child(compose);
    if home.attach.drop_hover == Some(place) {
        pane = pane.child(attach::drop_overlay(k, "Into this thread", "thread-drop-overlay"));
    }
    Some(pane)
}

/// Calm single-line strip above the transcript when showing a saved copy offline.
fn offline_banner(ui: &Ui<'_>, notice: String) -> El {
    let k = ui.k;
    let dot = k.text_size(6.0).min(8.0);
    row()
        .key("offline-notice")
        .w_full()
        .px(20.0)
        .py(7.0)
        .gap(8.0)
        .center_y()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .role("status")
        .label(notice.clone())
        .child(el().size(dot, dot).radius(dot * 0.5).fill(k.c.icon_muted).a11y_hidden())
        .child(text(notice).font(k.ty.text_small).color(k.c.text_muted).wrap().shrink().min_w(0.0).a11y_hidden())
}
