//! The window: sidebar, toolbar, page and thread, with dialogs and notices above them.

pub mod attach;
pub mod avatar;
pub mod composer;
pub mod dialogs;
pub mod emoji;
pub mod markup;
pub mod settings;
pub mod time;
pub mod toasts;
pub mod widgets;

use rune::{Cx, El, KeyEvent, Tx, col};
use rune_kit::Kit;
use rune_kit::shell::{self, SidebarToggle, SplitView, Toolbar};

use crate::app::{App, Home};
use crate::pages::{browse, channel, details, message_actions, preferences, profile, sidebar, sign_in};
use crate::preferences::{Preferences, Section};
use crate::shortcuts::{self, Handler, ShortcutId};
use crate::theme;

/// What a page needs to draw itself.
///
/// The lifetime `'a` ties this context to the [`Kit`] created for the current frame.
pub struct Ui<'a> {
    /// Colours, type and spacing.
    pub k: &'a Kit,
    /// Active user preferences for this frame.
    pub prefs: Preferences,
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
    let prefs = app.preferences;
    if let Some(reduced) = prefs.reduced_motion {
        cx.reduced_motion(reduced);
    }
    let dark = prefs.is_dark(cx.system_dark());
    let k = theme::build(prefs.theme, dark, prefs.scale(), prefs.underline_links);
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
    details::view(app, &mut ui);
    browse::view(app, &mut ui);
    preferences::view(app, &mut ui, cx);
    profile::dialogs(app, &mut ui);
    dialogs::invite(app, &mut ui);
    dialogs::confirm(app, &mut ui);
    toasts::view(app, &mut ui);
    rune_kit::root(body, ui.layer).chain_on_layout_tx(|s: &mut App, [_, _, width, _], tx| {
        if !s.set_window_width(width) {
            tx.live_only();
        }
    })
}

/// Builds the main workspace split view with sidebar, toolbar, conversation, and optional right pane.
fn workspace(app: &App, home: &Home, ui: &mut Ui<'_>, cx: &Cx<App>) -> El {
    // `fold` threads each trailing action through `Toolbar::trailing` without a mutable binding.
    let toolbar = channel::actions(app, home, ui).into_iter().fold(Toolbar::new().leading(channel::title(home, ui)), Toolbar::trailing);
    // Beside a thread or profile, the conversation may be left too narrow to read. The pane then takes its place.
    let right_pane = |ui: &mut Ui<'_>| channel::thread(app, home, ui).or_else(|| profile::pane(app, home, ui));
    let (page, beside) = if app.thread_hides_channel(cx.window_size().0) {
        let pane = right_pane(ui).unwrap_or_else(|| channel::view(app, home, ui));
        (col().w_full().h_full().min_h(0.0).child(pane), None)
    } else {
        let page = channel::view(app, home, ui);
        let pane = right_pane(ui);
        (page, pane)
    };
    let page = page.key("page");
    let sidebar = sidebar::view(app, home, ui);
    let inspector_label = if app.profile.open.is_some() { "Profile" } else { "Thread" };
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
    message_actions::overlay(home, ui);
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
            if app.preferences_open.is_some() {
                app.close_preferences();
            } else {
                app.open_preferences(Section::Appearance);
            }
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
        ShortcutId::FindChannel => {
            app.browser.find(tx);
            app.search_channels();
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
            app.sidebar.toggle();
            app.changed();
            true
        }
        ShortcutId::PreviousChannel => {
            app.step_channel(false, false);
            true
        }
        ShortcutId::NextChannel => {
            app.step_channel(true, false);
            true
        }
        ShortcutId::PreviousUnread => {
            app.step_channel(false, true);
            true
        }
        ShortcutId::NextUnread => {
            app.step_channel(true, true);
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
