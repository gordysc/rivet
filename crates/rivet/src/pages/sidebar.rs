//! The workspace, its sections, channels and people, down the window's left side.

use std::collections::HashMap;

use rivet_core::ChannelId;
use rivet_core::SectionId;
use rivet_core::channel::{ChannelEntry, Permissions};
use rivet_core::sections::{BuiltInGroup, Section, SectionSort};
use rune::{Drag, El, HasPopup, Key, KeyEvent, Phase, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarRow};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Menu, MenuEntry, MenuItem, SortableDragPresentation,
    SortableGroup, SortableItem, SortableItemRole, SortableKeyboardMode, SortableList, SortableMove, TextInput,
};

use crate::app::{App, Connection, Home};
use crate::pages::{activity, later, threads, updates};
use crate::preferences::{Density, Section as PrefSection};
use crate::shortcuts::{self, ShortcutId};
use crate::sidebar::{
    GROUP_CHANNELS, GROUP_DIRECTS, GROUP_STARRED, MenuTarget, SECTION_EMOJIS, SidebarGroupId, SidebarSubmenu, built_in_title,
    can_move_channel_to_group, section_group_id, show_conversation, sort_entries, sort_label,
};
use crate::ui::{Ui, avatar, dialogs, emoji, widgets};
use crate::{icons, theme};

/// Tall enough to press easily, short enough that thirty channels fit.
const ROW_HEIGHT: f32 = 30.0;
/// Tighter row height when compact density is enabled.
const COMPACT_ROW_HEIGHT: f32 = 26.0;
/// Height of a collapsible section header row.
const HEADER_HEIGHT: f32 = 28.0;
/// The width of a row's sign or face.
const SIGN: f32 = 18.0;
/// Vertical pointer drag distance in points before dragging a custom section header starts.
const SECTION_DRAG_SLOP: f32 = 5.0;

/// Active conversations partitioned into Starred, custom sections, Channels, and Direct messages,
/// sorted and filtered to the exact rows visible in the sidebar.
struct SidebarPartition<'a> {
    /// Whether the member has any starred conversations (even if hidden by collapse/filter).
    has_starred: bool,
    /// Visible conversations in the Starred group.
    starred: Vec<&'a ChannelEntry>,
    /// Custom sections in display order, paired with their visible conversations.
    custom: Vec<(&'a Section, Vec<&'a ChannelEntry>)>,
    /// Visible conversations in the built-in Channels group.
    channels: Vec<&'a ChannelEntry>,
    /// Visible conversations in the built-in Direct messages group.
    directs: Vec<&'a ChannelEntry>,
}

/// Partitions, sorts, and filters active conversations into the exact order shown in the sidebar.
///
/// Both [`ordered_channels`] and [`sections_body`] call this function so keyboard channel stepping,
/// roving arrow navigation, and visual rendering always agree.
fn partition_sidebar(home: &Home) -> SidebarPartition<'_> {
    let unread_only = home.sidebar.unread_only;
    let section_store = home.store.sections();

    let mut starred: Vec<&ChannelEntry> = Vec::new();
    let mut custom_buckets: HashMap<SectionId, Vec<&ChannelEntry>> = HashMap::new();
    let mut channels: Vec<&ChannelEntry> = Vec::new();
    let mut directs: Vec<&ChannelEntry> = Vec::new();

    for entry in home.store.channels().filter(|entry| !entry.channel.archived) {
        if entry.membership.starred {
            starred.push(entry);
        } else if let Some(section_id) = section_store.section_for(entry.channel.id) {
            custom_buckets.entry(section_id).or_default().push(entry);
        } else if entry.channel.kind.is_direct() {
            directs.push(entry);
        } else {
            channels.push(entry);
        }
    }

    let starred_meta = section_store.built_in(BuiltInGroup::Starred);
    let channels_meta = section_store.built_in(BuiltInGroup::Channels);
    let directs_meta = section_store.built_in(BuiltInGroup::DirectMessages);

    sort_entries(&mut starred, home, starred_meta.sort, None);
    sort_entries(&mut channels, home, channels_meta.sort, None);
    sort_entries(&mut directs, home, directs_meta.sort, None);

    let has_starred = !starred.is_empty();
    let starred_visible: Vec<&ChannelEntry> =
        starred.into_iter().filter(|e| show_conversation(home, e, starred_meta.collapsed, unread_only)).collect();
    let channels_visible: Vec<&ChannelEntry> =
        channels.into_iter().filter(|e| show_conversation(home, e, channels_meta.collapsed, unread_only)).collect();
    let directs_visible: Vec<&ChannelEntry> =
        directs.into_iter().filter(|e| show_conversation(home, e, directs_meta.collapsed, unread_only)).collect();

    let custom_sections = section_store.custom();
    let mut custom_visible: Vec<(&Section, Vec<&ChannelEntry>)> = Vec::with_capacity(custom_sections.len());
    for section in custom_sections {
        let mut items = custom_buckets.remove(&section.id).unwrap_or_default();
        sort_entries(&mut items, home, section.sort, Some(&section.channels));
        let shown: Vec<&ChannelEntry> = items.into_iter().filter(|e| show_conversation(home, e, section.collapsed, unread_only)).collect();
        custom_visible.push((section, shown));
    }

    SidebarPartition { has_starred, starred: starred_visible, custom: custom_visible, channels: channels_visible, directs: directs_visible }
}

/// Every visible non-archived channel ID in the exact top-to-bottom order shown in the sidebar.
///
/// Reflects custom sections, section sort orders, collapsed sections (which keep unread and open
/// conversations visible), and the unread-only filter. Used by `Alt+Up`/`Alt+Down` and
/// `Alt+Shift+Up`/`Alt+Shift+Down` so stepping visits only rows currently visible in the sidebar.
#[must_use]
pub fn ordered_channels(home: &Home) -> Vec<ChannelId> {
    let parts = partition_sidebar(home);
    let mut ordered = Vec::new();
    ordered.extend(parts.starred.into_iter().map(|entry| entry.channel.id));
    for (_, items) in parts.custom {
        ordered.extend(items.into_iter().map(|entry| entry.channel.id));
    }
    ordered.extend(parts.channels.into_iter().map(|entry| entry.channel.id));
    ordered.extend(parts.directs.into_iter().map(|entry| entry.channel.id));
    ordered
}

/// Returns whether `event` matches the keyboard shortcut to open a focused item's context menu
/// (`Shift+F10`).
fn is_context_menu_key(event: &KeyEvent) -> bool {
    event.key == Key::Function(10) && event.mods.shift && !event.mods.alt && !event.mods.cmd && !event.mods.ctrl
}

