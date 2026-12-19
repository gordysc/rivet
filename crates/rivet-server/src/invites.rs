//! Workspace invites: shareable links, email invitations, revocation, and verified-domain joins.

use jiff::{SignedDuration, Timestamp};
use rivet_core::admin::{
    DiscoverOutput, DiscoverWorkspaces, DiscoverableWorkspace, InviteInfo, InviteList, JoinByDomain, ListInvites, RevokeInvite, SendInvite,
};
use rivet_core::workspace::{AcceptInvite, CreateInvite, Invite, Role, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, InviteId, MemberId, WorkspaceId};
use serde_json::json;

use crate::accounts::{lock_account, tidy_email};
use crate::admin::{check_future_expiry, check_guest_channels, record_audit};
use crate::auth::{Actor, SignedIn, new_token, token_hash};
use crate::change::Change;
use crate::limits::Bucket;
use crate::rpc::Rpc;
use crate::{App, Result, mail, members, scim, workspaces};

/// Invites returned on one page of `invites.list`.
const PAGE: usize = 50;

/// The invite methods of [`rivet_core::workspace`] and [`rivet_core::admin`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(send).on(list).on(revoke).on(accept).on(discover).on(join_by_domain)
}

/// One row read from `invites` for [`InviteInfo`].
#[derive(Debug, sqlx::FromRow)]
struct InviteRow {
    /// Invite ID.
    id: InviteId,
    /// Member who created the invite.
    created_by: MemberId,
    /// Role assigned on accept.
    role: Role,
    /// Target email for an email invite, or `None` for a link invite.
    email: Option<String>,
    /// Number of times accepted so far.
    uses: i32,
    /// Maximum uses allowed, or `None` for unlimited.
    max_uses: Option<i32>,
    /// Channels assigned when a guest accepts.
    guest_channels: Vec<ChannelId>,
    /// Optional end date assigned when a guest accepts.
    guest_expires_at: Option<jiff_sqlx::Timestamp>,
    /// When the invite expires.
    expires_at: jiff_sqlx::Timestamp,
    /// When the invite was revoked, if it was.
    revoked_at: Option<jiff_sqlx::Timestamp>,
    /// When the invite was created.
    created_at: jiff_sqlx::Timestamp,
}

