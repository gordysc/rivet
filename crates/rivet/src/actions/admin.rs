//! Actions for members, invites, workspace settings and the audit log.
//!
//! Only admins and owners can use them, as in Workspace settings. An invite link, a sign-in provider
//! and a provisioning token hold a secret, so they have no action.

use rivet_core::admin::{
    Deactivate, ListAuditLog, ListInvites, Reactivate, RevokeInvite, SendInvite, SetGuestAccess, SetRole, TransferOwnership,
    UpdateWorkspaceSettings,
};
use rivet_core::member::Update;
use rivet_core::workspace::{EditWindow, Role, WhoCan, Workspace};
use rivet_core::{ApiError, FileId, Method};
use serde::{Deserialize, Serialize};

use super::data::{DataRequest, action, dispatch_checked, dispatch_request, permitted};
use super::{Action, ActionError, Effect, ReadTarget, workspace_callback};
use crate::app::App;

action!(
    SetRole,
    "members.set_role",
    Access,
    Admin,
    "Change a member's workspace role. A new guest keeps only direct messages and the channels you give.",
    PRIVATE = false
);
action!(Deactivate, "members.deactivate", Destroy, Admin, "End a member's access to the workspace and revoke their open invites.");
action!(Reactivate, "members.reactivate", Access, Admin, "Restore a deactivated member's access to the workspace.");
action!(SetGuestAccess, "members.set_guest_access", Access, Admin, "Change the channels or the end date of a guest.");
action!(
    TransferOwnership,
    "members.transfer_ownership",
    Destroy,
    Owner,
    "Make another member an owner and become an admin. Only the new owner can undo this.",
    PRIVATE = false
);
action!(ListInvites, "invites.list", Read, Admin, "List workspace invites without their links.");
action!(SendInvite, "invites.send", Access, Admin, "Invite one person to the workspace by email.");
action!(RevokeInvite, "invites.revoke", Destroy, Admin, "Revoke an invite so that nobody can use it.");
action!(ListAuditLog, "audit.list", Read, Owner, "Read the workspace audit log, newest first.");

/// Changes the name, the icon and the rules of the workspace. Omitted fields stay as they are.
///
/// `workspaces.set_retention` changes retention, because that can delete messages.
#[derive(Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSettings {
    /// New workspace name, from 1 to 80 characters.
    #[serde(default)]
    pub name: Option<String>,
    /// Image file for the icon. Use `null` to clear it.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub icon_file: Update<FileId>,
    /// Who may create channels.
    #[serde(default)]
    pub create_channels: Option<WhoCan>,
    /// Who may invite people.
    #[serde(default)]
    pub invite_members: Option<WhoCan>,
    /// Who may use `@channel`, `@here` and `@everyone`.
    #[serde(default)]
    pub mention_everyone: Option<WhoCan>,
    /// Who may manage user groups.
    #[serde(default)]
    pub manage_groups: Option<WhoCan>,
    /// Who may add custom emoji.
    #[serde(default)]
    pub add_emoji: Option<WhoCan>,
    /// Who may manage apps.
    #[serde(default)]
    pub manage_apps: Option<WhoCan>,
    /// How long after posting members may edit their own messages.
    #[serde(default)]
    pub message_edit_window: Option<EditWindow>,
    /// Replaces the list of company email domains that can join without an invite.
    #[serde(default)]
    pub allowed_domains: Option<Vec<String>>,
    /// Whether the server fetches previews of external links.
    #[serde(default)]
    pub link_previews: Option<bool>,
    /// Whether the desktop app serves agents on members' computers. Only an owner can change it, at
    /// the window.
    #[serde(default)]
    pub local_agents: Option<bool>,
}

/// Sends a settings change through the shared access checks.
pub(crate) fn dispatch_update_settings(
    app: &mut App,
    input: UpdateSettings,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<Workspace, ApiError>) + Send + 'static,
) {
    let request = UpdateWorkspaceSettings {
        name: input.name,
        icon_file: input.icon_file,
        create_channels: input.create_channels,
        invite_members: input.invite_members,
        mention_everyone: input.mention_everyone,
        manage_groups: input.manage_groups,
        add_emoji: input.add_emoji,
        manage_apps: input.manage_apps,
        message_edit_window: input.message_edit_window,
        allowed_domains: input.allowed_domains,
        link_previews: input.link_previews,
        local_agents: input.local_agents,
        message_retention: None,
    };
    dispatch_checked(app, Role::Admin, target, request, done);
}

impl Action for UpdateSettings {
    const NAME: &'static str = "workspaces.update_settings";
    const DESCRIPTION: &'static str = "Change the workspace's name, icon and rules, such as who may invite people.";
    const EFFECT: Effect = Effect::Access;
    type Output = Workspace;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Admin) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_update_settings(app, self, ReadTarget::Action, reply);
        }
    }
}