/// Returns `-1` when `event` matches [`ShortcutId::MoveSidebarItemUp`], `1` when it matches
/// [`ShortcutId::MoveSidebarItemDown`], or `None` otherwise.
fn move_shortcut_delta(event: &KeyEvent) -> Option<isize> {
    if shortcuts::get(ShortcutId::MoveSidebarItemUp).is_some_and(|s| s.chord.matches(event)) {
        return Some(-1);
    }
    if shortcuts::get(ShortcutId::MoveSidebarItemDown).is_some_and(|s| s.chord.matches(event)) {
        return Some(1);
    }
    None
}

/// The whole sidebar, including its floating context menus and section create/edit dialog.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let body = sections_body(app, home, ui);
    // Floating right-click context menu and section create/edit dialog mount onto `ui.layer`.
    render_context_menu(home, ui);
    render_section_dialog(home, ui);

    let mut bar = Sidebar::new().label("Channels").inset(0.0).header_padding(0.0, 8.0).header(workspace(app, home, ui));
    if let Some(paused) = crate::notifications::sidebar_paused_banner(app, home, k) {
        bar = bar.header(paused);
    }
    let mut footer = col().w_full().gap(6.0);
    if let Some(notice) = updates::sidebar_notice(app, k) {
        footer = footer.child(notice);
    }
    footer = footer.child(connection(home, ui));

    bar.header(find(ui))
        .header(activity::sidebar_row(app, home, ui))
        .header(threads::sidebar_row(app, home, ui))
        .header(later::sidebar_row(app, home, ui))
        .header(crate::pages::canvases::sidebar(app, ui.k))
        .header(crate::pages::lists::sidebar(app, ui.k))
        .header(files_nav(app, ui))
        .header(controls(home, ui))
        .body(body)
        .footer(footer)
        .build(k)
}

