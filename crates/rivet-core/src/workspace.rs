//! Organisations, their workspaces, and the people in them.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::channel::ChannelEntry;
use crate::{EventSeq, InviteId, MemberId, OrgId, WorkspaceId, method};

/// A place people work together. Everything but accounts belongs to exactly one.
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
    /// When it was made.
    pub created_at: Timestamp,
}

/// A workspace in someone's list of them.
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

/// Someone in a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// Their ID in this workspace.
    pub id: MemberId,
    /// What people call them, and what a mention shows.
    pub display_name: String,
    /// Their name in full.
    pub full_name: String,
    /// Their job, such as "Product designer".
    pub title: String,
    /// What they may do.
    pub role: Role,
    /// They left or were removed. Their messages stay.
    pub deactivated: bool,
    /// When they joined the workspace.
    pub joined_at: Timestamp,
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
    /// Everyone, including those who've left, whose messages remain.
    pub members: Vec<Member>,
    /// The channels the caller is in.
    pub channels: Vec<ChannelEntry>,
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
