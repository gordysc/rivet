//! Actions for followed threads and reading thread replies.

use rivet_core::message::{Anchor, History, HistoryOutput, MAX_PAGE};
use rivet_core::thread::{Follow, Get, GetOutput, List, ListOutput, MarkRead, ThreadState, Unfollow};
use rivet_core::{ChannelId, EventSeq, MessageId};
use serde::{Deserialize, Serialize};

use crate::actions::messages::dispatch_history;
use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;

/// Default page size when [`GetThreadMessages::limit`] is omitted.
const DEFAULT_THREAD_PAGE: u16 = 60;

/// Lists threads followed by the signed-in member via `threads.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListThreads {
    /// Pagination cursor from a previous [`ListOutput::next`].
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum threads to return, clamped by the server to `1..=50`.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(ListThreads { cursor, limit });

impl Action for ListThreads {
    const NAME: &'static str = "threads.list";
    const DESCRIPTION: &'static str = "List followed threads with their latest replies and unread counts.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let req = List { cursor: self.cursor, limit: self.limit };
        let req_for_store = req.clone();
        call_workspace_api(
            app,
            req,
            move |app, answer| {
                let output = answer.map_err(ActionError::from)?;
                if let Some(home) = &mut app.home {
                    let _ = home.store.add_threads_page(req_for_store, output.clone());
                }
                Ok(output)
            },
            done,
        );
    }
}

/// Reads one followed thread's preview and unread state via `threads.get`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetThread {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message that started the thread.
    pub thread: MessageId,
}
impl_no_secret!(GetThread { channel, thread });

impl Action for GetThread {
    const NAME: &'static str = "threads.get";
    const DESCRIPTION: &'static str = "Read one followed thread's summary and unread state.";
    const EFFECT: Effect = Effect::Read;
    type Output = GetOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let (channel, thread) = (self.channel, self.thread);
        call_workspace_api(
            app,
            Get { channel, thread },
            move |app, answer| {
                let output = answer.map_err(ActionError::from)?;
                if let Some(home) = &mut app.home {
                    let _ = home.store.add_thread(channel, thread, output.clone());
                }
                Ok(output)
            },
            done,
        );
    }
}

/// Fetches a page of messages in a specific thread via `messages.history`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetThreadMessages {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message that started the thread.
    pub thread: MessageId,
    /// Where to anchor the page (defaults to [`Anchor::Latest`]).
    #[serde(default = "default_latest")]
    pub from: Anchor,
    /// Maximum replies to return, clamped to `1..=MAX_PAGE`.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(GetThreadMessages { channel, thread, from, limit });

/// Default `Anchor::Latest` helper for serde deserialization.
const fn default_latest() -> Anchor {
    Anchor::Latest
}

impl Action for GetThreadMessages {
    const NAME: &'static str = "threads.messages";
    const DESCRIPTION: &'static str = "Fetch a page of replies in a thread.";
    const EFFECT: Effect = Effect::Read;
    type Output = HistoryOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let limit = self.limit.unwrap_or(DEFAULT_THREAD_PAGE).clamp(1, MAX_PAGE);
        let req = History { channel: self.channel, thread: Some(self.thread), from: self.from, limit };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_history(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map(|(page, _)| page).map_err(ActionError::from));
        });
    }
}

/// Follows a thread so new replies notify the signed-in member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FollowThread {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message that started the thread.
    pub thread: MessageId,
}
impl_no_secret!(FollowThread { channel, thread });

impl Action for FollowThread {
    const NAME: &'static str = "threads.follow";
    const DESCRIPTION: &'static str = "Follow a thread to receive updates on new replies.";
    const EFFECT: Effect = Effect::Write;
    type Output = ThreadState;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(app, Follow { channel: self.channel, thread: self.thread }, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Stops following a thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnfollowThread {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message that started the thread.
    pub thread: MessageId,
}
impl_no_secret!(UnfollowThread { channel, thread });

impl Action for UnfollowThread {
    const NAME: &'static str = "threads.unfollow";
    const DESCRIPTION: &'static str = "Stop following a thread.";
    const EFFECT: Effect = Effect::Write;
    type Output = ThreadState;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(
            app,
            Unfollow { channel: self.channel, thread: self.thread },
            |_, answer| answer.map_err(ActionError::from),
            done,
        );
    }
}

/// Marks a thread read up to `seq` via `threads.markRead`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkThreadRead {
    /// Channel holding the thread.
    pub channel: ChannelId,
    /// Root message that started the thread.
    pub thread: MessageId,
    /// Event sequence of the newest reply read.
    pub seq: EventSeq,
}
impl_no_secret!(MarkThreadRead { channel, thread, seq });

impl Action for MarkThreadRead {
    const NAME: &'static str = "threads.mark_read";
    const DESCRIPTION: &'static str = "Mark a thread read up to a given event sequence.";
    const EFFECT: Effect = Effect::Write;
    type Output = ThreadState;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(
            app,
            MarkRead { channel: self.channel, thread: self.thread, seq: self.seq },
            |_, answer| answer.map_err(ActionError::from),
            done,
        );
    }
}