/// Builds the filter bar below "Find a channel": an "Unread only" toggle and a "New section" button.
fn controls(home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let unread_only = home.sidebar.unread_only;
    let unread_count = home
        .store
        .channels()
        .filter(|entry| !entry.channel.archived && !entry.membership.muted && home.store.unread(entry.channel.id).has_unread)
        .count();

    let ink = if unread_only { k.c.text_accent } else { k.c.text_muted };
    let fill = if unread_only { theme::tokens(k).mention } else { rune::Color::TRANSPARENT };
    let mut filter_btn = row()
        .key("filter-unread")
        .min_h(k.text_size(26.0))
        .px(8.0)
        .py(3.0)
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(fill)
        .hover_fill(k.c.hover)
        .focusable(true)
        .press_on_return()
        .role("button")
        .label(if unread_only { "Unread only, active" } else { "Show unread only" })
        .on_press(|s: &mut App| s.toggle_unread_only())
        .child(icon(&icons::FILTER, k.text_size(13.0).min(18.0)).color(ink).a11y_hidden())
        .child(
            text("Unread only")
                .font(k.text(TextStyle::new(12.5, if unread_only { 600.0 } else { 500.0 })))
                .color(ink)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if unread_count > 0 {
        filter_btn = filter_btn.child(
            text(unread_count.to_string())
                .font(k.text(TextStyle::new(11.5, 600.0)))
                .color(if unread_only { k.c.text_accent } else { k.c.text_faint })
                .a11y_hidden(),
        );
    }

    let add_section = IconButton::new(&icons::PLUS)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label("New section")
        .help("New section")
        .on_press(|s: &mut App, tx: &mut Tx| s.open_new_section_dialog(None, tx))
        .build(k)
        .key("new-section");

    row().key("sidebar-controls").w_full().pt(4.0).px(2.0).gap(4.0).center_y().child(filter_btn).child(el().grow(1.0)).child(add_section)
}

/// Builds the scrollable, sortable section list wrapped in a single roving focus group (or the
/// calm empty state when filtering unread only with no unread conversations).
fn sections_body(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let unread_only = home.sidebar.unread_only;
    let section_store = home.store.sections();
    let starred_meta = section_store.built_in(BuiltInGroup::Starred);
    let channels_meta = section_store.built_in(BuiltInGroup::Channels);
    let directs_meta = section_store.built_in(BuiltInGroup::DirectMessages);

    let parts = partition_sidebar(home);

    let any_visible = !parts.starred.is_empty()
        || !parts.channels.is_empty()
        || !parts.directs.is_empty()
        || parts.custom.iter().any(|(_, items)| !items.is_empty());

    if unread_only && !any_visible {
        return col()
            .key("unread-empty")
            .w_full()
            .grow(1.0)
            .center()
            .px(16.0)
            .gap(6.0)
            .child(icon(&icons::CHECK, k.text_size(20.0).min(28.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text("All caught up").font(k.ty.body_medium).color(k.c.text_base))
            .child(text("No unread conversations right now.").font(k.ty.small).color(k.c.text_muted).wrap().align(rune::Align::Center))
            .child(
                Button::new("Show all")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut App| s.toggle_unread_only())
                    .build(k)
                    .key("show-all-conversations"),
            );
    }

    let utility_open = app.showing_utility_page();
    let mut groups: Vec<SortableGroup> = Vec::with_capacity(3 + parts.custom.len());

    // 1. Starred at the top whenever the member has starred conversations (and visible under filter).
    if parts.has_starred && (!unread_only || !parts.starred.is_empty()) {
        let header = built_in_header(home, BuiltInGroup::Starred, starred_meta.collapsed, ui, None);
        let collapse_empty = starred_meta.collapsed && parts.starred.is_empty();
        groups.push(
            SortableGroup::new(GROUP_STARRED, built_in_title(BuiltInGroup::Starred))
                .header(header)
                .collapsed(collapse_empty)
                .empty_placeholder(el().h(0.0))
                .items(parts.starred.into_iter().map(|entry| channel_item(home, entry, utility_open, ui))),
        );
    }

    // 2. Custom sections in display order.
    let custom_count = parts.custom.len();
    for (idx, (section, visible)) in parts.custom.into_iter().enumerate() {
        if unread_only && visible.is_empty() {
            continue;
        }
        let header = custom_section_header(home, section, idx, custom_count, ui);
        let collapse_empty = section.collapsed && visible.is_empty();
        groups.push(
            SortableGroup::new(section_group_id(section.id), section.name.clone())
                .header(header)
                .collapsed(collapse_empty)
                .empty_placeholder(empty_section_placeholder(k))
                .items(visible.into_iter().map(|entry| channel_item(home, entry, utility_open, ui))),
        );
    }

    // 3. Built-in Channels.
    if !unread_only || !parts.channels.is_empty() {
        let add = widgets::icon_button(k, &icons::PLUS, "Make a channel", |s: &mut App, tx: &mut Tx| s.browser.create(tx))
            .focus_group_item(false)
            .key("add-channel");
        let header = built_in_header(home, BuiltInGroup::Channels, channels_meta.collapsed, ui, Some(add));
        let collapse_empty = channels_meta.collapsed && parts.channels.is_empty();
        groups.push(
            SortableGroup::new(GROUP_CHANNELS, built_in_title(BuiltInGroup::Channels))
                .header(header)
                .collapsed(collapse_empty)
                .empty_placeholder(el().h(0.0))
                .items(parts.channels.into_iter().map(|entry| channel_item(home, entry, utility_open, ui))),
        );
    }

    // 4. Built-in Direct messages.
    if !unread_only || !parts.directs.is_empty() {
        let write = widgets::icon_button(k, &icons::PLUS, "New message", |s: &mut App, tx: &mut Tx| s.browser.people(tx))
            .focus_group_item(false)
            .key("new-direct");
        let header = built_in_header(home, BuiltInGroup::DirectMessages, directs_meta.collapsed, ui, Some(write));
        let collapse_empty = directs_meta.collapsed && parts.directs.is_empty();
        groups.push(
            SortableGroup::new(GROUP_DIRECTS, built_in_title(BuiltInGroup::DirectMessages))
                .header(header)
                .collapsed(collapse_empty)
                .empty_placeholder(el().h(0.0))
                .items(parts.directs.into_iter().map(|entry| channel_item(home, entry, utility_open, ui))),
        );
    }

    // `SortableItemRole::Host` keeps `SidebarRow`'s own `"channel-{id}"` key, `"listitem"` role,
    // `focus_selected`, and `landmark_entry`. `SortableKeyboardMode::Disabled` prevents the list
    // from claiming `Alt+Up`/`Alt+Down` (Slack's channel step); moving uses `Ctrl/Cmd+Shift+Up/Down`.
    let list = SortableList::new("sidebar-sections")
        .item_role(SortableItemRole::Host)
        .scrollable(true)
        .gap(1.0)
        .group_gap(8.0)
        .keyboard_mode(SortableKeyboardMode::Disabled)
        .drag_presentation(SortableDragPresentation::ghost())
        .ghost_lock_x(true)
        .clamp_drag_to_viewport(true)
        .state(&home.sidebar.sort_state, |s: &mut App| s.home.as_mut().map_or(&mut s.stray_sort, |home| &mut home.sidebar.sort_state))
        .on_drag_start(|s: &mut App| s.close_sidebar_menu())
        .can_move(|s: &App, dragged: &[String], to_group: Option<&str>| {
            let Some(home) = &s.home else { return false };
            let Some(group) = to_group.and_then(SidebarGroupId::parse) else { return false };
            dragged.iter().all(|raw| raw.parse::<ChannelId>().ok().is_some_and(|ch| can_move_channel_to_group(home, ch, group)))
        })
        .on_move(|s: &mut App, mv: SortableMove| s.apply_sortable_move(mv))
        .groups(groups)
        .build_layered_for(app, k, &mut ui.layer);

    // One roving Tab stop for all conversation rows, with Up/Down stepping through visible rows.
    col().key("sidebar-list").role("list").label("Channels").focus_group().focus_follows().w_full().grow(1.0).min_h(0.0).child(list)
}

/// Subtle drop-zone prompt shown inside an expanded custom section that has no conversations yet.
fn empty_section_placeholder(k: &rune_kit::Kit) -> El {
    row()
        .w_full()
        .min_h(k.text_size(28.0))
        .px(10.0)
        .py(4.0)
        .center_y()
        .radius(k.radius.sm)
        .child(text("Drop conversations here").font(k.ty.small).color(k.c.text_faint).truncate().shrink().min_w(0.0))
}

/// Header for one of the built-in groups (`Starred`, `Channels`, `Direct messages`).
fn built_in_header(home: &Home, group: BuiltInGroup, collapsed: bool, ui: &mut Ui<'_>, trailing: Option<El>) -> El {
    let k = ui.k;
    let title = built_in_title(group);
    let chevron = if collapsed { &icons::CHEVRON_RIGHT } else { &icons::CHEVRON_DOWN };
    let slug = match group {
        BuiltInGroup::Starred => "starred",
        BuiltInGroup::Channels => "channels",
        BuiltInGroup::DirectMessages => "directs",
    };
    let header_key = format!("section-header-{slug}");
    let menu_btn_key = format!("section-menu-{slug}");
    let menu_open = home.sidebar.menu.as_ref().is_some_and(|m| m.target == MenuTarget::BuiltInSection(group) && m.at.is_none());

    // Hover button is pointer-only so Tabbing through the sidebar stays compact; keyboard users
    // press Shift+F10 on the focused section header to open the exact same menu.
    let more_trigger = IconButton::new(&icons::MORE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(format!("{title} options"))
        .help(format!("{title} options"))
        .on_press({
            let key = menu_btn_key.clone();
            move |s: &mut App| s.open_sidebar_button_menu(MenuTarget::BuiltInSection(group), key.clone())
        })
        .build(k)
        .key(format!("section-more-{slug}"))
        .focusable(false)
        .focus_group_item(false)
        .group_opacity(0.0, 1.0);

    let more = build_built_in_menu(
        Menu::new(format!("menu-btn-{slug}"))
            .trigger(more_trigger)
            .open(menu_open)
            .min_width(k.text_size(196.0).min(280.0))
            .focus_return(header_key.clone()),
        home,
        group,
    )
    .build(k, &mut ui.layer);

    let mut header = row()
        .key(header_key)
        .w_full()
        .min_h(k.text_size(HEADER_HEIGHT))
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .hover_group()
        .focusable(true)
        .focus_group_item(false)
        .press_on_return()
        .role("button")
        .label(title)
        .expanded(!collapsed)
        .on_press(move |s: &mut App| s.toggle_built_in_collapsed(group))
        .on_secondary_press(move |s: &mut App, press, _| {
            s.open_sidebar_context_menu(MenuTarget::BuiltInSection(group), press.x, press.y);
        })
        .on_key(move |s: &mut App, event: &KeyEvent, _| {
            if is_context_menu_key(event) {
                s.open_sidebar_button_menu(MenuTarget::BuiltInSection(group), menu_btn_key.clone());
                return true;
            }
            false
        })
        .child(icon(chevron, k.text_size(12.0).min(17.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(title).font(k.ty.text_xsmall_medium).color(k.c.text_muted).truncate().shrink().min_w(0.0))
        .child(el().grow(1.0))
        .child(more);

    if let Some(action) = trailing {
        header = header.child(action);
    }
    header
}

/// Header for a custom section, supporting collapse, right-click and `Shift+F10` menus, hover
/// options button, pointer drag-to-reorder, and `Ctrl/Cmd+Shift+Up`/`Down` keyboard reordering.
fn custom_section_header(home: &Home, section: &Section, index: usize, total: usize, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let id = section.id;
    let chevron = if section.collapsed { &icons::CHEVRON_RIGHT } else { &icons::CHEVRON_DOWN };
    let is_dragging = home.sidebar.section_drag.active && home.sidebar.section_drag.dragging == Some(id);
    let drop_above = home.sidebar.section_drag.active && home.sidebar.section_drag.target_gap == Some(index);
    let drop_below = home.sidebar.section_drag.active && index + 1 == total && home.sidebar.section_drag.target_gap == Some(total);

    let header_key = format!("section-header-{id}");
    let menu_btn_key = format!("section-menu-{id}");
    let menu_open = home.sidebar.menu.as_ref().is_some_and(|m| m.target == MenuTarget::CustomSection(id) && m.at.is_none());

    let more_trigger = IconButton::new(&icons::MORE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(format!("{} options", section.name))
        .help(format!("{} options", section.name))
        .on_press({
            let key = menu_btn_key.clone();
            move |s: &mut App| s.open_sidebar_button_menu(MenuTarget::CustomSection(id), key.clone())
        })
        .build(k)
        .key(format!("section-more-{id}"))
        .focusable(false)
        .focus_group_item(false)
        .group_opacity(0.0, 1.0);

    let more = build_custom_section_menu(
        Menu::new(format!("menu-btn-{id}"))
            .trigger(more_trigger)
            .open(menu_open)
            .min_width(k.text_size(216.0).min(290.0))
            .focus_return(header_key.clone()),
        home,
        section,
        index,
        total,
    )
    .build(k, &mut ui.layer);

    let mut header = row()
        .key(header_key.clone())
        .w_full()
        .min_h(k.text_size(HEADER_HEIGHT))
        .px(6.0)
        .gap(5.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .hover_group()
        .focusable(true)
        .focus_group_item(false)
        .press_on_return()
        .click_slop(SECTION_DRAG_SLOP)
        .role("button")
        .label(section.name.clone())
        .expanded(!section.collapsed)
        .on_layout_tx(move |s: &mut App, rect, tx| {
            if let Some(home) = &mut s.home {
                let prev = home.sidebar.section_drag.header_rects.insert(id, rect);
                if prev == Some(rect) {
                    tx.live_only();
                }
            } else {
                tx.live_only();
            }
        })
        .on_press(move |s: &mut App| s.toggle_custom_section_collapsed(id))
        .on_secondary_press(move |s: &mut App, press, _| {
            s.open_sidebar_context_menu(MenuTarget::CustomSection(id), press.x, press.y);
        })
        .on_key(move |s: &mut App, event: &KeyEvent, tx: &mut Tx| {
            if let Some(delta) = move_shortcut_delta(event) {
                s.step_custom_section(id, delta);
                tx.focus_when_shown(header_key.clone(), true);
                return true;
            }
            if is_context_menu_key(event) {
                s.open_sidebar_button_menu(MenuTarget::CustomSection(id), menu_btn_key.clone());
                return true;
            }
            false
        })
        .on_drag(move |s: &mut App, drag: &mut Drag, tx: &mut Tx| handle_section_drag(s, id, drag, tx))
        .child(icon(chevron, k.text_size(12.0).min(17.0)).color(k.c.icon_muted).a11y_hidden());

    if let Some(code) = section.emoji.as_deref()
        && !code.is_empty()
    {
        header = header.child(emoji::view(k, home, code, 13.0));
    }

    header = header
        .child(text(section.name.clone()).font(k.ty.text_xsmall_medium).color(k.c.text_muted).truncate().shrink().min_w(0.0))
        .child(el().grow(1.0))
        .child(more);

    if is_dragging {
        header = header.opacity(0.5);
    }

    if drop_above || drop_below {
        let mut wrap = col().w_full();
        if drop_above {
            wrap = wrap.child(el().key(format!("section-drop-above-{id}")).w_full().h(2.0).radius(1.0).fill(k.c.border_focus));
        }
        wrap = wrap.child(header);
        if drop_below {
            wrap = wrap.child(el().key(format!("section-drop-below-{id}")).w_full().h(2.0).radius(1.0).fill(k.c.border_focus));
        }
        wrap
    } else {
        header
    }
}

/// Handles pointer drag phases on a custom section header to reorder custom sections.
fn handle_section_drag(app: &mut App, id: SectionId, drag: &Drag, tx: &mut Tx) {
    match drag.phase {
        Phase::Down => {
            if let Some(home) = &mut app.home {
                home.sidebar.section_drag.dragging = Some(id);
                home.sidebar.section_drag.active = false;
                home.sidebar.section_drag.target_gap = None;
            }
            tx.live_only();
        }
        Phase::Move => {
            let Some(home) = &mut app.home else { return };
            if home.sidebar.section_drag.dragging != Some(id) {
                tx.live_only();
                return;
            }
            if !home.sidebar.section_drag.active && drag.dy.abs() <= SECTION_DRAG_SLOP {
                tx.live_only();
                return;
            }
            let was_active = home.sidebar.section_drag.active;
            home.sidebar.section_drag.active = true;
            if !was_active {
                home.sidebar.menu = None;
            }
            let order: Vec<SectionId> = home.store.sections().custom().iter().map(|s| s.id).collect();
            let gap = home.sidebar.section_drag.gap_for_y(&order, drag.window_point()[1]);
            let changed = !was_active || home.sidebar.section_drag.target_gap != Some(gap);
            home.sidebar.section_drag.target_gap = Some(gap);
            if !changed {
                tx.live_only();
            }
        }
        Phase::Up => {
            let move_to = app.home.as_mut().and_then(|home| {
                let was_active = home.sidebar.section_drag.active && home.sidebar.section_drag.dragging == Some(id);
                let target_gap = home.sidebar.section_drag.target_gap;
                home.sidebar.section_drag.reset();
                if !was_active || drag.cancelled() {
                    return None;
                }
                let order: Vec<SectionId> = home.store.sections().custom().iter().map(|s| s.id).collect();
                let from = order.iter().position(|&sid| sid == id)?;
                let gap = target_gap.unwrap_or(from);
                Some(crate::sidebar::SectionDrag::gap_to_index(from, gap, order.len()))
            });
            if let Some(to_index) = move_to {
                app.reorder_custom_section(id, to_index);
            }
        }
    }
}

/// Wraps one conversation row inside a host-role [`SortableItem`] so it keeps `SidebarRow`'s
/// `"channel-{id}"` key, `"listitem"` role, roving focus, and `landmark_entry` while supporting
/// pointer drag between sections and within by-hand sections.
fn channel_item(home: &Home, entry: &ChannelEntry, utility_open: bool, ui: &mut Ui<'_>) -> SortableItem {
    let id = entry.channel.id;
    let title = home.channel_title(&entry.channel);
    let content = channel(home, entry, utility_open, ui);
    SortableItem::new(id.to_string(), title, content)
}

/// One conversation row. Unread rows are bold, muted rows are dimmed and never bold, and mention
/// counts show as copper badges. Supports roving arrows, `F6` landing, `Ctrl/Cmd+Shift+Up/Down`
/// move, right-click, `Shift+F10` menu, and drag-and-drop.
fn channel(home: &Home, entry: &ChannelEntry, utility_open: bool, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let id = entry.channel.id;
    let unread = home.store.unread(id);
    let open = !utility_open && home.channel().is_some_and(|shown| shown.id == id);
    let loud = unread.has_unread && !entry.membership.muted && !open;
    let row_height = k.text_size(if ui.prefs.density == Density::Compact { COMPACT_ROW_HEIGHT } else { ROW_HEIGHT });

    let row_key = format!("channel-{id}");
    let menu_btn_key = format!("channel-menu-{id}");
    let menu_open = home.sidebar.menu.as_ref().is_some_and(|m| m.target == MenuTarget::Channel(id) && m.at.is_none());

    let more_trigger = IconButton::new(&icons::MORE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(format!("{} options", home.channel_title(&entry.channel)))
        .help("More actions")
        .on_press({
            let key = menu_btn_key.clone();
            move |s: &mut App| s.open_sidebar_button_menu(MenuTarget::Channel(id), key.clone())
        })
        .build(k)
        .key(format!("channel-more-{id}"))
        .focusable(false)
        .focus_group_item(false);

    let more = build_channel_menu(
        Menu::new(format!("menu-ch-{id}"))
            .trigger(more_trigger)
            .open(menu_open)
            .min_width(k.text_size(216.0).min(290.0))
            .focus_return(row_key.clone()),
        home,
        entry,
    )
    .build(k, &mut ui.layer);

    let has_draft = home.has_draft(id);
    let has_badge = unread.mentions > 0 && !entry.membership.muted;
    // Keep mention badges aligned flush with section `+` buttons at rest; swap in the `...` button
    // in place on hover (and keep it visible while its menu is open).
    let mut rest = row().gap(6.0).center_y();
    if has_draft {
        let draft_size = k.text_size(16.0).min(22.0);
        rest = rest.child(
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
        rest = rest.child(widgets::badge(k, unread.mentions));
    }
    let trailing = if has_draft || has_badge {
        let rest_el = if menu_open { rest.opacity(0.0) } else { rest.group_opacity(1.0, 0.0) };
        let more_el = if menu_open { more } else { more.group_opacity(0.0, 1.0) };
        row()
            .center_y()
            .justify_end()
            .child(rest_el)
            .child(el().pin(None, Some(0.0), Some(0.0), Some(0.0)).child(row().h_full().center_y().child(more_el)))
    } else if menu_open {
        more
    } else {
        more.group_opacity(0.0, 1.0)
    };

    let item = SidebarRow::new(home.channel_title(&entry.channel))
        .height(row_height)
        .selected(open)
        .title_style(k.text(TextStyle::new(14.0, if loud { 650.0 } else { 450.0 })))
        .avatar(sign(home, entry, ui))
        .trailing(trailing)
        .on_select(move |s: &mut App, tx: &mut Tx| {
            // Arrow keys select too, so only a real change moves (or leaving Later to open a
            // channel), and keyboard roving keeps focus in the sidebar rather than jumping to the
            // composer.
            let already_open =
                !s.showing_utility_page() && s.home.as_ref().is_some_and(|home| home.channel().is_some_and(|shown| shown.id == id));
            if !already_open {
                if tx.focus_visible() {
                    s.select_channel(id);
                } else {
                    s.open_channel(id);
                }
            }
        });

    // A row takes its ink from the kit, which is quieter than a name with something new should be.
    let item = if loud {
        let mut bright = k.clone();
        bright.c.text_muted = k.c.text_base;
        item.build(&bright)
    } else {
        item.build(k)
    };
    let mut item = item
        .key(row_key)
        .on_secondary_press(move |s: &mut App, press, _| {
            s.open_sidebar_context_menu(MenuTarget::Channel(id), press.x, press.y);
        })
        .on_key(move |s: &mut App, event: &KeyEvent, tx: &mut Tx| {
            if let Some(delta) = move_shortcut_delta(event) {
                return s.move_focused_channel(id, delta, tx);
            }
            if is_context_menu_key(event) {
                s.open_sidebar_button_menu(MenuTarget::Channel(id), menu_btn_key.clone());
                return true;
            }
            false
        });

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

/// Mounts the floating right-click context menu when `home.sidebar.menu` has explicit `(x, y)`
/// coordinates.
fn render_context_menu(home: &Home, ui: &mut Ui<'_>) {
    let Some(menu) = &home.sidebar.menu else { return };
    let Some((x, y)) = menu.at else { return };
    let base = Menu::new("sidebar-context-menu").at(x, y).open(true).min_width(ui.k.text_size(216.0).min(290.0));
    match menu.target {
        MenuTarget::Channel(id) => {
            if let Some(entry) = home.store.channel(id) {
                build_channel_menu(base, home, entry).build_overlay(ui.k, &mut ui.layer);
            }
        }
        MenuTarget::CustomSection(id) => {
            let custom = home.store.sections().custom();
            if let Some((idx, section)) = custom.iter().enumerate().find(|(_, s)| s.id == id) {
                build_custom_section_menu(base, home, section, idx, custom.len()).build_overlay(ui.k, &mut ui.layer);
            }
        }
        MenuTarget::BuiltInSection(group) => {
            build_built_in_menu(base, home, group).build_overlay(ui.k, &mut ui.layer);
        }
    }
}

/// Populates a context menu for a channel or direct message.
fn build_channel_menu(menu: Menu, home: &Home, entry: &ChannelEntry) -> Menu {
    let id = entry.channel.id;
    let is_direct = entry.channel.kind.is_direct();
    let unread = home.store.unread(id);
    let starred = entry.membership.starred;
    let muted = entry.membership.muted;
    let current_section = if starred { None } else { home.store.sections().section_for(id) };
    let move_sub_open = home.sidebar.menu.as_ref().is_some_and(|m| m.submenu == Some(SidebarSubmenu::MoveTo));
    let notify_sub_open = home.sidebar.menu.as_ref().is_some_and(|m| m.submenu == Some(SidebarSubmenu::Notifications));
    let notify_entries = crate::notifications::channel_menu_entries(entry);

    let mut move_entries: Vec<MenuEntry> = Vec::new();
    move_entries.push(MenuEntry::item(MenuItem::new("Starred").key("move-to-starred").icon(&icons::STAR).checked(starred).on_select(
        move |s: &mut App| {
            s.close_sidebar_menu();
            s.set_channel_starred(id, true);
        },
    )));
    let custom_sections = home.store.sections().custom();
    if !custom_sections.is_empty() {
        move_entries.push(MenuEntry::Separator);
        for sec in custom_sections {
            let sid = sec.id;
            let label = match sec.emoji.as_deref().and_then(emoji::glyph) {
                Some(glyph) => format!("{glyph} {}", sec.name),
                None => sec.name.clone(),
            };
            move_entries.push(MenuEntry::item(
                MenuItem::new(label).key(format!("move-to-{sid}")).checked(current_section == Some(sid)).on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.move_channel_to_section(id, Some(sid), None);
                }),
            ));
        }
    }
    move_entries.push(MenuEntry::Separator);
    let default_group = if is_direct { "Direct messages" } else { "Channels" };
    let default_icon = if is_direct { &icons::MESSAGES } else { &icons::HASH };
    move_entries.push(MenuEntry::item(
        MenuItem::new(default_group).key("move-to-default").icon(default_icon).checked(!starred && current_section.is_none()).on_select(
            move |s: &mut App| {
                s.close_sidebar_menu();
                s.move_channel_to_section(id, None, None);
            },
        ),
    ));
    move_entries.push(MenuEntry::Separator);
    move_entries.push(MenuEntry::item(
        MenuItem::new("New section…")
            .key("move-to-new-section")
            .icon(&icons::PLUS)
            .on_select_tx(move |s: &mut App, tx: &mut Tx| s.open_new_section_dialog(Some(id), tx)),
    ));

    let mut menu = menu
        .on_close(|s: &mut App| s.close_sidebar_menu())
        .item(MenuItem::new("Mark as read").key("ctx-mark-read").icon(&icons::CHECK).disabled(!unread.has_unread).on_select(
            move |s: &mut App| {
                s.close_sidebar_menu();
                s.mark_channel_read_now(id);
            },
        ))
        .item(MenuItem::new(if starred { "Unstar" } else { "Star" }).key("ctx-star").icon(&icons::STAR).on_select(move |s: &mut App| {
            s.close_sidebar_menu();
            s.set_channel_starred(id, !starred);
        }))
        .item(
            MenuItem::new("Notifications").key("ctx-notifications").icon(&icons::BELL).submenu(notify_entries, notify_sub_open).on_submenu(
                |s: &mut App, open| {
                    if let Some(m) = s.home.as_mut().and_then(|home| home.sidebar.menu.as_mut()) {
                        m.submenu = if open { Some(SidebarSubmenu::Notifications) } else { None };
                    }
                },
            ),
        )
        .item(
            MenuItem::new(if muted { "Unmute" } else { "Mute" })
                .key("ctx-mute")
                .icon(if muted { &icons::BELL } else { &icons::BELL_OFF })
                .on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.set_channel_muted(id, !muted);
                }),
        )
        .separator()
        .item(MenuItem::new("Move to").key("ctx-move-to").icon(&icons::ARROW_RIGHT).submenu(move_entries, move_sub_open).on_submenu(
            |s: &mut App, open| {
                if let Some(m) = s.home.as_mut().and_then(|home| home.sidebar.menu.as_mut()) {
                    m.submenu = if open { Some(SidebarSubmenu::MoveTo) } else { None };
                }
            },
        ));

    // Inside a by-hand custom section, also expose explicit menu moves with their keyboard shortcut.
    if let Some(sid) = current_section
        && let Some(sec) = home.store.sections().section(sid)
        && sec.sort == SectionSort::Manual
        && let Some(pos) = sec.channels.iter().position(|&cid| cid == id)
    {
        menu = menu
            .item(
                MenuItem::new("Move up")
                    .key("ctx-move-up")
                    .icon(&icons::ARROW_UP)
                    .shortcut(shortcuts::hint(ShortcutId::MoveSidebarItemUp))
                    .disabled(pos == 0)
                    .on_select(move |s: &mut App| {
                        s.close_sidebar_menu();
                        s.step_channel_in_section(id, sid, -1);
                    }),
            )
            .item(
                MenuItem::new("Move down")
                    .key("ctx-move-down")
                    .icon(&icons::ARROW_DOWN)
                    .shortcut(shortcuts::hint(ShortcutId::MoveSidebarItemDown))
                    .disabled(pos + 1 >= sec.channels.len())
                    .on_select(move |s: &mut App| {
                        s.close_sidebar_menu();
                        s.step_channel_in_section(id, sid, 1);
                    }),
            );
    }

    let copy_value = if is_direct { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) };
    let copy_toast = if is_direct { "Name copied.".to_owned() } else { format!("Copied #{}.", entry.channel.name) };
    menu = menu
        .separator()
        .item(MenuItem::new("Copy link").key("ctx-copy-link").icon(&icons::LINK).on_select_tx(move |s: &mut App, tx: &mut Tx| {
            s.close_sidebar_menu();
            s.copy_channel_link(id, tx);
        }))
        .item(MenuItem::new("Copy name").key("ctx-copy-name").icon(&icons::COPY).on_select_tx(move |s: &mut App, tx: &mut Tx| {
            s.close_sidebar_menu();
            tx.copy(&copy_value);
            s.toast(copy_toast.clone());
        }));

    if !is_direct {
        let perms = Permissions::for_channel(home.store.me().role, home.store.me().id, &entry.channel, true);
        if perms.leave {
            menu = menu.item(
                MenuItem::new("Leave channel")
                    .key("ctx-leave")
                    .icon(&icons::LOGOUT)
                    .danger(true)
                    .on_select(move |s: &mut App| s.ask_to_leave_channel(id)),
            );
        }
    }

    menu
}

/// Populates a context menu for a custom section header.
fn build_custom_section_menu(menu: Menu, home: &Home, section: &Section, index: usize, total: usize) -> Menu {
    let id = section.id;
    let collapsed = section.collapsed;
    let current_sort = section.sort;
    let sort_sub_open = home.sidebar.menu.as_ref().is_some_and(|m| m.submenu == Some(SidebarSubmenu::Sort));

    let sort_entries: Vec<MenuEntry> = [SectionSort::Alphabetical, SectionSort::Recent, SectionSort::Manual]
        .into_iter()
        .map(|sort| {
            MenuEntry::item(MenuItem::new(sort_label(sort)).key(format!("sort-{sort:?}")).radio(current_sort == sort).on_select(
                move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.set_custom_section_sort(id, sort);
                },
            ))
        })
        .collect();

    menu.on_close(|s: &mut App| s.close_sidebar_menu())
        .item(
            MenuItem::new("Rename…")
                .key("ctx-section-rename")
                .icon(&icons::PENCIL)
                .on_select_tx(move |s: &mut App, tx: &mut Tx| s.open_edit_section_dialog(id, tx)),
        )
        .item(MenuItem::new("Sort by").key("ctx-section-sort").icon(&icons::FILTER).submenu(sort_entries, sort_sub_open).on_submenu(
            |s: &mut App, open| {
                if let Some(m) = s.home.as_mut().and_then(|home| home.sidebar.menu.as_mut()) {
                    m.submenu = if open { Some(SidebarSubmenu::Sort) } else { None };
                }
            },
        ))
        .item(
            MenuItem::new(if collapsed { "Expand" } else { "Collapse" })
                .key("ctx-section-collapse")
                .icon(if collapsed { &icons::CHEVRON_DOWN } else { &icons::CHEVRON_RIGHT })
                .on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.toggle_custom_section_collapsed(id);
                }),
        )
        .separator()
        .item(
            MenuItem::new("Move section up")
                .key("ctx-section-up")
                .icon(&icons::ARROW_UP)
                .shortcut(shortcuts::hint(ShortcutId::MoveSidebarItemUp))
                .disabled(index == 0)
                .on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.step_custom_section(id, -1);
                }),
        )
        .item(
            MenuItem::new("Move section down")
                .key("ctx-section-down")
                .icon(&icons::ARROW_DOWN)
                .shortcut(shortcuts::hint(ShortcutId::MoveSidebarItemDown))
                .disabled(index + 1 >= total)
                .on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.step_custom_section(id, 1);
                }),
        )
        .separator()
        .item(
            MenuItem::new("New section…")
                .key("ctx-new-section")
                .icon(&icons::PLUS)
                .on_select_tx(|s: &mut App, tx: &mut Tx| s.open_new_section_dialog(None, tx)),
        )
        .item(
            MenuItem::new("Delete section")
                .key("ctx-section-delete")
                .icon(&icons::TRASH)
                .danger(true)
                .on_select(move |s: &mut App| s.ask_to_delete_section(id)),
        )
}

