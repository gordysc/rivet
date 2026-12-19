//! The workspace, its channels and its people, down the window's left side.

use std::cmp::Reverse;

use rivet_core::channel::ChannelEntry;
use rune::{El, TextStyle, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{Menu, MenuItem};

use crate::app::{App, Connection, Home};
use crate::icons;
use crate::ui::{Ui, avatar, widgets};

/// Tall enough to press easily, short enough that thirty channels fit.
const ROW_HEIGHT: f32 = 30.0;
/// The width of a row's sign or face.
const SIGN: f32 = 18.0;

/// The whole sidebar.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let mut starred: Vec<&ChannelEntry> = Vec::new();
    let mut channels: Vec<&ChannelEntry> = Vec::new();
    let mut directs: Vec<&ChannelEntry> = Vec::new();
    for entry in home.store.channels().filter(|entry| !entry.channel.archived) {
        if entry.membership.starred {
            starred.push(entry);
        } else if entry.channel.kind.is_direct() {
            directs.push(entry);
        } else {
            channels.push(entry);
        }
    }
    starred.sort_by_cached_key(|entry| home.channel_title(&entry.channel).to_lowercase());
    channels.sort_by(|a, b| a.channel.name.cmp(&b.channel.name));
    // `Reverse` puts the highest `last_seq` first; `id` breaks ties deterministically.
    directs.sort_by_key(|entry| (Reverse(entry.channel.last_seq), entry.channel.id));

    let mut sidebar = Sidebar::new()
        .label("Channels")
        .inset(0.0)
        .header_padding(0.0, 12.0)
        .row_gap(1.0)
        .header(workspace(app, home, ui))
        .header(find(ui));
    if !starred.is_empty() {
        sidebar = sidebar
            .section(SidebarSection::new("Starred").rows(starred.iter().map(|entry| channel(home, entry, ui))))
            .child(gap("before-channels"));
    }
    let add = widgets::icon_button(k, &icons::PLUS, "Make a channel", |s: &mut App, tx: &mut rune::Tx| s.browser.create(tx));
    let write = widgets::icon_button(k, &icons::PLUS, "New message", |s: &mut App, tx: &mut rune::Tx| s.browser.people(tx));
    sidebar
        .section(SidebarSection::new("Channels").action(add.key("add-channel")).rows(channels.iter().map(|entry| channel(home, entry, ui))))
        .child(gap("before-directs"))
        .section(
            SidebarSection::new("Direct messages")
                .action(write.key("new-direct"))
                .rows(directs.iter().map(|entry| channel(home, entry, ui))),
        )
        .footer(connection(home, ui))
        .build(k)
}

/// Sets a section apart from the one above it.
fn gap(key: &str) -> El {
    el().key(key).h(10.0)
}

/// The workspace's name, with a menu for what concerns all of it.
fn workspace(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let shown = home.store.workspace();
    let trigger = row()
        .key("workspace")
        .w_full()
        .h(40.0)
        .px(6.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{}, workspace menu", shown.name))
        .on_press(|s: &mut App| s.workspace_menu = !s.workspace_menu)
        .child(avatar::tile(k, shown.id.0, &shown.name, 28.0))
        .child(text(shown.name.clone()).font(TextStyle::new(15.0, 650.0)).color(k.c.text_base).truncate().grow(1.0).min_w(0.0))
        .child(icon(&icons::CHEVRONS, 14.0).color(k.c.icon_muted));
    let mut menu = Menu::new("workspace-menu")
        .trigger(trigger)
        .open(app.workspace_menu)
        .min_width(240.0)
        .on_close(|s: &mut App| s.workspace_menu = false);
    for entry in &app.workspaces {
        let id = entry.workspace.id;
        menu = menu.item(MenuItem::new(entry.workspace.name.clone()).key(id.to_string()).checked(id == shown.id).on_select(
            move |s: &mut App| {
                s.workspace_menu = false;
                if s.home.as_ref().is_none_or(|home| home.store.workspace().id != id) {
                    s.open_workspace(id);
                }
            },
        ));
    }
    menu.separator()
        .item(MenuItem::new("Add a workspace…").key("add-workspace").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.leave_workspace();
        }))
        .item(MenuItem::new("Invite people…").key("invite").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.invite();
        }))
        .separator()
        .item(MenuItem::new("Sign out").key("sign-out").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.ask_to_sign_out();
        }))
        .build(k, &mut ui.layer)
}

