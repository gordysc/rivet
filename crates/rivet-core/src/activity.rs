//! Personal activity feed: mentions, followed-thread replies, reactions, and channel invitations.
//!
//! Every item carries only what the calling member may read right now. Items are ordered newest
//! first by workspace [`EventSeq`] and paged with opaque cursors.

use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::channel::Channel;
use crate::message::Reaction;
use crate::{EventSeq, GroupId, MemberId, MessageId, method};

/// Default number of activity items returned by one `activity.list` page.
pub const DEFAULT_PAGE: u16 = 20;

/// Maximum number of activity items returned by one `activity.list` page.
pub const MAX_PAGE: u16 = 50;

/// Maximum Unicode scalar values included in [`ActivityItem::excerpt`].
pub const MAX_EXCERPT_CHARS: usize = 200;

/// Maximum unread activity count returned by the server; higher totals stop at this cap.
pub const MAX_UNREAD_COUNT: i64 = 1_000;

/// Category of one entry in a member's activity feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ActivityKind {
    /// A direct `@name` mention, a mention of one of the member's user groups, or `@here`/`@channel`.
    Mention,
    /// A reply in a thread that the member follows.
    ThreadReply,
    /// One or more reactions by other members to a message the member authored.
    Reaction,
    /// Someone invited the member to a channel.
    ChannelInvite,
}

impl ActivityKind {
    /// Canonical wire and database name for this activity kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mention => "mention",
            Self::ThreadReply => "thread_reply",
            Self::Reaction => "reaction",
            Self::ChannelInvite => "channel_invite",
        }
    }
}

impl fmt::Display for ActivityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unknown [`ActivityKind`] string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseActivityKindError;

impl fmt::Display for ParseActivityKindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown activity kind")
    }
}

impl std::error::Error for ParseActivityKindError {}

impl FromStr for ActivityKind {
    type Err = ParseActivityKindError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "mention" => Ok(Self::Mention),
            "thread_reply" => Ok(Self::ThreadReply),
            "reaction" => Ok(Self::Reaction),
            "channel_invite" => Ok(Self::ChannelInvite),
            _ => Err(ParseActivityKindError),
        }
    }
}

/// Filter applied by `activity.list`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivityFilter {
    /// Every activity kind: mentions, followed-thread replies, reactions, and channel invitations.
    #[default]
    All,
    /// Only mentions (direct, user group, `@here`, `@channel`, `@everyone`).
    Mentions,
    /// Only replies in threads the member follows (including replies that also mention them).
    Threads,
    /// Only reactions to messages the member authored.
    Reactions,
}

/// How a [`ActivityKind::Mention`] item called for the reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MentionKind {
    /// The message mentioned the reader directly (`<@member_id>`).
    Direct,
    /// The message mentioned one of the reader's user groups (`<!subteam^group_id>`).
    Group {
        /// The matched group ID, when identified.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<GroupId>,
    },
    /// The message used `@here`.
    Here,
    /// The message used `@channel`.
    Channel,
    /// The message used `@everyone`.
    Everyone,
}

/// Stable identifier for one activity item belonging to a member.
///
/// Every item in a member's feed is uniquely identified by its [`ActivityKind`] and target
/// [`MessageId`]: reactions to one message are grouped into a single [`ActivityKind::Reaction`]
/// item, and channel invitations point to their invite notice message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ActivityItemRef {
    /// Category of the item.
    pub kind: ActivityKind,
    /// Message associated with the item.
    pub message: MessageId,
}

