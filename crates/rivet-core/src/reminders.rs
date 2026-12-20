//! Personal reminders for one member, optionally linked to a message they may read.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ChannelId, Empty, EventSeq, MessageId, ReminderId, method};

/// The longest reminder note, in characters.
pub const MAX_TEXT: usize = 500;

/// A personal reminder owned by one member.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    /// Its ID.
    pub id: ReminderId,
    /// What to be reminded about. May be empty only when linked to a message.
    pub text: String,
    /// The channel holding [`Self::message`], if linked to a message.
    pub channel: Option<ChannelId>,
    /// The message this reminder links to, if any.
    pub message: Option<MessageId>,
    /// When this reminder should notify the member.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub due_at: Timestamp,
    /// When the due notification fired, or `None` while still waiting.
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub fired_at: Option<Timestamp>,
    /// When the member marked this reminder done, or `None` while open.
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub completed_at: Option<Timestamp>,
    /// When the reminder was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the reminder last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Creates a personal reminder for the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// What to be reminded about, up to [`MAX_TEXT`] characters. May be empty when `message` is set.
    pub text: String,
    /// When to notify the caller. Must be in the future.
    pub due_at: Timestamp,
    /// Optional message the caller may read to link to this reminder.
    #[serde(default)]
    pub message: Option<MessageId>,
}
method!(Create, "reminders.create" => Reminder);

/// Lists the caller's reminders, ordered by [`Reminder::due_at`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Include completed reminders as well as open ones.
    #[serde(default)]
    pub include_completed: bool,
}
method!(List, "reminders.list" => ListOutput);

/// The caller's reminders together with the workspace event position they reflect.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Matching reminders, soonest due first.
    pub reminders: Vec<Reminder>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}

/// Marks one of the caller's reminders as completed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Complete {
    /// The reminder to complete.
    pub reminder: ReminderId,
}
method!(Complete, "reminders.complete" => Reminder);

/// Deletes one of the caller's reminders.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The reminder to delete.
    pub reminder: ReminderId,
}
method!(Delete, "reminders.delete" => Empty);
