//! Actions whose explicit purpose is to change what this desktop window displays.

use rivet_core::links::MessageLink;
use rivet_core::{ChannelId, Empty, EventSeq, MemberId, MessageId};
use rune::TextEdit;
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::{NoSecret, impl_no_secret};
use crate::actions::{Action, ActionError, Effect, require_workspace};
use crate::app::App;
use crate::find::{SearchTab, SearchViewMode};
use crate::later::LaterTab;
use crate::pages::details::Tab as DetailsTab;
use crate::preferences::Section as PreferencesSection;

/// Opens a joined channel or direct message in the main panel of this window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenChannel {
    /// Joined channel ID to show in the window.
    pub channel: ChannelId,
}
impl_no_secret!(OpenChannel { channel });

impl Action for OpenChannel {
    const NAME: &'static str = "window.open_channel";
    const DESCRIPTION: &'static str = "Show a joined channel or direct message in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        if app.home.as_ref().is_none_or(|home| home.store.channel(self.channel).is_none()) {
            done(Err(ActionError::not_found("Join that channel first before opening it in the window.")));
            return;
        }
        app.open_channel(self.channel);
        done(Ok(Empty {}));
    }
}

/// Opens a thread pane in this window, first navigating to `channel` if needed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenThread {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message ID of the thread to open.
    pub thread: MessageId,
}
impl_no_secret!(OpenThread { channel, thread });

impl Action for OpenThread {
    const NAME: &'static str = "window.open_thread";
    const DESCRIPTION: &'static str = "Open a thread in the right-hand pane of this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        if app.home.as_ref().is_none_or(|home| home.store.channel(self.channel).is_none()) {
            done(Err(ActionError::not_found("Join that channel first before opening its thread.")));
            return;
        }
        app.open_channel(self.channel);
        app.open_thread(self.thread);
        done(Ok(Empty {}));
    }
}

/// Closes the open thread pane in this window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloseThread {}
impl_no_secret!(CloseThread {});

impl Action for CloseThread {
    const NAME: &'static str = "window.close_thread";
    const DESCRIPTION: &'static str = "Close the right-hand thread pane in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        app.close_thread();
        done(Ok(Empty {}));
    }
}

/// Opens a member's profile pane on the right side of this window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenProfile {
    /// Member ID whose profile to display.
    pub member: MemberId,
}
impl_no_secret!(OpenProfile { member });

impl Action for OpenProfile {
    const NAME: &'static str = "window.open_profile";
    const DESCRIPTION: &'static str = "Open a workspace member's profile pane in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        if app.home.as_ref().is_none_or(|home| home.store.member(self.member).is_none()) {
            done(Err(ActionError::not_found("That member wasn't found in this workspace.")));
            return;
        }
        app.open_profile(self.member);
        done(Ok(Empty {}));
    }
}

/// Closes the open profile pane in this window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloseProfile {}
impl_no_secret!(CloseProfile {});

impl Action for CloseProfile {
    const NAME: &'static str = "window.close_profile";
    const DESCRIPTION: &'static str = "Close the right-hand profile pane in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        app.close_profile();
        done(Ok(Empty {}));
    }
}

/// Tab inside the Later page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LaterPageTab {
    /// Saved items.
    Saved,
    /// Reminders.
    Reminders,
    /// Scheduled messages.
    Scheduled,
    /// Unsent drafts.
    Drafts,
    /// Messages from the current member, newest first.
    Sent,
}

impl NoSecret for LaterPageTab {}

impl From<LaterPageTab> for LaterTab {
    fn from(tab: LaterPageTab) -> Self {
        match tab {
            LaterPageTab::Saved => Self::Saved,
            LaterPageTab::Reminders => Self::Reminders,
            LaterPageTab::Scheduled => Self::Scheduled,
            LaterPageTab::Drafts => Self::Drafts,
            LaterPageTab::Sent => Self::Sent,
        }
    }
}

/// Full-page workspace view that [`OpenPage`] can display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspacePage {
    /// Channel browser page.
    ChannelBrowser,
    /// People directory page.
    PeopleDirectory,
    /// Workspace file browser page.
    FileBrowser,
    /// Work lists available in the current workspace.
    Lists,
    /// Full search page, optionally pre-filled and run with `query`.
    Search {
        /// Optional search query to run immediately.
        #[serde(default)]
        query: Option<String>,
    },
    /// Personal activity with the current filters.
    Activity,
    /// Threads the current member follows.
    Threads,
    /// Later page with saved items, reminders, scheduled messages, drafts, or sent messages.
    Later {
        /// Optional tab to select on the Later page.
        #[serde(default)]
        tab: Option<LaterPageTab>,
    },
}

