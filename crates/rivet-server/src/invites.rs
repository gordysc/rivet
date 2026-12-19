//! Links that let people join a workspace.

use rivet_core::workspace::{AcceptInvite, CreateInvite, Invite, Role, WorkspaceEntry};
use rivet_core::{ApiError, InviteId, WorkspaceId};

use crate::auth::{Actor, SignedIn, new_token, token_hash};
use crate::change::Change;
use crate::limits::Bucket;
use crate::rpc::Rpc;
use crate::{App, Result, workspaces};

/// The methods of [`rivet_core::workspace`] about invites.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(accept)
}

/// Makes an invite. Guests can't, and nobody can invite someone to a higher role than their own.
///
/// # Errors
///
/// When the caller isn't allowed to, or the limits asked for are out of range.
async fn create(app: App, actor: Actor, req: CreateInvite) -> Result<Invite> {
    actor.require(Role::Member, "invite people")?;
    if req.role > actor.role {
        return Err(ApiError::forbidden("You can't invite someone to a higher role than yours.").into());
    }
    if !(1..=365).contains(&req.expires_in_days) || req.max_uses.is_some_and(|n| n < 1) {
        return Err(ApiError::invalid("An invite lasts 1 to 365 days and lets in at least one person.").into());
    }
    app.limits.check(Bucket::InviteAccount, &actor.signed_in.account.to_string()).await?;
    let (id, code) = (InviteId::new(), new_token("rvi"));
    let mut change = Change::begin(&app, actor.workspace).await?;
    let expires_at: jiff_sqlx::Timestamp = sqlx::query_scalar(
        "insert into invites (id, workspace_id, created_by, code_hash, role, max_uses, expires_at)
         values ($1, $2, $3, $4, $5, $6, now() + make_interval(days => $7)) returning expires_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(&token_hash(code.expose())[..])
    .bind(req.role)
    .bind(req.max_uses)
    .bind(i32::from(req.expires_in_days))
    .fetch_one(change.db())
    .await?;
    // No event: nobody's copy of the workspace holds its invites.
    change.commit().await?;
    Ok(Invite { id, code, expires_at: expires_at.to_jiff() })
}

/// Adds the caller to the workspace that an invite is for, and counts the use.
///
/// # Errors
///
/// When the invite is unknown, used up, revoked or too old. The answer is the same for all four, so
/// it doesn't tell a stranger which codes exist. Also when the caller is already a member.
async fn accept(app: App, caller: SignedIn, req: AcceptInvite) -> Result<WorkspaceEntry> {
    app.limits.check(Bucket::InviteAccount, &caller.account.to_string()).await?;
    let hash = token_hash(req.code.expose().trim());
    let used_up = || ApiError::not_found("That invite doesn't work any more. Ask for a new one.");
    let workspace: WorkspaceId = sqlx::query_scalar("select workspace_id from invites where code_hash = $1")
        .bind(&hash[..])
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(used_up)?;

    let mut change = Change::begin(&app, workspace).await?;
    // Checks the limits and counts the use in one statement, so two people can't share the last use.
    let role: Role = sqlx::query_scalar(
        "update invites set uses = uses + 1
          where code_hash = $1 and expires_at > now() and revoked_at is null and (max_uses is null or uses < max_uses)
         returning role",
    )
    .bind(&hash[..])
    .fetch_optional(change.db())
    .await?
    .ok_or_else(used_up)?;
    workspaces::add_member(&mut change, workspace, caller.account, role).await?;
    change.commit().await?;
    workspaces::entry(&app.db, caller.account, workspace).await
}
