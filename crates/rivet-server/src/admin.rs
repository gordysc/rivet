//! Workspace administration: member roles, deactivation, guest access, settings, and audit logs.

use std::collections::HashSet;
use std::fmt::Write as _;

use jiff::Timestamp;
use rivet_core::admin::{
    AuditCsv, AuditEntry, AuditLogPage, DEFAULT_AUDIT_PAGE, Deactivate, ExportAuditCsv, LeaveWorkspace, ListAuditLog, MAX_ALLOWED_DOMAINS,
    MAX_AUDIT_CSV, MAX_AUDIT_PAGE, Reactivate, SetGuestAccess, SetRole, TransferOwnership, UpdateWorkspaceSettings, normalize_domain,
};
use rivet_core::file::FileKind;
use rivet_core::member::{Member, Update};
use rivet_core::workspace::{EditWindow, Role, WhoCan, Workspace};
use rivet_core::{ApiError, AuditLogId, ChannelId, Empty, Event, FileId, MemberId, WorkspaceId};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::accounts::lock_account;
use crate::auth::Actor;
use crate::bus::Notice;
use crate::change::{Audience, Change};
use crate::channels::access;
use crate::members::{MemberRow, member_columns, pg_timestamp};
use crate::rpc::Rpc;
use crate::{App, Result, invites, members, scim, workspaces};

/// The administrative methods of [`rivet_core::admin`] other than invites.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(set_role)
        .on(deactivate)
        .on(reactivate)
        .on(transfer_ownership)
        .on(leave_workspace)
        .on(set_guest_access)
        .on(update_settings)
        .on(list_audit)
        .on(export_audit_csv)
}

/// Writes one audit log row inside the active [`Change`] transaction.
///
/// Callers must never pass tokens, passwords, invite secrets, or message text in `details`.
///
/// # Errors
///
/// When the database fails.
#[expect(clippy::too_many_arguments, reason = "each field maps directly to one audit_logs column")]
pub(crate) async fn record_audit(
    change: &mut Change,
    workspace: WorkspaceId,
    actor: MemberId,
    action: &str,
    target_kind: &str,
    target_id: Option<Uuid>,
    details: Value,
    now: Timestamp,
) -> Result<()> {
    sqlx::query(
        "insert into audit_logs (id, workspace_id, actor_id, action, target_kind, target_id, details, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(AuditLogId::new())
    .bind(workspace)
    .bind(actor)
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(Json(details))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;
    Ok(())
}

/// Outcome of [`deactivate_member_in_change`].
#[derive(Debug)]
pub(crate) enum DeactivateOutcome {
    /// The member was deactivated in this change; the caller must publish [`Notice::MemberEnded`]
    /// after committing the transaction.
    Deactivated(Member),
    /// The member was already deactivated by an admin or SCIM, so no rows changed.
    AlreadyDeactivated(Member),
    /// Refused because this member is the last active owner of the workspace.
    LastOwner,
}

/// Locks all active owner rows in `workspace` and reports whether removing or demoting `losing`
/// leaves at least one other active owner.
pub(crate) async fn has_another_owner(db: &mut PgConnection, workspace: WorkspaceId, losing: MemberId) -> Result<bool> {
    // Ordering by `id` avoids lock inversion if anything else locks multiple member rows.
    let owners: Vec<MemberId> = sqlx::query_scalar(
        "select id from members
          where workspace_id = $1 and role = 'owner' and not is_bot and deactivated_at is null
          order by id
          for update",
    )
    .bind(workspace)
    .fetch_all(db)
    .await?;
    Ok(owners.iter().any(|&id| id != losing))
}

/// Locks all active owner rows in `workspace` and ensures removing or demoting `losing` still
/// leaves at least one active owner.
async fn require_another_owner(db: &mut PgConnection, workspace: WorkspaceId, losing: MemberId) -> Result<()> {
    if !has_another_owner(db, workspace, losing).await? {
        return Err(ApiError::forbidden("A workspace must have at least one owner.").into());
    }
    Ok(())
}

/// Deactivates a non-bot member inside an open [`Change`], announcing [`Event::MemberUpdated`],
/// recording `member.deactivated` in the audit log, and revoking open invites they created.
///
/// Shared by `members.deactivate` and SCIM provisioning (`active: false` / `DELETE`) so both paths
/// enforce the exact same last-owner check, event emission, audit logging, and invite cleanup.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn deactivate_member_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    before: MemberRow,
    deactivated_by: Option<MemberId>,
    audit_actor: Option<MemberId>,
    via: Option<&str>,
    now: Timestamp,
) -> Result<DeactivateOutcome> {
    // An already admin/SCIM-deactivated member is a no-op; someone who left voluntarily can still
    // be explicitly deactivated so they cannot return via link or domain.
    if before.deactivated_at.is_some() && !before.left_voluntarily {
        return Ok(DeactivateOutcome::AlreadyDeactivated(before.into_member(now)));
    }
    let member_id = before.id;
    let role = before.role;
    if role == Role::Owner && before.deactivated_at.is_none() && !has_another_owner(change.db(), workspace, member_id).await? {
        return Ok(DeactivateOutcome::LastOwner);
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members set deactivated_at = $2, deactivated_by = $3, left_voluntarily = false where id = $1 returning ",
        member_columns!()
    ))
    .bind(member_id)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(deactivated_by)
    .fetch_one(change.db())
    .await?;

    let member = updated.into_member(now);
    members::announce(change, member.clone()).await?;
    let mut details = json!({ "role": role });
    if let Some(source) = via
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("via".into(), json!(source));
    }
    if let Some(actor_id) = audit_actor {
        record_audit(change, workspace, actor_id, "member.deactivated", "member", Some(member_id.0), details, now).await?;
        invites::revoke_for_member(change, workspace, actor_id, member_id, None, "deactivated", now).await?;
    } else {
        invites::revoke_for_member_without_audit(change, workspace, member_id, now).await?;
    }
    Ok(DeactivateOutcome::Deactivated(member))
}

