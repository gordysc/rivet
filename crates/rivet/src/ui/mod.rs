//! The window: sidebar, toolbar, page and thread, with dialogs and notices above them.

pub mod attach;
pub mod avatar;
pub(crate) mod blocks;
pub mod composer;
pub mod dialogs;
pub mod emoji;
pub mod emoji_picker;
pub mod files;
pub mod link_preview;
pub mod markup;
pub mod people;
pub mod settings;
pub mod time;
pub mod toasts;
pub mod when;
pub mod widgets;
pub mod zones;

use rune::{Cx, El, KeyEvent, Tx, col};
use rune_kit::Kit;
use rune_kit::shell::{self, SidebarToggle, SplitView, Toolbar};

use crate::app::{App, Home};
use crate::pages::{
    activity, apps, browse, channel, details, directory, emoji_manager, file_viewer, files as files_page, forward, groups, later,
    message_actions, preferences, profile, quick_switcher, remind, schedule, search, sidebar, sign_in, threads,
};
use crate::preferences::{Preferences, Section};
use crate::shortcuts::{self, Handler, ShortcutId};
use crate::theme;

/// What a page needs to draw itself.
///
/// The lifetime `'a` ties this context to the [`Kit`] created for the current frame, and to the [`App`]
/// that owns the preferences.
pub struct Ui<'a> {
    /// Colours, type and spacing.
    pub k: &'a Kit,
    /// Active user preferences for this frame.
    pub prefs: &'a Preferences,
    /// Drawn above the page: menus and dialogs push theirs here.
    pub layer: Vec<El>,
    /// The window's width, in points.
    pub width: f32,
    /// The window's height, in points.
    pub height: f32,
}

/// The narrowest a conversation is drawn, in points.
pub(crate) const MIN_CONVERSATION: f32 = 360.0;

/// Draws the window.
pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    let prefs = &app.preferences;
    if let Some(reduced) = prefs.reduced_motion {
        cx.reduced_motion(reduced);
    }
    let dark = prefs.is_dark(cx.system_dark());
    let mut k = theme::build(prefs.theme, dark, prefs.scale(), prefs.underline_links);
    theme::set_reduced_motion(&mut k, cx.is_reduced_motion());
    cx.foreground(k.c.text_base);
    cx.focus_ring(2.0, 1.5, k.c.border_focus);
    cx.press_on_return();
    cx.tab_into_view();

    let (width, height) = cx.window_size();
    let mut ui = Ui { k: &k, prefs, layer: Vec::new(), width, height };
    let body = match &app.home {
        Some(home) => workspace(app, home, &mut ui, cx),
        None => sign_in::view(app, &ui),
    };
    profile::hover_card(app, &mut ui);
    groups::standalone_card_view(app, &mut ui);
    details::view(app, &mut ui);
    if let Some(home) = &app.home {
        crate::pages::bookmarks::dialog(home, &mut ui);
        emoji_picker::overlay(app, home, &mut ui);
    }
    quick_switcher::view(app, &mut ui);
    browse::view(app, &mut ui);
    groups::manager_view(app, &mut ui);
    emoji_manager::view(app, &mut ui);
    apps::view(app, &mut ui);
    crate::pages::lists::dialog(app, &mut ui);
    crate::pages::workspace_settings::dialog(app, &mut ui);
    preferences::view(app, &mut ui, cx);
    profile::dialogs(app, &mut ui);
    dialogs::invite(app, &mut ui);
    file_viewer::view(app, &mut ui);
    crate::pages::canvases::dialog(app, &mut ui);
    blocks::dialogs(app, &mut ui);
    dialogs::confirm(app, &mut ui);
    sign_in::join_dialog(app, &mut ui);
    toasts::view(app, &mut ui);
    let body = if app.agents.connected() { crate::pages::agents::connected(body, &k) } else { body };
    crate::pages::agents::question(app, &mut ui);
    rune_kit::root(body, ui.layer).chain_on_layout_tx(|s: &mut App, [_, _, width, _], tx| {
        if !s.set_window_width(width) {
            tx.live_only();
        }
    })
}

