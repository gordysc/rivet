//! Sidebar organisation tests: collapsing sections, unread-only filter, context menus, keyboard
//! reordering, cross-section drag moves, confirmations, and optimistic rollback on server refusal.

use rivet::backend::Backend;
use rivet::demo;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::pages::sidebar as sidebar_page;
use rivet::sidebar::{GROUP_CHANNELS, GROUP_DIRECTS, GROUP_STARRED, MenuTarget, SidebarMenu, section_group_id};
use rivet_core::channel::{ChannelKind, MarkRead, SetPreferences};
use rivet_core::sections::{BuiltInGroup, Delete, MoveChannel, Reorder, SectionSort, Update, UpdateBuiltIn};
use rivet_core::{ApiError, ErrorCode, Method};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime};
use rune_kit::SortableMove;

/// Opens a headless Rune runtime on a named demo scene and settles its first frame.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Runs frames until animations settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed `key` and settles the frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on screen"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Checks that a collapsed section hides read conversations while still showing unread ones and
/// the currently open conversation.
#[test]
fn collapsed_section_keeps_unread_and_open_conversations_visible() {
    let runtime = window("sidebar-collapsed");
    let home = runtime.state.home.as_ref().expect("signed in");
    let find_id = |name: &str| home.store.channels().find(|e| e.channel.name == name).expect(name).channel.id;

    let firmware = find_id("firmware"); // open, read -> must stay visible in collapsed Hardware
    let design = find_id("design"); // unread -> must stay visible in collapsed Hardware
    let support = find_id("support"); // unread with mentions -> must stay visible in collapsed Channels
    let general = find_id("general"); // read, not open -> hidden in collapsed Channels
    let supply = find_id("supply-chain"); // read, not open -> hidden in collapsed Operations

    assert!(runtime.find(&format!("channel-{firmware}")).is_some(), "open channel stays visible");
    assert!(runtime.find(&format!("channel-{design}")).is_some(), "unread channel stays visible");
    assert!(runtime.find(&format!("channel-{support}")).is_some(), "unread channel in built-in group stays visible");
    assert!(runtime.find(&format!("channel-{general}")).is_none(), "read channel is hidden when collapsed");
    assert!(runtime.find(&format!("channel-{supply}")).is_none(), "read channel in collapsed custom section is hidden");
}

/// Checks that the unread-only filter shows only unmuted unread conversations and renders the
/// calm empty state when everything is read.
#[test]
fn unread_only_filter_hides_read_and_muted_and_shows_all_caught_up_when_empty() {
    let mut runtime = window("channel");
    let (design, random, general) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let find_id = |name: &str| home.store.channels().find(|e| e.channel.name == name).expect(name).channel.id;
        (find_id("design"), find_id("random"), find_id("general"))
    };

    press(&mut runtime, "filter-unread");
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.sidebar.unread_only));
    assert!(runtime.find(&format!("channel-{design}")).is_some(), "unread channel is shown");
    assert!(runtime.find(&format!("channel-{random}")).is_none(), "muted channel is hidden under unread only");
    assert!(runtime.find(&format!("channel-{general}")).is_none(), "read channel is hidden under unread only");

    // Mark every channel read -> shows the "All caught up" empty state.
    runtime.update(|s, _| {
        let ids: Vec<_> = s.home.as_ref().expect("signed in").store.channels().map(|e| e.channel.id).collect();
        for id in ids {
            s.mark_channel_read_now(id);
        }
    });
    settle(&mut runtime);
    assert!(runtime.find("unread-empty").is_some());
    press(&mut runtime, "show-all-conversations");
    assert!(runtime.state.home.as_ref().is_some_and(|h| !h.sidebar.unread_only));
    assert!(runtime.find(&format!("channel-{general}")).is_some());
}