/// Reactivates an inactive non-bot member inside an open [`Change`], announcing
/// [`Event::MemberUpdated`] and recording `member.reactivated` in the audit log.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn reactivate_member_in_change(
    change: &mut Change,
    workspace: WorkspaceId,
    before: MemberRow,
    guest_expires_at: Option<Timestamp>,
    audit_actor: Option<MemberId>,
    via: Option<&str>,
    now: Timestamp,
) -> Result<(Member, bool)> {
    if !before.is_inactive(now) {
        return Ok((before.into_member(now), false));
    }
    let member_id = before.id;
    let role = before.role;
    let next_expires = if role == Role::Guest { guest_expires_at } else { None };
    let updated: MemberRow = sqlx::query_as(concat!(
        "update members set deactivated_at = null, deactivated_by = null, left_voluntarily = false, guest_expires_at = $2 where id = $1 returning ",
        member_columns!()
    ))
    .bind(member_id)
    .bind(next_expires.map(jiff_sqlx::Timestamp::from))
    .fetch_one(change.db())
    .await?;

    let member = updated.into_member(now);
    members::announce(change, member.clone()).await?;
    let mut details = json!({ "role": role });
    if let Some(until) = next_expires
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("guest_expires_at".into(), json!(until));
    }
    if let Some(source) = via
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("via".into(), json!(source));
    }
    if let Some(actor_id) = audit_actor {
        record_audit(change, workspace, actor_id, "member.reactivated", "member", Some(member_id.0), details, now).await?;
    }
    Ok((member, true))
}