/// Builds the main workspace split view with sidebar, toolbar, page, and optional right pane.
fn workspace(app: &App, home: &Home, ui: &mut Ui<'_>, cx: &Cx<App>) -> El {
    let window_width = cx.window_size().0;
    let (toolbar, base_page) = if app.canvas_full(window_width) {
        (crate::pages::canvases::toolbar(app, ui.k), crate::pages::canvases::page(app, home, ui, false))
    } else if app.search.is_page() {
        (search::toolbar(app, ui), search::page(app, home, ui))
    } else if app.browser.is_page() {
        (browse::toolbar(app, home, ui), browse::page(app, home, ui))
    } else if app.directory.open {
        (directory::toolbar(app, home, ui), directory::view(app, home, ui))
    } else if let Some(settings) = &app.workspace_settings {
        crate::pages::workspace_settings::page(app, home, settings, ui)
    } else if app.file_browser.open {
        (files_page::toolbar(app, home, ui), files_page::view(app, home, ui))
    } else if app.lists.open {
        crate::pages::lists::page(app, home, ui)
    } else if home.activity.open {
        (activity::toolbar(app, home, ui), activity::view(app, home, ui))
    } else if home.threads_page.open {
        (threads::toolbar(app, home, ui), threads::view(app, home, ui))
    } else if home.later.open {
        let toolbar = later::actions(ui).into_iter().fold(Toolbar::new().leading(later::title(ui)), Toolbar::trailing);
        (toolbar, later::view(app, home, ui))
    } else {
        // `fold` threads each trailing action through `Toolbar::trailing` without a mutable binding.
        let toolbar =
            channel::actions(app, home, ui).into_iter().fold(Toolbar::new().leading(channel::title(app, home, ui)), Toolbar::trailing);
        (toolbar, channel::view(app, home, ui, cx))
    };

    // Beside a thread or profile, the main view may be left too narrow to read. The pane then takes
    // its place, except when a utility page (search, channel browser, people directory, or Later)
    // was opened more recently than the pane (`!app.inspector_visible()`).
    let (page, beside, inspector_label) = if app.canvases.visible && !app.canvas_full(window_width) {
        (base_page, Some(crate::pages::canvases::page(app, home, ui, true)), "Canvas")
    } else if app.thread_hides_channel(window_width) {
        let pane = channel::thread(app, home, ui).or_else(|| profile::pane(app, home, ui)).unwrap_or(base_page);
        let label = if app.profile.open.is_some() { "Profile" } else { "Thread" };
        (pane, None, label)
    } else if app.inspector_visible()
        && let Some(thread) = channel::thread(app, home, ui)
    {
        (base_page, Some(thread), "Thread")
    } else if app.inspector_visible()
        && let Some(pane) = profile::pane(app, home, ui)
    {
        (base_page, Some(pane), "Profile")
    } else if !app.showing_utility_page() && app.docked_search_fits_beside(window_width) {
        (base_page, Some(search::docked(app, home, ui)), "Search results")
    } else {
        (base_page, None, "Thread")
    };
    // Wrap `page` rather than replacing its key so inner pages (`people-directory`, `search-page`,
    // `channel-browser`, `channel`, `profile-pane`, `thread-pane`) keep their own keys inside `"page"`.
    let page = col().key("page").w_full().h_full().min_h(0.0).child(page);
    let sidebar = sidebar::view(app, home, ui);
    let mut split = SplitView::new(page)
        .sidebar(&app.sidebar, |s: &mut App| &mut s.sidebar, sidebar)
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(12.0, 10.0)
        .sidebar_toggle(SidebarToggle::new().edge(16.0).past_lights(12.0))
        .region_labels("Channels", inspector_label)
        .reduced_motion(cx.is_reduced_motion());
    if let Some(pane) = beside {
        split = split.inspector(&app.pane, |s: &mut App| &mut s.pane, pane);
    }
    message_actions::overlay(app, home, ui);
    schedule::overlay(app, home, ui);
    forward::overlay(app, home, ui);
    remind::overlay(app, home, ui);
    // `on_key_preview` runs before focused text fields consume Alt+Arrow or global chords, while
    // leaving Escape, plain arrows, Enter, Tab, and formatting chords to open composer popups,
    // link editors, and inline editors. Stops at modal boundaries so dialogs still own their keys.
    split
        .build(ui.k)
        .on_key_preview(on_workspace_key_preview)
        .on_paste_content(|s: &mut App, clipboard, _| s.paste_into_active_composer(clipboard))
}

