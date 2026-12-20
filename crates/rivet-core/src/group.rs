//! User groups: mentionable teams of members such as `@design`, with default channels.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ApiError, ChannelId, GroupId, MemberId, method};

/// The longest display name a group can have, in characters.
pub const MAX_NAME: usize = 80;
/// The longest mention handle a group can have, in characters.
pub const MAX_HANDLE: usize = 80;
/// The longest description a group can have, in characters.
pub const MAX_DESCRIPTION: usize = 250;
/// The most default channels a group can hold.
pub const MAX_DEFAULT_CHANNELS: usize = 50;

/// Handles reserved for built-in mentions and markup syntax.
pub const RESERVED_HANDLES: &[&str] = &["channel", "here", "everyone", "all", "subteam"];

/// A mentionable group of workspace members, such as `@design`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// Its ID.
    pub id: GroupId,
    /// What people call it, such as "Design".
    pub name: String,
    /// What people type after `@`, such as `design`. Unique within the workspace.
    pub handle: String,
    /// What the group is for. May be empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Public channels new full members of this group join automatically.
    ///
    /// Guests see only default channels they already belong to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_channels: Vec<ChannelId>,
    /// How many members belong to the group.
    ///
    /// For a guest this also counts people whom `groups.members` hides from them.
    pub member_count: i64,
    /// Who created it. `None` if that member record was removed, and always `None` for a guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<MemberId>,
    /// When it was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When it was last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
    /// Disabled groups keep their data and old message labels, but can't be mentioned or edited.
    #[serde(default)]
    pub disabled: bool,
}

/// Turns what someone typed into a group handle: lowercase, without a leading `@`.
///
/// Handles allow lowercase ASCII letters, digits, hyphens, underscores and dots, up to
/// [`MAX_HANDLE`] characters, must start with a letter or digit, and cannot be in
/// [`RESERVED_HANDLES`].
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when the handle is
/// empty, too long, holds disallowed characters, starts with punctuation, or uses a reserved word.
pub fn normalize_handle(input: &str) -> Result<String, ApiError> {
    let handle = input.trim().trim_start_matches('@').to_ascii_lowercase();
    if handle.is_empty() {
        return Err(ApiError::invalid("Give the group a handle."));
    }
    if handle.chars().count() > MAX_HANDLE {
        return Err(ApiError::invalid(format!("Group handles can be up to {MAX_HANDLE} characters.")));
    }
    if !handle.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')) {
        return Err(ApiError::invalid("Group handles can use lowercase letters, numbers, hyphens, underscores and dots."));
    }
    if !handle.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err(ApiError::invalid("Group handles must start with a letter or number."));
    }
    if RESERVED_HANDLES.contains(&handle.as_str()) {
        return Err(ApiError::invalid(format!("@{handle} is reserved. Choose another handle.")));
    }
    Ok(handle)
}

/// Creates a user group, optionally with initial default channels and members.
///
/// Who may call this follows [`WorkspaceSettings::manage_groups`](crate::workspace::WorkspaceSettings::manage_groups).
/// Guests can never manage groups.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Display name, up to [`MAX_NAME`] characters.
    pub name: String,
    /// Mention handle (without `@`), tidied by [`normalize_handle`].
    pub handle: String,
    /// What the group is for, up to [`MAX_DESCRIPTION`] characters. May be empty.
    #[serde(default)]
    pub description: String,
    /// Public channels new full members of this group join automatically.
    #[serde(default)]
    pub default_channels: Vec<ChannelId>,
    /// Initial members of the group.
    #[serde(default)]
    pub members: Vec<MemberId>,
}
method!(Create, "groups.create" => Group);

/// Changes a user group's name, handle, description, or default channels.
///
/// Omitted fields stay as they are. Disabled groups must be enabled before editing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The group to update.
    pub group: GroupId,
    /// New display name, when changing it.
    #[serde(default)]
    pub name: Option<String>,
    /// New mention handle, when changing it.
    #[serde(default)]
    pub handle: Option<String>,
    /// New description, when changing it. An empty string clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// Replaces the group's default public channels when `Some`.
    #[serde(default)]
    pub default_channels: Option<Vec<ChannelId>>,
}
method!(Update, "groups.update" => Group);

/// Replaces the member list of a user group.
///
/// Newly added full members join the group's active public default channels automatically. Guests
/// are never added to channels automatically. Removed members stay in any channels they already
/// joined. Disabled groups must be enabled first.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetMembers {
    /// The group to update.
    pub group: GroupId,
    /// Complete set of members the group should contain.
    pub members: Vec<MemberId>,
}
method!(SetMembers, "groups.setMembers" => Group);

/// Disables a user group.
///
/// Its data is kept and old messages still show its handle, but it can no longer be mentioned or
/// edited until enabled again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Disable {
    /// The group to disable.
    pub group: GroupId,
}
method!(Disable, "groups.disable" => Group);

/// Re-enables a disabled user group so it can be mentioned and edited again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Enable {
    /// The group to enable.
    pub group: GroupId,
}
method!(Enable, "groups.enable" => Group);

/// Lists user groups in the workspace, ordered by handle.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Include disabled groups when `true`. Defaults to `false`.
    #[serde(default)]
    pub include_disabled: bool,
}
method!(List, "groups.list" => ListOutput);

/// The user groups returned by [`List`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Matching user groups, ordered by handle.
    pub groups: Vec<Group>,
}

/// Lists one page of members in a user group, ordered by display name.
///
/// Guests see only group members they share a channel with (plus themselves).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Members {
    /// The group to inspect.
    pub group: GroupId,
    /// Optional filter matching display name or full name.
    #[serde(default)]
    pub query: String,
    /// Cursor from the previous page's `next` field.
    #[serde(default)]
    pub after: Option<String>,
}
method!(Members, "groups.members" => MembersOutput);

/// One page of members in a user group.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembersOutput {
    /// Member IDs on this page, ordered by display name.
    pub members: Vec<MemberId>,
    /// Cursor for the next page, if more members remain.
    pub next: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Confirms valid handles normalize cleanly while malformed and reserved handles are refused.
    #[test]
    fn handle_normalization_accepts_valid_and_rejects_reserved_or_malformed() {
        assert_eq!(normalize_handle("  @Design ").unwrap(), "design");
        assert_eq!(normalize_handle("on-call_team.2").unwrap(), "on-call_team.2");

        for reserved in RESERVED_HANDLES {
            let err = normalize_handle(reserved).unwrap_err();
            assert_eq!(err.code, ErrorCode::Invalid, "{reserved} should be refused");
            assert_eq!(normalize_handle(&format!("@{reserved}")).unwrap_err().code, ErrorCode::Invalid);
            assert_eq!(normalize_handle(&reserved.to_uppercase()).unwrap_err().code, ErrorCode::Invalid);
        }

        let too_long = "a".repeat(MAX_HANDLE + 1);
        for bad in ["", "@", "   ", "-leading", "_leading", ".leading", "has space", "bad!char", "café", &too_long] {
            assert_eq!(normalize_handle(bad).unwrap_err().code, ErrorCode::Invalid, "{bad:?} should be refused");
        }
    }
}