impl From<InviteRow> for InviteInfo {
    fn from(row: InviteRow) -> Self {
        Self {
            id: row.id,
            created_by: row.created_by,
            role: row.role,
            email: row.email,
            uses: row.uses,
            max_uses: row.max_uses,
            guest_channels: row.guest_channels,
            guest_expires_at: row.guest_expires_at.map(|t| t.to_jiff()),
            expires_at: row.expires_at.to_jiff(),
            revoked_at: row.revoked_at.map(|t| t.to_jiff()),
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// Checks workspace invite policy and role cap for `actor` inside an active [`Change`].
async fn require_can_invite(change: &mut Change, actor: &Actor, role: Role) -> Result<()> {
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    if !settings.invite_members.allows(actor.role) {
        let msg = match settings.invite_members {
            rivet_core::workspace::WhoCan::Members => "You need to be a full member to invite people.",
            rivet_core::workspace::WhoCan::Admins => "Only admins can invite people to this workspace.",
            rivet_core::workspace::WhoCan::Owners => "Only owners can invite people to this workspace.",
        };
        return Err(ApiError::forbidden(msg).into());
    }
    if role > actor.role {
        return Err(ApiError::forbidden("You can't invite someone to a higher role than yours.").into());
    }
    Ok(())
}

/// Makes a shareable link invite.
///
/// # Errors
///
/// When the caller isn't allowed to invite, asks for a higher role than their own, or passes
/// out-of-range limits.
async fn create(app: App, actor: Actor, req: CreateInvite) -> Result<Invite> {
    if !(1..=365).contains(&req.expires_in_days) || req.max_uses.is_some_and(|n| n < 1) {
        return Err(ApiError::invalid("An invite lasts 1 to 365 days and lets in at least one person.").into());
    }
    let signed_in = actor.require_human("create workspace invites")?;
    app.limits.check(Bucket::InviteAccount, &signed_in.account.to_string()).await?;
    let now = app.now();
    let expires_at = now + SignedDuration::from_hours(i64::from(req.expires_in_days) * 24);
    let (id, code) = (InviteId::new(), new_token("rvi"));

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_invite(&mut change, &actor, req.role).await?;

    let stored_expires: jiff_sqlx::Timestamp = sqlx::query_scalar(
        "insert into invites (id, workspace_id, created_by, code_hash, role, max_uses, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8) returning expires_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(&token_hash(code.expose())[..])
    .bind(req.role)
    .bind(req.max_uses)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    let expires_at = stored_expires.to_jiff();
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "invite.created",
        "invite",
        Some(id.0),
        json!({ "kind": "link", "role": req.role, "max_uses": req.max_uses, "expires_at": expires_at }),
        now,
    )
    .await?;
    // No event: nobody's copy of the workspace holds its invites.
    change.commit().await?;
    Ok(Invite { id, code, expires_at })
}

/// Sends a single-use invite by email.
///
/// # Errors
///
/// When the caller isn't allowed to invite, the email or guest options are invalid, or any chosen
/// guest channel is unavailable.
async fn send(app: App, actor: Actor, req: SendInvite) -> Result<InviteInfo> {
    let now = app.now();
    let email = tidy_email(&req.email)?;
    if !(1..=365).contains(&req.expires_in_days) {
        return Err(ApiError::invalid("An invite lasts 1 to 365 days.").into());
    }
    if req.role != Role::Guest && (!req.channels.is_empty() || req.guest_expires_at.is_some()) {
        return Err(ApiError::invalid("Channels and end dates apply only to guest invites.").into());
    }
    let guest_expires_at = check_future_expiry(req.guest_expires_at, now)?;
    let signed_in = actor.require_human("send workspace invites")?;
    app.limits.check(Bucket::InviteAccount, &signed_in.account.to_string()).await?;

    let expires_at = now + SignedDuration::from_hours(i64::from(req.expires_in_days) * 24);
    let (id, code) = (InviteId::new(), new_token("rvi"));

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_invite(&mut change, &actor, req.role).await?;
    let channels = if req.role == Role::Guest { check_guest_channels(change.db(), &actor, &req.channels).await? } else { Vec::new() };

    let row: InviteRow = sqlx::query_as(
        "insert into invites (id, workspace_id, created_by, code_hash, role, email, max_uses,
                              guest_channels, guest_expires_at, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, 1, $7, $8, $9, $10)
         returning id, created_by, role, email::text as email, uses, max_uses,
                   guest_channels, guest_expires_at, expires_at, revoked_at, created_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(&token_hash(code.expose())[..])
    .bind(req.role)
    .bind(&email)
    .bind(&channels)
    .bind(guest_expires_at.map(jiff_sqlx::Timestamp::from))
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    let (workspace_name, inviter_name): (String, String) = sqlx::query_as(
        "select w.name, m.display_name from workspaces w join members m on m.workspace_id = w.id where w.id = $1 and m.id = $2",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(change.db())
    .await?;

    let info: InviteInfo = row.into();
    // Never write the invite secret `code` into the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "invite.created",
        "invite",
        Some(id.0),
        json!({ "kind": "email", "role": req.role, "email": email, "expires_at": info.expires_at }),
        now,
    )
    .await?;
    change.commit().await?;

    app.mailer.send_later(mail::workspace_invite(&email, &workspace_name, &inviter_name, code.expose(), req.expires_in_days));
    Ok(info)
}

/// Lists workspace invites, newest first. Admins and owners only.
///
/// Any private channel in `guest_channels` that the caller cannot access is omitted so listing
/// invites never reveals hidden private channel IDs.
async fn list(app: App, actor: Actor, req: ListInvites) -> Result<InviteList> {
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    actor.require(Role::Admin, "list workspace invites")?;

    let mut rows: Vec<InviteRow> = sqlx::query_as(
        "select i.id, i.created_by, i.role, i.email::text as email, i.uses, i.max_uses,
                array(
                    select cid
                      from unnest(i.guest_channels) with ordinality as u(cid, ord)
                      join channels c on c.id = u.cid and c.workspace_id = i.workspace_id
                     where c.kind = 'public'
                        or exists(
                            select from channel_members cm
                             where cm.channel_id = c.id and cm.member_id = $6
                        )
                     order by u.ord
                ) as guest_channels,
                i.guest_expires_at, i.expires_at, i.revoked_at, i.created_at
           from invites i
          where i.workspace_id = $1
            and ($2::uuid is null or i.id < $2)
            and ($3 or (i.revoked_at is null and i.expires_at > $4 and (i.max_uses is null or i.uses < i.max_uses)))
          order by i.id desc
          limit $5",
    )
    .bind(actor.workspace)
    .bind(req.after)
    .bind(req.include_inactive)
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(PAGE as i64 + 1)
    .bind(actor.member)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|row| row.id);
    Ok(InviteList { invites: rows.into_iter().map(Into::into).collect(), next })
}

/// Revokes a pending invite so it can no longer be used. Admins and owners only.
async fn revoke(app: App, actor: Actor, req: RevokeInvite) -> Result<rivet_core::Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    actor.require(Role::Admin, "revoke workspace invites")?;

    let found: Option<(Role, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select role, revoked_at from invites where id = $1 and workspace_id = $2")
            .bind(req.invite)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let Some((role, revoked_at)) = found else {
        return Err(ApiError::not_found("That invite doesn't exist.").into());
    };
    if role == Role::Owner && actor.role < Role::Owner {
        return Err(ApiError::forbidden("Only an owner can revoke an owner invite.").into());
    }
    if revoked_at.is_some() {
        return Ok(rivet_core::Empty {});
    }

    sqlx::query("update invites set revoked_at = $2 where id = $1")
        .bind(req.invite)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    record_audit(&mut change, actor.workspace, actor.member, "invite.revoked", "invite", Some(req.invite.0), json!({ "role": role }), now)
        .await?;
    change.commit().await?;
    Ok(rivet_core::Empty {})
}

/// Revokes open invites created by `member` that they can no longer issue, writing one audit row
/// with the revoked count when at least one invite is revoked.
///
/// Pass `remaining_role = None` when `member` left or was deactivated (revokes all open invites
/// they made). Pass `Some(role)` after a role change (revokes all open invites if `role` no longer
/// satisfies `settings.invite_members`, or invites whose target role exceeds `role`).
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn revoke_for_member(
    change: &mut Change,
    workspace: WorkspaceId,
    actor: MemberId,
    member: MemberId,
    remaining_role: Option<Role>,
    reason: &str,
    now: Timestamp,
) -> Result<u64> {
    let settings = workspaces::fetch_settings(change.db(), workspace).await?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let revoke_all = match remaining_role {
        None => true,
        Some(role) => !settings.invite_members.allows(role),
    };
    let count = if revoke_all {
        sqlx::query(
            "update invites
                set revoked_at = $3
              where workspace_id = $1
                and created_by = $2
                and revoked_at is null
                and expires_at > $3
                and (max_uses is null or uses < max_uses)",
        )
        .bind(workspace)
        .bind(member)
        .bind(now_sql)
        .execute(change.db())
        .await?
        .rows_affected()
    } else {
        let disallowed: &[Role] = match remaining_role {
            Some(Role::Owner) => &[],
            Some(Role::Admin) => &[Role::Owner],
            Some(Role::Member) => &[Role::Admin, Role::Owner],
            Some(Role::Guest) | None => &[Role::Guest, Role::Member, Role::Admin, Role::Owner],
        };
        if disallowed.is_empty() {
            0
        } else {
            sqlx::query(
                "update invites
                    set revoked_at = $3
                  where workspace_id = $1
                    and created_by = $2
                    and role = any($4)
                    and revoked_at is null
                    and expires_at > $3
                    and (max_uses is null or uses < max_uses)",
            )
            .bind(workspace)
            .bind(member)
            .bind(now_sql)
            .bind(disallowed)
            .execute(change.db())
            .await?
            .rows_affected()
        }
    };
    if count > 0 {
        record_audit(
            change,
            workspace,
            actor,
            "invites.revoked",
            "member",
            Some(member.0),
            json!({ "count": count, "reason": reason }),
            now,
        )
        .await?;
    }
    Ok(count)
}

/// Revokes all open invites created by `member` without writing an audit entry (used when a
/// background or SCIM deactivation has no workspace member to attribute the audit entry to).
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn revoke_for_member_without_audit(
    change: &mut Change,
    workspace: WorkspaceId,
    member: MemberId,
    now: Timestamp,
) -> Result<u64> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    Ok(sqlx::query(
        "update invites
            set revoked_at = $3
          where workspace_id = $1
            and created_by = $2
            and revoked_at is null
            and expires_at > $3
            and (max_uses is null or uses < max_uses)",
    )
    .bind(workspace)
    .bind(member)
    .bind(now_sql)
    .execute(change.db())
    .await?
    .rows_affected())
}

/// Stored fields of an invite locked while accepting it.
#[derive(Debug, sqlx::FromRow)]
struct AcceptRow {
    /// Invite ID.
    id: InviteId,
    /// Member who created the invite, checked for active status and policy at accept time.
    created_by: MemberId,
    /// Role granted on accept.
    role: Role,
    /// Target email when this is an email invite.
    email: Option<String>,
    /// Channels assigned when accepting a guest invite.
    guest_channels: Vec<ChannelId>,
    /// Optional end date when accepting a guest invite.
    guest_expires_at: Option<jiff_sqlx::Timestamp>,
    /// When the invite was created, checked against prior deactivation or guest expiry.
    created_at: jiff_sqlx::Timestamp,
}

/// Error returned when a member whose access was ended tries to rejoin without reactivation or a
/// newer email invite from an admin.
fn access_ended_error() -> ApiError {
    ApiError::forbidden("Your access to this workspace has ended. Ask an admin to reactivate you.")
}

/// Adds the caller to the workspace that an invite is for, and counts the use.
///
/// Checks both that the invite's maker is still active and permitted by the workspace invite
/// policy, and that a deactivated member or expired guest can only return through an email invite
/// that an admin sent after their access ended.
///
/// # Errors
///
/// When the invite is unknown, used up, revoked, expired, made by someone no longer allowed to
/// issue it, addressed to another email, refused by prior deactivation, or when the caller is
/// already an active member.
async fn accept(app: App, caller: SignedIn, req: AcceptInvite) -> Result<WorkspaceEntry> {
    app.limits.check(Bucket::InviteAccount, &caller.account.to_string()).await?;
    let now = app.now();
    let hash = token_hash(req.code.expose().trim());
    let used_up = || ApiError::not_found("That invite doesn't work any more. Ask for a new one.");
    let workspace: WorkspaceId = sqlx::query_scalar("select workspace_id from invites where code_hash = $1")
        .bind(&hash[..])
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(used_up)?;

    // Account lock order: lock the account row before `Change::within` locks the workspace row.
    let mut tx = app.db.begin().await?;
    lock_account(&mut tx, caller.account).await?;
    let account_email: String =
        sqlx::query_scalar("select email::text from accounts where id = $1").bind(caller.account).fetch_one(&mut *tx).await?;
    let mut change = Change::within(&app, tx, workspace).await?;

    let now_sql = jiff_sqlx::Timestamp::from(now);
    let invite: Option<AcceptRow> = sqlx::query_as(
        "select id, created_by, role, email::text as email, guest_channels, guest_expires_at, created_at
           from invites
          where code_hash = $1
            and expires_at > $2
            and revoked_at is null
            and (max_uses is null or uses < max_uses)
          for update",
    )
    .bind(&hash[..])
    .bind(now_sql)
    .fetch_optional(change.db())
    .await?;
    let invite = invite.ok_or_else(used_up)?;
    if let Some(target_email) = &invite.email
        && !account_email.eq_ignore_ascii_case(target_email)
    {
        return Err(ApiError::forbidden("This invite was sent to a different email address.").into());
    }
    let guest_expires_at = invite.guest_expires_at.map(|t| t.to_jiff());
    if invite.role == Role::Guest && guest_expires_at.is_some_and(|until| until <= now) {
        return Err(used_up().into());
    }

    // Re-check the invite's maker and workspace invite policy at accept time (covers expired
    // guests and policy tightening even when no change revoked the invite row).
    let maker_role: Option<Role> = sqlx::query_scalar(
        "select role from members
          where id = $1 and workspace_id = $2
            and deactivated_at is null
            and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
    )
    .bind(invite.created_by)
    .bind(workspace)
    .bind(now_sql)
    .fetch_optional(change.db())
    .await?;
    let settings = workspaces::fetch_settings(change.db(), workspace).await?;
    let Some(maker_role) = maker_role.filter(|role| settings.invite_members.allows(*role) && invite.role <= *role) else {
        return Err(used_up().into());
    };

    // Refuse SCIM-deactivated accounts from joining any workspace of that organisation (checked
    // after validating the invite so invalid invites never reveal organisation status).
    let org_id: rivet_core::OrgId =
        sqlx::query_scalar("select org_id from workspaces where id = $1").bind(workspace).fetch_one(change.db()).await?;
    if scim::is_deactivated_in_org(change.db(), org_id, caller.account).await? {
        return Err(access_ended_error().into());
    }

    // Check prior membership before incrementing `uses`, so refused attempts never burn an invite.
    if let Some(existing) = members::fetch_member_by_account(change.db(), workspace, caller.account).await? {
        if !existing.is_inactive(now) {
            return Err(ApiError::conflict("You're already in that workspace.").into());
        }
        if let Some(ended_at) = existing.access_ended_at(now) {
            // Someone whose access was ended by an admin or guest expiry may only return through
            // an email invite that an admin sent strictly after their access ended. Otherwise any
            // member who may invite people could undo an admin's decision.
            let allowed_email = invite.email.is_some() && maker_role >= Role::Admin && invite.created_at.to_jiff() > ended_at;
            if !allowed_email {
                return Err(access_ended_error().into());
            }
        } else if invite.email.is_none() && invite.role == Role::Owner {
            // An owner (or any departed member) never comes back as an owner through a link invite.
            return Err(ApiError::forbidden("Ask an owner to grant ownership instead of rejoining through a link invite.").into());
        }
    } else {
        // Imported unclaimed members may only claim their imported identity through an admin or
        // owner invite (or via single sign-on).
        let has_unclaimed: bool = sqlx::query_scalar(
            "select exists(
                 select from members
                  where workspace_id = $1
                    and imported_unclaimed
                    and import_email = $2::citext
             )",
        )
        .bind(workspace)
        .bind(&account_email)
        .fetch_one(change.db())
        .await?;
        if has_unclaimed && maker_role < Role::Admin {
            return Err(ApiError::forbidden("An admin must invite you to claim your imported account in this workspace.").into());
        }
    }

