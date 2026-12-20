//! Organisations, their workspaces, and the people in them.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::channel::ChannelEntry;
use crate::compliance::RetentionPolicy;
use crate::emoji::CustomEmoji;
use crate::group::Group;
pub use crate::member::Member;
use crate::notify;
use crate::sections::SidebarSections;
use crate::thread::FollowedThread;
use crate::{EventSeq, FileId, InviteId, MemberId, OrgId, WorkspaceId, method};

/// Who may perform a workspace action, ordered from broadest to strictest.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum WhoCan {
    /// Any full member, admin or owner (never guests).
    #[default]
    Members,
    /// Only admins and owners.
    Admins,
    /// Only owners.
    Owners,
}

impl WhoCan {
    /// Minimum [`Role`] allowed by this setting.
    #[must_use]
    pub const fn min_role(self) -> Role {
        match self {
            Self::Members => Role::Member,
            Self::Admins => Role::Admin,
            Self::Owners => Role::Owner,
        }
    }

    /// Whether someone with `role` is allowed.
    #[must_use]
    pub fn allows(self, role: Role) -> bool {
        role >= self.min_role()
    }
}

/// How long after posting a member may edit their own message.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "seconds", rename_all = "snake_case")]
pub enum EditWindow {
    /// Messages can be edited at any time.
    #[default]
    Always,
    /// Messages cannot be edited after posting.
    Never,
    /// Messages can be edited within this many seconds of posting (at least 1).
    Seconds(u32),
}

impl EditWindow {
    /// Whether a message posted at `posted_at` may still be edited at `now`.
    #[must_use]
    pub fn allows(self, posted_at: Timestamp, now: Timestamp) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Seconds(secs) => now.duration_since(posted_at) <= SignedDuration::from_secs(i64::from(secs)),
        }
    }

    /// Converts a stored database column value (`None` = always, `Some(0)` = never, `Some(n)` = `n` seconds).
    #[must_use]
    pub fn from_db_secs(secs: Option<i32>) -> Self {
        match secs {
            None => Self::Always,
            Some(n) if n <= 0 => Self::Never,
            Some(n) => Self::Seconds(u32::try_from(n).unwrap_or_default()),
        }
    }

    /// Encodes this window for Postgres storage (`None` = always, `Some(0)` = never, `Some(n)` = `n` seconds).
    #[must_use]
    pub fn to_db_secs(self) -> Option<i32> {
        match self {
            Self::Always => None,
            Self::Never => Some(0),
            Self::Seconds(secs) => Some(i32::try_from(secs).unwrap_or(i32::MAX)),
        }
    }
}

/// Default policy for [`WorkspaceSettings::manage_groups`]: admins and owners.
const fn default_manage_groups() -> WhoCan {
    WhoCan::Admins
}

/// Default policy for [`WorkspaceSettings::manage_apps`]: admins and owners.
const fn default_manage_apps() -> WhoCan {
    WhoCan::Admins
}

/// Default `true` helper for serde fields added to stored workspace settings.
const fn default_true() -> bool {
    true
}

/// Workspace-wide policies and allowed sign-up domains.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSettings {
    /// Who may create public and private channels.
    #[serde(default)]
    pub create_channels: WhoCan,
    /// Who may invite people to the workspace.
    #[serde(default)]
    pub invite_members: WhoCan,
    /// Who may use `@channel`, `@here` and `@everyone`.
    #[serde(default)]
    pub mention_everyone: WhoCan,
    /// Who may create, edit, enable, disable and change members of user groups.
    #[serde(default = "default_manage_groups")]
    pub manage_groups: WhoCan,
    /// Who may add custom emoji and aliases.
    #[serde(default)]
    pub add_emoji: WhoCan,
    /// Who may create and manage workspace apps, bot tokens, and incoming webhooks. Defaults to
    /// [`WhoCan::Admins`].
    #[serde(default = "default_manage_apps")]
    pub manage_apps: WhoCan,
    /// How long after posting a member may edit their own message.
    #[serde(default)]
    pub message_edit_window: EditWindow,
    /// Lowercase email domains whose verified accounts may join without an invite.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    /// Whether the server fetches link previews for external URLs posted in this workspace.
    #[serde(default = "default_true")]
    pub link_previews: bool,
    /// Whether the desktop app lets agents on a member's computer use this workspace.
    ///
    /// The app enforces this, not the server. A person with a changed client can still use an agent.
    #[serde(default = "default_true")]
    pub local_agents: bool,
    /// Default message retention policy for channels without a channel-specific override.
    #[serde(default)]
    pub message_retention: RetentionPolicy,
}