/// One row in a member's activity feed, carrying everything a client row needs to draw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ActivityItem {
    /// What kind of activity this item represents.
    pub kind: ActivityKind,
    /// Workspace event position that orders this item and determines read state.
    pub seq: EventSeq,
    /// Position of the target message. A reaction can come much later than its target.
    /// Older servers omit this field, so clients fall back to the activity position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_seq: Option<EventSeq>,
    /// Channel where the activity occurred.
    pub channel: Channel,
    /// Target message to open when pressed (the message, reply, reacted message, or invite notice).
    pub message: MessageId,
    /// Thread root when the target message lives inside a thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Member who triggered this item (message author, replier, newest reactor, or inviter).
    pub actor: MemberId,
    /// When the activity happened (message creation time, or newest reaction time for reactions).
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// Short `mrkdwn` excerpt of the message, empty for channel invitations or file-only messages.
    #[serde(default)]
    pub excerpt: String,
    /// Whether this item is still unread for the caller.
    pub unread: bool,
    /// Which mention form matched when [`Self::kind`] is [`ActivityKind::Mention`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<MentionKind>,
    /// Current reactions by other members on [`Self::message`] when [`Self::kind`] is
    /// [`ActivityKind::Reaction`], ordered by first reaction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    /// Number of files attached to [`Self::message`], so file-only messages still describe themselves.
    #[serde(default)]
    pub file_count: u16,
}

impl ActivityItem {
    /// Returns the stable `(kind, message)` reference for this item.
    #[must_use]
    pub const fn item_ref(&self) -> ActivityItemRef {
        ActivityItemRef { kind: self.kind, message: self.message }
    }
}

/// Lists the caller's activity items in readable channels, newest first.
///
/// Closed to bot tokens.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct List {
    /// Which category of activity to return. Defaults to [`ActivityFilter::All`].
    #[serde(default)]
    pub filter: ActivityFilter,
    /// When `true`, return only items that are still unread.
    #[serde(default)]
    pub unread_only: bool,
    /// Cursor from the previous page's [`ListOutput::next`]. Omit for the newest page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Page size, clamped to `1..=MAX_PAGE`. Defaults to [`DEFAULT_PAGE`].
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(List, "activity.list" => ListOutput);

/// One page of the caller's activity feed, read from a single database snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListOutput {
    /// Activity items on this page, newest first.
    pub items: Vec<ActivityItem>,
    /// Pass as [`List::cursor`] for the next page, or `None` at the end.
    pub next: Option<String>,
    /// Position up to which all activity is marked read for the caller at [`Self::seq`].
    pub last_read: EventSeq,
    /// Total unread activity items across readable channels at [`Self::seq`], capped at
    /// [`MAX_UNREAD_COUNT`].
    pub unread_activity: i64,
    /// Workspace event log position that this snapshot reflects.
    pub seq: EventSeq,
}

/// Marks either one activity item or every activity item up to `seq` as read.
///
/// Closed to bot tokens.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarkRead {
    /// Mark all activity items at or before this position as read (clamped to the current log
    /// position, or the current log position when both `seq` and `item` are `None`).
    #[serde(default)]
    pub seq: Option<EventSeq>,
    /// Mark only this single activity item as read without advancing the global read position.
    #[serde(default)]
    pub item: Option<ActivityItemRef>,
}
method!(MarkRead, "activity.markRead" => MarkReadOutput);

/// Updated read cursor and unread total returned by `activity.markRead`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MarkReadOutput {
    /// Position up to which all activity is now marked read.
    pub last_read: EventSeq,
    /// Total unread activity items across readable channels now, capped at [`MAX_UNREAD_COUNT`].
    pub unread_activity: i64,
    /// Workspace event log position that this response reflects.
    #[serde(default)]
    pub seq: EventSeq,
}

#[cfg(test)]
mod tests {
    //! Unit tests for activity wire representations and parsing.

    use super::*;

    /// Checks that every [`ActivityKind`] round-trips through its canonical string form.
    #[test]
    fn activity_kind_round_trips_as_str() {
        for kind in [ActivityKind::Mention, ActivityKind::ThreadReply, ActivityKind::Reaction, ActivityKind::ChannelInvite] {
            assert_eq!(kind.as_str().parse::<ActivityKind>(), Ok(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert!("unknown".parse::<ActivityKind>().is_err());
    }
}
