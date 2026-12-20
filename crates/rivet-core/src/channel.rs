//! Channels and direct messages. A direct message is a channel too, without a name.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::compliance::RetentionPolicy;
use crate::notify::ChannelOverride;
use crate::workspace::Role;
use crate::{ApiError, ChannelId, Empty, EventSeq, MemberId, MessageId, method};

/// Who a channel is open to.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// It's kept for reading, and takes no new messages.
    pub archived: bool,
    /// New members join it automatically. It can't be archived, deleted, made private or left.
    // Events logged before this field existed omit it.
    #[serde(default)]
    pub is_default: bool,
    /// How many people are in it.
    pub member_count: i64,
    /// Who's in a direct message, the caller included. Empty for other channels.
    pub dm_members: Vec<MemberId>,
    /// The newest text message's position. Notices don't advance it; zero when there are none.
    pub last_seq: EventSeq,
    /// Channel-specific message retention override. `None` follows the workspace default.
    // Events logged before retention existed omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<RetentionPolicy>,
}

/// A channel the caller is in, with what's theirs alone.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEntry {
    /// The channel, as everyone in it sees it.
    pub channel: Channel,
    /// What's the caller's alone.
    pub membership: Membership,
}

/// One member's side of a channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    /// Everything up to here has been read.
    pub last_read: EventSeq,
    /// Unread messages that mention the member, or any unread message in a direct message.
    pub mentions: i64,
    /// Sits quietly in the sidebar and notifies only for direct mentions of the member (unless
    /// [`notifications`](Self::notifications) disables notifications completely).
    pub muted: bool,
    /// It's kept at the top of their sidebar.
    pub starred: bool,
    /// Per-channel notification overrides for this member.
    // Events logged before this field existed omit it.
    #[serde(default)]
    pub notifications: ChannelOverride,
}

/// The longest name a channel can have, in characters.
pub const MAX_NAME: usize = 80;
/// The longest topic a channel can have, in characters.
pub const MAX_TOPIC: usize = 250;
/// The longest purpose a channel can have, in characters.
pub const MAX_PURPOSE: usize = 250;

/// What a member may do in one channel.
///
/// The server enforces these rules and clients use the same check to decide what to offer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    /// Post, edit and react to messages.
    pub post: bool,
    /// Change the channel's name.
    pub rename: bool,
    /// Change the channel's topic or purpose.
    pub edit_details: bool,
    /// Archive the channel.
    pub archive: bool,
    /// Reopen an archived channel.
    pub unarchive: bool,
    /// Turn a public channel into a private one.
    pub make_private: bool,
    /// Delete the channel and all its messages.
    pub delete: bool,
    /// Add people to the channel.
    pub invite: bool,
    /// Remove someone else from the channel.
    pub remove: bool,
    /// Leave the channel.
    pub leave: bool,
    /// Star or mute the channel.
    pub set_preferences: bool,
}

impl Permissions {
    /// What someone with `role` may do in a channel with these properties.
    #[must_use]
    pub fn for_member(role: Role, kind: ChannelKind, joined: bool, archived: bool, creator: bool, is_default: bool) -> Self {
        let is_admin = role >= Role::Admin;
        let is_member = role >= Role::Member;
        let is_direct = kind.is_direct();
        // Admins manage any public channel and private ones they're in; members only channels they're in.
        let in_scope = joined || (is_admin && kind == ChannelKind::Public);
        let can_edit = is_member && in_scope;
        let can_moderate = in_scope && (is_admin || (is_member && creator));
        Self {
            post: joined && !archived,
            rename: can_edit && !is_direct && !archived,
            edit_details: can_edit && !archived,
            archive: can_moderate && !is_direct && !is_default && !archived,
            unarchive: can_moderate && !is_direct && archived,
            make_private: can_moderate && kind == ChannelKind::Public && !is_default && !archived,
            delete: is_admin && in_scope && !is_direct && !is_default,
            invite: can_edit && !is_direct && !archived,
            remove: can_moderate && !is_direct && !archived,
            leave: joined && !is_direct && !is_default && !archived,
            set_preferences: joined,
        }
    }

    /// What `member` with `role` may do in `channel`.
    #[must_use]
    pub fn for_channel(role: Role, member: MemberId, channel: &Channel, joined: bool) -> Self {
        Self::for_member(role, channel.kind, joined, channel.archived, channel.created_by == Some(member), channel.is_default)
    }
}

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

