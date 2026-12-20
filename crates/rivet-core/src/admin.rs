//! Member administration, email and domain invites, workspace settings, and audit logs.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::compliance::RetentionPolicy;
use crate::member::{Member, Update};
use crate::workspace::{EditWindow, Role, WhoCan, Workspace, WorkspaceEntry};
use crate::{ApiError, AuditLogId, ChannelId, Empty, FileId, InviteId, MemberId, WorkspaceId, method};

/// Maximum number of allowed email domains a workspace may configure.
pub const MAX_ALLOWED_DOMAINS: usize = 50;

/// Maximum number of entries returned on one page of `audit.list`.
pub const MAX_AUDIT_PAGE: u16 = 100;

/// Default number of entries returned on one page of `audit.list`.
pub const DEFAULT_AUDIT_PAGE: u16 = 50;

/// Maximum number of entries exported in one `audit.exportCsv` call.
pub const MAX_AUDIT_CSV: u16 = 2000;

/// Public consumer email domains refused for automatic domain-based workspace joining.
pub const PUBLIC_MAIL_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "yahoo.com",
    "yahoo.co.uk",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "fastmail.com",
    "zoho.com",
    "yandex.com",
    "gmx.com",
    "gmx.net",
    "mail.com",
    "tutanota.com",
    "tuta.io",
    "hey.com",
    "qq.com",
    "163.com",
];

/// Validates and lowercases an email domain for automatic workspace joining.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `raw` is not
/// a valid domain name or belongs to a public consumer mail provider in [`PUBLIC_MAIL_DOMAINS`].
pub fn normalize_domain(raw: &str) -> Result<String, ApiError> {
    let domain = raw.trim().to_ascii_lowercase();
    if domain.is_empty() || domain.len() > 253 || domain.contains('@') || !domain.contains('.') {
        return Err(ApiError::invalid("Enter a valid domain name, such as acme.com."));
    }
    let valid_labels = domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    if !valid_labels {
        return Err(ApiError::invalid("Enter a valid domain name, such as acme.com."));
    }
    if PUBLIC_MAIL_DOMAINS.contains(&domain.as_str()) {
        return Err(ApiError::invalid(format!(
            "Public email domains like {domain} can't join automatically. Use a company domain instead."
        )));
    }
    Ok(domain)
}

/// Changes a workspace member's role.
///
/// Admins may change members, guests and other admins, but may not change owners or make owners.
/// Nobody may raise their own role, and the last active owner cannot be demoted. Demoting a member
/// to [`Role::Guest`] removes them from all non-direct channels not listed in [`channels`](Self::channels).
/// Any open invites the member created that their new role can no longer issue (under the workspace
/// invite policy or role cap) are revoked automatically in the same transaction.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetRole {
    /// Whose role to change.
    pub member: MemberId,
    /// The role to assign.
    pub role: Role,
    /// Channels the member should belong to when becoming a [`Role::Guest`]. Must be empty for other roles.
    #[serde(default)]
    pub channels: Vec<ChannelId>,
    /// Optional end date when assigning [`Role::Guest`]. Must be `None` for other roles.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub guest_expires_at: Option<Timestamp>,
}
method!(SetRole, "members.setRole" => Member);

/// Deactivates a workspace member, ending their access to this workspace at once without signing
/// them out of other workspaces.
///
/// Any open invites created by the deactivated member are revoked automatically in the same
/// transaction. Once deactivated by an admin, the person can return only through [`Reactivate`] or
/// an email invite that an admin or owner sends to their address after deactivation.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Deactivate {
    /// The member to deactivate.
    pub member: MemberId,
}
method!(Deactivate, "members.deactivate" => Member);

/// Reactivates a deactivated or expired member in this workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reactivate {
    /// The member to reactivate.
    pub member: MemberId,
    /// Optional new end date when reactivating a [`Role::Guest`]. Omit to leave active without an end date.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub guest_expires_at: Option<Timestamp>,
}
method!(Reactivate, "members.reactivate" => Member);

/// Transfers workspace ownership to another active member and steps the caller down to admin.
/// Owners only.
///
/// Any open invites created by the former owner that an admin can no longer issue (such as owner
/// invites, or all invites when only owners may invite) are revoked automatically in the same
/// transaction.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransferOwnership {
    /// The active member who will become an owner.
    pub member: MemberId,
}
method!(TransferOwnership, "members.transferOwnership" => Member);

/// Leaves the current workspace voluntarily. The last active owner cannot leave.
///
/// Any open invites created by the departing member are revoked automatically in the same
/// transaction. Someone who left voluntarily may return through a non-owner link invite, an email
/// invite, or an allowed email domain.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LeaveWorkspace {}
method!(LeaveWorkspace, "members.leave" => Empty);