/// Populates a context menu for a built-in group header (`Starred`, `Channels`, `Direct messages`).
fn build_built_in_menu(menu: Menu, home: &Home, group: BuiltInGroup) -> Menu {
    let state = home.store.sections().built_in(group);
    let sort_sub_open = home.sidebar.menu.as_ref().is_some_and(|m| m.submenu == Some(SidebarSubmenu::Sort));

    let sort_entries: Vec<MenuEntry> = [SectionSort::Alphabetical, SectionSort::Recent]
        .into_iter()
        .map(|sort| {
            MenuEntry::item(MenuItem::new(sort_label(sort)).key(format!("builtin-sort-{sort:?}")).radio(state.sort == sort).on_select(
                move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.set_built_in_sort(group, sort);
                },
            ))
        })
        .collect();

    menu.on_close(|s: &mut App| s.close_sidebar_menu())
        .item(MenuItem::new("Sort by").key("ctx-builtin-sort").icon(&icons::FILTER).submenu(sort_entries, sort_sub_open).on_submenu(
            |s: &mut App, open| {
                if let Some(m) = s.home.as_mut().and_then(|home| home.sidebar.menu.as_mut()) {
                    m.submenu = if open { Some(SidebarSubmenu::Sort) } else { None };
                }
            },
        ))
        .item(
            MenuItem::new(if state.collapsed { "Expand" } else { "Collapse" })
                .key("ctx-builtin-collapse")
                .icon(if state.collapsed { &icons::CHEVRON_DOWN } else { &icons::CHEVRON_RIGHT })
                .on_select(move |s: &mut App| {
                    s.close_sidebar_menu();
                    s.toggle_built_in_collapsed(group);
                }),
        )
        .separator()
        .item(
            MenuItem::new("New section…")
                .key("ctx-builtin-new-section")
                .icon(&icons::PLUS)
                .on_select_tx(|s: &mut App, tx: &mut Tx| s.open_new_section_dialog(None, tx)),
        )
}

