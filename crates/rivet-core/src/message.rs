//! Messages, threads and reactions.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::blocks::Block;
use crate::commands::EphemeralMessage;
use crate::file::File;
use crate::links::{LinkPreview, MessageExpansion};
use crate::{ChannelId, Empty, EventSeq, FileId, MemberId, MessageId, method};

/// The longest message, in characters. Anything longer belongs in a file.
pub const MAX_TEXT: usize = 12_000;

/// Something said in a channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Its ID.
    pub id: MessageId,
    /// Where it was posted.
    pub channel: ChannelId,
    /// Its place in the channel: later messages have larger ones.
    pub seq: EventSeq,
    /// Who posted it.
    pub author: MemberId,
    /// What it says, in the form [`markup`](crate::markup) reads. Empty once deleted.
    pub text: String,
    /// Interactive blocks attached by an app, in display order. Empty once deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// Whether it was written or records something that happened.
    pub kind: MessageKind,
    /// The message that began the thread this is a reply in.
    pub thread: Option<MessageId>,
    /// A reply that also shows in the channel.
    pub broadcast: bool,
    /// Replies to this message. `None` when there are none.
    pub replies: Option<ThreadSummary>,
    /// Emoji people added, in the order each was first used.
    pub reactions: Vec<Reaction>,
    /// Files shared with this message, in the order they were attached.
    #[serde(default)]
    pub files: Vec<File>,
    /// External link previews attached to this message, in the order their URLs appear.
    #[serde(default)]
    pub previews: Vec<LinkPreview>,
    /// Snapshot of another message forwarded by this one, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<Box<Forwarded>>,
    /// When it was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When it was last edited, if it was.
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub edited_at: Option<Timestamp>,
    /// It was deleted, and remains only to hold its thread together.
    pub deleted: bool,
}

/// Why a message is there.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum MessageKind {
    /// Someone wrote it.
    #[default]
    Text,
    /// Someone sent an action message using `/me`.
    Action,
    /// The author joined the channel.
    Joined,
    /// The author left the channel.
    Left,
    /// The author did something to the channel, which the text describes.
    Notice,
}

impl MessageKind {
    /// Reports whether this kind is a user- or bot-authored message ([`Self::Text`] or
    /// [`Self::Action`]) rather than a system channel notice.
    #[must_use]
    pub const fn is_user(self) -> bool {
        matches!(self, Self::Text | Self::Action)
    }
}

/// Which message kind a caller may post with [`Post`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PostKind {
    /// A standard chat message.
    #[default]
    Text,
    /// An action message created by `/me`.
    Action,
}

impl From<PostKind> for MessageKind {
    fn from(kind: PostKind) -> Self {
        match kind {
            PostKind::Text => Self::Text,
            PostKind::Action => Self::Action,
        }
    }
}

/// What a thread's first message shows about its replies.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    /// How many replies there are, leaving out deleted ones.
    pub count: i64,
    /// The newest reply's position.
    pub last_seq: EventSeq,
    /// When the newest reply was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub last_at: Timestamp,
    /// A few of the people who replied, the latest first.
    pub members: Vec<MemberId>,
}

/// One emoji on a message.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    /// The emoji's short name, such as `thumbs_up`, without colons.
    pub emoji: String,
    /// Who reacted, in the order they did.
    pub members: Vec<MemberId>,
}

/// A snapshot of another message forwarded into this one.
///
/// Forwarding copies the original author, timestamp, text and file attachments at the moment of
/// forwarding. Later edits or deletions of the original message do not change this copy, except
/// that deleting a file removes it everywhere. Only the source channel's ID is stored — never its
/// name or kind — so readers who cannot access that channel never learn about it; clients display
/// the channel name locally when they know the channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forwarded {
    /// The original message's ID.
    pub message: MessageId,
    /// The channel the original message came from.
    pub channel: ChannelId,
    /// Who wrote the original message.
    pub author: MemberId,
    /// When the original message was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// The original message's text at the moment it was forwarded.
    pub text: String,
    /// The original message's interactive blocks at the moment it was forwarded, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// Files from the original message that are still present, in their original order.
    #[serde(default)]
    pub files: Vec<File>,
}

/// Posts a message, as the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Post {
    /// Where to post it. The caller must be in it.
    pub channel: ChannelId,
    /// What to say, in [`markup`](crate::markup). Up to [`MAX_TEXT`] characters.
    pub text: String,
    /// The message to reply to, in its thread.
    pub thread: Option<MessageId>,
    /// Show a reply in the channel as well as its thread.
    pub broadcast: bool,
    /// Made by the client for each message it sends. Sending the same one again, after a lost
    /// answer, returns the message that was already posted.
    pub nonce: Uuid,
    /// Uploaded files to share with this message, at most [`MAX_PER_MESSAGE`](crate::file::MAX_PER_MESSAGE).
    #[serde(default)]
    pub files: Vec<FileId>,
    /// Whether this is a regular message or a `/me` action message.
    #[serde(default)]
    pub kind: PostKind,
    /// Interactive blocks attached to this message. Allowed for workspace apps only.
    #[serde(default)]
    pub blocks: Vec<Block>,
}
method!(Post, "messages.post", bot: MessagesWrite => Message);