/// Validates and deduplicates guest channel IDs, ensuring each is a non-archived public or private
/// channel in `actor.workspace` that `actor` may access.
pub(crate) async fn check_guest_channels(db: &mut PgConnection, actor: &Actor, raw: &[ChannelId]) -> Result<Vec<ChannelId>> {
    let mut seen = HashSet::with_capacity(raw.len());
    let mut channels = Vec::with_capacity(raw.len());
    for &id in raw {
        if !seen.insert(id) {
            continue;
        }
        let channel = access(db, actor, id).await?.channel;
        if channel.kind.is_direct() {
            return Err(ApiError::invalid("Choose channels, not direct messages, for guest access.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("Archived channels can't be assigned to a guest.").into());
        }
        channels.push(id);
    }
    Ok(channels)
}

/// Validates an optional future timestamp for guest expiry, truncated to Postgres microseconds.
pub(crate) fn check_future_expiry(ts: Option<Timestamp>, now: Timestamp) -> Result<Option<Timestamp>> {
    let Some(ts) = ts else { return Ok(None) };
    let ts = pg_timestamp(ts)?;
    if ts <= now {
        return Err(ApiError::invalid("Choose a guest end date in the future.").into());
    }
    Ok(Some(ts))
}

/// Handles `members.setRole`.
async fn set_role(app: App, actor: Actor, req: SetRole) -> Result<Member> {
    let now = app.now();
    if req.role != Role::Guest && (!req.channels.is_empty() || req.guest_expires_at.is_some()) {
        return Err(ApiError::invalid("Channels and end dates apply only to guests.").into());
    }
    let guest_expires_at = check_future_expiry(req.guest_expires_at, now)?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "change member roles")?;

    let before = members::fetch_member(change.db(), actor.workspace, req.member)
        .await?
        .ok_or_else(|| ApiError::not_found("That member doesn't exist."))?;
    if before.is_bot {
        return Err(ApiError::forbidden("A bot's role can't be changed.").into());
    }
    if before.is_inactive(now) {
        return Err(ApiError::conflict("Reactivate that member before changing their role.").into());
    }
    if req.member == actor.member && req.role > actor.role {
        return Err(ApiError::forbidden("You can't raise your own role.").into());
    }
    if before.role == Role::Owner && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can change an owner's role.").into());
    }
    if req.role == Role::Owner && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can make someone an owner.").into());
    }
    if before.role == Role::Owner && req.role < Role::Owner {
        require_another_owner(change.db(), actor.workspace, req.member).await?;
    }

    let guest_channels = if req.role == Role::Guest { check_guest_channels(change.db(), &actor, &req.channels).await? } else { Vec::new() };
    let before_expires = before.guest_expires_at.map(|t| t.to_jiff());
    if before.role == req.role && (req.role != Role::Guest || (req.channels.is_empty() && before_expires == guest_expires_at)) {
        return Ok(before.into_member(now));
    }

    let updated: MemberRow =
        sqlx::query_as(concat!("update members set role = $2, guest_expires_at = $3 where id = $1 returning ", member_columns!()))
            .bind(req.member)
            .bind(req.role)
            .bind(guest_expires_at.map(jiff_sqlx::Timestamp::from))
            .fetch_one(change.db())
            .await?;

    let member = updated.into_member(now);
    if req.role == Role::Guest {
        // Announce the downgrade before syncing channels so clients treat subsequent `ChannelLeft`
        // events as guest access revocation and drop threads and saved items from removed channels.
        // Demoting a non-guest removes all unchosen channels; updating an existing guest preserves
        // private channels the caller cannot see.
        let visible_to = (before.role == Role::Guest).then_some(actor.member);
        members::announce(&mut change, member.clone()).await?;
        workspaces::sync_guest_channels(&mut change, actor.workspace, req.member, &guest_channels, visible_to, now).await?;
        crate::activity::on_access_changed(&mut change, actor.workspace, req.member, now).await?;
    } else {
        if before.role == Role::Guest {
            workspaces::join_default_channels(&mut change, actor.workspace, req.member, now).await?;
        }
        members::announce(&mut change, member.clone()).await?;
    }
    let mut details = json!({ "from": before.role, "to": req.role });
    if req.role == Role::Guest
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("channels".into(), json!(guest_channels));
        if let Some(until) = guest_expires_at {
            obj.insert("guest_expires_at".into(), json!(until));
        }
    }
    record_audit(&mut change, actor.workspace, actor.member, "member.role_changed", "member", Some(req.member.0), details, now).await?;
    if req.role < before.role {
        invites::revoke_for_member(&mut change, actor.workspace, actor.member, req.member, Some(req.role), "role_changed", now).await?;
    }
    change.commit().await?;
    app.bus.publish(Notice::CanvasMemberAccessChanged { workspace: actor.workspace, member: req.member }).await;
    Ok(member)
}

/// Handles `members.deactivate`, revoking any open invites created by the deactivated member in
/// the same transaction.
async fn deactivate(app: App, actor: Actor, req: Deactivate) -> Result<Member> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "deactivate members")?;

    let before = members::fetch_member(change.db(), actor.workspace, req.member)
        .await?
        .ok_or_else(|| ApiError::not_found("That member doesn't exist."))?;
    if before.is_bot {
        return Err(ApiError::invalid("Disable the app instead of deactivating its bot.").into());
    }
    if before.role == Role::Owner && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can deactivate an owner.").into());
    }
    match deactivate_member_in_change(&mut change, actor.workspace, before, Some(actor.member), Some(actor.member), None, now).await? {
        DeactivateOutcome::AlreadyDeactivated(member) => Ok(member),
        DeactivateOutcome::LastOwner => Err(ApiError::forbidden("A workspace must have at least one owner.").into()),
        DeactivateOutcome::Deactivated(member) => {
            change.commit().await?;
            // Close only this member's open gateways in this workspace; their other workspaces stay active.
            app.bus.publish(Notice::MemberEnded { workspace: actor.workspace, member: req.member }).await;
            Ok(member)
        }
    }
}