/// Draws the "Find a channel" row with the platform keyboard shortcut hint.
fn find(ui: &Ui<'_>) -> El {
    SidebarRow::new("Find a channel")
        .icon(&icons::SEARCH)
        .detail(if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl K" })
        .height(ROW_HEIGHT)
        .on_select(|s: &mut App, tx| {
            s.browser.find(tx);
            s.search_channels();
        })
        .build(ui.k)
        .key("find")
}

/// One conversation. It's heavier while there's something new in it, unless it's muted.
fn channel(home: &Home, entry: &ChannelEntry, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = entry.channel.id;
    let unread = home.store.unread(id);
    let open = home.channel().is_some_and(|shown| shown.id == id);
    let loud = unread.has_unread && !entry.membership.muted && !open;
    let mut item = SidebarRow::new(home.channel_title(&entry.channel))
        .height(ROW_HEIGHT)
        .selected(open)
        .title_style(TextStyle::new(14.0, if loud { 650.0 } else { 450.0 }))
        .avatar(sign(home, entry, ui))
        .on_select(move |s: &mut App, _| {
            // Arrow keys select too, so only a real change moves.
            if s.home.as_ref().and_then(Home::channel).is_none_or(|shown| shown.id != id) {
                s.open_channel(id);
            }
        });
    let has_draft = home.has_draft(id);
    let has_badge = unread.mentions > 0 && !entry.membership.muted;
    if has_draft || has_badge {
        let mut trailing = row().gap(6.0).center_y();
        if has_draft {
            trailing = trailing.child(
                row()
                    .key(format!("draft-{id}"))
                    .size(16.0, 16.0)
                    .center()
                    .label("Draft")
                    .help("Draft")
                    .child(icon(&icons::PENCIL, 12.0).color(k.c.icon_muted)),
            );
        }
        if has_badge {
            trailing = trailing.child(widgets::badge(k, unread.mentions));
        }
        item = item.trailing(trailing);
    }
    // A row takes its ink from the kit, which is quieter than a name with something new should be.
    let item = if loud {
        let mut bright = k.clone();
        bright.c.text_muted = k.c.text_base;
        item.build(&bright)
    } else {
        item.build(k)
    };
    let item = item.key(format!("channel-{id}"));
    if entry.membership.muted { item.opacity(0.6) } else { item }
}

/// What stands before a conversation's name: a face for one person, a count for several, or a sign.
fn sign(home: &Home, entry: &ChannelEntry, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let slot = row().size(SIGN, SIGN).center();
    if !entry.channel.kind.is_direct() {
        return slot.child(icon(widgets::channel_icon(entry.channel.kind), 15.0).color(k.c.icon_muted));
    }
    let Some(member) = home.other_person(&entry.channel) else {
        let others = entry.channel.dm_members.len().saturating_sub(1);
        return slot.radius(5.0).fill(k.c.layer_03).child(text(others.to_string()).font(TextStyle::new(11.0, 600.0)).color(k.c.text_base));
    };
    let here = home.store.is_active(member.id);
    slot.child(avatar::member(k, member, SIGN))
        .child(el().pin(None, None, Some(-2.5), Some(-2.5)).padding(1.5).radius(6.0).fill(k.c.page).child(avatar::presence(k, here)))
}

/// Says so when what's shown may be out of date.
fn connection(home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let label = match home.connection {
        Connection::Online => return el().key("connection"),
        Connection::Connecting => "Connecting…",
        Connection::Offline => "You're offline. Trying again…",
    };
    row().key("connection").w_full().h(32.0).px(8.0).center_y().child(widgets::busy(k, label))
}
