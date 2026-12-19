//! Workspaces and the people in them.

use jiff::Timestamp;
use rivet_core::workspace::{Boot, BootOutput, Create, Role, Workspace, WorkspaceEntry};
use rivet_core::{AccountId, ApiError, ChannelId, EventSeq, MemberId, OrgId, WorkspaceId};
use sqlx::{PgConnection, PgPool};

use crate::accounts::fetch_account;
use crate::auth::{Actor, SignedIn};
use crate::change::Change;
use crate::members::{MemberRow, member_columns};
use crate::rpc::Rpc;
use crate::{App, Result, channels, members, threads};

/// The channels every workspace starts with, and what they're for.
const FIRST_CHANNELS: [(&str, &str); 2] =
    [("general", "Announcements and news for everyone."), ("random", "Everything else: jokes, pets and lunch.")];

/// The methods of [`rivet_core::workspace`], other than those about invites.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(boot)
}

/// A workspace's row.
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
    /// Creation time.
    created_at: jiff_sqlx::Timestamp,
}

impl From<WorkspaceRow> for Workspace {
    fn from(row: WorkspaceRow) -> Self {
        Self { id: row.id, org_id: row.org_id, name: row.name, slug: row.slug, created_at: row.created_at.to_jiff() }
    }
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
            org
        }
        None => {
            let org = OrgId::new();
            sqlx::query("insert into organizations (id, name) values ($1, $2)").bind(org).bind(name).execute(&mut *tx).await?;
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
    add_member(&mut change, id, caller.account, Role::Owner).await?;
    change.commit().await?;
    entry(&app.db, caller.account, id).await
}

/// Adds a workspace, with a slug made from its name that no other has.
async fn insert_with_slug(db: &mut PgConnection, id: WorkspaceId, org: OrgId, name: &str) -> Result<()> {
    let mut base: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while base.contains("--") {
        base = base.replace("--", "-");
    }
    let base = base.trim_matches('-');
    let base = if base.is_empty() { "workspace" } else { base };
    let mut slug = base.to_owned();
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

/// Puts an account in a workspace, or back in it, and in the channels new members start with.
///
/// # Errors
///
/// When it's already an active member.
pub async fn add_member(change: &mut Change, workspace: WorkspaceId, account: AccountId, role: Role) -> Result<MemberId> {
    let account = fetch_account(change.db(), account).await?;
    let first_name = account.name.split_whitespace().next().unwrap_or(&account.name);
    let added: sqlx::Result<Option<MemberRow>> = sqlx::query_as(concat!(
        "insert into members (id, workspace_id, account_id, role, display_name, full_name) values ($1, $2, $3, $4, $5, $6)
         on conflict (workspace_id, account_id) do update set deactivated_at = null, role = excluded.role
          where members.deactivated_at is not null
         returning ",
        member_columns!()
    ))
    .bind(MemberId::new())
    .bind(workspace)
    .bind(account.id)
    .bind(role)
    .bind(first_name)
    .bind(&account.name)
    .fetch_optional(change.db())
    .await;
    let member = added?.ok_or_else(|| ApiError::conflict("You're already in that workspace."))?.into_member(Timestamp::now());
    let id = member.id;
    members::announce(change, member).await?;

    // Guests are only in the channels they're added to.
    if role > Role::Guest {
        let channels: Vec<ChannelId> = sqlx::query_scalar(
            "select id from channels where workspace_id = $1 and auto_join and archived_at is null
              and id not in (select channel_id from channel_members where member_id = $2) order by name",
        )
        .bind(workspace)
        .bind(id)
        .fetch_all(change.db())
        .await?;
        for channel in channels {
            channels::add(change, channel, id).await?;
        }
    }
    Ok(id)
}

/// Handles `workspaces.boot`: returns one repeatable-read snapshot of the workspace, members,
/// caller's `away` flag, joined channels, and the log sequence number to resume the gateway from.
///
/// # Errors
///
/// When the database fails.
async fn boot(app: App, actor: Actor, _: Boot) -> Result<BootOutput> {
    // One view of the database for all of it, so that it matches the position it's given with.
    let mut tx = app.snapshot().await?;
    let (seq, away): (EventSeq, bool) = sqlx::query_as(
        "select w.event_seq, m.away from workspaces w join members m on m.workspace_id = w.id where w.id = $1 and m.id = $2",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_one(&mut *tx)
    .await?;
    let workspace = fetch_workspace(&mut tx, actor.workspace).await?;
    let members = members::visible(&mut tx, &actor, app.now()).await?;
    let channels = channels::entries(&mut tx, actor.member).await?;
    let followed_threads = threads::boot_followed(&mut tx, actor.workspace, actor.member, actor.role > Role::Guest).await?;
    let unread_threads = i64::try_from(followed_threads.iter().filter(|t| t.unread > 0).count()).unwrap_or(i64::MAX);
    tx.commit().await?;
    Ok(BootOutput { workspace, me: actor.member, away, members, channels, unread_threads, followed_threads, seq })
}

/// Loads one workspace row by ID.
///
/// # Errors
///
/// When the row doesn't exist or the database fails.
async fn fetch_workspace(db: &mut PgConnection, id: WorkspaceId) -> Result<Workspace> {
    let row: WorkspaceRow =
        sqlx::query_as("select id, org_id, name, slug, created_at from workspaces where id = $1").bind(id).fetch_one(db).await?;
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

/// The workspaces an account is an active member of, by name.
///
/// # Errors
///
/// When the database does.
pub async fn entries(db: &PgPool, account: AccountId) -> Result<Vec<WorkspaceEntry>> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "select w.id, w.org_id, w.name, w.slug, w.created_at, o.name as org_name, m.id as member_id, m.role
           from members m join workspaces w on w.id = m.workspace_id join organizations o on o.id = w.org_id
          where m.account_id = $1 and m.deactivated_at is null
          order by lower(w.name), w.id",
    )
    .bind(account)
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

/// One of the workspaces an account is an active member of.
///
/// # Errors
///
/// When it isn't a member of that one.
pub async fn entry(db: &PgPool, account: AccountId, workspace: WorkspaceId) -> Result<WorkspaceEntry> {
    let all = entries(db, account).await?;
    Ok(all.into_iter().find(|e| e.workspace.id == workspace).ok_or_else(|| ApiError::not_found("That workspace doesn't exist."))?)
}
