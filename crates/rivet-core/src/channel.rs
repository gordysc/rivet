//! Channels and direct messages. A direct message is a channel too, without a name.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ApiError, ChannelId, Empty, EventSeq, MemberId, method};

/// Who a channel is open to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ChannelKind {
    /// Anyone but a guest can find, read and join it.
    Public,
    /// Only its members know it exists.
    Private,
    /// Two people, or one person's notes to themselves.
    Dm,
    /// A few people, fixed when it's made.
    Group,
}

impl ChannelKind {
    /// Whether this is a conversation between particular people, with no name to join it by.
    #[must_use]
    pub fn is_direct(self) -> bool {
        matches!(self, Self::Dm | Self::Group)
    }
}

/// A place for messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// Its ID.
    pub id: ChannelId,
    /// Who it's open to.
    pub kind: ChannelKind,
    /// Empty for direct messages, which show who's in them.
    pub name: String,
    /// What's being worked on now, shown in the header.
    pub topic: String,
    /// What the channel is for.
    pub purpose: String,
    /// Who made it. `None` for those the workspace came with.
    pub created_by: Option<MemberId>,
    /// When it was made.
    pub created_at: Timestamp,
    /// It's kept for reading, and takes no new messages.
    pub archived: bool,
    /// How many people are in it.
    pub member_count: i64,
    /// Who's in a direct message, the caller included. Empty for other channels.
    pub dm_members: Vec<MemberId>,
    /// The newest message's position. Zero when there are none.
    pub last_seq: EventSeq,
}

/// A channel the caller is in, with what's theirs alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEntry {
    /// The channel, as everyone in it sees it.
    pub channel: Channel,
    /// What's the caller's alone.
    pub membership: Membership,
}

/// One member's side of a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    /// Everything up to here has been read.
    pub last_read: EventSeq,
    /// Unread messages that mention the member, or any unread message in a direct message.
    pub mentions: i64,
    /// It doesn't notify them, and sits quietly in the sidebar.
    pub muted: bool,
    /// It's kept at the top of their sidebar.
    pub starred: bool,
}

/// The longest name a channel can have.
pub const MAX_NAME: usize = 80;

/// Turns what someone typed into a channel name: lowercase, with hyphens for spaces.
///
/// # Errors
///
/// When nothing usable is left, it's too long, or it holds punctuation that links can't.
pub fn normalize_name(input: &str) -> Result<String, ApiError> {
    let name = input.trim().trim_start_matches('#').to_lowercase().split_whitespace().collect::<Vec<_>>().join("-");
    if name.is_empty() {
        return Err(ApiError::invalid("Give the channel a name."));
    }
    if name.chars().count() > MAX_NAME {
        return Err(ApiError::invalid(format!("Channel names can be up to {MAX_NAME} characters.")));
    }
    if !name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
        return Err(ApiError::invalid("Channel names can use letters, numbers, hyphens and underscores."));
    }
    Ok(name)
}

/// Makes a channel with the caller in it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// What to call it, tidied by [`normalize_name`].
    pub name: String,
    /// What it's for. May be empty.
    pub purpose: String,
    /// Only people added to it will know it exists.
    pub private: bool,
}
method!(Create, "channels.create" => ChannelEntry);

/// The public channels, and the private ones the caller is in, by name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Browse {
    /// Part of a name or purpose. Empty finds every channel.
    pub query: String,
    /// Where the last page stopped.
    pub after: Option<String>,
}
method!(Browse, "channels.browse" => BrowseOutput);

/// A page of channels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowseOutput {
    /// Channels by name, leaving out archived ones.
    pub channels: Vec<BrowseEntry>,
    /// Ask with this as [`Browse::after`] for more. `None` at the end.
    pub next: Option<String>,
}

/// A channel found by browsing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowseEntry {
    /// The channel.
    pub channel: Channel,
    /// The caller is in it.
    pub joined: bool,
}

/// Joins a public channel. Does nothing more when the caller is already in it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Join {
    /// The channel to join.
    pub channel: ChannelId,
}
method!(Join, "channels.join" => ChannelEntry);

/// Leaves a channel. A private one can't be rejoined without being added.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Leave {
    /// The channel to leave.
    pub channel: ChannelId,
}
method!(Leave, "channels.leave" => Empty);

/// Opens the direct message with these people, making it the first time. The caller is added.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenDirect {
    /// The other people: one for a direct message, up to eight for a group.
    pub members: Vec<MemberId>,
}
method!(OpenDirect, "channels.openDirect" => ChannelEntry);

/// Marks everything up to `seq` as read. Going backwards marks messages unread.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarkRead {
    /// The channel that was read.
    pub channel: ChannelId,
    /// The last message read.
    pub seq: EventSeq,
}
method!(MarkRead, "channels.markRead" => Membership);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_tidied_or_refused() {
        assert_eq!(normalize_name("  #Design Crit ").unwrap(), "design-crit");
        assert_eq!(normalize_name("équipe_été").unwrap(), "équipe_été");
        for bad in ["", "  #  ", "a/b", "hello!", &"x".repeat(MAX_NAME + 1)] {
            assert!(normalize_name(bad).is_err(), "{bad:?} should be refused");
        }
    }
}