/// Handles `members.reactivate`.
async fn reactivate(app: App, actor: Actor, req: Reactivate) -> Result<Member> {
    let now = app.now();
    let guest_expires_at = check_future_expiry(req.guest_expires_at, now)?;
    actor.require(Role::Admin, "reactivate members")?;

    // Look up the target member's account before locking so we can follow global lock order:
    // Tier 3 (`accounts ... for update`) before Tier 5 (`Change` workspace lock).
    let target_account: Option<(rivet_core::OrgId, Option<rivet_core::AccountId>)> = sqlx::query_as(
        "select w.org_id, m.account_id
           from members m
           join workspaces w on w.id = m.workspace_id
          where m.workspace_id = $1 and m.id = $2",
    )
    .bind(actor.workspace)
    .bind(req.member)
    .fetch_optional(&app.db)
    .await?;

    let (mut change, actor, target_org_and_account) = match target_account {
        Some((org_id, Some(account_id))) => {
            let mut tx = app.begin_db().await?;
            lock_account(&mut tx, account_id).await?;
            let mut change = Change::within(&app, tx, actor.workspace).await?;
            let actor = actor.refresh(change.db(), now).await?;
            (change, actor, Some((org_id, account_id)))
        }
        _ => {
            let (change, actor) = Change::begin(&app, actor).await?;
            (change, actor, None)
        }
    };
    actor.require(Role::Admin, "reactivate members")?;

    let before = members::fetch_member(change.db(), actor.workspace, req.member)
        .await?
        .ok_or_else(|| ApiError::not_found("That member doesn't exist."))?;
    if before.is_bot {
        return Err(ApiError::invalid("Enable the app instead of reactivating its bot.").into());
    }
    if before.role == Role::Owner && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can reactivate an owner.").into());
    }
    if before.role != Role::Guest && guest_expires_at.is_some() {
        return Err(ApiError::invalid("End dates apply only to guests.").into());
    }
    if let Some((org_id, account_id)) = target_org_and_account
        && scim::is_deactivated_in_org(change.db(), org_id, account_id).await?
    {
        return Err(ApiError::forbidden(
            "This member is deactivated by SCIM provisioning. Reactivate them in your identity provider instead.",
        )
        .into());
    }
    let (member, changed) =
        reactivate_member_in_change(&mut change, actor.workspace, before, guest_expires_at, Some(actor.member), None, now).await?;
    if changed {
        change.commit().await?;
    }
    Ok(member)
}

/// Handles `members.transferOwnership`.
async fn transfer_ownership(app: App, actor: Actor, req: TransferOwnership) -> Result<Member> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Owner, "transfer workspace ownership")?;

    if req.member == actor.member {
        return Err(ApiError::invalid("Choose another member to transfer ownership to.").into());
    }
    let before = members::fetch_member(change.db(), actor.workspace, req.member)
        .await?
        .ok_or_else(|| ApiError::not_found("That member doesn't exist."))?;
    if before.is_bot {
        return Err(ApiError::forbidden("Workspace ownership can't be transferred to a bot.").into());
    }
    if before.is_inactive(now) {
        return Err(ApiError::conflict("Reactivate that member before transferring ownership to them.").into());
    }

    // Lock active owner rows in deterministic order alongside the workspace row lock.
    let _: Vec<MemberId> = sqlx::query_scalar(
        "select id from members where workspace_id = $1 and role = 'owner' and not is_bot and deactivated_at is null order by id for update",
    )
    .bind(actor.workspace)
    .fetch_all(change.db())
    .await?;

    let promoted: MemberRow =
        sqlx::query_as(concat!("update members set role = 'owner', guest_expires_at = null where id = $1 returning ", member_columns!()))
            .bind(req.member)
            .fetch_one(change.db())
            .await?;
    let demoted: MemberRow = sqlx::query_as(concat!("update members set role = 'admin' where id = $1 returning ", member_columns!()))
        .bind(actor.member)
        .fetch_one(change.db())
        .await?;

    if before.role == Role::Guest {
        workspaces::join_default_channels(&mut change, actor.workspace, req.member, now).await?;
    }

    let new_owner = promoted.into_member(now);
    let former_owner = demoted.into_member(now);
    members::announce(&mut change, new_owner.clone()).await?;
    members::announce(&mut change, former_owner).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "workspace.ownership_transferred",
        "member",
        Some(req.member.0),
        json!({ "from": actor.member, "to": req.member }),
        now,
    )
    .await?;
    invites::revoke_for_member(&mut change, actor.workspace, actor.member, actor.member, Some(Role::Admin), "ownership_transferred", now)
        .await?;
    change.commit().await?;
    Ok(new_owner)
}

/// Handles `members.leave`, recording `member.left` and revoking any open invites created by the
/// departing member in the same transaction.
async fn leave_workspace(app: App, actor: Actor, _: LeaveWorkspace) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require_human("leave a workspace")?;
    if actor.role == Role::Owner {
        require_another_owner(change.db(), actor.workspace, actor.member).await?;
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members set deactivated_at = $2, deactivated_by = null, left_voluntarily = true where id = $1 returning ",
        member_columns!()
    ))
    .bind(actor.member)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;
    members::announce(&mut change, updated.into_member(now)).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "member.left",
        "member",
        Some(actor.member.0),
        json!({ "role": actor.role }),
        now,
    )
    .await?;
    invites::revoke_for_member(&mut change, actor.workspace, actor.member, actor.member, None, "left", now).await?;
    change.commit().await?;
    app.bus.publish(Notice::MemberEnded { workspace: actor.workspace, member: actor.member }).await;
    Ok(Empty {})
}

