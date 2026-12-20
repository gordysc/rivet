//! Read the window and wait for live posts without moving the person's read position.

use std::collections::VecDeque;
use std::time::Duration;

use rivet_core::{AccountId, ChannelId, Event, EventSeq, MemberId, MessageId, WorkspaceId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::{Action, ActionError, Completion, Effect, no_secret::impl_no_secret};
use crate::app::{App, Connection};
use crate::mcp::visible;

/// Returns the current account and view, including the workspace chooser.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct Location {}
impl_no_secret!(Location {});

/// Which transcript pane holds the selected message in [`Position`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SelectionPane {
    /// The main conversation transcript.
    Main,
    /// The right-hand thread pane.
    Thread,
}

/// Identity and position without credentials or composer contents.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct Position {
    /// Signed-in account ID.
    pub account: AccountId,
    /// Account holder's name.
    pub name: String,
    /// Current workspace, absent at the chooser. Use workspaces.list for other memberships.
    pub workspace: Option<WorkspaceId>,
    /// Workspace title for the person.
    pub workspace_name: Option<String>,
    /// Conversation in the main pane.
    pub channel: Option<ChannelId>,
    /// Conversation that holds the open thread pane, absent when no visible thread is open.
    pub thread_channel: Option<ChannelId>,
    /// Root of the open thread in `thread_channel`.
    pub thread: Option<MessageId>,
    /// Keyboard selection in the pane named by `selected_pane`.
    pub selected: Option<MessageId>,
    /// Which pane holds `selected`, absent when no message is selected.
    pub selected_pane: Option<SelectionPane>,
    /// One of online, connecting, offline or closed.
    pub connection: String,
}
impl_no_secret!(Position {
    account,
    name,
    workspace,
    workspace_name,
    channel,
    thread_channel,
    thread,
    selected,
    selected_pane,
    connection
});

impl Action for Location {
    const NAME: &'static str = "window.location";
    const DESCRIPTION: &'static str = "Read the account, open conversation, selection and connection. Use workspaces.list for memberships.";
    const EFFECT: Effect = Effect::Read;
    type Output = Position;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Position, ActionError>) + Send + 'static) {
        let Some(account) = &app.account else { return done(Err(ActionError::signed_out())) };
        let home = app.home.as_ref();
        // A thread can stay open alongside another conversation. Check its own destination so a
        // hidden conversation never appears in thread fields or selection.
        let pane = home.and_then(|h| {
            let thread = h.thread.as_ref()?;
            let place = thread.place()?;
            let root = place.thread?;
            visible(app, Some(h.store.workspace().id), Some(place.channel)).then_some((thread, place.channel, root))
        });
        let channel = home.and_then(|h| h.channel()).map(|c| c.id);
        let (selected, selected_pane) = if let Some(id) = pane.and_then(|(p, _, _)| p.selected()) {
            (Some(id), Some(SelectionPane::Thread))
        } else if channel.is_some()
            && let Some(id) = home.and_then(|h| h.transcript.selected())
        {
            (Some(id), Some(SelectionPane::Main))
        } else {
            (None, None)
        };
        let connection = match home.map(|h| h.connection) {
            None => "closed",
            Some(Connection::Connecting) => "connecting",
            Some(Connection::Online) => "online",
            Some(Connection::Offline) => "offline",
        };
        done(Ok(Position {
            account: account.id,
            name: account.name.clone(),
            workspace_name: home.map(|h| h.store.workspace().name.clone()),
            workspace: home.map(|h| h.store.workspace().id),
            channel,
            thread_channel: pane.map(|(_, ch, _)| ch),
            thread: pane.map(|(_, _, root)| root),
            selected,
            selected_pane,
            connection: connection.into(),
        }));
    }
}

/// Filters posts that arrive in the open workspace.
#[derive(Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForNews {
    /// Require this workspace to still be open.
    pub workspace: Option<WorkspaceId>,
    /// Restrict posts to one joined channel.
    pub channel: Option<ChannelId>,
    /// Restrict posts to replies under this root. Supply its channel too.
    pub thread: Option<MessageId>,
    /// Only posts that mention the signed-in person.
    #[serde(default)]
    pub mentions: bool,
    /// Only replies to threads, including replies that also mention the person.
    #[serde(default)]
    pub replies: bool,
    /// Wait up to 50 seconds. Zero reads the latest matching live post immediately.
    #[schemars(range(max = 50))]
    pub seconds: Option<u8>,
}
impl_no_secret!(WaitForNews { workspace, channel, thread, mentions, replies, seconds });