/// Mounts the "New section" / "Edit section" modal dialog onto `ui.layer` when open.
fn render_section_dialog(home: &Home, ui: &mut Ui<'_>) {
    let Some(dialog) = &home.sidebar.dialog else { return };
    let k = ui.k;
    let editing = dialog.editing.is_some();
    let title = if editing { "Edit section" } else { "New section" };
    let submit_label = if editing { "Save" } else { "Create" };

    let name_field = TextInput::new(&dialog.name)
        .label("Section name")
        .placeholder("e.g. Launch, Design, Projects")
        .width(None)
        .on_edit(App::section_dialog_name)
        .on_submit(|s: &mut App, _| s.submit_section_dialog())
        .build(k)
        .key("section-dialog-name");

    let selected_emoji = dialog.emoji.text.trim().trim_matches(':');
    let mut emoji_picks = row().w_full().gap(6.0).flex_wrap();
    emoji_picks = emoji_picks.child(emoji_chip(k, None, selected_emoji.is_empty()));
    for &code in SECTION_EMOJIS {
        emoji_picks = emoji_picks.child(emoji_chip(k, Some(code), selected_emoji == code));
    }

    let emoji_field = TextInput::new(&dialog.emoji)
        .label("Emoji short name")
        .placeholder("Optional, e.g. rocket")
        .width(None)
        .on_edit(App::section_dialog_emoji)
        .on_submit(|s: &mut App, _| s.submit_section_dialog())
        .build(k)
        .key("section-dialog-emoji");

    let mut body = col()
        .w_full()
        .px(20.0)
        .gap(12.0)
        .child(col().w_full().gap(6.0).child(text("Name").font(k.ty.text_small_medium).color(k.c.text_base)).child(name_field))
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("Emoji").font(k.ty.text_small_medium).color(k.c.text_base))
                .child(emoji_picks)
                .child(emoji_field),
        );

    if let Some(error) = &dialog.error {
        body = body.child(widgets::problem(k, error));
    }

    let cancel = widgets::quiet(k, "Cancel", |s: &mut App| s.close_section_dialog()).key("section-dialog-cancel");
    let save = Button::new(submit_label)
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Regular)
        .disabled(dialog.busy)
        .on_press(|s: &mut App| s.submit_section_dialog())
        .build(k)
        .key("section-dialog-submit");

    let width = (ui.width - 32.0).min(k.text_size(420.0).min(540.0));
    Dialog::new("section-dialog", title)
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_section_dialog())
        .child(body)
        .child(dialogs::footer(cancel, save))
        .build(k, &mut ui.layer);
}