    sqlx::query("update invites set uses = uses + 1 where id = $1").bind(invite.id).execute(change.db()).await?;
    let member_id = workspaces::add_member_with_guest(
        &mut change,
        workspace,
        caller.account,
        invite.role,
        now,
        guest_expires_at,
        &invite.guest_channels,
    )
    .await?;
    let via = if invite.email.is_some() { "email_invite" } else { "link_invite" };
    record_audit(
        &mut change,
        workspace,
        member_id,
        "member.joined",
        "member",
        Some(member_id.0),
        json!({ "via": via, "invite_id": invite.id, "role": invite.role }),
        now,
    )
    .await?;
    change.commit().await?;
    workspaces::entry(&app.db, caller.account, workspace, now).await
}

/// Extracts the lowercase domain part of an email address.
fn email_domain(email: &str) -> Option<String> {
    let (_, domain) = email.rsplit_once('@')?;
    Some(domain.trim().to_ascii_lowercase())
}

/// One discoverable workspace row.
#[derive(Debug, sqlx::FromRow)]
struct DiscoverRow {
    /// Workspace ID.
    id: WorkspaceId,
    /// Workspace display name.
    name: String,
    /// Workspace URL slug.
    slug: String,
    /// Owning organisation name.
    org_name: String,
}

/// Lists workspaces whose allowed domains match the caller's verified email address.
async fn discover(app: App, caller: SignedIn, _: DiscoverWorkspaces) -> Result<DiscoverOutput> {
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let (email, verified): (String, bool) = sqlx::query_as("select email::text, email_verified_at is not null from accounts where id = $1")
        .bind(caller.account)
        .fetch_one(&mut *tx)
        .await?;
    if !verified {
        tx.commit().await?;
        return Ok(DiscoverOutput { workspaces: Vec::new() });
    }
    let Some(domain) = email_domain(&email) else {
        tx.commit().await?;
        return Ok(DiscoverOutput { workspaces: Vec::new() });
    };
    // Omit workspaces the caller is already in or was deactivated/expired from, while still
    // letting someone who left voluntarily via `members.leave` rediscover and rejoin.
    let rows: Vec<DiscoverRow> = sqlx::query_as(
        "select w.id, w.name, w.slug, o.name as org_name
           from workspaces w
           join organizations o on o.id = w.org_id
          where $1 = any(w.allowed_domains)
            and not exists (
                select from scim_users su
                 where su.org_id = w.org_id and su.account_id = $2 and not su.active
            )
            and not exists (
                select from members m
                 where m.workspace_id = w.id
                   and m.account_id = $2
                   and not (
                       m.deactivated_at is not null
                       and m.left_voluntarily
                       and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
                   )
            )
          order by lower(w.name), w.id",
    )
    .bind(domain)
    .bind(caller.account)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let workspaces =
        rows.into_iter().map(|row| DiscoverableWorkspace { id: row.id, name: row.name, slug: row.slug, org_name: row.org_name }).collect();
    Ok(DiscoverOutput { workspaces })
}