/// A pointer to a new message. Fetch the text with messages.history.
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Post {
    /// Where the message arrived.
    pub channel: ChannelId,
    /// ID of the new message.
    pub message: MessageId,
    /// Thread root for a reply.
    pub thread: Option<MessageId>,
    /// Sender in this workspace.
    pub author: MemberId,
    /// Position for a history request.
    pub seq: EventSeq,
    /// Whether this mentions the signed-in person.
    pub mention: bool,
}
impl_no_secret!(Post { channel, message, thread, author, seq, mention });

/// An empty post means the time ran out or no matching post is in recent history.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct Update {
    /// Workspace at registration.
    pub workspace: WorkspaceId,
    /// Only metadata leaves the notification path.
    pub post: Option<Post>,
}
impl_no_secret!(Update { workspace, post });

/// A completed or cancelled wait must not wake the window again at its old deadline.
struct Deadline(Option<tokio::task::AbortHandle>);

impl Drop for Deadline {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// A single pending tool call, owned by the current workspace.
struct Waiting {
    /// Action tracker key, also used by the deadline.
    id: u64,
    /// Dropping this guard stops the timer even on a disconnect.
    _deadline: Deadline,
    /// Conditions for the next post.
    filter: WaitForNews,
    /// Shared with cancellation and sign-out.
    done: Completion<Update>,
}

/// One subscription stream. A full queue ends the subscription.
#[derive(Clone)]
pub(crate) struct Subscription {
    /// Validated URI filters in wire order.
    pub(crate) filters: Vec<WaitForNews>,
    /// Only indices cross to the protocol task.
    pub(crate) changes: mpsc::Sender<usize>,
}

/// Live state belongs to one opening of one workspace.
#[derive(Default)]
pub(crate) struct News {
    /// At most 64 pointers, never message bodies.
    recent: VecDeque<Post>,
    /// Outstanding calls, limited by the window queue.
    waits: Vec<Waiting>,
    /// At most 64 streams across the whole app.
    streams: Vec<(Subscription, crate::mcp::StreamAccess)>,
}

impl WaitForNews {
    /// Requires current membership even for a URI supplied by the client.
    fn available(&self, app: &App) -> bool {
        let Some(home) = &app.home else { return false };
        let workspace = home.store.workspace().id;
        self.workspace.is_none_or(|id| id == workspace)
            && (self.thread.is_none() || self.channel.is_some())
            && self.channel.is_none_or(|id| home.store.channel(id).is_some())
            && visible(app, Some(workspace), self.channel)
    }

    /// Checks the post's own channel even for workspace-wide subscriptions.
    fn matches(&self, app: &App, post: &Post) -> bool {
        self.channel.is_none_or(|id| id == post.channel)
            && self.thread.is_none_or(|id| Some(id) == post.thread)
            && (!self.mentions || post.mention)
            && (!self.replies || post.thread.is_some())
            && app
                .home
                .as_ref()
                .is_some_and(|h| h.store.channel(post.channel).is_some() && visible(app, Some(h.store.workspace().id), Some(post.channel)))
    }
}

impl Action for WaitForNews {
    const NAME: &'static str = "news.wait";
    const DESCRIPTION: &'static str =
        "Wait for the next post, thread reply or mention. A null post means timeout. Zero seconds reads recent news.";
    const EFFECT: Effect = Effect::Read;
    type Output = Update;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Update, ActionError>) + Send + 'static) {
        let Ok(workspace) = super::require_workspace(app) else { return done(Err(ActionError::no_workspace())) };
        let seconds = self.seconds.unwrap_or(30);
        if seconds > 50 || !self.available(app) {
            return done(Err(ActionError::invalid("Check the workspace, channel and time limit.")));
        }
        if seconds == 0 {
            let post = app.home.as_ref().and_then(|h| h.news.recent.iter().rev().find(|p| self.matches(app, p))).cloned();
            return done(Ok(Update { workspace, post }));
        }
        let Some(home) = &mut app.home else { return done(Err(ActionError::no_workspace())) };
        home.news.waits.retain(|w| !w.done.is_resolved());
        if home.news.waits.len() >= 16 {
            return done(Err(ActionError::io("Too many waits. Try again later.")));
        }
        let (id, done) = app.actions.register(Some(workspace), done);
        let timer = app.backend.timer(Duration::from_secs(seconds.into()), false, move |app| {
            let Some(home) = &mut app.home else { return };
            if let Some(index) = home.news.waits.iter().position(|w| w.id == id) {
                let wait = home.news.waits.swap_remove(index);
                app.actions.finish(id);
                wait.done.resolve(Ok(Update { workspace, post: None }));
            }
        });
        home.news.waits.push(Waiting { id, filter: self, done, _deadline: Deadline(timer) });
    }
}

