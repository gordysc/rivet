//! The workspace, its channels and its people, down the window's left side.

use std::cmp::Reverse;

use rivet_core::ChannelId;
use rivet_core::channel::ChannelEntry;
use rune::{El, HasPopup, TextStyle, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{Menu, MenuItem};

use crate::app::{App, Connection, Home};
use crate::icons;
use crate::preferences::Section;
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, avatar, widgets};

/// Tall enough to press easily, short enough that thirty channels fit.
const ROW_HEIGHT: f32 = 30.0;
/// The width of a row's sign or face.
const SIGN: f32 = 18.0;

/// Partitions active channels into starred, regular, and direct-message lists in display order.
fn grouped_channels(home: &Home) -> (Vec<&ChannelEntry>, Vec<&ChannelEntry>, Vec<&ChannelEntry>) {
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
    (starred, channels, directs)
}

/// Every non-archived channel ID in the exact top-to-bottom order shown in the sidebar.
#[must_use]
pub fn ordered_channels(home: &Home) -> Vec<ChannelId> {
    let (starred, channels, directs) = grouped_channels(home);
    starred.into_iter().chain(channels).chain(directs).map(|entry| entry.channel.id).collect()
}

/// The whole sidebar.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let (starred, channels, directs) = grouped_channels(home);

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
    let add = widgets::icon_button(k, &icons::PLUS, "Make a channel", |s: &mut App, tx: &mut rune::Tx| s.browser.create(tx))
        .focus_group_item(false);
    let write =
        widgets::icon_button(k, &icons::PLUS, "New message", |s: &mut App, tx: &mut rune::Tx| s.browser.people(tx)).focus_group_item(false);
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
    let tile_size = k.text_size(28.0).min(38.0);
    let trigger = row()
        .key("workspace")
        .w_full()
        .h(k.text_size(40.0))
        .px(6.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{}, workspace menu", shown.name))
        .has_popup(HasPopup::Menu)
        .expanded(app.workspace_menu)
        .focusable(true)
        .on_press(|s: &mut App| s.workspace_menu = !s.workspace_menu)
        .child(avatar::tile(k, shown.id.0, &shown.name, tile_size))
        .child(text(shown.name.clone()).font(k.text(TextStyle::new(15.0, 650.0))).color(k.c.text_base).truncate().grow(1.0).min_w(0.0))
        .child(icon(&icons::CHEVRONS, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden());
    let mut menu = Menu::new("workspace-menu")
        .trigger(trigger)
        .open(app.workspace_menu)
        .min_width(k.text_size(240.0))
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
        .item(
            MenuItem::new("Preferences…")
                .key("preferences")
                .shortcut(shortcuts::hint(ShortcutId::OpenPreferences))
                .on_select(|s: &mut App| s.open_preferences(Section::Appearance)),
        )
        .item(MenuItem::new("Sign out").key("sign-out").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.ask_to_sign_out();
        }))
        .build(k, &mut ui.layer)
}

/// Draws the "Find a channel" row with the platform keyboard shortcut hint.
fn find(ui: &Ui<'_>) -> El {
    let k = ui.k;
    SidebarRow::new("Find a channel")
        .icon(&icons::SEARCH)
        .detail(shortcuts::hint(ShortcutId::FindChannel))
        .height(k.text_size(ROW_HEIGHT))
        .on_select(|s: &mut App, tx| {
            s.browser.find(tx);
            s.search_channels();
        })
        .build(k)
        .key("find")
}

/// One conversation. It's heavier while there's something new in it, unless it's muted.
fn channel(home: &Home, entry: &ChannelEntry, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let id = entry.channel.id;
    let unread = home.store.unread(id);
    let open = home.channel().is_some_and(|shown| shown.id == id);
    let loud = unread.has_unread && !entry.membership.muted && !open;
    let mut item = SidebarRow::new(home.channel_title(&entry.channel))
        .height(k.text_size(ROW_HEIGHT))
        .selected(open)
        .title_style(k.text(TextStyle::new(14.0, if loud { 650.0 } else { 450.0 })))
        .avatar(sign(home, entry, ui))
        .on_select(move |s: &mut App, tx: &mut rune::Tx| {
            // Arrow keys select too, so only a real change moves, and keyboard roving keeps focus
            // in the sidebar rather than jumping to the composer.
            if s.home.as_ref().and_then(Home::channel).is_none_or(|shown| shown.id != id) {
                if tx.focus_visible() {
                    s.select_channel(id);
                } else {
                    s.open_channel(id);
                }
            }
        });
    let has_draft = home.has_draft(id);
    let has_badge = unread.mentions > 0 && !entry.membership.muted;
    if has_draft || has_badge {
        let mut trailing = row().gap(6.0).center_y();
        if has_draft {
            let draft_size = k.text_size(16.0).min(22.0);
            trailing = trailing.child(
                row()
                    .key(format!("draft-{id}"))
                    .size(draft_size, draft_size)
                    .center()
                    .label("Draft")
                    .help("Draft")
                    .child(icon(&icons::PENCIL, k.text_size(12.0).min(17.0)).color(k.c.icon_muted).a11y_hidden()),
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
    let mut item = item.key(format!("channel-{id}"));
    let mut notes = Vec::new();
    if has_draft {
        notes.push("Draft".to_owned());
    }
    if unread.mentions > 0 && !entry.membership.muted {
        let count = unread.mentions;
        notes.push(if count == 1 { "1 unread mention".to_owned() } else { format!("{count} unread mentions") });
    } else if loud {
        notes.push("Unread".to_owned());
    } else if entry.membership.muted {
        notes.push("Muted".to_owned());
    }
    if !notes.is_empty() {
        item = item.description(notes.join(", "));
    }
    if open {
        // Pressing F6 into the sidebar lands directly on the active channel so arrows work immediately.
        item = item.landmark_entry();
    }
    if entry.membership.muted { item.opacity(0.6) } else { item }
}

/// What stands before a conversation's name: a face for one person, a count for several, or a sign.
fn sign(home: &Home, entry: &ChannelEntry, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let sign_size = k.text_size(SIGN).min(24.0);
    let slot = row().size(sign_size, sign_size).center();
    if !entry.channel.kind.is_direct() {
        return slot.child(icon(widgets::channel_icon(entry.channel.kind), k.text_size(15.0).min(21.0)).color(k.c.icon_muted));
    }
    let Some(member) = home.other_person(&entry.channel) else {
        let others = entry.channel.dm_members.len().saturating_sub(1);
        return slot
            .radius(5.0)
            .fill(k.c.layer_03)
            .child(text(others.to_string()).font(k.text(TextStyle::new(11.0, 600.0))).color(k.c.text_base));
    };
    let here = home.store.is_active(member.id);
    slot.child(avatar::member(k, member, sign_size))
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
    row().key("connection").w_full().min_h(k.text_size(32.0)).px(8.0).center_y().child(widgets::busy(k, label))
}
