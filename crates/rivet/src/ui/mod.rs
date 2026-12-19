//! The window: sidebar, toolbar, page and thread, with dialogs and notices above them.

pub mod avatar;
pub mod composer;
pub mod dialogs;
pub mod emoji;
pub mod markup;
pub mod time;
pub mod toasts;
pub mod widgets;

use rune::{Cx, El, Key, KeyEvent, Tx, col};
use rune_kit::Kit;
use rune_kit::shell::{self, SidebarToggle, SplitView, Toolbar};

use crate::app::{App, Home};
use crate::pages::{browse, channel, sidebar, sign_in};
use crate::theme;

/// What a page needs to draw itself.
///
/// The lifetime `'a` ties this context to the [`Kit`] created for the current frame.
pub struct Ui<'a> {
    /// Colours, type and spacing.
    pub k: &'a Kit,
    /// Drawn above the page: menus and dialogs push theirs here.
    pub layer: Vec<El>,
    /// The window's height, in points.
    pub height: f32,
}

/// The narrowest a conversation is drawn, in points.
pub(crate) const MIN_CONVERSATION: f32 = 360.0;

/// Draws the window.
pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    let k = theme::kit(cx.system_dark());
    let mut ui = Ui { k: &k, layer: Vec::new(), height: cx.window_size().1 };
    let body = match &app.home {
        Some(home) => workspace(app, home, &mut ui, cx),
        None => sign_in::view(app, &ui),
    };
    browse::view(app, &mut ui);
    dialogs::invite(app, &mut ui);
    dialogs::confirm(app, &mut ui);
    toasts::view(app, &mut ui);
    rune_kit::root(body, ui.layer).chain_on_layout_tx(|s: &mut App, [_, _, width, _], tx| {
        if !s.set_window_width(width) {
            tx.live_only();
        }
    })
}

/// Builds the main workspace split view with sidebar, toolbar, conversation, and optional thread.
fn workspace(app: &App, home: &Home, ui: &mut Ui<'_>, cx: &Cx<App>) -> El {
    // `fold` threads each trailing action through `Toolbar::trailing` without a mutable binding.
    let toolbar = channel::actions(home, ui).into_iter().fold(Toolbar::new().leading(channel::title(home, ui)), Toolbar::trailing);
    // Beside a thread, the conversation may be left too narrow to read. The thread then takes its place.
    let (page, beside) = if app.thread_hides_channel(cx.window_size().0) {
        let thread = channel::thread(app, home, ui).unwrap_or_else(|| channel::view(app, home, ui));
        (col().w_full().h_full().min_h(0.0).child(thread), None)
    } else {
        let page = channel::view(app, home, ui);
        let thread = channel::thread(app, home, ui);
        (page, thread)
    };
    let page = page.key("page");
    let sidebar = sidebar::view(app, home, ui);
    let mut split = SplitView::new(page)
        .sidebar(&app.sidebar, |s: &mut App| &mut s.sidebar, sidebar)
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(12.0, 10.0)
        .sidebar_toggle(SidebarToggle::new().edge(16.0).past_lights(12.0))
        .region_labels("Channels", "Thread")
        .reduced_motion(cx.is_reduced_motion());
    if let Some(thread) = beside {
        split = split.inspector(&app.pane, |s: &mut App| &mut s.pane, thread);
    }
    split.build(ui.k)
}

/// Shortcuts that work wherever focus is. `true` when the key was one.
pub fn on_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if app.home.is_none() {
        return false;
    }
    if event.is_command('k') {
        app.browser.find(tx);
        app.search_channels();
        return true;
    }
    if shell::is_sidebar_toggle(event) {
        app.sidebar.toggle();
        app.changed();
        return true;
    }
    if event.key == Key::Escape {
        if app.home.as_ref().is_some_and(|home| home.editing.is_some()) {
            app.cancel_editing(tx);
            return true;
        }
        if app.home.as_ref().is_some_and(|home| home.thread.is_some()) {
            app.close_thread();
            return true;
        }
    }
    false
}