/// Checks optimistic updates and rollback with an error notice when the server refuses section and
/// channel preference requests.
#[test]
fn optimistic_sidebar_changes_undo_with_notice_when_server_refuses() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let (sec1, sec2, support) = {
        let home = app.home.as_ref().expect("signed in");
        let custom = home.store.sections().custom();
        let support = home.store.channels().find(|e| e.channel.name == "support").expect("support").channel.id;
        (custom[0].id, custom[1].id, support)
    };

    // 1. Collapse custom section -> immediately collapsed -> server refuses -> reverted + error toast.
    app.toggle_custom_section_collapsed(sec1);
    assert!(app.home.as_ref().unwrap().store.sections().section(sec1).unwrap().collapsed);
    let call = app.backend.take_call(Update::NAME).expect("sections.update sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Couldn't reach the server."));
    assert!(!app.home.as_ref().unwrap().store.sections().section(sec1).unwrap().collapsed);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains("Couldn't reach")));

    // 2. Built-in group sort -> immediately updated -> refused -> reverted.
    app.set_built_in_sort(BuiltInGroup::Channels, SectionSort::Recent);
    assert_eq!(app.home.as_ref().unwrap().store.sections().built_in(BuiltInGroup::Channels).sort, SectionSort::Recent);
    let call = app.backend.take_call(UpdateBuiltIn::NAME).expect("sections.updateBuiltIn sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Invalid, "Refused."));
    assert_eq!(app.home.as_ref().unwrap().store.sections().built_in(BuiltInGroup::Channels).sort, SectionSort::Alphabetical);

    // 3. Reorder custom sections -> immediately reordered -> refused -> restored.
    app.reorder_custom_section(sec2, 0);
    assert_eq!(app.home.as_ref().unwrap().store.sections().custom()[0].id, sec2);
    let call = app.backend.take_call(Reorder::NAME).expect("sections.reorder sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Reorder failed."));
    assert_eq!(app.home.as_ref().unwrap().store.sections().custom()[0].id, sec1);

    // 4. Delete section asks confirmation first, deletes optimistically, restores on refusal.
    app.ask_to_delete_section(sec2);
    assert!(app.confirm.is_some());
    app.delete_section(sec2);
    assert!(app.home.as_ref().unwrap().store.sections().section(sec2).is_none());
    let call = app.backend.take_call(Delete::NAME).expect("sections.delete sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Delete failed."));
    assert!(app.home.as_ref().unwrap().store.sections().section(sec2).is_some());

    // 5. Star, mute, and mark read update optimistically and revert on refusal.
    app.set_channel_starred(support, true);
    assert!(app.home.as_ref().unwrap().store.channel(support).unwrap().membership.starred);
    let call = app.backend.take_call(SetPreferences::NAME).expect("channels.setPreferences sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Star failed."));
    assert!(!app.home.as_ref().unwrap().store.channel(support).unwrap().membership.starred);

    app.set_channel_muted(support, true);
    assert!(app.home.as_ref().unwrap().store.channel(support).unwrap().membership.muted);
    let call = app.backend.take_call(SetPreferences::NAME).expect("channels.setPreferences sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Mute failed."));
    assert!(!app.home.as_ref().unwrap().store.channel(support).unwrap().membership.muted);

    app.mark_channel_read_now(support);
    assert!(!app.home.as_ref().unwrap().store.unread(support).has_unread);
    let call = app.backend.take_call(MarkRead::NAME).expect("channels.markRead sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Mark read failed."));
    assert!(app.home.as_ref().unwrap().store.unread(support).has_unread);

    // 6. Move channel optimistically and revert on refusal.
    app.move_channel_to_section(support, Some(sec1), Some(0));
    assert_eq!(app.home.as_ref().unwrap().store.sections().section_for(support), Some(sec1));
    let call = app.backend.take_call(MoveChannel::NAME).expect("sections.moveChannel sent");
    call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Move failed."));
    assert_eq!(app.home.as_ref().unwrap().store.sections().section_for(support), None);
}

/// Modifiers for the sidebar move shortcut (`⌘⇧` on macOS, `Ctrl+Shift` on Linux/Windows).
fn move_mods() -> Mods {
    Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), shift: true, ..Mods::default() }
}

/// Checks that `ordered_channels` reflects custom sections, sort order, collapsed sections (keeping
/// unread and open conversations visible), and the unread-only filter.
#[test]
fn ordered_channels_matches_visible_sidebar_rows() {
    let runtime = window("sidebar-collapsed");
    let home = runtime.state.home.as_ref().expect("signed in");
    let find_id = |name: &str| home.store.channels().find(|e| e.channel.name == name).expect(name).channel.id;
    let ordered = sidebar_page::ordered_channels(home);

    assert!(ordered.contains(&find_id("launch-mk2")), "starred channel is visible");
    assert!(ordered.contains(&find_id("firmware")), "open channel stays visible in collapsed section");
    assert!(ordered.contains(&find_id("design")), "unread channel stays visible in collapsed section");
    assert!(ordered.contains(&find_id("support")), "unread channel stays visible in collapsed Channels");
    assert!(!ordered.contains(&find_id("general")), "read channel is omitted when collapsed");
    assert!(!ordered.contains(&find_id("supply-chain")), "read channel in collapsed custom section is omitted");

    let unread_runtime = window("sidebar-unread");
    let unread_home = unread_runtime.state.home.as_ref().expect("signed in");
    let unread_ordered = sidebar_page::ordered_channels(unread_home);
    assert!(unread_ordered.iter().all(|&id| {
        let entry = unread_home.store.channel(id).expect("channel exists");
        unread_home.store.unread(id).has_unread && !entry.membership.muted
    }));
}