/// Opens one workspace page in the main panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenPage {
    /// Workspace page to show in the main panel.
    pub page: WorkspacePage,
}
impl_no_secret!(OpenPage { page });

impl Action for OpenPage {
    const NAME: &'static str = "window.open_page";
    const DESCRIPTION: &'static str = "Open Activity, Threads, Search, Channel browser, People, Files, Lists, or a Later tab such as Sent.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if app.canvases.dirty() {
            done(Err(ActionError::invalid("Save or close the canvas first.")));
            return;
        }
        app.canvases = Default::default();
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        if let Some(home) = &mut app.home {
            home.activity.close();
            home.threads_page.close();
        }
        match self.page {
            WorkspacePage::Lists => app.open_lists(super::lists::Open::default()),
            WorkspacePage::Activity => app.open_activity_page(),
            WorkspacePage::Threads => app.open_threads_page(),
            WorkspacePage::ChannelBrowser => {
                app.workspace_menu = false;
                app.inspector_over_utility = false;
                app.quick_switcher.close();
                if app.search.is_page() {
                    app.search.close();
                }
                app.directory.close();
                if app.file_browser.open {
                    app.file_browser.close();
                }
                if let Some(home) = &mut app.home {
                    home.later.open = false;
                    home.later.schedule_menu = None;
                }
                app.browser.open_page_without_focus();
                app.search_channels();
            }
            WorkspacePage::PeopleDirectory => {
                app.workspace_menu = false;
                app.inspector_over_utility = false;
                app.quick_switcher.close();
                if app.search.is_page() {
                    app.search.close();
                }
                if app.browser.is_page() {
                    app.browser.close();
                }
                if app.file_browser.open {
                    app.file_browser.close();
                }
                if let Some(home) = &mut app.home {
                    home.later.open = false;
                    home.later.schedule_menu = None;
                }
                app.directory.open = true;
                app.directory.selected = None;
            }
            WorkspacePage::FileBrowser => {
                app.workspace_menu = false;
                app.inspector_over_utility = false;
                app.quick_switcher.close();
                if app.search.is_page() {
                    app.search.close();
                }
                if app.browser.is_page() {
                    app.browser.close();
                }
                app.directory.close();
                if let Some(home) = &mut app.home {
                    home.later.open = false;
                    home.later.schedule_menu = None;
                }
                app.file_browser.open = true;
                app.file_browser.menu = None;
                app.file_browser.selected = None;
                app.dispatch_file_browser(false);
            }
            WorkspacePage::Search { query } => {
                app.workspace_menu = false;
                app.inspector_over_utility = false;
                app.quick_switcher.close();
                if app.browser.is_page() {
                    app.browser.close();
                }
                app.directory.close();
                if app.file_browser.open {
                    app.file_browser.close();
                }
                if let Some(home) = &mut app.home {
                    home.later.open = false;
                    home.later.schedule_menu = None;
                }
                app.search.mode = Some(SearchViewMode::Page);
                app.search.menu = None;
                app.search.tab = SearchTab::Messages;
                if let Some(query) = query {
                    app.search.query = TextEdit::new(query);
                    app.submit_search();
                }
            }
            WorkspacePage::Later { tab } => {
                app.open_later(tab.map(LaterTab::from));
            }
        }
        done(Ok(Empty {}));
    }
}

/// Tab inside the Channel details dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChannelDetailsTab {
    /// Channel description, topic, and leave/rename controls.
    #[default]
    About,
    /// Channel members list.
    Members,
    /// Pinned messages.
    Pins,
    /// Shared files in the channel.
    Files,
    /// Privacy, archive, notification overrides, and delete settings.
    Settings,
}

impl NoSecret for ChannelDetailsTab {}

impl From<ChannelDetailsTab> for DetailsTab {
    fn from(tab: ChannelDetailsTab) -> Self {
        match tab {
            ChannelDetailsTab::About => Self::About,
            ChannelDetailsTab::Members => Self::Members,
            ChannelDetailsTab::Pins => Self::Pins,
            ChannelDetailsTab::Files => Self::Files,
            ChannelDetailsTab::Settings => Self::Settings,
        }
    }
}

/// Opens the Channel details dialog for `channel` on `tab`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenChannelDetails {
    /// Joined channel ID to inspect.
    pub channel: ChannelId,
    /// Tab to open inside the details dialog (defaults to `about`).
    #[serde(default)]
    pub tab: ChannelDetailsTab,
}
impl_no_secret!(OpenChannelDetails { channel, tab });