/// One quick-pick emoji button inside [`SectionDialog`](crate::sidebar::SectionDialog).
fn emoji_chip(k: &rune_kit::Kit, code: Option<&'static str>, active: bool) -> El {
    let key = match code {
        Some(name) => format!("section-emoji-{name}"),
        None => "section-emoji-none".to_owned(),
    };
    let label = code.unwrap_or("No emoji");
    let display = code.and_then(emoji::glyph).unwrap_or("None");
    let side = k.text_size(28.0).min(38.0);
    let mut chip = row()
        .key(key)
        .min_h(side)
        .min_w(side)
        .px(if code.is_some() { 6.0 } else { 8.0 })
        .center()
        .radius(k.radius.sm)
        .fill(if active { theme::tokens(k).mention } else { k.c.layer_02 })
        .hover_fill(k.c.hover)
        .focusable(true)
        .press_on_return()
        .role("button")
        .label(label)
        .on_press(move |s: &mut App| s.pick_section_dialog_emoji(code))
        .child(text(display).font(k.text(TextStyle::new(if code.is_some() { 15.0 } else { 12.0 }, 500.0))).color(k.c.text_base));
    if active {
        chip = chip.border(1.0, k.c.border_focus);
    }
    chip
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
        .child(crate::pages::workspace_settings::workspace_tile(k, home, shown.icon_file, &shown.name, tile_size))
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
    menu = menu.separator().item(MenuItem::new("Add a workspace…").key("add-workspace").on_select(|s: &mut App| {
        s.workspace_menu = false;
        s.leave_workspace();
    }));
    if home.store.can_invite_members() {
        menu = menu.item(MenuItem::new("Invite people…").key("invite").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.invite();
        }));
    }
    menu = menu
        .item(MenuItem::new("User groups…").key("user-groups").on_select(|s: &mut App| {
            s.open_groups();
        }))
        .item(
            MenuItem::new("Files")
                .key("workspace-files")
                .shortcut(shortcuts::hint(ShortcutId::FileBrowser))
                .on_select_tx(|s: &mut App, tx: &mut Tx| s.open_file_browser(tx)),
        )
        .item(MenuItem::new("Custom emoji…").key("custom-emoji").on_select_tx(|s: &mut App, tx: &mut Tx| {
            s.open_emoji_manager(tx);
        }));
    if crate::workspace_settings::allowed(home, app.now) {
        menu = menu.item(MenuItem::new("Workspace settings").key("workspace-settings").on_select_tx(App::open_workspace_settings));
    }
    if home.store.can_manage_apps() {
        menu = menu.item(MenuItem::new("Apps…").key("workspace-apps").on_select_tx(|s: &mut App, tx: &mut Tx| {
            s.open_apps(tx);
        }));
    }
    menu.separator()
        .item(MenuItem::new("Copy workspace link").key("copy-workspace-link").icon(&icons::LINK).on_select_tx(
            |s: &mut App, tx: &mut Tx| {
                s.workspace_menu = false;
                s.copy_workspace_link(tx);
            },
        ))
        .item(
            MenuItem::new("Preferences…")
                .key("preferences")
                .shortcut(shortcuts::hint(ShortcutId::OpenPreferences))
                .on_select(|s: &mut App| s.open_preferences(PrefSection::Appearance)),
        )
        .item(MenuItem::new("Sign out").key("sign-out").on_select(|s: &mut App| {
            s.workspace_menu = false;
            s.ask_to_sign_out();
        }))
        .build(k, &mut ui.layer)
}