/// Which subset of visible channels [`Browse`] returns.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowseFilter {
    /// Active public channels and active private channels the caller is in (or all visible
    /// channels including archived ones when [`Browse::include_archived`] is `true`).
    #[default]
    All,
    /// Active channels the caller is in.
    Mine,
    /// Active public channels the caller has not joined.
    NotJoined,
    /// Active private channels the caller is in.
    Private,
    /// Archived public channels and archived private channels the caller is in.
    Archived,
}

/// The public channels, and the private ones the caller is in, by name.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Browse {
    /// Part of a name or purpose. Empty finds every channel.
    #[serde(default)]
    pub query: String,
    /// Where the last page stopped.
    #[serde(default)]
    pub after: Option<String>,
    /// Whether to include archived channels alongside active ones when [`filter`](Self::filter) is
    /// [`BrowseFilter::All`].
    #[serde(default)]
    pub include_archived: bool,
    /// Which subset of visible channels to return.
    #[serde(default)]
    pub filter: BrowseFilter,
}
method!(Browse, "channels.browse", bot: ChannelsRead => BrowseOutput);

/// A page of channels.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowseOutput {
    /// Channels by name. Archived ones appear only when [`Browse::include_archived`] is `true`.
    pub channels: Vec<BrowseEntry>,
    /// Ask with this as [`Browse::after`] for more. `None` at the end.
    pub next: Option<String>,
}

/// A channel found by browsing.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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

/// Counts unread messages for one page of joined conversations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnreadCounts {
    /// At most 25 IDs. The server omits conversations the caller has left.
    pub channels: Vec<ChannelId>,
}
method!(UnreadCounts, "channels.unreadCounts" => Vec<UnreadCount>);

/// A read position and both counts from the same snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct UnreadCount {
    /// Joined conversation.
    pub channel: ChannelId,
    /// The last position the caller has read.
    pub last_read: EventSeq,
    /// Other people's visible text messages after that position in the main timeline.
    pub unread: i64,
    /// Unread mentions, including direct messages.
    pub mentions: i64,
}

/// Marks a channel unread starting from `message`, moving the caller's read position to just
/// before it on all their devices.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarkUnread {
    /// The first message to treat as unread.
    pub message: MessageId,
}
method!(MarkUnread, "channels.markUnread" => Membership);

/// Changes a channel's name, topic or purpose. `None` leaves a field alone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The channel to change.
    pub channel: ChannelId,
    /// A new name, tidied by [`normalize_name`]. Direct messages have no name.
    pub name: Option<String>,
    /// A new topic, up to [`MAX_TOPIC`] characters. Empty clears it.
    pub topic: Option<String>,
    /// A new purpose, up to [`MAX_PURPOSE`] characters. Empty clears it.
    pub purpose: Option<String>,
}
method!(Update, "channels.update" => Channel);

/// Archives a channel so it's kept for reading and takes no new messages or changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Archive {
    /// The channel to archive.
    pub channel: ChannelId,
}
method!(Archive, "channels.archive" => Channel);

/// Reopens an archived channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unarchive {
    /// The channel to reopen.
    pub channel: ChannelId,
}
method!(Unarchive, "channels.unarchive" => Channel);

/// Turns a public channel into a private one.
///
/// This is one-way only: turning a private channel public would expose history written when people
/// expected privacy, so no reverse method is offered.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MakePrivate {
    /// The public channel to make private.
    pub channel: ChannelId,
}
method!(MakePrivate, "channels.makePrivate" => Channel);

/// Deletes a channel along with its messages, mentions and reactions. Admins only.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The channel to delete.
    pub channel: ChannelId,
}
method!(Delete, "channels.delete" => Empty);

/// Adds people to a channel. People already in it are left alone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invite {
    /// The channel to add them to.
    pub channel: ChannelId,
    /// Who to add.
    pub members: Vec<MemberId>,
}
method!(Invite, "channels.invite" => Empty);

/// Removes someone else from a channel. Not offered for direct messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remove {
    /// The channel to remove them from.
    pub channel: ChannelId,
    /// Who to remove.
    pub member: MemberId,
}
method!(Remove, "channels.remove" => Empty);

/// The people in a channel, sorted by display name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Members {
    /// The channel to list.
    pub channel: ChannelId,
    /// Part of a display name or full name. Empty lists everyone in the channel.
    pub query: String,
    /// Where the last page stopped.
    pub after: Option<String>,
}
method!(Members, "channels.members", bot: ChannelsRead => MembersOutput);

