//! Unsent message drafts synced across one member's devices.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ChannelId, EventSeq, MessageId, method};

/// One member's draft for a channel or thread.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// The channel this draft is for.
    pub channel: ChannelId,
    /// The thread root when drafting a thread reply, or `None` for the main channel composer.
    pub thread: Option<MessageId>,
    /// What the member wrote, in [`markup`](crate::markup).
    pub text: String,
    /// Server-assigned version (`EventSeq`) of this draft; higher versions win.
    pub version: EventSeq,
    /// When the draft was last saved on the server.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Saves or replaces the caller's draft for a channel or thread.
///
/// Last write wins using the server's version, except when the draft was cleared at a version newer
/// than `base_version` (or when `base_version` is omitted): an older device cannot resurrect a
/// cleared draft, and receives the current clear version so a genuine new edit can save on top of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Set {
    /// The channel the draft belongs to.
    pub channel: ChannelId,
    /// Optional thread root in `channel`.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Draft body in [`markup`](crate::markup), non-empty and up to [`MAX_TEXT`](crate::message::MAX_TEXT) characters.
    pub text: String,
    /// Latest server version this device has observed for this place (including clears). Missing or
    /// older values are treated as older than a recorded clear.
    #[serde(default)]
    pub base_version: Option<EventSeq>,
}
method!(Set, "drafts.set" => SetOutput);

/// Result of [`Set`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOutput {
    /// The saved draft, or `None` when a newer clear won over an older `base_version`.
    pub draft: Option<Draft>,
    /// The authoritative server version for this place after the call.
    pub version: EventSeq,
}

/// Clears the caller's draft for a channel or thread, leaving a tombstone version so older devices
/// cannot bring it back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Clear {
    /// The channel the draft belongs to.
    pub channel: ChannelId,
    /// Optional thread root in `channel`.
    #[serde(default)]
    pub thread: Option<MessageId>,
}
method!(Clear, "drafts.clear" => ClearOutput);

/// Result of [`Clear`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearOutput {
    /// The server version recorded for this clear.
    pub version: EventSeq,
}

/// Returns all of the caller's active drafts across the workspace.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {}
method!(List, "drafts.list" => ListOutput);

/// All active drafts for the caller at one workspace event position.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Active drafts, most recently updated first.
    pub drafts: Vec<Draft>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}