/// Handles `members.setGuestAccess`, preserving any private channels the caller cannot see.
async fn set_guest_access(app: App, actor: Actor, req: SetGuestAccess) -> Result<Member> {
    let now = app.now();
    let expires_update = match req.expires_at {
        Update::Keep => Update::Keep,
        Update::Clear => Update::Clear,
        Update::Set(ts) => {
            let ts = check_future_expiry(Some(ts), now)?.expect("Some timestamp stays Some");
            Update::Set(ts)
        }
    };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "change guest access")?;

    let before = members::fetch_member(change.db(), actor.workspace, req.member)
        .await?
        .ok_or_else(|| ApiError::not_found("That member doesn't exist."))?;
    if before.is_bot || before.role != Role::Guest {
        return Err(ApiError::invalid("That member isn't a guest.").into());
    }
    if before.deactivated_at.is_some() {
        return Err(ApiError::conflict("Reactivate that guest before changing their access.").into());
    }

    let channels = match req.channels.as_deref() {
        Some(list) => Some(check_guest_channels(change.db(), &actor, list).await?),
        None => None,
    };
    let before_expires = before.guest_expires_at.map(|t| t.to_jiff());
    let next_expires = match expires_update {
        Update::Keep => before_expires,
        Update::Clear => None,
        Update::Set(ts) => Some(ts),
    };
    let expires_changed = next_expires != before_expires;

    if !expires_changed && channels.is_none() {
        return Ok(before.into_member(now));
    }

    let mut details = Map::new();
    let member = if expires_changed {
        let updated: MemberRow =
            sqlx::query_as(concat!("update members set guest_expires_at = $2 where id = $1 returning ", member_columns!()))
                .bind(req.member)
                .bind(next_expires.map(jiff_sqlx::Timestamp::from))
                .fetch_one(change.db())
                .await?;
        details.insert("expires_at".into(), json!(next_expires));
        let member = updated.into_member(now);
        members::announce(&mut change, member.clone()).await?;
        member
    } else {
        before.into_member(now)
    };

    if let Some(channels) = channels {
        workspaces::sync_guest_channels(&mut change, actor.workspace, req.member, &channels, Some(actor.member), now).await?;
        details.insert("channels".into(), json!(channels));
    }

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "guest.access_updated",
        "member",
        Some(req.member.0),
        Value::Object(details),
        now,
    )
    .await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasMemberAccessChanged { workspace: actor.workspace, member: req.member }).await;
    Ok(member)
}

/// Validates a workspace name against length and single-line rules.
fn check_workspace_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(ApiError::invalid("Give the workspace a name, in up to 80 characters.").into());
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("Workspace name must be one line.").into());
    }
    Ok(name.to_owned())
}

/// Validates an [`EditWindow`] update before acquiring a transaction.
fn check_edit_window(window: EditWindow) -> Result<EditWindow> {
    if let EditWindow::Seconds(secs) = window
        && (secs == 0 || i32::try_from(secs).is_err())
    {
        return Err(ApiError::invalid("Choose an edit limit of at least 1 second, or use 'never'.").into());
    }
    Ok(window)
}

/// Validates, normalizes, sorts, and deduplicates a workspace's allowed sign-up domains.
fn check_allowed_domains(raw: &[String]) -> Result<Vec<String>> {
    if raw.len() > MAX_ALLOWED_DOMAINS {
        return Err(ApiError::invalid(format!("A workspace can allow up to {MAX_ALLOWED_DOMAINS} domains.")).into());
    }
    let mut domains = Vec::with_capacity(raw.len());
    for entry in raw {
        domains.push(normalize_domain(entry)?);
    }
    domains.sort_unstable();
    domains.dedup();
    Ok(domains)
}

/// Verifies `file_id` is an unshared image uploaded by `actor` in `actor.workspace` (or already
/// the workspace's icon).
async fn check_icon_file(db: &mut PgConnection, actor: &Actor, file_id: FileId, current: Option<FileId>) -> Result<()> {
    if current == Some(file_id) {
        return Ok(());
    }
    let row: Option<(FileKind, MemberId, Option<rivet_core::MessageId>, bool, bool)> = sqlx::query_as(
        "select f.kind, f.uploaded_by, f.message_id,
                exists(select from scheduled_message_files smf where smf.file_id = f.id),
                exists(select from forwarded_files ff where ff.file_id = f.id)
           from files f where f.id = $1 and f.workspace_id = $2",
    )
    .bind(file_id)
    .bind(actor.workspace)
    .fetch_optional(db)
    .await?;
    let Some((kind, uploaded_by, message_id, scheduled, forwarded)) = row else {
        return Err(ApiError::not_found("That file doesn't exist.").into());
    };
    if uploaded_by != actor.member || message_id.is_some() || scheduled || forwarded {
        return Err(ApiError::invalid("Upload a fresh image file to use as the workspace icon.").into());
    }
    if kind != FileKind::Image {
        return Err(ApiError::invalid("Choose an image file for the workspace icon.").into());
    }
    Ok(())
}