/// Drops the timer immediately after the tracker cancels the completion.
pub(crate) fn cancel(app: &mut App, id: u64) {
    if let Some(home) = &mut app.home {
        home.news.waits.retain(|wait| wait.id != id);
    }
}

/// Cancels timers by removing their tracker keys before dropping a workspace or its streams.
pub(crate) fn close(app: &mut App) {
    if let Some(home) = &mut app.home {
        for wait in std::mem::take(&mut home.news).waits {
            app.actions.fail_one(wait.id, ActionError::workspace_changed());
        }
    }
}

/// Installs all filters together before the protocol acknowledges the request.
///
/// # Errors
/// Refuses inaccessible channels and excess streams.
pub(crate) fn subscribe(app: &mut App, stream: Subscription, access: crate::mcp::StreamAccess) -> Result<(), ActionError> {
    if !access.current(app) || !stream.filters.iter().all(|filter| filter.available(app)) {
        return Err(ActionError::no_workspace());
    }
    let home = app.home.as_mut().ok_or_else(ActionError::no_workspace)?;
    home.news.streams.retain(|(s, _)| !s.changes.is_closed());
    if home.news.streams.len() >= 64 {
        return Err(ActionError::io("Too many subscriptions. Try again later."));
    }
    home.news.streams.push((stream, access));
    Ok(())
}

/// Checks access after the store applies each event, including removals.
pub(crate) fn publish(app: &mut App, event: &Event) {
    let Some(home) = &mut app.home else { return };
    if !app.preferences.mcp && home.news.waits.is_empty() && home.news.streams.is_empty() {
        return;
    }
    let workspace = home.store.workspace().id;
    let me = home.store.me().id;
    // Temporarily take ownership so permission checks can borrow the entire window.
    let mut news = std::mem::take(&mut home.news);
    let post = match event {
        Event::MessagePosted { message, mentions, .. }
            if !message.deleted
                && message.kind == rivet_core::message::MessageKind::Text
                && home.store.channel(message.channel).is_some() =>
        {
            Some(Post {
                channel: message.channel,
                message: message.id,
                thread: message.thread,
                author: message.author,
                seq: message.seq,
                mention: mentions.includes(me),
            })
        }
        _ => None,
    };
    news.recent.retain(|p| {
        home.store.channel(p.channel).is_some()
            && match event {
                Event::MessageUpdated { message } => !message.deleted || message.id != p.message,
                Event::MessagesPurged { messages, .. } => !messages.contains(&p.message),
                _ => true,
            }
    });
    if let Some(post) = &post
        && app.preferences.mcp
        && visible(app, Some(workspace), Some(post.channel))
    {
        if news.recent.len() == 64 {
            news.recent.pop_front();
        }
        news.recent.push_back(post.clone());
    }
    news.streams.retain(|(s, access)| {
        access.current(app)
            && !s.changes.is_closed()
            // Validate the whole subscription before sending any part of the event.
            && s.filters.iter().all(|filter| filter.available(app))
            && s.filters.iter().enumerate().all(|(index, f)| {
                !post.as_ref().is_some_and(|p| f.matches(app, p)) || s.changes.try_send(index).is_ok()
            })
    });
    for wait in std::mem::take(&mut news.waits) {
        if wait.done.is_resolved() {
            continue;
        }
        if !wait.filter.available(app) {
            app.actions.fail_one(wait.id, ActionError::workspace_changed());
        } else if post.as_ref().is_some_and(|p| wait.filter.matches(app, p)) {
            app.actions.finish(wait.id);
            wait.done.resolve(Ok(Update { workspace, post: post.clone() }));
        } else {
            news.waits.push(wait);
        }
    }
    if let Some(home) = &mut app.home {
        home.news = news;
    }
}
