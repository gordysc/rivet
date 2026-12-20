//! Personal sidebar sections and synced built-in group preferences.
//!
//! Each workspace member owns their own custom sections, section order, channel assignments, and
//! collapsed/sort state for built-in groups. A conversation belongs to at most one custom section.

use serde::{Deserialize, Serialize};

use crate::{ApiError, ChannelId, Empty, EventSeq, SectionId, method};

/// The most custom sections one member can have in a workspace.
pub const MAX_SECTIONS: usize = 50;
/// The longest name a custom section can have, in characters.
pub const MAX_NAME: usize = 50;
/// The longest emoji short name a custom section can have, in bytes.
pub const MAX_EMOJI: usize = 100;

/// How conversations inside a sidebar section are ordered.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum SectionSort {
    /// Sorted by display name, A to Z.
    #[default]
    Alphabetical,
    /// Sorted by newest message first.
    Recent,
    /// Ordered by hand through drag-and-drop or move actions. Only custom sections support this.
    Manual,
}

/// One of the sidebar's built-in conversation groups.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum BuiltInGroup {
    /// Starred channels and direct messages at the top of the sidebar.
    Starred,
    /// Public and private channels that are not starred or in a custom section.
    Channels,
    /// Direct and group messages that are not starred or in a custom section.
    DirectMessages,
}

impl BuiltInGroup {
    /// Every built-in group in sidebar display order.
    pub const ALL: [Self; 3] = [Self::Starred, Self::Channels, Self::DirectMessages];

    /// The default sort order for this built-in group before the member changes it.
    #[must_use]
    pub const fn default_sort(self) -> SectionSort {
        match self {
            Self::Starred | Self::Channels => SectionSort::Alphabetical,
            Self::DirectMessages => SectionSort::Recent,
        }
    }
}

/// Synced collapsed and sort state for one built-in sidebar group.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltInSection {
    /// Which built-in group these settings belong to.
    pub group: BuiltInGroup,
    /// Whether the group is collapsed in the sidebar.
    #[serde(default)]
    pub collapsed: bool,
    /// How conversations in this group are sorted.
    pub sort: SectionSort,
}

impl BuiltInSection {
    /// The default state for `group` when the member has not customized it.
    #[must_use]
    pub const fn default_for(group: BuiltInGroup) -> Self {
        Self { group, collapsed: false, sort: group.default_sort() }
    }
}

/// A custom sidebar section's metadata without its assigned channels.
///
/// Carried in [`Event::SectionUpdated`](crate::Event::SectionUpdated) so renaming, collapsing or
/// changing sort never repeats channel IDs in the event log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionMeta {
    /// Its ID.
    pub id: SectionId,
    /// What the member calls this section.
    pub name: String,
    /// Optional emoji short name shown beside the name, without colons.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Zero-based position among this member's custom sections.
    pub position: u32,
    /// Whether the section is collapsed in the sidebar.
    #[serde(default)]
    pub collapsed: bool,
    /// How conversations in this section are sorted.
    #[serde(default)]
    pub sort: SectionSort,
}

/// A custom sidebar section belonging to one member of one workspace, with its channels.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    /// Its ID.
    pub id: SectionId,
    /// What the member calls this section.
    pub name: String,
    /// Optional emoji short name shown beside the name, without colons.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Zero-based position among this member's custom sections.
    pub position: u32,
    /// Whether the section is collapsed in the sidebar.
    #[serde(default)]
    pub collapsed: bool,
    /// How conversations in this section are sorted.
    #[serde(default)]
    pub sort: SectionSort,
    /// Conversations assigned to this section, in manual display order.
    #[serde(default)]
    pub channels: Vec<ChannelId>,
}

impl Section {
    /// Extracts the section's metadata without its channel list for gateway events.
    #[must_use]
    pub fn meta(&self) -> SectionMeta {
        SectionMeta {
            id: self.id,
            name: self.name.clone(),
            emoji: self.emoji.clone(),
            position: self.position,
            collapsed: self.collapsed,
            sort: self.sort,
        }
    }

    /// Creates a section with no channels from its gateway metadata.
    #[must_use]
    pub fn from_meta(meta: SectionMeta) -> Self {
        Self {
            id: meta.id,
            name: meta.name,
            emoji: meta.emoji,
            position: meta.position,
            collapsed: meta.collapsed,
            sort: meta.sort,
            channels: Vec::new(),
        }
    }
}

/// All sidebar section state for the caller, returned in [`BootOutput`](crate::workspace::BootOutput).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarSections {
    /// Custom sections in display order, ascending by [`Section::position`].
    #[serde(default)]
    pub custom: Vec<Section>,
    /// Synced collapsed and sort preferences for built-in groups.
    #[serde(default)]
    pub built_in: Vec<BuiltInSection>,
}

/// Checks a custom section's name and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, longer than [`MAX_NAME`] characters, or holds
/// control characters. Never repeats the invalid input in the error message.
pub fn check_name(input: &str) -> Result<&str, ApiError> {
    let name = input.trim();
    if name.is_empty() {
        return Err(ApiError::invalid("Give the section a name."));
    }
    if name.chars().count() > MAX_NAME {
        return Err(ApiError::invalid(format!("Section names can have up to {MAX_NAME} characters.")));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("Keep section names on one line."));
    }
    Ok(name)
}