/// Handles `workspaces.updateSettings`.
async fn update_settings(app: App, actor: Actor, req: UpdateWorkspaceSettings) -> Result<Workspace> {
    let now = app.now();
    let name = req.name.as_deref().map(check_workspace_name).transpose()?;
    let edit_window = req.message_edit_window.map(check_edit_window).transpose()?;
    let allowed_domains = req.allowed_domains.as_deref().map(check_allowed_domains).transpose()?;
    let message_retention = req.message_retention.map(rivet_core::compliance::RetentionPolicy::validate).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "change workspace settings")?;

    let before = workspaces::fetch_workspace(change.db(), actor.workspace).await?;
    let next_name = name.unwrap_or_else(|| before.name.clone());
    let next_icon = match req.icon_file {
        Update::Keep => before.icon_file,
        Update::Clear => None,
        Update::Set(id) => {
            check_icon_file(change.db(), &actor, id, before.icon_file).await?;
            Some(id)
        }
    };
    let next_create_channels = req.create_channels.unwrap_or(before.settings.create_channels);
    let next_invite_members = req.invite_members.unwrap_or(before.settings.invite_members);
    let next_mention_everyone = req.mention_everyone.unwrap_or(before.settings.mention_everyone);
    let next_manage_groups = req.manage_groups.unwrap_or(before.settings.manage_groups);
    let next_add_emoji = req.add_emoji.unwrap_or(before.settings.add_emoji);
    let next_manage_apps = req.manage_apps.unwrap_or(before.settings.manage_apps);
    let next_edit_window = edit_window.unwrap_or(before.settings.message_edit_window);
    let next_domains = allowed_domains.unwrap_or_else(|| before.settings.allowed_domains.clone());
    let next_link_previews = req.link_previews.unwrap_or(before.settings.link_previews);
    let next_local_agents = req.local_agents.unwrap_or(before.settings.local_agents);
    let next_retention = message_retention.unwrap_or(before.settings.message_retention);

    // Prevent admins from lowering an owner-only restriction or locking themselves out with one.
    let touches_owner_policy = [
        (before.settings.create_channels, next_create_channels),
        (before.settings.invite_members, next_invite_members),
        (before.settings.mention_everyone, next_mention_everyone),
        (before.settings.manage_groups, next_manage_groups),
        (before.settings.add_emoji, next_add_emoji),
        (before.settings.manage_apps, next_manage_apps),
    ]
    .into_iter()
    .any(|(old, new)| old != new && (old == WhoCan::Owners || new == WhoCan::Owners));
    // Only an owner decides whether agents may read the workspace, in both directions.
    let touches_owner_policy = touches_owner_policy || next_local_agents != before.settings.local_agents;
    if touches_owner_policy && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can change an owner-only setting.").into());
    }

    let mut details = Map::new();
    if next_name != before.name {
        details.insert("name".into(), json!({ "from": before.name, "to": next_name }));
    }
    if next_icon != before.icon_file {
        details.insert("icon_file".into(), json!({ "from": before.icon_file, "to": next_icon }));
    }
    if next_create_channels != before.settings.create_channels {
        details.insert("create_channels".into(), json!({ "from": before.settings.create_channels, "to": next_create_channels }));
    }
    if next_invite_members != before.settings.invite_members {
        details.insert("invite_members".into(), json!({ "from": before.settings.invite_members, "to": next_invite_members }));
    }
    if next_mention_everyone != before.settings.mention_everyone {
        details.insert("mention_everyone".into(), json!({ "from": before.settings.mention_everyone, "to": next_mention_everyone }));
    }
    if next_manage_groups != before.settings.manage_groups {
        details.insert("manage_groups".into(), json!({ "from": before.settings.manage_groups, "to": next_manage_groups }));
    }
    if next_add_emoji != before.settings.add_emoji {
        details.insert("add_emoji".into(), json!({ "from": before.settings.add_emoji, "to": next_add_emoji }));
    }
    if next_manage_apps != before.settings.manage_apps {
        details.insert("manage_apps".into(), json!({ "from": before.settings.manage_apps, "to": next_manage_apps }));
    }
    if next_edit_window != before.settings.message_edit_window {
        details.insert("message_edit_window".into(), json!({ "from": before.settings.message_edit_window, "to": next_edit_window }));
    }
    if next_domains != before.settings.allowed_domains {
        details.insert("allowed_domains".into(), json!({ "from": before.settings.allowed_domains, "to": next_domains }));
    }
    if next_link_previews != before.settings.link_previews {
        details.insert("link_previews".into(), json!({ "from": before.settings.link_previews, "to": next_link_previews }));
    }
    if next_local_agents != before.settings.local_agents {
        details.insert("local_agents".into(), json!({ "from": before.settings.local_agents, "to": next_local_agents }));
    }
    if next_retention != before.settings.message_retention {
        details.insert("message_retention".into(), json!({ "from": before.settings.message_retention, "to": next_retention }));
    }
    if details.is_empty() {
        return Ok(before);
    }

    sqlx::query(
        "update workspaces
            set name = $2,
                icon_file_id = $3,
                who_can_create_channels = $4,
                who_can_invite = $5,
                who_can_mention_everyone = $6,
                who_can_manage_groups = $7,
                who_can_add_emoji = $8,
                who_can_manage_apps = $9,
                message_edit_window_secs = $10,
                allowed_domains = $11,
                link_previews = $12,
                message_retention_days = $13,
                local_agents = $14
          where id = $1",
    )
    .bind(actor.workspace)
    .bind(&next_name)
    .bind(next_icon)
    .bind(next_create_channels)
    .bind(next_invite_members)
    .bind(next_mention_everyone)
    .bind(next_manage_groups)
    .bind(next_add_emoji)
    .bind(next_manage_apps)
    .bind(next_edit_window.to_db_secs())
    .bind(&next_domains)
    .bind(next_link_previews)
    .bind(next_retention.to_workspace_db())
    .bind(next_local_agents)
    .execute(change.db())
    .await?;

    let updated = workspaces::fetch_workspace(change.db(), actor.workspace).await?;
    change.log(Audience::Workspace, &Event::WorkspaceUpdated { workspace: updated.clone() }).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "workspace.settings_updated",
        "workspace",
        Some(actor.workspace.0),
        Value::Object(details),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// One row read from `audit_logs`.