/// Joins a workspace that allows the caller's verified email domain.
async fn join_by_domain(app: App, caller: SignedIn, req: JoinByDomain) -> Result<WorkspaceEntry> {
    app.limits.check(Bucket::InviteAccount, &caller.account.to_string()).await?;
    let now = app.now();

    // Account lock order: lock the account row first so verification status and email stay stable.
    let mut tx = app.db.begin().await?;
    let (email, verified): (String, bool) =
        sqlx::query_as("select email::text, email_verified_at is not null from accounts where id = $1 for update")
            .bind(caller.account)
            .fetch_one(&mut *tx)
            .await?;
    if !verified {
        return Err(ApiError::forbidden("Verify your email address before joining with your domain.").into());
    }
    let domain = email_domain(&email).ok_or_else(|| ApiError::not_found("No workspace matches your email domain."))?;

    let mut change = Change::within(&app, tx, req.workspace).await?;
    let (org_id, allowed): (rivet_core::OrgId, Vec<String>) =
        sqlx::query_as("select org_id, allowed_domains from workspaces where id = $1").bind(req.workspace).fetch_one(change.db()).await?;
    if !allowed.iter().any(|entry| entry.eq_ignore_ascii_case(&domain)) {
        return Err(ApiError::not_found("No workspace matches your email domain.").into());
    }
    if scim::is_deactivated_in_org(change.db(), org_id, caller.account).await? {
        return Err(access_ended_error().into());
    }

    // Members who left voluntarily may rejoin as a regular member; deactivated members and expired
    // guests cannot bypass deactivation through domain join.
    if let Some(existing) = members::fetch_member_by_account(change.db(), req.workspace, caller.account).await? {
        if !existing.is_inactive(now) {
            return Err(ApiError::conflict("You're already in that workspace.").into());
        }
        if existing.access_ended_at(now).is_some() {
            return Err(access_ended_error().into());
        }
    } else {
        let has_unclaimed: bool = sqlx::query_scalar(
            "select exists(
                 select from members
                  where workspace_id = $1
                    and imported_unclaimed
                    and import_email = $2::citext
             )",
        )
        .bind(req.workspace)
        .bind(&email)
        .fetch_one(change.db())
        .await?;
        if has_unclaimed {
            return Err(
                ApiError::forbidden("Ask an admin to invite you, or sign in with single sign-on, to claim your imported account.").into()
            );
        }
    }

    let member_id = workspaces::add_member_with_guest(&mut change, req.workspace, caller.account, Role::Member, now, None, &[]).await?;
    record_audit(
        &mut change,
        req.workspace,
        member_id,
        "member.joined",
        "member",
        Some(member_id.0),
        json!({ "via": "domain", "domain": domain, "role": Role::Member }),
        now,
    )
    .await?;
    change.commit().await?;
    workspaces::entry(&app.db, caller.account, req.workspace, now).await
}