/// Intercepts workspace shortcuts while focus is inside the workspace (including text fields),
/// without stealing Escape, plain arrows, or composer formatting chords from popups and editors.
fn on_workspace_key_preview(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if shell::is_sidebar_toggle(event) {
        app.sidebar.toggle();
        app.changed();
        return true;
    }
    let Some(shortcut) = shortcuts::match_workspace_preview_shortcut(event) else {
        return false;
    };
    dispatch(app, shortcut.id, shortcut.handler, tx)
}

/// Shortcuts that work wherever focus is. `true` when the key was one.
pub fn on_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if app.agents.question.is_some() {
        return event.key == rune::Key::Escape && app.close_top(tx);
    }
    if app.home.is_some() && shell::is_sidebar_toggle(event) {
        app.sidebar.toggle();
        app.changed();
        return true;
    }
    let Some(shortcut) = shortcuts::match_app_shortcut(event) else {
        return false;
    };
    dispatch(app, shortcut.id, shortcut.handler, tx)
}

/// Runs the action for a matched [`ShortcutId`] from [`shortcuts::SHORTCUTS`].
fn dispatch(app: &mut App, id: ShortcutId, handler: Handler, tx: &mut Tx) -> bool {
    if handler == Handler::Workspace && app.home.is_none() {
        return false;
    }
    match id {
        ShortcutId::OpenPreferences => {
            let section = if app.preferences_open.is_some() { None } else { Some(Section::Appearance) };
            crate::actions::run(app, crate::actions::window::OpenPreferences { section }, |_| {});
            true
        }
        ShortcutId::TextLarger => {
            app.step_text_size(true);
            true
        }
        ShortcutId::TextSmaller => {
            app.step_text_size(false);
            true
        }
        ShortcutId::TextReset => {
            app.reset_text_size();
            true
        }
        ShortcutId::QuickSwitcher => {
            if app.quick_switcher.open {
                app.close_quick_switcher(tx);
            } else {
                app.open_quick_switcher(None, tx);
            }
            true
        }
        ShortcutId::SearchConversation => {
            app.open_search_in_current_conversation(tx);
            true
        }
        ShortcutId::ChannelBrowser => {
            app.open_channel_browser(tx);
            true
        }
        ShortcutId::PeopleDirectory => {
            app.open_directory(tx);
            true
        }
        ShortcutId::FileBrowser => {
            app.open_file_browser(tx);
            true
        }
        ShortcutId::Activity => {
            app.open_activity(tx);
            true
        }
        ShortcutId::Threads => {
            app.open_threads(tx);
            true
        }
        ShortcutId::ChannelDetails => {
            if app.details.is_open() {
                app.details.close_with_focus(tx);
            } else {
                app.open_channel_details(details::Tab::About);
            }
            true
        }
        ShortcutId::SetStatus => {
            if app.profile.status_dialog.is_none() {
                app.open_status_dialog(tx);
            }
            true
        }
        ShortcutId::ToggleSidebar => {
            crate::actions::run(app, crate::actions::window::ToggleSidebar { open: None }, |_| {});
            true
        }
        ShortcutId::PreviousChannel => {
            crate::actions::run(app, crate::actions::window::StepChannel { forward: false, unread_only: false }, |_| {});
            true
        }
        ShortcutId::NextChannel => {
            crate::actions::run(app, crate::actions::window::StepChannel { forward: true, unread_only: false }, |_| {});
            true
        }
        ShortcutId::PreviousUnread => {
            crate::actions::run(app, crate::actions::window::StepChannel { forward: false, unread_only: true }, |_| {});
            true
        }
        ShortcutId::NextUnread => {
            crate::actions::run(app, crate::actions::window::StepChannel { forward: true, unread_only: true }, |_| {});
            true
        }
        ShortcutId::AttachFiles => {
            app.choose_files_for_active(tx);
            true
        }
        ShortcutId::CloseTop => app.close_top(tx),
        ShortcutId::NextPane
        | ShortcutId::PreviousPane
        | ShortcutId::FocusNext
        | ShortcutId::FocusPrevious
        | ShortcutId::ListNavigate
        | ShortcutId::MoveSidebarItemUp
        | ShortcutId::MoveSidebarItemDown
        | ShortcutId::SendMessage
        | ShortcutId::NewLine
        | ShortcutId::EditLastMessage
        | ShortcutId::Format(_)
        | ShortcutId::MessageAction(_)
        | ShortcutId::MessageMenu => false,
    }
}