#[derive(Debug, sqlx::FromRow)]
struct AuditRow {
    /// Entry ID.
    id: AuditLogId,
    /// Acting member ID.
    actor_id: MemberId,
    /// Acting member's display name (populated for CSV exports).
    actor_name: String,
    /// Action name.
    action: String,
    /// Target object kind.
    target_kind: String,
    /// Target object ID.
    target_id: Option<Uuid>,
    /// Structured JSON details.
    details: Json<Value>,
    /// When the action occurred.
    created_at: jiff_sqlx::Timestamp,
}

impl From<AuditRow> for AuditEntry {
    fn from(row: AuditRow) -> Self {
        Self {
            id: row.id,
            actor: row.actor_id,
            action: row.action,
            target_kind: row.target_kind,
            target_id: row.target_id,
            details: row.details.0,
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// Collects channel IDs from a JSON array of UUID strings into `referenced` without duplicates.
fn collect_channel_ids(values: &[Value], seen: &mut HashSet<ChannelId>, referenced: &mut Vec<ChannelId>) {
    for id in values.iter().filter_map(Value::as_str).filter_map(|s| s.parse::<ChannelId>().ok()) {
        if seen.insert(id) {
            referenced.push(id);
        }
    }
}

/// Retains only channel IDs in `visible` inside a JSON array of UUID strings.
fn retain_visible_channel_ids(values: &mut Vec<Value>, visible: &HashSet<ChannelId>) {
    values.retain(|value| value.as_str().and_then(|s| s.parse::<ChannelId>().ok()).is_some_and(|id| visible.contains(&id)));
}

/// Removes private channel IDs that `actor` cannot access from `"channels"`, `"default_channels"`,
/// and `"channel_id"` fields in audit-row `details`, matching [`access`] visibility rules.
async fn redact_hidden_channels(db: &mut PgConnection, actor: &Actor, rows: &mut [AuditRow]) -> Result<()> {
    let mut referenced = Vec::new();
    let mut seen = HashSet::new();
    for row in rows.iter() {
        for key in ["channels", "default_channels"] {
            match row.details.0.get(key) {
                Some(Value::Array(list)) => collect_channel_ids(list, &mut seen, &mut referenced),
                Some(Value::Object(diff)) => {
                    for side in ["from", "to"] {
                        if let Some(Value::Array(list)) = diff.get(side) {
                            collect_channel_ids(list, &mut seen, &mut referenced);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(id) = row.details.0.get("channel_id").and_then(Value::as_str).and_then(|s| s.parse::<ChannelId>().ok())
            && seen.insert(id)
        {
            referenced.push(id);
        }
    }
    if referenced.is_empty() {
        return Ok(());
    }
    // Audit readers are owners (above `Role::Guest`), so public channels are visible while private
    // channels stay hidden unless `actor.member` belongs to them.
    let visible: HashSet<ChannelId> = sqlx::query_scalar(
        "select id from channels
          where workspace_id = $1
            and id = any($2)
            and (kind = 'public'
                 or exists(select from channel_members cm where cm.channel_id = channels.id and cm.member_id = $3))",
    )
    .bind(actor.workspace)
    .bind(&referenced)
    .bind(actor.member)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    for row in rows.iter_mut() {
        for key in ["channels", "default_channels"] {
            match row.details.0.get_mut(key) {
                Some(Value::Array(list)) => retain_visible_channel_ids(list, &visible),
                Some(Value::Object(diff)) => {
                    for side in ["from", "to"] {
                        if let Some(Value::Array(list)) = diff.get_mut(side) {
                            retain_visible_channel_ids(list, &visible);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(obj) = row.details.0.as_object_mut()
            && let Some(id) = obj.get("channel_id").and_then(Value::as_str).and_then(|s| s.parse::<ChannelId>().ok())
            && !visible.contains(&id)
        {
            obj.remove("channel_id");
        }
    }
    Ok(())
}

/// Fetches one newest-first page of audit rows after `after` with an extra row to detect pagination,
/// redacting private channel IDs that `actor` cannot access.
async fn fetch_audit_rows(
    db: &mut PgConnection,
    actor: &Actor,
    after: Option<AuditLogId>,
    limit: u16,
) -> Result<(Vec<AuditRow>, Option<AuditLogId>)> {
    let mut rows: Vec<AuditRow> = sqlx::query_as(
        "select a.id, a.actor_id, m.display_name as actor_name, a.action, a.target_kind,
                a.target_id, a.details, a.created_at
           from audit_logs a
           join members m on m.id = a.actor_id
          where a.workspace_id = $1
            and ($2::uuid is null or a.id < $2)
          order by a.id desc
          limit $3",
    )
    .bind(actor.workspace)
    .bind(after)
    .bind(i64::from(limit) + 1)
    .fetch_all(&mut *db)
    .await?;
    let wanted = usize::from(limit);
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    redact_hidden_channels(db, actor, &mut rows).await?;
    let next = rows.last().filter(|_| more).map(|row| row.id);
    Ok((rows, next))
}

/// Handles `audit.list` (owners only).
async fn list_audit(app: App, actor: Actor, req: ListAuditLog) -> Result<AuditLogPage> {
    let limit = req.limit.unwrap_or(DEFAULT_AUDIT_PAGE).clamp(1, MAX_AUDIT_PAGE);
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Owner, "read the audit log")?;
    let (rows, next) = fetch_audit_rows(&mut tx, &actor, req.after, limit).await?;
    tx.commit().await?;
    Ok(AuditLogPage { entries: rows.into_iter().map(Into::into).collect(), next })
}

/// Handles `audit.exportCsv` (owners only).
async fn export_audit_csv(app: App, actor: Actor, req: ExportAuditCsv) -> Result<AuditCsv> {
    let limit = req.limit.unwrap_or(MAX_AUDIT_CSV).clamp(1, MAX_AUDIT_CSV);
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Owner, "export the audit log")?;
    let (rows, next) = fetch_audit_rows(&mut tx, &actor, req.after, limit).await?;
    tx.commit().await?;
    Ok(AuditCsv { csv: render_csv(&rows), next })
}

/// Escapes one CSV cell per RFC 4180 and neutralizes spreadsheet formula injection.
///
/// Any cell starting with `=`, `+`, `-`, `@`, tab, or carriage return is prefixed with `'` so
/// spreadsheet software treats it as literal text instead of a formula.
fn csv_cell(value: &str) -> String {
    let neutralized = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{value}") } else { value.to_owned() };
    if neutralized.contains([',', '"', '\n', '\r']) {
        let mut out = String::with_capacity(neutralized.len() + 2);
        out.push('"');
        for ch in neutralized.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        neutralized
    }
}

/// Formats audit rows as an RFC 4180 CSV document with a header row.
fn render_csv(rows: &[AuditRow]) -> String {
    let mut out = String::from("id,created_at,actor_id,actor_name,action,target_kind,target_id,details\r\n");
    for row in rows {
        let target_id = row.target_id.map(|id| id.to_string()).unwrap_or_default();
        let details = serde_json::to_string(&row.details.0).unwrap_or_else(|_| "{}".into());
        let cols = [
            row.id.to_string(),
            row.created_at.to_jiff().to_string(),
            row.actor_id.to_string(),
            row.actor_name.clone(),
            row.action.clone(),
            row.target_kind.clone(),
            target_id,
            details,
        ];
        for (idx, col) in cols.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}", csv_cell(col));
        }
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms all six formula-injection leading characters and RFC 4180 quoting are neutralized.
    #[test]
    fn csv_cell_stops_formula_injection_and_escapes_delimiters() {
        assert_eq!(csv_cell("=SUM(A1:A2)"), "'=SUM(A1:A2)");
        assert_eq!(csv_cell("+1+2"), "'+1+2");
        assert_eq!(csv_cell("-2+3"), "'-2+3");
        assert_eq!(csv_cell("@SUM(1)"), "'@SUM(1)");
        assert_eq!(csv_cell("\t=cmd"), "'\t=cmd");
        assert_eq!(csv_cell("\r=cmd"), "\"'\r=cmd\"");
        assert_eq!(csv_cell("=HYPERLINK(\"http://evil\",\"click\")"), "\"'=HYPERLINK(\"\"http://evil\"\",\"\"click\"\")\"");
        assert_eq!(csv_cell("plain, text"), "\"plain, text\"");
        assert_eq!(csv_cell("Ada"), "Ada");
    }
}