impl Action for OpenChannelDetails {
    const NAME: &'static str = "window.open_channel_details";
    const DESCRIPTION: &'static str = "Open the Channel details dialog for a specific channel.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        if app.home.as_ref().is_none_or(|home| home.store.channel(self.channel).is_none()) {
            done(Err(ActionError::not_found("That channel wasn't found in this workspace.")));
            return;
        }
        app.open_channel_details_for(self.channel, self.tab.into());
        done(Ok(Empty {}));
    }
}

/// Opens or closes the Preferences dialog in this window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenPreferences {
    /// Preferences section to open, or `None` to close Preferences.
    #[serde(default)]
    pub section: Option<PreferencesSection>,
}
impl_no_secret!(OpenPreferences { section });

impl Action for OpenPreferences {
    const NAME: &'static str = "window.open_preferences";
    const DESCRIPTION: &'static str = "Open Preferences at a specific section, or close it when section is omitted.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        match self.section {
            Some(section) => app.open_preferences(section),
            None => app.close_preferences(),
        }
        done(Ok(Empty {}));
    }
}

/// Shows, hides, or toggles the channel sidebar in this window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ToggleSidebar {
    /// Explicit target state (`true` = open, `false` = closed), or `None` to toggle.
    #[serde(default)]
    pub open: Option<bool>,
}
impl_no_secret!(ToggleSidebar { open });

impl Action for ToggleSidebar {
    const NAME: &'static str = "window.toggle_sidebar";
    const DESCRIPTION: &'static str = "Show, hide, or toggle the channel sidebar in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        match self.open {
            Some(open) => app.sidebar.set_open(open),
            None => app.sidebar.toggle(),
        }
        app.changed();
        done(Ok(Empty {}));
    }
}

/// Moves to the next or previous channel (or unread channel) in sidebar order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StepChannel {
    /// `true` for next channel, `false` for previous channel.
    pub forward: bool,
    /// When `true`, skips read and muted channels.
    #[serde(default)]
    pub unread_only: bool,
}
impl_no_secret!(StepChannel { forward, unread_only });

impl Action for StepChannel {
    const NAME: &'static str = "window.step_channel";
    const DESCRIPTION: &'static str = "Move to the next or previous channel (or unread channel) in sidebar order.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        app.step_channel(self.forward, self.unread_only);
        done(Ok(Empty {}));
    }
}

/// Toggles or sets the sidebar's "Unread only" filter in this window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ToggleUnreadOnly {
    /// Explicit target state, or `None` to toggle.
    #[serde(default)]
    pub unread_only: Option<bool>,
}
impl_no_secret!(ToggleUnreadOnly { unread_only });

impl Action for ToggleUnreadOnly {
    const NAME: &'static str = "window.toggle_unread_only";
    const DESCRIPTION: &'static str = "Turn the sidebar unread-only filter on, off, or toggle it.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        match self.unread_only {
            Some(on) => {
                if let Some(home) = &mut app.home {
                    home.sidebar.unread_only = on;
                    home.sidebar.menu = None;
                }
            }
            None => app.toggle_unread_only(),
        }
        done(Ok(Empty {}));
    }
}

/// Jumps this window to a specific message by ID, opening its channel and thread and highlighting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenMessageLink {
    /// Channel holding the target message.
    pub channel: ChannelId,
    /// Target message ID to scroll to and highlight.
    pub message: MessageId,
    /// Optional thread root if the target message is a reply.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Optional workspace event sequence for loading older history around the message.
    #[serde(default)]
    pub seq: Option<EventSeq>,
}
impl_no_secret!(OpenMessageLink { channel, message, thread, seq });

impl Action for OpenMessageLink {
    const NAME: &'static str = "window.open_message_link";
    const DESCRIPTION: &'static str = "Jump this window to a specific message and highlight it.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let joined = app.home.as_ref().is_some_and(|home| home.store.channel(self.channel).is_some());
        let previewing = app.home.as_ref().is_some_and(|home| home.previewing.as_ref().is_some_and(|ch| ch.id == self.channel));
        if !joined && !previewing {
            done(Err(ActionError::not_found("Join that channel first to open the linked message.")));
            return;
        }
        let link = MessageLink { workspace, channel: self.channel, message: self.message, thread: self.thread, seq: self.seq };
        app.open_message_link_opt(link, None);
        done(Ok(Empty {}));
    }
}