impl Default for WorkspaceSettings {
    fn default() -> Self {
        Self {
            create_channels: WhoCan::Members,
            invite_members: WhoCan::Members,
            mention_everyone: WhoCan::Members,
            manage_groups: default_manage_groups(),
            add_emoji: WhoCan::Members,
            manage_apps: default_manage_apps(),
            message_edit_window: EditWindow::Always,
            allowed_domains: Vec::new(),
            link_previews: true,
            local_agents: true,
            message_retention: RetentionPolicy::Forever,
        }
    }
}

/// A place people work together. Everything but accounts belongs to exactly one.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// Its ID.
    pub id: WorkspaceId,
    /// The organisation that owns it.
    pub org_id: OrgId,
    /// What people call it.
    pub name: String,
    /// Its name in links: lowercase letters, digits and hyphens.
    pub slug: String,
    /// Uploaded image file used as the workspace's icon, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_file: Option<FileId>,
    /// Workspace-wide policies and allowed join domains.
    #[serde(default)]
    pub settings: WorkspaceSettings,
    /// When it was made.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// A workspace in someone's list of them.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    /// The workspace.
    pub workspace: Workspace,
    /// What its organisation is called.
    pub org_name: String,
    /// Who the account is in this workspace.
    pub member_id: MemberId,
    /// What they may do there.
    pub role: Role,
}

/// What a member may do, weakest first, so `role >= Role::Admin` asks "at least an admin".
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum Role {
    /// Sees only the channels they were added to.
    Guest,
    /// Works anywhere that isn't private.
    #[default]
    Member,
    /// Also manages people, channels and settings.
    Admin,
    /// Also manages admins, and can delete the workspace.
    Owner,
}

/// Makes a workspace, and an organisation to own it, with the caller as owner of both.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// What to call it.
    pub name: String,
    /// The organisation to add it to, which the caller must own or administer. `None` makes one.
    pub org_id: Option<OrgId>,
}
method!(Create, "workspaces.create", Account => WorkspaceEntry);

/// Everything needed to draw a workspace: what a client asks for before it opens the gateway.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Boot {}
method!(Boot, "workspaces.boot" => BootOutput);

/// A workspace as the caller sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BootOutput {
    /// The workspace.
    pub workspace: Workspace,
    /// Which of the members the caller is.
    pub me: MemberId,
    /// Whether the caller chose to appear away.
    pub away: bool,
    /// Everyone, including those who've left, whose messages remain.
    pub members: Vec<Member>,
    /// The channels the caller is in.
    pub channels: Vec<ChannelEntry>,
    /// User groups in the workspace, including disabled ones so old messages still show their handle.
    #[serde(default)]
    pub groups: Vec<Group>,
    /// Followed threads with unread replies in channels the caller may read.
    #[serde(default)]
    pub unread_threads: i64,
    /// Followed threads with replies in channels the caller may read.
    #[serde(default)]
    pub followed_threads: Vec<FollowedThread>,
    /// Unread items in the caller's activity feed across readable channels, capped at
    /// [`MAX_UNREAD_COUNT`](crate::activity::MAX_UNREAD_COUNT).
    #[serde(default)]
    pub unread_activity: i64,
    /// Position up to which all activity is marked read for the caller.
    #[serde(default)]
    pub activity_last_read: EventSeq,
    /// The caller's sidebar sections and built-in group preferences.
    // Snapshots recorded before sidebar sections existed omit this field.
    #[serde(default)]
    pub sections: SidebarSections,
    /// Largest file upload the server accepts, in bytes, or `None` from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
    /// Custom emoji and aliases in this workspace, ordered by name.
    #[serde(default)]
    pub emoji: Vec<CustomEmoji>,
    /// The caller's private workspace-wide notification preferences.
    #[serde(default)]
    pub notifications: notify::Preferences,
    /// Where the log stood when this was read. The gateway resumes from here, so nothing is missed.
    pub seq: EventSeq,
}

/// Makes a link that lets people join.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateInvite {
    /// What people who use it become. No higher than the caller's own role.
    pub role: Role,
    /// How many people it lets in. `None` is as many as use it.
    pub max_uses: Option<i32>,
    /// How long it works for, from 1 to 365 days.
    pub expires_in_days: u16,
}
method!(CreateInvite, "invites.create" => Invite);

/// A link that lets people join.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invite {
    /// Its ID, for revoking it.
    pub id: InviteId,
    /// Shown once. Whoever holds it can join.
    pub code: Secret,
    /// When it stops working.
    pub expires_at: Timestamp,
}

/// Joins the workspace an invite is for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcceptInvite {
    /// The code from the link.
    pub code: Secret,
}
method!(AcceptInvite, "invites.accept", Account => WorkspaceEntry);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_order_by_power() {
        assert!(Role::Owner > Role::Admin && Role::Admin > Role::Member && Role::Member > Role::Guest);
    }
}