/// Draws the quick-switcher trigger row with the platform keyboard shortcut hint.
fn find(ui: &Ui<'_>) -> El {
    let k = ui.k;
    SidebarRow::new("Jump to…")
        .icon(&icons::SEARCH)
        .detail(shortcuts::hint(ShortcutId::QuickSwitcher))
        .height(k.text_size(ROW_HEIGHT))
        .on_select(|s: &mut App, tx| s.open_quick_switcher(Some("find".to_owned()), tx))
        .build(k)
        .key("find")
}

/// Draws the Files browser shortcut row in the sidebar header.
fn files_nav(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    SidebarRow::new("Files")
        .icon(&icons::FILE)
        .detail(shortcuts::hint(ShortcutId::FileBrowser))
        .selected(app.file_browser.open)
        .height(k.text_size(ROW_HEIGHT))
        .on_select(|s: &mut App, tx| s.open_file_browser(tx))
        .build(k)
        .key("sidebar-files")
}

/// What stands before a conversation's name: a face for one person, a count for several, or a sign.
fn sign(home: &Home, entry: &ChannelEntry, ui: &mut Ui<'_>) -> El {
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
fn connection(home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let label = match home.connection {
        Connection::Online => return el().key("connection"),
        Connection::Connecting => "Connecting…",
        Connection::Offline if home.synced_at.is_some() => "Trying again…",
        Connection::Offline => "You're offline. Trying again…",
    };
    row().key("connection").w_full().min_h(k.text_size(32.0)).px(8.0).center_y().child(widgets::busy(k, label))
}