/// Updates a guest's chosen channels and optional end date. Admins and owners only.
///
/// Replacing [`channels`](Self::channels) updates only channels the caller can see: public channels
/// and private channels the caller belongs to. Private channels the caller cannot see are left
/// untouched.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetGuestAccess {
    /// The guest member to update.
    pub member: MemberId,
    /// Replaces the guest's visible non-direct channels when `Some`, keeping any private channels
    /// the caller cannot see. Omit to keep current channels.
    #[serde(default)]
    pub channels: Option<Vec<ChannelId>>,
    /// Updates the guest's access end date. Omit to keep, `null` to clear, timestamp to set.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub expires_at: Update<Timestamp>,
}
method!(SetGuestAccess, "members.setGuestAccess" => Member);

/// Sends a single-use workspace invitation by email.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendInvite {
    /// Email address of the person to invite.
    pub email: String,
    /// Role they receive on joining. Cannot exceed the caller's own role.
    pub role: Role,
    /// How long the invite lasts, from 1 to 365 days.
    pub expires_in_days: u16,
    /// Channels a guest invited by this email will start in. Must be empty for non-guests.
    #[serde(default)]
    pub channels: Vec<ChannelId>,
    /// Optional end date for a guest who accepts this invite. Must be `None` for non-guests.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub guest_expires_at: Option<Timestamp>,
}
method!(SendInvite, "invites.send" => InviteInfo);

/// Metadata for one workspace invite. Never includes the invite secret or its hash.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteInfo {
    /// Its ID, for revoking it.
    pub id: InviteId,
    /// Member who created the invite.
    pub created_by: MemberId,
    /// Role assigned when accepted.
    pub role: Role,
    /// Target email address for an email invite, or `None` for a general link invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// How many times the invite has been used.
    pub uses: i32,
    /// Maximum allowed uses, or `None` when unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<i32>,
    /// Channels assigned when a guest accepts this invite. Private channels the caller cannot
    /// access are omitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guest_channels: Vec<ChannelId>,
    /// End date assigned when a guest accepts this invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub guest_expires_at: Option<Timestamp>,
    /// When the invite stops working.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub expires_at: Timestamp,
    /// When the invite was revoked, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub revoked_at: Option<Timestamp>,
    /// When the invite was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// Lists workspace invites, newest first. Admins and owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListInvites {
    /// Cursor from the previous page's `next` field.
    #[serde(default)]
    pub after: Option<InviteId>,
    /// Include revoked, expired and exhausted invites when `true`.
    #[serde(default)]
    pub include_inactive: bool,
}
method!(ListInvites, "invites.list" => InviteList);

/// One page of workspace invites.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteList {
    /// Invites on this page, newest first.
    pub invites: Vec<InviteInfo>,
    /// Cursor for the next page, if more invites exist.
    pub next: Option<InviteId>,
}

/// Revokes a pending invite so it can no longer be used. Admins and owners only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevokeInvite {
    /// The invite to revoke.
    pub invite: InviteId,
}
method!(RevokeInvite, "invites.revoke" => Empty);

/// Lists workspaces the caller may join automatically using their verified email domain.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiscoverWorkspaces {}
method!(DiscoverWorkspaces, "invites.discover", Account => DiscoverOutput);

/// A workspace open to the caller's verified email domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverableWorkspace {
    /// Workspace ID to pass to [`JoinByDomain`].
    pub id: WorkspaceId,
    /// Workspace display name.
    pub name: String,
    /// Workspace slug.
    pub slug: String,
    /// Owning organisation's name.
    pub org_name: String,
}

/// Workspaces matching the caller's verified email domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverOutput {
    /// Matching workspaces the caller is not already a member of.
    pub workspaces: Vec<DiscoverableWorkspace>,
}

/// Joins a workspace that allows the caller's verified email domain.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinByDomain {
    /// The workspace to join.
    pub workspace: WorkspaceId,
}
method!(JoinByDomain, "invites.joinByDomain", Account => WorkspaceEntry);

