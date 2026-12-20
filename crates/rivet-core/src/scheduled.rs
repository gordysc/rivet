//! Messages scheduled by a member to be posted at a later time.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::{ChannelId, Empty, EventSeq, FileId, MessageId, ScheduledMessageId, method};

/// Where a scheduled message stands in its life cycle.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ScheduledStatus {
    /// Waiting for [`ScheduledMessage::send_at`].
    #[default]
    Pending,
    /// Posted to the channel.
    Sent,
    /// Could not be posted when due; see [`ScheduledMessage::failure_reason`].
    Failed,
}

/// A message scheduled to be posted later by its author.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledMessage {
    /// Its ID.
    pub id: ScheduledMessageId,
    /// Where it will be posted.
    pub channel: ChannelId,
    /// The thread root to reply in, if any.
    pub thread: Option<MessageId>,
    /// Show a thread reply in the channel as well as its thread.
    pub broadcast: bool,
    /// What it will say, in [`markup`](crate::markup).
    pub text: String,
    /// Uploaded file IDs attached to this scheduled message, in order.
    #[serde(default)]
    pub files: Vec<FileId>,
    /// When it should be posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub send_at: Timestamp,
    /// Whether it is pending, sent or failed.
    pub status: ScheduledStatus,
    /// Plain-language reason why delivery failed, when [`Self::status`] is [`ScheduledStatus::Failed`].
    pub failure_reason: Option<String>,
    /// The posted message's ID, when [`Self::status`] is [`ScheduledStatus::Sent`].
    pub message: Option<MessageId>,
    /// When it was first scheduled.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When it last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Schedules a message to post later as the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Where to post it. The caller must be in it and it must not be archived.
    pub channel: ChannelId,
    /// What to say, in [`markup`](crate::markup). Up to [`MAX_TEXT`](crate::message::MAX_TEXT) characters.
    pub text: String,
    /// Optional thread root to reply in.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Show a thread reply in the channel as well as its thread.
    #[serde(default)]
    pub broadcast: bool,
    /// Uploaded files to attach, at most [`MAX_PER_MESSAGE`](crate::file::MAX_PER_MESSAGE).
    #[serde(default)]
    pub files: Vec<FileId>,
    /// When to post the message. Must be in the future.
    pub send_at: Timestamp,
}
method!(Create, "scheduled.create" => ScheduledMessage);

/// Lists the caller's pending and failed scheduled messages, soonest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Limit results to one channel when set.
    #[serde(default)]
    pub channel: Option<ChannelId>,
}
method!(List, "scheduled.list" => ListOutput);

/// The caller's pending and failed scheduled messages at one workspace event position.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Pending and failed scheduled messages, ordered by [`ScheduledMessage::send_at`].
    pub messages: Vec<ScheduledMessage>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}

/// Edits one of the caller's pending scheduled messages. `None` leaves a field alone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edit {
    /// The scheduled message to change.
    pub scheduled: ScheduledMessageId,
    /// Replacement message text.
    #[serde(default)]
    pub text: Option<String>,
    /// Replacement send time. Must be in the future.
    #[serde(default)]
    pub send_at: Option<Timestamp>,
    /// Replacement broadcast flag for a thread reply.
    #[serde(default)]
    pub broadcast: Option<bool>,
    /// Replacement list of attached file IDs.
    #[serde(default)]
    pub files: Option<Vec<FileId>>,
}
method!(Edit, "scheduled.edit" => ScheduledMessage);

/// Cancels a pending scheduled message or dismisses a failed one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cancel {
    /// The scheduled message to cancel.
    pub scheduled: ScheduledMessageId,
}
method!(Cancel, "scheduled.cancel" => Empty);

/// Posts one of the caller's pending scheduled messages immediately.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendNow {
    /// The scheduled message to post now.
    pub scheduled: ScheduledMessageId,
}
method!(SendNow, "scheduled.sendNow" => Message);