/// Checks keyboard reordering of custom sections and conversations (`Ctrl/Cmd+Shift+Up/Down`),
/// verifies `Alt+Up/Down` keeps Slack's channel-stepping meaning, and checks cross-group rules.
#[test]
fn keyboard_and_sortable_moves_respect_group_rules() {
    let mut runtime = window("channel");
    let (sec1, sec2, firmware, design, dm) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let custom = home.store.sections().custom();
        let firmware = home.store.channels().find(|e| e.channel.name == "firmware").expect("firmware").channel.id;
        let design = home.store.channels().find(|e| e.channel.name == "design").expect("design").channel.id;
        let dm = home.store.channels().find(|e| e.channel.kind == ChannelKind::Dm).expect("dm").channel.id;
        (custom[0].id, custom[1].id, firmware, design, dm)
    };

    // Focus custom section 1 header and press Ctrl/Cmd+Shift+Down to move it below section 2.
    runtime.update(|_, tx| tx.focus(format!("section-header-{sec1}"), true));
    settle(&mut runtime);
    runtime.key(KeyEvent { key: Key::Down, mods: move_mods() });
    settle(&mut runtime);
    let custom_ids: Vec<_> = runtime.state.home.as_ref().unwrap().store.sections().custom().iter().map(|s| s.id).collect();
    assert_eq!(custom_ids, [sec2, sec1]);

    // Focus `#design` inside by-hand section `sec1` and press Ctrl/Cmd+Shift+Up to move it before `#firmware`.
    runtime.update(|_, tx| tx.focus(format!("channel-{design}"), true));
    settle(&mut runtime);
    runtime.key(KeyEvent { key: Key::Up, mods: move_mods() });
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.sections().section(sec1).unwrap().channels, [design, firmware]);

    // Alt+Down steps channels rather than reordering the focused conversation.
    let before_open = runtime.state.home.as_ref().unwrap().channel().unwrap().id;
    runtime.key(KeyEvent { key: Key::Down, mods: Mods { alt: true, ..Mods::default() } });
    settle(&mut runtime);
    assert_ne!(runtime.state.home.as_ref().unwrap().channel().unwrap().id, before_open);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.sections().section(sec1).unwrap().channels, [design, firmware]);

    // Dragging a channel onto Direct messages is ignored; dragging a DM onto Channels is ignored.
    runtime.update(|s, _| {
        s.apply_sortable_move(SortableMove {
            item_id: firmware.to_string(),
            from_group: Some(section_group_id(sec1)),
            from_index: 1,
            to_group: Some(GROUP_DIRECTS.to_owned()),
            to_index: 0,
        });
        s.apply_sortable_move(SortableMove {
            item_id: dm.to_string(),
            from_group: Some(GROUP_DIRECTS.to_owned()),
            from_index: 0,
            to_group: Some(GROUP_CHANNELS.to_owned()),
            to_index: 0,
        });
    });
    assert_eq!(runtime.state.home.as_ref().unwrap().store.sections().section_for(firmware), Some(sec1));
    assert_eq!(runtime.state.home.as_ref().unwrap().store.sections().section_for(dm), None);

    // Dragging a DM onto Starred stars it.
    runtime.update(|s, _| {
        s.apply_sortable_move(SortableMove {
            item_id: dm.to_string(),
            from_group: Some(GROUP_DIRECTS.to_owned()),
            from_index: 0,
            to_group: Some(GROUP_STARRED.to_owned()),
            to_index: 0,
        });
    });
    assert!(runtime.state.home.as_ref().unwrap().store.channel(dm).unwrap().membership.starred);
}

/// Checks that leaving a channel from its context menu asks for confirmation first.
#[test]
fn leaving_channel_and_deleting_section_from_context_menu_confirm_first() {
    let mut runtime = window("sidebar-channel-menu");
    press(&mut runtime, "ctx-leave");
    assert!(runtime.state.confirm.is_some(), "leaving a channel must ask first");
    press(&mut runtime, "confirm-cancel");
    assert!(runtime.state.confirm.is_none());

    // Open section menu and click Delete section -> asks first.
    runtime.update(|s, _| {
        let home = s.home.as_mut().expect("signed in");
        let sec = home.store.sections().custom()[0].id;
        home.sidebar.menu =
            Some(SidebarMenu { target: MenuTarget::CustomSection(sec), at: Some((150.0, 210.0)), anchor: None, submenu: None });
    });
    settle(&mut runtime);
    press(&mut runtime, "ctx-section-delete");
    assert!(runtime.state.confirm.is_some(), "deleting a section must ask first");
    press(&mut runtime, "confirm-cancel");
    assert!(runtime.state.confirm.is_none());
}