/// Checks an optional emoji short name for a section.
///
/// Empty or whitespace-only input returns `Ok(None)`, which clears the emoji on an update.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is longer than [`MAX_EMOJI`] bytes or holds disallowed
/// characters.
pub fn check_emoji(input: &str) -> Result<Option<&str>, ApiError> {
    let emoji = input.trim().trim_matches(':');
    if emoji.is_empty() {
        return Ok(None);
    }
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-+':".contains(c);
    if emoji.len() > MAX_EMOJI || !emoji.chars().all(allowed) {
        return Err(ApiError::invalid("Enter a valid emoji name."));
    }
    Ok(Some(emoji))
}

/// A custom section and the workspace event position of the change that produced it.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionOutput {
    /// The created or updated custom section.
    pub section: Section,
    /// Event position of this change, or the workspace position when nothing changed.
    #[serde(default)]
    pub seq: EventSeq,
}

/// Creates a custom sidebar section at the end of the caller's custom sections.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Display name, up to [`MAX_NAME`] characters.
    pub name: String,
    /// Optional emoji short name without colons.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Initial sort order. Defaults to [`SectionSort::Alphabetical`].
    #[serde(default)]
    pub sort: SectionSort,
}
method!(Create, "sections.create" => SectionOutput);

/// Updates a custom section's name, emoji, collapsed state, or sort order. `None` leaves a field
/// unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The custom section to change.
    pub section: SectionId,
    /// A new name, up to [`MAX_NAME`] characters.
    #[serde(default)]
    pub name: Option<String>,
    /// A new emoji short name. An empty string clears the emoji.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Whether the section is collapsed.
    #[serde(default)]
    pub collapsed: Option<bool>,
    /// How conversations inside this section are sorted.
    #[serde(default)]
    pub sort: Option<SectionSort>,
}
method!(Update, "sections.update" => SectionOutput);

/// Deletes a custom section and returns its conversations to the built-in groups.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The custom section to delete.
    pub section: SectionId,
}
method!(Delete, "sections.delete" => Empty);

/// Sets the display order of the caller's custom sections.
///
/// Any custom sections created concurrently on another device that are not listed in `order` stay
/// at the end in their existing relative order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reorder {
    /// Custom section IDs in their desired display order.
    pub order: Vec<SectionId>,
}
method!(Reorder, "sections.reorder" => ReorderOutput);

/// The authoritative display order after [`Reorder`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReorderOutput {
    /// All of the caller's custom section IDs in their new display order.
    pub order: Vec<SectionId>,
    /// Event position of this change, or the workspace position when nothing changed.
    #[serde(default)]
    pub seq: EventSeq,
}

/// Moves a conversation into a custom section (with an optional manual position) or back to its
/// built-in group.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MoveChannel {
    /// The conversation to move. The caller must be a member of it.
    pub channel: ChannelId,
    /// Target custom section, or `None` to return the conversation to its built-in group.
    #[serde(default)]
    pub section: Option<SectionId>,
    /// Zero-based position in the target section's manual order. `None` appends to the end, or
    /// keeps the current position when already in that section. Positions past the end clamp to
    /// the last slot. Ignored when `section` is `None`.
    #[serde(default)]
    pub position: Option<u32>,
}
method!(MoveChannel, "sections.moveChannel" => MoveChannelOutput);

/// The resulting section channel order after [`MoveChannel`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveChannelOutput {
    /// Target custom section, or `None` when returned to built-in groups.
    pub section: Option<SectionId>,
    /// Conversations in the target custom section in manual order; empty when `section` is `None`.
    #[serde(default)]
    pub order: Vec<ChannelId>,
    /// Event position of this change, or the workspace position when nothing changed.
    #[serde(default)]
    pub seq: EventSeq,
}

/// A built-in sidebar group's state and the workspace event position of the change that produced it.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltInSectionOutput {
    /// The updated built-in group state.
    pub section: BuiltInSection,
    /// Event position of this change, or the current workspace position when nothing changed.
    #[serde(default)]
    pub seq: EventSeq,
}

/// Updates a built-in sidebar group's collapsed state or sort order. `None` leaves a field
/// unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateBuiltIn {
    /// Which built-in group to update.
    pub group: BuiltInGroup,
    /// Whether the group is collapsed.
    #[serde(default)]
    pub collapsed: Option<bool>,
    /// New sort order. Built-in groups accept [`SectionSort::Alphabetical`] and
    /// [`SectionSort::Recent`].
    #[serde(default)]
    pub sort: Option<SectionSort>,
}
method!(UpdateBuiltIn, "sections.updateBuiltIn" => BuiltInSectionOutput);

#[cfg(test)]
mod tests {
    //! Unit tests for section name and emoji validation.

    use super::*;

    /// Checks that valid names and emoji pass, and invalid inputs fail without echoing user text.
    #[test]
    fn name_and_emoji_validation_refuses_bad_values_without_echoing_them() {
        assert_eq!(check_name("  Launch Mk II  ").unwrap(), "Launch Mk II");
        assert_eq!(check_emoji("  rocket  ").unwrap(), Some("rocket"));
        assert_eq!(check_emoji(":tada:").unwrap(), Some("tada"));
        assert_eq!(check_emoji("   ").unwrap(), None);

        let too_long = "s".repeat(MAX_NAME + 1);
        for bad in ["", "   ", "first\nsecond", too_long.as_str()] {
            let err = check_name(bad).unwrap_err();
            if !bad.trim().is_empty() {
                assert!(!err.message.contains(bad.trim()), "error leaked section name: {}", err.message);
            }
        }

        let long_emoji = "a".repeat(MAX_EMOJI + 1);
        for bad in ["<script>", "UPPER", "two words", long_emoji.as_str()] {
            assert!(check_emoji(bad).is_err(), "{bad:?} should be refused");
        }
    }
}
