//! Personal saved messages, tracked as in progress, archived or completed.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::{ChannelId, Empty, EventSeq, MessageId, method};

/// The most saved items returned on one page.
pub const MAX_PAGE: u16 = 100;
/// The default number of saved items on one page.
pub const DEFAULT_PAGE: u16 = 50;

/// Returns [`DEFAULT_PAGE`] for serde when a request omits `limit`.
const fn default_limit() -> u16 {
    DEFAULT_PAGE
}

/// Where a saved item stands in a member's list.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum SavedState {
    /// Still to act on.
    #[default]
    InProgress,
    /// Put aside without finishing.
    Archived,
    /// Done with.
    Completed,
}

/// How [`Update`] changes a saved item's due time.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueChange {
    /// Leave the due time as it is.
    #[default]
    Keep,
    /// Set or replace the due time.
    Set(#[cfg_attr(feature = "schema", schemars(with = "String"))] Timestamp),
    /// Remove the due time.
    Clear,
}

/// A saved item's status without its message text.
///
/// Carried in gateway events so a member who later loses access to a channel can never replay that
/// channel's message text from the event log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedEntry {
    /// The saved message's ID.
    pub message: MessageId,
    /// The channel the message belongs to.
    pub channel: ChannelId,
    /// Where the item stands in the member's list.
    pub state: SavedState,
    /// Optional due time. Fires once per due time while in progress.
    pub due_at: Option<Timestamp>,
    /// When the member first saved the message.
    pub saved_at: Timestamp,
    /// When the item's state or due time last changed.
    pub updated_at: Timestamp,
}

/// A saved message returned by the API, pairing its status with the message itself.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedItem {
    /// The saved message, as it stands now.
    pub message: Message,
    /// Where the item stands in the member's list.
    pub state: SavedState,
    /// Optional due time. Fires once per due time while in progress.
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub due_at: Option<Timestamp>,
    /// When the member first saved the message.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub saved_at: Timestamp,
    /// When the item's state or due time last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

impl SavedItem {
    /// Extracts the metadata-only [`SavedEntry`] for gateway events and store indexing.
    #[must_use]
    pub fn entry(&self) -> SavedEntry {
        SavedEntry {
            message: self.message.id,
            channel: self.message.channel,
            state: self.state,
            due_at: self.due_at,
            saved_at: self.saved_at,
            updated_at: self.updated_at,
        }
    }
}

/// Saves a message for the caller in [`SavedState::InProgress`].
///
/// Saving an already-saved message moves it back to [`SavedState::InProgress`] and sets `due_at`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Save {
    /// The message to save.
    pub message: MessageId,
    /// Optional due time. Fires once per due time while in progress.
    #[serde(default)]
    pub due_at: Option<Timestamp>,
}
method!(Save, "saved.save" => SavedItem);

/// Changes the state or due time of one of the caller's saved items.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The saved message to update.
    pub message: MessageId,
    /// A new state. `None` leaves it alone.
    #[serde(default)]
    pub state: Option<SavedState>,
    /// How to change the due time. Defaults to [`DueChange::Keep`].
    #[serde(default)]
    pub due: DueChange,
}
method!(Update, "saved.update" => SavedItem);

/// Removes a message from the caller's saved items.
///
/// Removing a message that isn't saved succeeds without changing anything.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remove {
    /// The message to remove from saved items.
    pub message: MessageId,
}
method!(Remove, "saved.remove" => Empty);

/// Lists a page of the caller's saved items in one state, most recently changed first.
///
/// Items from channels the caller can no longer read are omitted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct List {
    /// Which state to list. Defaults to [`SavedState::InProgress`].
    #[serde(default)]
    pub state: SavedState,
    /// Cursor from the previous page's [`ListOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// How many items to return, up to [`MAX_PAGE`].
    #[serde(default = "default_limit")]
    pub limit: u16,
}
method!(List, "saved.list" => ListOutput);

/// One page of the caller's saved items.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Saved items in the requested state, most recently changed first.
    pub items: Vec<SavedItem>,
    /// Pass as [`List::after`] for the next page. `None` at the end.
    pub next: Option<String>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}
