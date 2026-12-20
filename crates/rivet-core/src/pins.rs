//! Messages pinned in a channel so everyone can find them quickly.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::{ChannelId, Empty, EventSeq, MemberId, MessageId, method};

/// The most messages one channel can pin at once.
pub const MAX_PINS: usize = 100;

/// A message pinned to a channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    /// The channel the message is pinned in.
    pub channel: ChannelId,
    /// The pinned message, as it stands now.
    pub message: Message,
    /// Who pinned it.
    pub pinned_by: MemberId,
    /// When it was pinned.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub pinned_at: Timestamp,
}

/// Pins a message to its channel.
///
/// Pinning a message that is already pinned succeeds without changing anything or posting a second
/// notice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Add {
    /// The message to pin.
    pub message: MessageId,
}
method!(Add, "pins.add" => Pin);

/// Unpins a message from its channel.
///
/// Unpinning a message that isn't pinned succeeds without changing anything.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remove {
    /// The message to unpin.
    pub message: MessageId,
}
method!(Remove, "pins.remove" => Empty);

/// Lists a channel's pinned messages, newest pin first.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct List {
    /// The channel to list pins for.
    pub channel: ChannelId,
}
method!(List, "pins.list", bot: MessagesRead => ListOutput);

/// Every pin in a channel, newest first.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Pinned messages, most recently pinned first.
    pub pins: Vec<Pin>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}
