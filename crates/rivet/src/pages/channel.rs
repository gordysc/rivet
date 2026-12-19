//! The open channel: its conversation, and the thread beside it.

use rune::{El, TextStyle, col, el, icon, row, text};
use rune_kit::shell::toolbar_height;

use crate::app::{App, Home};
use crate::pages::{composer, transcript};
use crate::ui::{Ui, attach, avatar, composer as ui_composer, dialogs::Confirm, widgets};
use crate::{cache, icons};

/// The channel's name and topic, for the toolbar.
pub fn title(home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let Some(channel) = home.channel() else { return row() };
    let mut line = row().gap(8.0).center_y().shrink().min_w(0.0);
    line = line.child(match home.other_person(channel) {
        Some(member) => avatar::member(k, member, k.text_size(22.0).min(30.0)),
        None => icon(widgets::channel_icon(channel.kind), k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden(),
    });
    line = line.child(
        text(home.channel_title(channel))
            .key("page-title")
            .font(k.text(TextStyle::new(16.0, 650.0)))
            .color(k.c.text_base)
            .role("heading")
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    if !channel.topic.is_empty() {
        // High shrink weight lets the topic give way before the channel name truncates.
        line = line.child(
            text(channel.topic.clone()).key("page-topic").font(k.ty.ui).color(k.c.text_muted).truncate().shrink_by(1000.0).min_w(0.0),
        );
    }
    line
}

/// The buttons at the toolbar's end.
pub fn actions(home: &Home, ui: &Ui<'_>) -> Vec<El> {
    let k = ui.k;
    let Some(channel) = home.channel().filter(|channel| !channel.kind.is_direct()) else { return Vec::new() };
    let (id, name) = (channel.id, channel.name.clone());
    let people = row()
        .key("people")
        .h(k.text_size(28.0))
        .px(8.0)
        .gap(6.0)
        .center_y()
        .role("status")
        .label(format!("{} members", channel.member_count))
        .child(icon(&icons::USERS, k.text_size(15.0).min(21.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(channel.member_count.to_string()).font(k.ty.text_small_medium).color(k.c.text_muted).a11y_hidden());
    // `move` transfers owned `name` and `Copy` `id` into the button handler; the inner `move` moves `id` again.
    let leave = widgets::icon_button(k, &icons::LOGOUT, "Leave channel", move |s: &mut App| {
        s.confirm = Some(Confirm::new(
            format!("Leave #{name}?"),
            "You can come back to a public channel whenever you like. Someone has to add you to a private one.",
            "Leave",
            move |s| s.leave_channel(id),
        ));
    });
    vec![people, leave.key("leave")]
}

/// The conversation and its composer.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let mut page = col()
        .key("channel")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], ui.k.c.border_weak)
        // Re-check read state when the channel mounts or changes size (for example after closing a sidebar).
        .on_layout(|s: &mut App, _| s.changed());
    if let Some(notice) = cache::offline_status_line(home, app.now, &app.zone) {
        page = page.child(offline_banner(ui, notice));
    }
    page = page.child(transcript::view(home, &home.transcript, ui, "transcript").grow(1.0).min_h(0.0));
    if let Some(place) = home.transcript.place() {
        ui_composer::edit_overlay(home, place, ui);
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

/// The open thread, for the pane on the right.
pub fn thread(app: &App, home: &Home, ui: &mut Ui<'_>) -> Option<El> {
    let k = ui.k;
    let thread = home.thread.as_ref()?;
    let place = thread.place()?;
    let channel = home.channel().map(|channel| home.channel_title(channel)).unwrap_or_default();
    let head = row()
        .w_full()
        .h(toolbar_height(k))
        .pl(20.0)
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(text("Thread").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"))
        .child(text(channel).font(k.ty.ui).color(k.c.text_muted).truncate().grow(1.0).min_w(0.0))
        .child(widgets::icon_button(k, &icons::CLOSE, "Close thread", |s: &mut App| s.close_thread()).key("close-thread"));
    let list = transcript::view(home, thread, ui, "thread").grow(1.0).min_h(0.0);
    ui_composer::edit_overlay(home, place, ui);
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