/// Updates workspace name, icon, policies, or allowed sign-up domains.
///
/// Admins and owners may call this. Changing any policy to or from [`WhoCan::Owners`] requires an
/// owner.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateWorkspaceSettings {
    /// New workspace display name (1 to 80 characters).
    #[serde(default)]
    pub name: Option<String>,
    /// Uploaded image file for the workspace icon. Omit to keep, `null` to clear, file ID to set.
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
    /// Who may create, edit, enable, disable and change members of user groups.
    #[serde(default)]
    pub manage_groups: Option<WhoCan>,
    /// Who may add custom emoji and aliases.
    #[serde(default)]
    pub add_emoji: Option<WhoCan>,
    /// Who may create and manage workspace apps, bot tokens, and incoming webhooks.
    #[serde(default)]
    pub manage_apps: Option<WhoCan>,
    /// How long after posting members may edit their own messages.
    #[serde(default)]
    pub message_edit_window: Option<EditWindow>,
    /// Replaces the list of company email domains allowed to join without an invite.
    #[serde(default)]
    pub allowed_domains: Option<Vec<String>>,
    /// Turns external link preview fetching on or off for the workspace.
    #[serde(default)]
    pub link_previews: Option<bool>,
    /// Lets the desktop app serve agents on members' computers, or stops it. Owners only.
    #[serde(default)]
    pub local_agents: Option<bool>,
    /// Updates the workspace-wide default message retention policy.
    #[serde(default)]
    pub message_retention: Option<RetentionPolicy>,
}
method!(UpdateWorkspaceSettings, "workspaces.updateSettings" => Workspace);

/// Reads a page of the workspace audit log, newest first. Owners only.
///
/// Private channel IDs in entry details are omitted unless the caller belongs to those channels.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListAuditLog {
    /// Cursor from the previous page's `next` field.
    #[serde(default)]
    pub after: Option<AuditLogId>,
    /// Maximum entries to return (1 to [`MAX_AUDIT_PAGE`], defaults to [`DEFAULT_AUDIT_PAGE`]).
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(ListAuditLog, "audit.list" => AuditLogPage);

/// One recorded administrative action in a workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Entry ID, ordered newest first.
    pub id: AuditLogId,
    /// Member who performed the action.
    pub actor: MemberId,
    /// Short dotted action name, such as `member.role_changed`.
    pub action: String,
    /// Kind of object affected, such as `member`, `invite`, or `workspace`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_kind: String,
    /// ID of the affected member, invite, or workspace, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<Uuid>,
    /// Small structured details; never contains tokens, passwords, invite secrets or message text.
    pub details: Value,
    /// When the action took place.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// One page of audit log entries, newest first.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogPage {
    /// Entries on this page, newest first.
    pub entries: Vec<AuditEntry>,
    /// Cursor for the next (older) page, if more entries exist.
    pub next: Option<AuditLogId>,
}

/// Exports the workspace audit log as formula-safe CSV, newest first. Owners only.
///
/// Private channel IDs in entry details are omitted unless the caller belongs to those channels.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExportAuditCsv {
    /// Cursor from the previous export's `next` field.
    #[serde(default)]
    pub after: Option<AuditLogId>,
    /// Maximum rows to include (1 to [`MAX_AUDIT_CSV`], defaults to [`MAX_AUDIT_CSV`]).
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(ExportAuditCsv, "audit.exportCsv" => AuditCsv);

/// Exported CSV text for the workspace audit log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditCsv {
    /// RFC 4180 CSV document with header row and formula-injection protection.
    pub csv: String,
    /// Cursor for the next batch if more rows exist.
    pub next: Option<AuditLogId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Confirms valid domains normalize to lowercase while malformed and public mail domains fail.
    #[test]
    fn domain_validation_normalizes_and_refuses_public_mail() {
        assert_eq!(normalize_domain("  Acme.COM ").unwrap(), "acme.com");
        assert_eq!(normalize_domain("sub.example-co.org").unwrap(), "sub.example-co.org");

        for bad in ["", "localhost", "bad@acme.com", "-acme.com", "acme-.com", "a..b.com", "ac me.com"] {
            assert_eq!(normalize_domain(bad).unwrap_err().code, ErrorCode::Invalid, "{bad:?} should fail");
        }
        for public in ["gmail.com", "GMAIL.COM", "Outlook.com", "proton.me", "iCloud.com"] {
            let err = normalize_domain(public).unwrap_err();
            assert_eq!(err.code, ErrorCode::Invalid);
            assert!(err.message.contains("Public email domains"), "unexpected error for {public}: {err}");
        }
    }

    /// Confirms `EditWindow` evaluates `Always`, `Never`, and exact `Seconds` boundaries.
    #[test]
    fn edit_window_checks_bounds_and_db_round_trip() {
        let posted = Timestamp::from_second(1_700_000_000).unwrap();
        let later = Timestamp::from_second(1_700_000_300).unwrap();
        let past = Timestamp::from_second(1_700_000_301).unwrap();

        assert!(EditWindow::Always.allows(posted, past));
        assert!(!EditWindow::Never.allows(posted, posted));
        assert!(EditWindow::Seconds(300).allows(posted, later));
        assert!(!EditWindow::Seconds(300).allows(posted, past));

        for window in [EditWindow::Always, EditWindow::Never, EditWindow::Seconds(900)] {
            assert_eq!(EditWindow::from_db_secs(window.to_db_secs()), window);
        }
    }
}