/// Posts an ephemeral message visible only to one member. Apps with `messages:write` only.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PostEphemeral {
    /// Channel where the ephemeral message appears. The bot must be able to write in it.
    pub channel: ChannelId,
    /// The single member who will see the ephemeral message (must be able to read `channel`).
    pub recipient: MemberId,
    /// Optional thread root in `channel`.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Message text in Rivet `mrkdwn` (optional when `blocks` is non-empty).
    #[serde(default)]
    pub text: String,
    /// Optional interactive blocks accompanying `text`.
    #[serde(default)]
    pub blocks: Vec<Block>,
}
method!(PostEphemeral, "messages.postEphemeral", bot: MessagesWrite => EphemeralMessage);

/// Forwards a message the caller may read into another channel, direct message or thread, with
/// optional text from the caller.
///
/// Forwarding captures a snapshot of the original message at that moment; later edits or deletions
/// of the original do not change the forwarded copy. Forwarding a forwarded message forwards its
/// innermost original together with the caller's new text. Mentions inside the forwarded text
/// notify nobody and add no unread mentions; mentions in `text` work like [`Post`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Forward {
    /// The message to forward.
    pub message: MessageId,
    /// Where to post the forwarded message. The caller must be in it and it must not be archived.
    pub channel: ChannelId,
    /// Optional thread root in `channel` to reply in.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Show a thread reply in `channel` as well as its thread.
    #[serde(default)]
    pub broadcast: bool,
    /// Optional text from the caller, in [`markup`](crate::markup). Up to [`MAX_TEXT`] characters.
    #[serde(default)]
    pub text: String,
    /// Client deduplication key, same as [`Post::nonce`].
    pub nonce: Uuid,
}
method!(Forward, "messages.forward", bot: MessagesWrite => Message);

/// Changes what one of the caller's messages says.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edit {
    /// The message to change.
    pub message: MessageId,
    /// What it should say instead.
    pub text: String,
    /// Replacement blocks for app messages. Omit (`None`) to keep existing blocks unchanged, or
    /// pass an empty list to remove blocks.
    #[serde(default)]
    pub blocks: Option<Vec<Block>>,
}
method!(Edit, "messages.edit", bot: MessagesWrite => Message);

/// Deletes a message: the caller's own, or anyone's for an admin.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The message to delete.
    pub message: MessageId,
}
method!(Delete, "messages.delete", bot: MessagesWrite => Empty);

/// Adds the caller's reaction, or takes it back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct React {
    /// The message to react to.
    pub message: MessageId,
    /// The emoji's short name, without colons.
    pub emoji: String,
    /// Whether the reaction should be there afterwards.
    pub on: bool,
}
method!(React, "messages.react", bot: ReactionsWrite => Empty);

/// A page of a channel's messages, or of a thread's replies, oldest first.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct History {
    /// The channel to read.
    pub channel: ChannelId,
    /// Read this thread, its first message included, instead of the channel.
    pub thread: Option<MessageId>,
    /// Where the page starts.
    pub from: Anchor,
    /// Up to [`MAX_PAGE`].
    pub limit: u16,
}
method!(History, "messages.history", bot: MessagesRead => HistoryOutput);

/// The most messages one page holds.
pub const MAX_PAGE: u16 = 200;

/// Where a page of history starts.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    /// The newest messages.
    #[default]
    Latest,
    /// Messages before this one.
    Before(EventSeq),
    /// Messages after this one.
    After(EventSeq),
    /// Messages on both sides of this one, and it too: for a link to a message.
    Around(EventSeq),
}

/// A page of messages.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryOutput {
    /// The messages, oldest first.
    pub messages: Vec<Message>,
    /// There are older ones than these.
    pub more_before: bool,
    /// There are newer ones than these.
    pub more_after: bool,
    /// A position in the workspace's event log that this page is at least as new as.
    ///
    /// Read before the messages are fetched, so the page may already reflect events newer than
    /// `seq`, but never misses any event at or before `seq`.
    pub seq: EventSeq,
    /// Same-workspace message links found in [`messages`](Self::messages) that the caller may
    /// read now. Decided per reader on read and never stored in events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expansions: Vec<MessageExpansion>,
}
