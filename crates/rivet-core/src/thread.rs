//! Followed threads and their read state.

use serde::{Deserialize, Serialize};

use crate::channel::Channel;
use crate::message::Message;
use crate::{ChannelId, EventSeq, MessageId, method};

/// Default number of threads returned by one `threads.list` page.
pub const DEFAULT_PAGE: u16 = 20;

/// Maximum number of threads returned by one `threads.list` page.
pub const MAX_PAGE: u16 = 50;

/// Maximum number of recent replies included with each entry in `threads.list`.
pub const PREVIEW_REPLIES: usize = 3;

/// One member's subscription and read state for a thread.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadState {
    /// Whether the member follows this thread.
    pub following: bool,
    /// Everything in the thread up to this position has been read.
    pub last_read: EventSeq,
    /// Unread non-deleted replies by others after `last_read`. Zero when not following.
    pub unread: i64,
    /// Whether an unread reply mentions the member. False when not following.
    pub has_mention: bool,
}

/// Lightweight per-thread state sent in `workspaces.boot` so clients track unread counts from
/// live channel events before loading `threads.list`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowedThread {
    /// The channel that holds the thread.
    pub channel: ChannelId,
    /// The thread's root message.
    pub thread: MessageId,
    /// The caller's read position in this thread.
    pub last_read: EventSeq,
    /// Unread non-deleted replies by others after `last_read`.
    pub unread: i64,
    /// Whether an unread reply mentions the caller.
    pub has_mention: bool,
}

/// One followed thread in a member's thread list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadEntry {
    /// The channel that holds the thread.
    pub channel: Channel,
    /// The message that started the thread. Remains present if deleted while replies exist.
    pub root: Message,
    /// Up to [`PREVIEW_REPLIES`] of the newest non-deleted replies, oldest first.
    pub replies: Vec<Message>,
    /// The caller's read position in this thread.
    pub last_read: EventSeq,
    /// Unread non-deleted replies by others after `last_read`.
    pub unread: i64,
    /// Whether an unread reply mentions the caller.
    pub has_mention: bool,
}

/// Lists threads the caller follows, newest reply first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Cursor from the previous page. Omit to read from the newest thread.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Page size, clamped to `1..=MAX_PAGE`. Defaults to [`DEFAULT_PAGE`].
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(List, "threads.list", bot: MessagesRead => ListOutput);

/// A page of followed threads.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Followed threads with at least one non-deleted reply, newest reply first.
    pub threads: Vec<ThreadEntry>,
    /// Pass as [`List::cursor`] for the next page. `None` at the end.
    pub next: Option<String>,
    /// Total followed threads with unread replies across readable channels at `seq`.
    #[serde(default)]
    pub unread_threads: i64,
    /// A position in the workspace's event log that this page is at least as new as.
    ///
    /// Read before the threads are fetched, so the page may already reflect events newer than
    /// `seq`, but never misses any event at or before `seq`.
    pub seq: EventSeq,
}

/// Loads one followed thread's preview and unread state, checked against current channel access.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Get {
    /// The channel that holds the thread.
    pub channel: ChannelId,
    /// The thread's root message.
    pub thread: MessageId,
}
method!(Get, "threads.get", bot: MessagesRead => GetOutput);

/// One thread's preview, or `None` when the caller does not follow it or all replies were deleted.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetOutput {
    /// The thread entry if followed and holding at least one non-deleted reply.
    pub thread: Option<ThreadEntry>,
    /// Total followed threads with unread replies across readable channels at `seq`.
    #[serde(default)]
    pub unread_threads: i64,
    /// A position in the workspace's event log that this answer is at least as new as.
    pub seq: EventSeq,
}

/// Moves the caller's read position in a thread forward, never backwards.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarkRead {
    /// The channel that holds the thread.
    pub channel: ChannelId,
    /// The thread's root message.
    pub thread: MessageId,
    /// The newest reply the caller has read.
    pub seq: EventSeq,
}
method!(MarkRead, "threads.markRead" => ThreadState);

/// Follows a thread in a channel the caller may read.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Follow {
    /// The channel that holds the thread.
    pub channel: ChannelId,
    /// The thread's root message.
    pub thread: MessageId,
}
method!(Follow, "threads.follow" => ThreadState);

/// Stops following a thread. Replies by others will not follow it again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unfollow {
    /// The channel that holds the thread.
    pub channel: ChannelId,
    /// The thread's root message.
    pub thread: MessageId,
}
method!(Unfollow, "threads.unfollow" => ThreadState);
