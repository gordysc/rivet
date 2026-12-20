//! Workspaces and the people in them.

use jiff::Timestamp;
use rivet_core::compliance::RetentionPolicy;
use rivet_core::workspace::{Boot, BootOutput, Create, EditWindow, Role, WhoCan, Workspace, WorkspaceEntry, WorkspaceSettings};
use rivet_core::{AccountId, ApiError, ChannelId, EventSeq, FileId, MemberId, OrgId, WorkspaceId};
use sqlx::{PgConnection, PgPool};

use crate::accounts::{fetch_account, lock_account};
use crate::auth::{Actor, SignedIn};
use crate::change::Change;
use crate::members::{MemberRow, member_columns};
use crate::rpc::Rpc;
use crate::{App, Result, activity, channels, emoji, groups, members, notify, scim, sections, threads};

/// The channels every workspace starts with, and what they're for.
const FIRST_CHANNELS: [(&str, &str); 2] =
    [("general", "Announcements and news for everyone."), ("random", "Everything else: jokes, pets and lunch.")];

/// The methods of [`rivet_core::workspace`], other than those about invites.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(boot)
}

/// A workspace's row, including its icon and workspace-wide policies.
#[derive(Debug, sqlx::FromRow)]
struct WorkspaceRow {
    /// Workspace ID.
    id: WorkspaceId,
    /// Owning organisation ID.
    org_id: OrgId,
    /// Display name.
    name: String,
    /// Unique URL slug.
    slug: String,
    /// Uploaded image file used as the workspace icon, if set.
    icon_file_id: Option<FileId>,
    /// Who may create channels.
    who_can_create_channels: WhoCan,
    /// Who may invite people.
    who_can_invite: WhoCan,
    /// Who may use `@channel`, `@here` and `@everyone`.
    who_can_mention_everyone: WhoCan,
    /// Who may manage user groups.
    who_can_manage_groups: WhoCan,
    /// Who may add custom emoji and aliases.
    who_can_add_emoji: WhoCan,
    /// Who may create and manage workspace apps, bot tokens, and webhooks.
    who_can_manage_apps: WhoCan,
    /// Message edit time limit in seconds (`None` = always, `Some(0)` = never).
    message_edit_window_secs: Option<i32>,
    /// Lowercase email domains allowed to join without an invite.
    allowed_domains: Vec<String>,
    /// Whether external link previews are fetched in this workspace.
    link_previews: bool,
    /// Whether the desktop app lets agents on members' computers use this workspace.
    local_agents: bool,
    /// Workspace default message retention in days (`None` = keep forever).
    message_retention_days: Option<i32>,
    /// Creation time.
    created_at: jiff_sqlx::Timestamp,
}