/// A page of a channel's members.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembersOutput {
    /// Member IDs, sorted by display name.
    pub members: Vec<MemberId>,
    /// Ask with this as [`Members::after`] for more. `None` at the end.
    pub next: Option<String>,
}

/// Stars or mutes a channel for the caller alone. `None` leaves a setting alone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetPreferences {
    /// The channel to update. The caller must be in it.
    pub channel: ChannelId,
    /// Whether the channel sits quietly in the sidebar without notifying.
    pub muted: Option<bool>,
    /// Whether the channel is kept at the top of the sidebar.
    pub starred: Option<bool>,
}
method!(SetPreferences, "channels.setPreferences" => Membership);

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

    #[test]
    fn channel_permissions_follow_role_and_channel_state() {
        use ChannelKind::{Dm, Group, Private, Public};
        use Role::{Admin, Guest, Member, Owner};

        // Compact shorthand so each row of the table fits on one line:
        // [post, rename, edit_details, archive, unarchive, make_private, delete, invite, remove, leave, set_preferences]
        let perms = |flags: [bool; 11]| Permissions {
            post: flags[0],
            rename: flags[1],
            edit_details: flags[2],
            archive: flags[3],
            unarchive: flags[4],
            make_private: flags[5],
            delete: flags[6],
            invite: flags[7],
            remove: flags[8],
            leave: flags[9],
            set_preferences: flags[10],
        };
        const T: bool = true;
        const F: bool = false;

        // (label, role, kind, joined, archived, creator, is_default, expected)
        let cases: &[(&str, Role, ChannelKind, bool, bool, bool, bool, [bool; 11])] = &[
            //                   post ren  det  arc  una  prv  del  inv  rem  lve  prf
            ("owner in public", Owner, Public, T, F, F, F, [T, T, T, T, F, T, T, T, T, T, T]),
            ("admin outside public", Admin, Public, F, F, F, F, [F, T, T, T, F, T, T, T, T, F, F]),
            ("admin in private", Admin, Private, T, F, F, F, [T, T, T, T, F, F, T, T, T, T, T]),
            ("admin outside private", Admin, Private, F, F, F, F, [F, F, F, F, F, F, F, F, F, F, F]),
            ("admin archived public", Admin, Public, F, T, F, F, [F, F, F, F, T, F, T, F, F, F, F]),
            ("admin archived private in", Admin, Private, T, T, F, F, [F, F, F, F, T, F, T, F, F, F, T]),
            ("owner default channel", Owner, Public, T, F, F, T, [T, T, T, F, F, F, F, T, T, F, T]),
            ("member in public", Member, Public, T, F, F, F, [T, T, T, F, F, F, F, T, F, T, T]),
            ("member creator public", Member, Public, T, F, T, F, [T, T, T, T, F, T, F, T, T, T, T]),
            ("member creator private", Member, Private, T, F, T, F, [T, T, T, T, F, F, F, T, T, T, T]),
            ("member outside public", Member, Public, F, F, T, F, [F, F, F, F, F, F, F, F, F, F, F]),
            ("member archived creator", Member, Public, T, T, T, F, [F, F, F, F, T, F, F, F, F, F, T]),
            ("member archived other", Member, Public, T, T, F, F, [F, F, F, F, F, F, F, F, F, F, T]),
            ("member default channel", Member, Public, T, F, F, T, [T, T, T, F, F, F, F, T, F, F, T]),
            ("guest in public", Guest, Public, T, F, T, F, [T, F, F, F, F, F, F, F, F, T, T]),
            ("guest in private", Guest, Private, T, F, F, F, [T, F, F, F, F, F, F, F, F, T, T]),
            ("guest in default", Guest, Public, T, F, F, T, [T, F, F, F, F, F, F, F, F, F, T]),
            ("guest outside public", Guest, Public, F, F, F, F, [F, F, F, F, F, F, F, F, F, F, F]),
            ("guest in archived", Guest, Private, T, T, F, F, [F, F, F, F, F, F, F, F, F, F, T]),
            ("owner in dm", Owner, Dm, T, F, T, F, [T, F, T, F, F, F, F, F, F, F, T]),
            ("member in group dm", Member, Group, T, F, T, F, [T, F, T, F, F, F, F, F, F, F, T]),
            ("guest in dm", Guest, Dm, T, F, F, F, [T, F, F, F, F, F, F, F, F, F, T]),
        ];

        for &(label, role, kind, joined, archived, creator, is_default, expected) in cases {
            let actual = Permissions::for_member(role, kind, joined, archived, creator, is_default);
            assert_eq!(actual, perms(expected), "case: {label}");
        }
    }
}