impl From<WorkspaceRow> for Workspace {
    fn from(row: WorkspaceRow) -> Self {
        Self {
            id: row.id,
            org_id: row.org_id,
            name: row.name,
            slug: row.slug,
            icon_file: row.icon_file_id,
            settings: WorkspaceSettings {
                create_channels: row.who_can_create_channels,
                invite_members: row.who_can_invite,
                mention_everyone: row.who_can_mention_everyone,
                manage_groups: row.who_can_manage_groups,
                add_emoji: row.who_can_add_emoji,
                manage_apps: row.who_can_manage_apps,
                message_edit_window: EditWindow::from_db_secs(row.message_edit_window_secs),
                allowed_domains: row.allowed_domains,
                link_previews: row.link_previews,
                local_agents: row.local_agents,
                message_retention: RetentionPolicy::from_workspace_db(row.message_retention_days),
            },
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// Workspace policy columns read inside write transactions to enforce settings.
#[derive(Debug, sqlx::FromRow)]
struct SettingsRow {
    /// Who may create channels.
    who_can_create_channels: WhoCan,
    /// Who may invite people.
    who_can_invite: WhoCan,
    /// Who may use `@channel`, `@here` and `@everyone`.
    who_can_mention_everyone: WhoCan,
    /// Who may manage user groups.
    who_can_manage_groups: WhoCan,
    /// Who may add custom emoji and aliases.
    who_can_add_emoji: WhoCan,
    /// Who may create and manage workspace apps, bot tokens, and webhooks.
    who_can_manage_apps: WhoCan,
    /// Message edit time limit in seconds (`None` = always, `Some(0)` = never).
    message_edit_window_secs: Option<i32>,
    /// Lowercase email domains allowed to join without an invite.
    allowed_domains: Vec<String>,
    /// Whether external link previews are fetched in this workspace.
    link_previews: bool,
    /// Whether the desktop app lets agents on members' computers use this workspace.
    local_agents: bool,
    /// Workspace default message retention in days (`None` = keep forever).
    message_retention_days: Option<i32>,
}

/// Reads a workspace's settings on an existing connection or transaction.
///
/// # Errors
///
/// When the workspace does not exist or the database fails.
pub(crate) async fn fetch_settings(db: &mut PgConnection, id: WorkspaceId) -> Result<WorkspaceSettings> {
    let row: SettingsRow = sqlx::query_as(
        "select who_can_create_channels, who_can_invite, who_can_mention_everyone,
                who_can_manage_groups, who_can_add_emoji, who_can_manage_apps, message_edit_window_secs, allowed_domains,
                link_previews, local_agents, message_retention_days
           from workspaces where id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(WorkspaceSettings {
        create_channels: row.who_can_create_channels,
        invite_members: row.who_can_invite,
        mention_everyone: row.who_can_mention_everyone,
        manage_groups: row.who_can_manage_groups,
        add_emoji: row.who_can_add_emoji,
        manage_apps: row.who_can_manage_apps,
        message_edit_window: EditWindow::from_db_secs(row.message_edit_window_secs),
        allowed_domains: row.allowed_domains,
        link_previews: row.link_previews,
        local_agents: row.local_agents,
        message_retention: RetentionPolicy::from_workspace_db(row.message_retention_days),
    })
}

/// Handles `workspaces.create`: makes a workspace (and a new organisation if needed) with its
/// default channels and the caller as owner.
///
/// # Errors
///
/// When the name is invalid, the caller can't manage `req.org_id`, or the database fails.
async fn create(app: App, caller: SignedIn, req: Create) -> Result<WorkspaceEntry> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(ApiError::invalid("Give the workspace a name, in up to 80 characters.").into());
    }
    let id = WorkspaceId::new();
    let mut tx = app.db.begin().await?;
    let org = match req.org_id {
        Some(org) => {
            // Tier 3 (`accounts ... for update`) before reading `scim_users` (Tier 4) and locking
            // the new workspace (Tier 5), matching the global lock order.
            lock_account(&mut tx, caller.account).await?;
            let manages: bool = sqlx::query_scalar(
                "select exists(select from org_members where org_id = $1 and account_id = $2 and role in ('admin', 'owner'))",
            )
            .bind(org)
            .bind(caller.account)
            .fetch_one(&mut *tx)
            .await?;
            if !manages {
                return Err(ApiError::forbidden("Only an organisation's admins can add workspaces to it.").into());
            }
            if scim::is_deactivated_in_org(&mut tx, org, caller.account).await? {
                return Err(ApiError::forbidden("Your access to this organisation has ended. Ask an admin to reactivate you.").into());
            }
            org
        }
        None => {
            let org = OrgId::new();
            insert_org_with_slug(&mut tx, org, name).await?;
            sqlx::query("insert into org_members (org_id, account_id, role) values ($1, $2, 'owner')")
                .bind(org)
                .bind(caller.account)
                .execute(&mut *tx)
                .await?;
            org
        }
    };
    insert_with_slug(&mut tx, id, org, name).await?;
    let mut change = Change::within(&app, tx, id).await?;
    for (name, purpose) in FIRST_CHANNELS {
        sqlx::query("insert into channels (id, workspace_id, kind, name, purpose, auto_join) values ($1, $2, 'public', $3, $4, true)")
            .bind(ChannelId::new())
            .bind(id)
            .bind(name)
            .bind(purpose)
            .execute(change.db())
            .await?;
    }
    let now = app.now();
    add_member_with_guest(&mut change, id, caller.account, Role::Owner, now, None, &[], ClaimPolicy::VerifiedOnly).await?;
    change.commit().await?;
    entry(&app.db, caller.account, id, now).await
}

/// Turns a display name into a lowercase ASCII slug stem, falling back to `fallback`.
fn slug_base(name: &str, fallback: &str) -> String {
    let mut base: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while base.contains("--") {
        base = base.replace("--", "-");
    }
    let trimmed = base.trim_matches('-');
    if trimmed.is_empty() { fallback.to_owned() } else { trimmed.to_owned() }
}

/// Adds an organisation with a unique slug derived from its name.
///
/// Retries with random numeric suffixes on slug collision, then falls back to the full UUIDv7
/// before returning a clear conflict error so creation can never loop forever.
async fn insert_org_with_slug(db: &mut PgConnection, id: OrgId, name: &str) -> Result<()> {
    let base = slug_base(name, "org");
    let mut slug = base.clone();
    for attempt in 0..=16 {
        let added = sqlx::query("insert into organizations (id, name, slug) values ($1, $2, $3) on conflict (slug) do nothing")
            .bind(id)
            .bind(name)
            .bind(&slug)
            .execute(&mut *db)
            .await?;
        if added.rows_affected() == 1 {
            return Ok(());
        }
        slug = if attempt < 15 { format!("{base}-{}", rand::random_range(1000..100_000)) } else { format!("{base}-{}", id.0.simple()) };
    }
    Err(ApiError::conflict("Couldn't pick a unique address for that organisation. Try a different name.").into())
}

/// Adds a workspace, with a slug made from its name that no other has.
async fn insert_with_slug(db: &mut PgConnection, id: WorkspaceId, org: OrgId, name: &str) -> Result<()> {
    let base = slug_base(name, "workspace");
    let mut slug = base.clone();
    loop {
        let added = sqlx::query("insert into workspaces (id, org_id, name, slug) values ($1, $2, $3, $4) on conflict (slug) do nothing")
            .bind(id)
            .bind(org)
            .bind(name)
            .bind(&slug)
            .execute(&mut *db)
            .await?;
        if added.rows_affected() == 1 {
            return Ok(());
        }
        slug = format!("{base}-{}", rand::random_range(1000..100_000));
    }
}

/// How [`add_member_with_guest`] and [`claim_unclaimed_member_inactive`] handle an unclaimed
/// imported member whose `import_email` matches the joining account's email.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimPolicy {
    /// Claim only when `accounts.email_verified_at` is set; otherwise refuse so an unproven email
    /// never claims imported private channels or direct messages and never creates a duplicate row.
    VerifiedOnly,
    /// Claim when `accounts.email_verified_at` is set, or when an admin/owner sent an email invite
    /// addressed to that exact email. Otherwise refuse and ask the person to verify their email.
    VerifiedOrAdminEmailInvite {
        /// `true` only when an admin or owner sent an email invite directly to this account's email.
        admin_email_invite: bool,
    },
    /// Refuse claiming an unclaimed imported member (for example non-admin invites or domain join)
    /// without creating a duplicate member beside the unclaimed row.
    Refuse {
        /// Plain user-facing explanation returned as `Forbidden`.
        reason: &'static str,
    },
}

/// Checks whether `workspace` has an unclaimed imported member matching `account.email` and
/// enforces `claim_policy` before any caller may claim or insert beside that row.
async fn find_claimable_unclaimed(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    account: &rivet_core::account::Account,
    claim_policy: ClaimPolicy,
) -> Result<Option<(MemberId, Role)>> {
    let existing_for_account: bool = sqlx::query_scalar("select exists(select from members where workspace_id = $1 and account_id = $2)")
        .bind(workspace)
        .bind(account.id)
        .fetch_one(&mut *db)
        .await?;
    if existing_for_account {
        return Ok(None);
    }

    let unclaimed: Option<(MemberId, Role)> = sqlx::query_as(
        "select id, role
           from members
          where workspace_id = $1
            and imported_unclaimed
            and import_email = $2::citext
          for update",
    )
    .bind(workspace)
    .bind(&account.email)
    .fetch_optional(&mut *db)
    .await?;
    let Some((id, prior_role)) = unclaimed else {
        return Ok(None);
    };

    match claim_policy {
        ClaimPolicy::VerifiedOnly if account.email_verified => Ok(Some((id, prior_role))),
        ClaimPolicy::VerifiedOrAdminEmailInvite { admin_email_invite } if account.email_verified || admin_email_invite => {
            Ok(Some((id, prior_role)))
        }
        ClaimPolicy::Refuse { reason } => Err(ApiError::forbidden(reason).into()),
        ClaimPolicy::VerifiedOnly | ClaimPolicy::VerifiedOrAdminEmailInvite { .. } => {
            Err(ApiError::forbidden("Verify your email address before claiming your imported account.").into())
        }
    }
}

/// Puts an account in a workspace, or back in it, and in the channels new members start with.
///
/// # Errors
///
/// When it's already an active member, or when an unclaimed imported member requires email
/// verification before claiming.
pub async fn add_member(change: &mut Change, workspace: WorkspaceId, account: AccountId, role: Role) -> Result<MemberId> {
    add_member_with_guest(change, workspace, account, role, Timestamp::now(), None, &[], ClaimPolicy::VerifiedOnly).await
}

/// Puts an account in a workspace (or reactivates a deactivated/expired record), assigning
/// `guest_expires_at` and `guest_channels` when `role == Role::Guest`.
///
/// All claiming of Slack-imported unclaimed members passes through `claim_policy` here so no
/// caller can hand over imported channels or direct messages to an unproven email address.
///
/// # Errors
///
/// When the account is already an active member of `workspace`, when `claim_policy` refuses
/// claiming an unclaimed imported member, or when the database fails.
#[expect(clippy::too_many_arguments, reason = "explicit membership fields keep every caller's claim policy visible")]
pub(crate) async fn add_member_with_guest(
    change: &mut Change,
    workspace: WorkspaceId,
    account: AccountId,
    role: Role,
    now: Timestamp,
    guest_expires_at: Option<Timestamp>,
    guest_channels: &[ChannelId],
    claim_policy: ClaimPolicy,
) -> Result<MemberId> {
    let account = fetch_account(change.db(), account).await?;
    let first_name = account.name.split_whitespace().next().unwrap_or(&account.name);
    let expires_sql = (role == Role::Guest).then_some(guest_expires_at).flatten().map(jiff_sqlx::Timestamp::from);
    let now_sql = jiff_sqlx::Timestamp::from(now);

    // Someone new starts with an empty activity page. A person who claims an imported place keeps
    // theirs, so mentions written since the import still show as unread.
    let activity_last_read = change.position();
    let unclaimed = find_claimable_unclaimed(change.db(), workspace, &account, claim_policy).await?;
    let (member, claimed_prior_role) = match unclaimed {
        Some((unclaimed_id, prior_role)) => {
            let row: MemberRow = sqlx::query_as(concat!(
                "update members
                    set account_id = $2,
                        imported_unclaimed = false,
                        import_email = null,
                        deactivated_at = null,
                        deactivated_by = null,
                        left_voluntarily = false,
                        role = $3,
                        guest_expires_at = $4
                  where id = $1
                 returning ",
                member_columns!()
            ))
            .bind(unclaimed_id)
            .bind(account.id)
            .bind(role)
            .bind(expires_sql)
            .fetch_one(change.db())
            .await?;
            (row.into_member(now), Some(prior_role))
        }
        None => {
            let added: sqlx::Result<Option<MemberRow>> = sqlx::query_as(concat!(
                "insert into members (id, workspace_id, account_id, role, display_name, full_name, guest_expires_at, activity_last_read)
                 values ($1, $2, $3, $4, $5, $6, $7, $9)
                 on conflict (workspace_id, account_id) do update
                    set deactivated_at = null,
                        deactivated_by = null,
                        left_voluntarily = false,
                        role = excluded.role,
                        guest_expires_at = excluded.guest_expires_at,
                        activity_last_read = greatest(members.activity_last_read, excluded.activity_last_read)
                  where members.deactivated_at is not null
                     or (members.role = 'guest' and members.guest_expires_at is not null and members.guest_expires_at <= $8)
                 returning ",
                member_columns!()
            ))
            .bind(MemberId::new())
            .bind(workspace)
            .bind(account.id)
            .bind(role)
            .bind(first_name)
            .bind(&account.name)
            .bind(expires_sql)
            .bind(now_sql)
            .bind(activity_last_read)
            .fetch_optional(change.db())
            .await;
            (added?.ok_or_else(|| ApiError::conflict("You're already in that workspace."))?.into_member(now), None)
        }
    };
    let id = member.id;
    members::announce_tagged(change, member, Some("member.joined_workspace")).await?;

    if role > Role::Guest {
        join_default_channels(change, workspace, id, now).await?;
    } else {
        // Guests belong only to the channels explicitly chosen for them.
        sync_guest_channels(change, workspace, id, guest_channels, None, now).await?;
        // A non-guest imported person claiming as a guest must not keep pre-guest DMs or MPIMs.
        if claimed_prior_role.is_some_and(|prior| prior != Role::Guest) {
            remove_direct_channels_for_guest(change, workspace, id).await?;
        }
    }
    Ok(id)
}

/// Claims an unclaimed imported member matching `account` into a deactivated SCIM member row so
/// provisioning an inactive SCIM user never creates a duplicate beside the imported record.
///
/// Uses the same [`ClaimPolicy::VerifiedOnly`] guard as [`add_member_with_guest`].
///
/// # Errors
///
/// When `account`'s email is unverified, or when the database fails.
#[expect(clippy::too_many_arguments, reason = "explicit SCIM profile fields match the direct insert path")]
pub(crate) async fn claim_unclaimed_member_inactive(
    change: &mut Change,
    workspace: WorkspaceId,
    account: AccountId,
    display_name: &str,
    full_name: &str,
    title: &str,
    phone: &str,
    time_zone: Option<&str>,
    deactivated_by: Option<MemberId>,
    now: Timestamp,
) -> Result<Option<MemberRow>> {
    let account = fetch_account(change.db(), account).await?;
    let Some((unclaimed_id, _)) = find_claimable_unclaimed(change.db(), workspace, &account, ClaimPolicy::VerifiedOnly).await? else {
        return Ok(None);
    };
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let row: MemberRow = sqlx::query_as(concat!(
        "update members
            set account_id = $2,
                imported_unclaimed = false,
                import_email = null,
                role = 'member',
                display_name = $3,
                full_name = $4,
                title = $5,
                phone = $6,
                time_zone = $7,
                deactivated_at = coalesce(deactivated_at, $8),
                deactivated_by = $9,
                left_voluntarily = false,
                guest_expires_at = null
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(unclaimed_id)
    .bind(account.id)
    .bind(display_name)
    .bind(full_name)
    .bind(title)
    .bind(phone)
    .bind(time_zone)
    .bind(now_sql)
    .bind(deactivated_by)
    .fetch_one(change.db())
    .await?;
    Ok(Some(row))
}

/// Removes `guest` from all direct and group-DM memberships imported before they became a guest so
/// they keep only the channels named in their guest invite.
async fn remove_direct_channels_for_guest(change: &mut Change, workspace: WorkspaceId, guest: MemberId) -> Result<()> {
    let direct_channels: Vec<ChannelId> = sqlx::query_scalar(
        "select cm.channel_id
           from channel_members cm
           join channels c on c.id = cm.channel_id
          where cm.member_id = $1 and c.workspace_id = $2 and c.kind in ('dm', 'group')
          order by cm.channel_id",
    )
    .bind(guest)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    for channel in direct_channels {
        channels::remove(change, channel, guest).await?;
    }
    Ok(())
}

/// Adds `member` to every non-archived default (`auto_join`) channel in `workspace` they aren't in.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn join_default_channels(change: &mut Change, workspace: WorkspaceId, member: MemberId, now: Timestamp) -> Result<()> {
    let channels: Vec<ChannelId> = sqlx::query_scalar(
        "select id from channels where workspace_id = $1 and auto_join and archived_at is null
          and id not in (select channel_id from channel_members where member_id = $2) order by name",
    )
    .bind(workspace)
    .bind(member)
    .fetch_all(change.db())
    .await?;
    for channel in channels {
        channels::add(change, channel, member, now).await?;
    }
    Ok(())
}

/// Replaces a guest's non-direct channel memberships with `desired` (ignoring archived or missing
/// channels from older invites).
///
/// When `visible_to` is `Some(caller)`, only public channels and private channels that `caller`
/// belongs to are candidates for removal, leaving the guest in hidden private channels untouched.
/// When `None`, every non-direct channel not in `desired` is removed.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn sync_guest_channels(
    change: &mut Change,
    workspace: WorkspaceId,
    guest: MemberId,
    desired: &[ChannelId],
    visible_to: Option<MemberId>,
    now: Timestamp,
) -> Result<()> {
    let current: Vec<ChannelId> = sqlx::query_scalar(
        "select cm.channel_id
           from channel_members cm join channels c on c.id = cm.channel_id
          where cm.member_id = $1 and c.workspace_id = $2 and c.kind in ('public', 'private')
          order by cm.channel_id",
    )
    .bind(guest)
    .bind(workspace)
    .fetch_all(change.db())
    .await?;
    let removable: Vec<ChannelId> = match visible_to {
        None => current.clone(),
        Some(caller) => {
            sqlx::query_scalar(
                "select cm.channel_id
                   from channel_members cm join channels c on c.id = cm.channel_id
                  where cm.member_id = $1
                    and c.workspace_id = $2
                    and (
                        c.kind = 'public'
                        or (c.kind = 'private' and exists (
                            select from channel_members caller_cm
                             where caller_cm.channel_id = c.id and caller_cm.member_id = $3
                        ))
                    )
                  order by cm.channel_id",
            )
            .bind(guest)
            .bind(workspace)
            .bind(caller)
            .fetch_all(change.db())
            .await?
        }
    };
    // Add new channels before removing old ones so peers shared across both never flicker out and back in.
    if !desired.is_empty() {
        let valid: Vec<ChannelId> = sqlx::query_scalar(
            "select id from channels
              where workspace_id = $1 and id = any($2) and kind in ('public', 'private') and archived_at is null
              order by name, id",
        )
        .bind(workspace)
        .bind(desired)
        .fetch_all(change.db())
        .await?;
        for channel in valid {
            if !current.contains(&channel) {
                channels::add(change, channel, guest, now).await?;
            }
        }
    }
    for channel in &removable {
        if !desired.contains(channel) {
            channels::remove(change, *channel, guest).await?;
        }
    }
    Ok(())
}

/// Handles `workspaces.boot`: returns one repeatable-read snapshot of the workspace, members,
/// caller's `away` flag, joined channels, and the log sequence number to resume the gateway from.
///
/// # Errors
///
/// When the database fails.
async fn boot(app: App, actor: Actor, _: Boot) -> Result<BootOutput> {
    // One view of the database for all of it, so that it matches the position it's given with.
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    let (seq, away): (EventSeq, bool) = sqlx::query_as(
        "select w.event_seq, m.away from workspaces w join members m on m.workspace_id = w.id where w.id = $1 and m.id = $2",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(&mut *tx)
    .await?;
    let workspace = fetch_workspace(&mut tx, actor.workspace).await?;
    let members = members::visible(&mut tx, &actor, now).await?;
    let channels = channels::entries(&mut tx, actor.member).await?;
    let groups = groups::boot_groups(&mut tx, &actor).await?;
    let followed_threads = threads::boot_followed(&mut tx, actor.workspace, actor.member, actor.can_read_public_channels()).await?;
    let unread_threads = i64::try_from(followed_threads.iter().filter(|t| t.unread > 0).count()).unwrap_or(i64::MAX);
    let (activity_last_read, unread_activity) =
        activity::boot_state(&mut tx, actor.workspace, actor.member, actor.can_read_public_channels()).await?;
    let sections = sections::load(&mut tx, actor.workspace, actor.member).await?;
    let emoji = emoji::list_in(&mut tx, actor.workspace).await?;
    let notifications = notify::fetch(&mut tx, actor.workspace, actor.member).await?;
    tx.commit().await?;
    Ok(BootOutput {
        workspace,
        me: actor.member,
        away,
        members,
        channels,
        groups,
        unread_threads,
        followed_threads,
        unread_activity,
        activity_last_read,
        sections,
        emoji,
        notifications,
        max_file_bytes: Some(app.max_file_bytes),
        seq,
    })
}

/// Loads one workspace row by ID.
///
/// # Errors
///
/// When the row doesn't exist or the database fails.
pub(crate) async fn fetch_workspace(db: &mut PgConnection, id: WorkspaceId) -> Result<Workspace> {
    let row: WorkspaceRow = sqlx::query_as(
        "select id, org_id, name, slug, icon_file_id, who_can_create_channels, who_can_invite,
                who_can_mention_everyone, who_can_manage_groups, who_can_add_emoji, who_can_manage_apps, message_edit_window_secs,
                allowed_domains, link_previews, local_agents, message_retention_days, created_at
           from workspaces where id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(row.into())
}

/// A workspace in an account's list of them.
#[derive(Debug, sqlx::FromRow)]
struct EntryRow {
    /// Embedded workspace columns.
    #[sqlx(flatten)]
    workspace: WorkspaceRow,
    /// Name of the owning organisation.
    org_name: String,
    /// The account's member ID in this workspace.
    member_id: MemberId,
    /// The account's role in this workspace.
    role: Role,
}

/// The workspaces an account is an active member of at `now`, by name.
///
/// # Errors
///
/// When the database does.
pub async fn entries(db: &PgPool, account: AccountId, now: Timestamp) -> Result<Vec<WorkspaceEntry>> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "select w.id, w.org_id, w.name, w.slug, w.icon_file_id, w.who_can_create_channels, w.who_can_invite,
                w.who_can_mention_everyone, w.who_can_manage_groups, w.who_can_add_emoji, w.who_can_manage_apps, w.message_edit_window_secs,
                w.allowed_domains, w.link_previews, w.local_agents, w.message_retention_days, w.created_at,
                o.name as org_name, m.id as member_id, m.role
           from members m join workspaces w on w.id = m.workspace_id join organizations o on o.id = w.org_id
          where m.account_id = $1
            and not m.is_bot
            and m.deactivated_at is null
            and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $2)
          order by lower(w.name), w.id",
    )
    .bind(account)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_all(db)
    .await?;
    let entry = |row: EntryRow| WorkspaceEntry {
        workspace: row.workspace.into(),
        org_name: row.org_name,
        member_id: row.member_id,
        role: row.role,
    };
    Ok(rows.into_iter().map(entry).collect())
}

/// One of the workspaces an account is an active member of at `now`.
///
/// # Errors
///
/// When it isn't a member of that one.
pub async fn entry(db: &PgPool, account: AccountId, workspace: WorkspaceId, now: Timestamp) -> Result<WorkspaceEntry> {
    let all = entries(db, account, now).await?;
    Ok(all.into_iter().find(|e| e.workspace.id == workspace).ok_or_else(|| ApiError::not_found("That workspace doesn't exist."))?)
}
