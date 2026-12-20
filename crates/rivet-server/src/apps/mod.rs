//! Workspace apps, their bot users, scoped bot tokens, incoming webhooks, and outgoing event
//! subscriptions.

/// Server-side block validation, safe external image proxying, and authorized image serving.
pub(crate) mod blocks;
/// Slash commands, interactive message actions, response URLs, modals, and ephemeral messages.
pub(crate) mod commands;
/// Outgoing signed app event subscriptions, URL challenges, ordered delivery queue, and worker.
mod events;
/// Incoming webhook HTTP handler (`POST /hooks/{id}/{secret}`) and Slack payload conversion.
mod webhook;

pub(crate) use events::run_worker;
pub use events::{AppEventsOptions, AppEventsRuntime};

use axum::Router;
use rivet_core::apps::{
    BotApp, BotScope, BotTokenInfo, Create, CreateToken, CreateWebhook, CreatedBotToken, CreatedWebhook, List, ListOutput, ListTokens,
    ListWebhooks, RevokeToken, RevokeWebhook, RotateWebhook, SetEnabled, TokenList, Update, WebhookInfo, WebhookList, check_description,
    check_label, check_name, normalize_scopes,
};
use rivet_core::channel::Permissions;
use rivet_core::member::MAX_TITLE;
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, BotAppId, BotTokenId, ChannelId, Empty, MemberId, WebhookId, WorkspaceId};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::admin::record_audit;
use crate::auth::{Actor, new_token, token_hash};
use crate::bus::Notice;
use crate::change::Change;
use crate::channels::{Access, access};
use crate::members::{MemberRow, member_columns};
use crate::rpc::Rpc;
use crate::{App, Result, channels, members, workspaces};

/// The RPC methods of [`rivet_core::apps`]. All are denied to bot tokens by default.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    let rpc = rpc
        .on(create)
        .on(list)
        .on(update)
        .on(set_enabled)
        .on(create_token)
        .on(list_tokens)
        .on(revoke_token)
        .on(create_webhook)
        .on(list_webhooks)
        .on(rotate_webhook)
        .on(revoke_webhook);
    let rpc = events::routes(rpc);
    commands::routes(rpc)
}

/// The plain HTTP routes for incoming webhooks, delayed app response URLs, and proxied block images.
pub fn http_routes() -> Router<App> {
    webhook::http_routes().merge(commands::http_routes()).merge(blocks::http_routes())
}

/// One row read from `apps`.
#[derive(Debug, sqlx::FromRow)]
struct AppRow {
    /// App ID.
    id: BotAppId,
    /// Owning bot member ID.
    bot_member_id: MemberId,
    /// Member who created the app.
    created_by: MemberId,
    /// Display name shared with the bot member.
    name: String,
    /// Optional description.
    description: String,
    /// Stored scope strings.
    scopes: Vec<String>,
    /// When the app was disabled, or `None` while enabled.
    disabled_at: Option<jiff_sqlx::Timestamp>,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<AppRow> for BotApp {
    fn from(row: AppRow) -> Self {
        let scopes = normalize_scopes(&row.scopes.iter().filter_map(|s| s.parse::<BotScope>().ok()).collect::<Vec<_>>());
        Self {
            id: row.id,
            name: row.name,
            description: row.description,
            bot_member: row.bot_member_id,
            created_by: row.created_by,
            scopes,
            enabled: row.disabled_at.is_none(),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// One row read from `bot_tokens` for [`BotTokenInfo`].
#[derive(Debug, sqlx::FromRow)]
struct TokenRow {
    /// Token ID.
    id: BotTokenId,
    /// Owning app ID.
    app_id: BotAppId,
    /// User-chosen label.
    name: String,
    /// Member who created the token.
    created_by: MemberId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Approximate last-used time, if ever used.
    last_used_at: Option<jiff_sqlx::Timestamp>,
    /// Revocation timestamp, if revoked.
    revoked_at: Option<jiff_sqlx::Timestamp>,
}

impl From<TokenRow> for BotTokenInfo {
    fn from(row: TokenRow) -> Self {
        Self {
            id: row.id,
            app: row.app_id,
            name: row.name,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            last_used_at: row.last_used_at.map(|t| t.to_jiff()),
            revoked_at: row.revoked_at.map(|t| t.to_jiff()),
        }
    }
}

/// One row read from `webhooks` for [`WebhookInfo`].
#[derive(Debug, sqlx::FromRow)]
struct WebhookRow {
    /// Webhook ID.
    id: WebhookId,
    /// Owning app ID.
    app_id: BotAppId,
    /// Target channel ID.
    channel_id: ChannelId,
    /// User-chosen label.
    name: String,
    /// Member who created the webhook.
    created_by: MemberId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last secret rotation timestamp, if ever rotated.
    rotated_at: Option<jiff_sqlx::Timestamp>,
    /// Approximate last post timestamp, if ever used.
    last_used_at: Option<jiff_sqlx::Timestamp>,
    /// Revocation timestamp, if revoked.
    revoked_at: Option<jiff_sqlx::Timestamp>,
}

impl From<WebhookRow> for WebhookInfo {
    fn from(row: WebhookRow) -> Self {
        Self {
            id: row.id,
            app: row.app_id,
            channel: row.channel_id,
            name: row.name,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            rotated_at: row.rotated_at.map(|t| t.to_jiff()),
            last_used_at: row.last_used_at.map(|t| t.to_jiff()),
            revoked_at: row.revoked_at.map(|t| t.to_jiff()),
        }
    }
}

/// Checks the workspace `manage_apps` policy for `actor`. Guests and bots are always refused.
async fn require_manage_apps(db: &mut PgConnection, actor: &Actor) -> Result<()> {
    actor.require_human("manage workspace apps")?;
    let settings = workspaces::fetch_settings(db, actor.workspace).await?;
    if !settings.manage_apps.allows(actor.role) {
        let msg = match settings.manage_apps {
            WhoCan::Members => "Guests can't manage workspace apps.",
            WhoCan::Admins => "Only admins can manage apps in this workspace.",
            WhoCan::Owners => "Only owners can manage apps in this workspace.",
        };
        return Err(ApiError::forbidden(msg).into());
    }
    Ok(())
}

/// Loads one app in `workspace`, returning `NotFound` when absent or in another workspace.
async fn fetch_app(db: &mut PgConnection, workspace: WorkspaceId, id: BotAppId) -> Result<AppRow> {
    let row: Option<AppRow> = sqlx::query_as(
        "select id, bot_member_id, created_by, name, description, scopes, disabled_at, created_at, updated_at
           from apps
          where id = $1 and workspace_id = $2",
    )
    .bind(id)
    .bind(workspace)
    .fetch_optional(db)
    .await?;
    row.ok_or_else(|| ApiError::not_found("That app doesn't exist.").into())
}

/// Ensures `actor` may modify `app`: admins and owners may manage any app; regular members (when
/// `manage_apps = members`) may manage only apps they created themselves.
fn require_can_manage_app(actor: &Actor, app: &AppRow) -> Result<()> {
    if actor.role >= Role::Admin || app.created_by == actor.member {
        return Ok(());
    }
    Err(ApiError::forbidden("You can only manage apps that you created.").into())
}

/// Converts normalized [`BotScope`]s into database text strings.
fn scope_strings(scopes: &[BotScope]) -> Vec<String> {
    scopes.iter().map(|scope| scope.as_str().to_owned()).collect()
}

/// Truncates an app description to [`MAX_TITLE`] characters for storage in `members.title`.
fn bot_title(description: &str) -> String {
    description.chars().take(MAX_TITLE).collect()
}

/// Handles `apps.create`: creates a workspace app and its bot member in one transaction.
async fn create(app: App, actor: Actor, req: Create) -> Result<BotApp> {
    let name = check_name(&req.name)?;
    let description = check_description(&req.description)?;
    let scopes = normalize_scopes(&req.scopes);
    let scope_names = scope_strings(&scopes);
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;

    let bot_id = MemberId::new();
    let bot_title_text = bot_title(&description);
    let bot_row: MemberRow = sqlx::query_as(concat!(
        "insert into members (id, workspace_id, account_id, role, is_bot, display_name, full_name, title, joined_at)
         values ($1, $2, null, 'member', true, $3, $3, $4, $5)
         returning ",
        member_columns!()
    ))
    .bind(bot_id)
    .bind(actor.workspace)
    .bind(&name)
    .bind(&bot_title_text)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let app_id = BotAppId::new();
    let row: AppRow = sqlx::query_as(
        "insert into apps (id, workspace_id, bot_member_id, created_by, name, description, scopes, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         returning id, bot_member_id, created_by, name, description, scopes, disabled_at, created_at, updated_at",
    )
    .bind(app_id)
    .bind(actor.workspace)
    .bind(bot_id)
    .bind(actor.member)
    .bind(&name)
    .bind(&description)
    .bind(&scope_names)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    members::announce(&mut change, bot_row.into_member(now)).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.created",
        "app",
        Some(app_id.0),
        json!({ "name": name, "bot_member": bot_id, "scopes": scopes }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(row.into())
}

/// Handles `apps.list`: lists workspace apps newest first.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_manage_apps(&mut tx, &actor).await?;

    let rows: Vec<AppRow> = sqlx::query_as(
        "select id, bot_member_id, created_by, name, description, scopes, disabled_at, created_at, updated_at
           from apps
          where workspace_id = $1
            and ($2 or disabled_at is null)
          order by id desc",
    )
    .bind(actor.workspace)
    .bind(req.include_disabled)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ListOutput { apps: rows.into_iter().map(Into::into).collect() })
}

/// Handles `apps.update`: updates app metadata or scopes and announces bot name changes.
async fn update(app: App, actor: Actor, req: Update) -> Result<BotApp> {
    let name = req.name.as_deref().map(check_name).transpose()?;
    let description = req.description.as_deref().map(check_description).transpose()?;
    let scopes = req.scopes.as_deref().map(normalize_scopes);
    let now = app.now();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let before = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &before)?;

    let before_scopes = normalize_scopes(&before.scopes.iter().filter_map(|s| s.parse::<BotScope>().ok()).collect::<Vec<_>>());
    let next_name = name.unwrap_or_else(|| before.name.clone());
    let next_description = description.unwrap_or_else(|| before.description.clone());
    let next_scopes = scopes.unwrap_or_else(|| before_scopes.clone());

    let name_changed = next_name != before.name;
    let desc_changed = next_description != before.description;
    let scopes_changed = next_scopes != before_scopes;
    if !name_changed && !desc_changed && !scopes_changed {
        return Ok(before.into());
    }

    let scope_names = scope_strings(&next_scopes);
    let updated: AppRow = sqlx::query_as(
        "update apps
            set name = $2, description = $3, scopes = $4, updated_at = $5
          where id = $1
         returning id, bot_member_id, created_by, name, description, scopes, disabled_at, created_at, updated_at",
    )
    .bind(before.id)
    .bind(&next_name)
    .bind(&next_description)
    .bind(&scope_names)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    if name_changed || desc_changed {
        let bot_title_text = bot_title(&next_description);
        let bot_row: MemberRow = sqlx::query_as(concat!(
            "update members
                set display_name = $2,
                    full_name = $2,
                    title = case when $3 then $4 else title end
              where id = $1
             returning ",
            member_columns!()
        ))
        .bind(before.bot_member_id)
        .bind(&next_name)
        .bind(desc_changed)
        .bind(&bot_title_text)
        .fetch_one(change.db())
        .await?;
        members::announce(&mut change, bot_row.into_member(now)).await?;
    }

    let mut details = Map::new();
    if name_changed {
        details.insert("name".into(), json!({ "from": before.name, "to": next_name }));
    }
    if desc_changed {
        details.insert("description".into(), json!({ "from": before.description, "to": next_description }));
    }
    if scopes_changed {
        details.insert("scopes".into(), json!({ "from": before_scopes, "to": next_scopes }));
    }
    record_audit(&mut change, actor.workspace, actor.member, "app.updated", "app", Some(before.id.0), Value::Object(details), now).await?;
    change.commit().await?;

    if scopes_changed {
        // Tell open bot gateway connections to reload so removed scopes take effect right away.
        app.bus.publish(Notice::BotAppUpdated { app: before.id }).await;
    }
    Ok(updated.into())
}

/// Handles `apps.setEnabled`: disables or re-enables an app and its bot member at once.
async fn set_enabled(app: App, actor: Actor, req: SetEnabled) -> Result<BotApp> {
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let before = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &before)?;

    let was_enabled = before.disabled_at.is_none();
    if was_enabled == req.enabled {
        return Ok(before.into());
    }

    let disabled_at = (!req.enabled).then_some(now_sql);
    let updated: AppRow = sqlx::query_as(
        "update apps set disabled_at = $2, updated_at = $3 where id = $1
         returning id, bot_member_id, created_by, name, description, scopes, disabled_at, created_at, updated_at",
    )
    .bind(before.id)
    .bind(disabled_at)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let bot_row: MemberRow = if req.enabled {
        sqlx::query_as(concat!(
            "update members set deactivated_at = null, deactivated_by = null, left_voluntarily = false
              where id = $1 returning ",
            member_columns!()
        ))
        .bind(before.bot_member_id)
        .fetch_one(change.db())
        .await?
    } else {
        sqlx::query_as(concat!(
            "update members set deactivated_at = $2, deactivated_by = $3, left_voluntarily = false
              where id = $1 returning ",
            member_columns!()
        ))
        .bind(before.bot_member_id)
        .bind(now_sql)
        .bind(actor.member)
        .fetch_one(change.db())
        .await?
    };

    members::announce(&mut change, bot_row.into_member(now)).await?;
    let action = if req.enabled { "app.enabled" } else { "app.disabled" };
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        action,
        "app",
        Some(before.id.0),
        json!({ "name": before.name, "bot_member": before.bot_member_id }),
        now,
    )
    .await?;
    change.commit().await?;

    if !req.enabled {
        // Close every open gateway connection for this bot across all servers immediately.
        app.bus.publish(Notice::MemberEnded { workspace: actor.workspace, member: before.bot_member_id }).await;
    } else {
        app.app_events.wake();
    }
    Ok(updated.into())
}

/// Handles `apps.createToken`: issues a named `rvb_...` bot token, storing only its SHA-256 hash.
async fn create_token(app: App, actor: Actor, req: CreateToken) -> Result<CreatedBotToken> {
    let name = check_label(&req.name, "token")?;
    let now = app.now();
    let token_id = BotTokenId::new();
    let token = new_token("rvb");
    let hash = token_hash(token.expose());

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;
    if target.disabled_at.is_some() {
        return Err(ApiError::conflict("Enable the app before creating a token for it.").into());
    }

    let row: TokenRow = sqlx::query_as(
        "insert into bot_tokens (id, workspace_id, app_id, created_by, name, token_hash, created_at)
         values ($1, $2, $3, $4, $5, $6, $7)
         returning id, app_id, name, created_by, created_at, last_used_at, revoked_at",
    )
    .bind(token_id)
    .bind(actor.workspace)
    .bind(target.id)
    .bind(actor.member)
    .bind(&name)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    // Never write the token secret or its hash into the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.token_created",
        "bot_token",
        Some(token_id.0),
        json!({ "app_id": target.id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(CreatedBotToken { info: row.into(), token })
}

/// Handles `apps.listTokens`: lists bot token metadata for an app without secrets.
async fn list_tokens(app: App, actor: Actor, req: ListTokens) -> Result<TokenList> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_manage_apps(&mut tx, &actor).await?;
    let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let rows: Vec<TokenRow> = sqlx::query_as(
        "select id, app_id, name, created_by, created_at, last_used_at, revoked_at
           from bot_tokens
          where workspace_id = $1 and app_id = $2
            and ($3 or revoked_at is null)
          order by id desc",
    )
    .bind(actor.workspace)
    .bind(target.id)
    .bind(req.include_revoked)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(TokenList { tokens: rows.into_iter().map(Into::into).collect() })
}

/// Handles `apps.revokeToken`: revokes a bot token and closes any open gateways using it.
async fn revoke_token(app: App, actor: Actor, req: RevokeToken) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;

    let found: Option<(BotAppId, String, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select app_id, name, revoked_at from bot_tokens where id = $1 and workspace_id = $2")
            .bind(req.token)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let Some((app_id, token_name, revoked_at)) = found else {
        return Err(ApiError::not_found("That bot token doesn't exist.").into());
    };
    let target = fetch_app(change.db(), actor.workspace, app_id).await?;
    require_can_manage_app(&actor, &target)?;
    if revoked_at.is_some() {
        return Ok(Empty {});
    }

    sqlx::query("update bot_tokens set revoked_at = $2 where id = $1")
        .bind(req.token)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.token_revoked",
        "bot_token",
        Some(req.token.0),
        json!({ "app_id": app_id, "name": token_name }),
        now,
    )
    .await?;
    change.commit().await?;

    app.bus.publish(Notice::BotTokenEnded { token: req.token }).await;
    Ok(Empty {})
}

/// Handles `apps.createWebhook`: creates a channel-bound incoming webhook and adds the app's bot
/// to the channel if it is not already a member.
async fn create_webhook(app: App, actor: Actor, req: CreateWebhook) -> Result<CreatedWebhook> {
    let name = check_label(&req.name, "webhook")?;
    let now = app.now();
    let webhook_id = WebhookId::new();
    let secret = new_token("rvw");
    let hash = token_hash(secret.expose());

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;
    if target.disabled_at.is_some() {
        return Err(ApiError::conflict("Enable the app before adding a webhook to it.").into());
    }

    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    if channel.kind.is_direct() {
        return Err(ApiError::invalid("Incoming webhooks can post only to channels, not direct messages.").into());
    }
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so webhooks can't post to it.").into());
    }
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.invite {
        return Err(ApiError::forbidden("Join the channel first.").into());
    }

    let bot_in_channel: bool = sqlx::query_scalar("select exists(select from channel_members where channel_id = $1 and member_id = $2)")
        .bind(channel.id)
        .bind(target.bot_member_id)
        .fetch_one(change.db())
        .await?;
    if !bot_in_channel {
        channels::add(&mut change, channel.id, target.bot_member_id, now).await?;
    }

    let row: WebhookRow = sqlx::query_as(
        "insert into webhooks (id, workspace_id, app_id, channel_id, created_by, name, secret_hash, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         returning id, app_id, channel_id, name, created_by, created_at, rotated_at, last_used_at, revoked_at",
    )
    .bind(webhook_id)
    .bind(actor.workspace)
    .bind(target.id)
    .bind(channel.id)
    .bind(actor.member)
    .bind(&name)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    // Never write the webhook secret or its hash into the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.webhook_created",
        "webhook",
        Some(webhook_id.0),
        json!({ "app_id": target.id, "channel_id": channel.id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(CreatedWebhook { info: row.into(), secret })
}

/// Handles `apps.listWebhooks`: lists webhook metadata for an app, hiding webhooks on private
/// channels the caller cannot access.
async fn list_webhooks(app: App, actor: Actor, req: ListWebhooks) -> Result<WebhookList> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_manage_apps(&mut tx, &actor).await?;
    let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let rows: Vec<WebhookRow> = sqlx::query_as(
        "select w.id, w.app_id, w.channel_id, w.name, w.created_by, w.created_at, w.rotated_at, w.last_used_at, w.revoked_at
           from webhooks w
           join channels c on c.id = w.channel_id
          where w.workspace_id = $1 and w.app_id = $2
            and ($3 or w.revoked_at is null)
            and (c.kind = 'public' or exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $4))
          order by w.id desc",
    )
    .bind(actor.workspace)
    .bind(target.id)
    .bind(req.include_revoked)
    .bind(actor.member)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(WebhookList { webhooks: rows.into_iter().map(Into::into).collect() })
}

/// Handles `apps.rotateWebhook`: replaces a webhook's secret immediately.
async fn rotate_webhook(app: App, actor: Actor, req: RotateWebhook) -> Result<CreatedWebhook> {
    let now = app.now();
    let secret = new_token("rvw");
    let hash = token_hash(secret.expose());

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;

    let found: Option<(BotAppId, ChannelId, String, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select app_id, channel_id, name, revoked_at from webhooks where id = $1 and workspace_id = $2")
            .bind(req.webhook)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let Some((app_id, channel_id, name, revoked_at)) = found else {
        return Err(ApiError::not_found("That webhook doesn't exist.").into());
    };
    let target = fetch_app(change.db(), actor.workspace, app_id).await?;
    require_can_manage_app(&actor, &target)?;
    // Refuse to reveal or rotate a webhook on a private channel the caller cannot access.
    access(change.db(), &actor, channel_id).await.map_err(|_| ApiError::not_found("That webhook doesn't exist."))?;
    if revoked_at.is_some() {
        return Err(ApiError::conflict("That webhook has been revoked.").into());
    }

    let row: WebhookRow = sqlx::query_as(
        "update webhooks set secret_hash = $2, rotated_at = $3 where id = $1
         returning id, app_id, channel_id, name, created_by, created_at, rotated_at, last_used_at, revoked_at",
    )
    .bind(req.webhook)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await?;

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.webhook_rotated",
        "webhook",
        Some(req.webhook.0),
        json!({ "app_id": app_id, "channel_id": channel_id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(CreatedWebhook { info: row.into(), secret })
}

/// Handles `apps.revokeWebhook`: permanently disables an incoming webhook.
async fn revoke_webhook(app: App, actor: Actor, req: RevokeWebhook) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;

    let found: Option<(BotAppId, ChannelId, String, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select app_id, channel_id, name, revoked_at from webhooks where id = $1 and workspace_id = $2")
            .bind(req.webhook)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    let Some((app_id, channel_id, name, revoked_at)) = found else {
        return Err(ApiError::not_found("That webhook doesn't exist.").into());
    };
    let target = fetch_app(change.db(), actor.workspace, app_id).await?;
    require_can_manage_app(&actor, &target)?;
    access(change.db(), &actor, channel_id).await.map_err(|_| ApiError::not_found("That webhook doesn't exist."))?;
    if revoked_at.is_some() {
        return Ok(Empty {});
    }

    sqlx::query("update webhooks set revoked_at = $2 where id = $1")
        .bind(req.webhook)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(change.db())
        .await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.webhook_revoked",
        "webhook",
        Some(req.webhook.0),
        json!({ "app_id": app_id, "channel_id": channel_id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(Empty {})
}

#[cfg(test)]
mod tests {
    use rivet_core::apps::BotScope;
    use rivet_core::member::MAX_TITLE;
    use rivet_core::method::Scope;

    use super::bot_title;
    use crate::App;

    /// Confirms `bot_title` caps multi-byte descriptions to [`MAX_TITLE`] characters cleanly.
    #[test]
    fn bot_title_clamps_unicode_to_max_title() {
        let short = "Posts deploy alerts";
        assert_eq!(bot_title(short), short);

        let long: String = "é".repeat(MAX_TITLE + 40);
        let clamped = bot_title(&long);
        assert_eq!(clamped.chars().count(), MAX_TITLE);
        assert_eq!(clamped, "é".repeat(MAX_TITLE));
    }

    /// Fails whenever a new RPC method becomes open to bots without being explicitly reviewed and
    /// added to the allowlist below.
    #[test]
    fn bot_accessible_methods_match_explicit_allowlist() {
        let rpc = App::rpc_routes();
        let mut allowed: Vec<(&'static str, BotScope)> =
            rpc.methods().iter().filter_map(|m| m.bot_scope.map(|scope| (m.name, scope))).collect();
        allowed.sort_by_key(|&(name, _)| name);

        let expected: Vec<(&'static str, BotScope)> = vec![
            ("bookmarks.list", BotScope::ChannelsRead),
            ("channels.browse", BotScope::ChannelsRead),
            ("channels.members", BotScope::ChannelsRead),
            ("emoji.list", BotScope::MessagesRead),
            ("files.delete", BotScope::FilesWrite),
            ("files.list", BotScope::FilesRead),
            ("files.rename", BotScope::FilesWrite),
            ("members.list", BotScope::PeopleRead),
            ("messages.delete", BotScope::MessagesWrite),
            ("messages.edit", BotScope::MessagesWrite),
            ("messages.forward", BotScope::MessagesWrite),
            ("messages.history", BotScope::MessagesRead),
            ("messages.post", BotScope::MessagesWrite),
            ("messages.postEphemeral", BotScope::MessagesWrite),
            ("messages.react", BotScope::ReactionsWrite),
            ("pins.list", BotScope::MessagesRead),
            ("search.files", BotScope::FilesRead),
            ("search.messages", BotScope::MessagesRead),
            ("threads.get", BotScope::MessagesRead),
            ("threads.list", BotScope::MessagesRead),
            ("views.open", BotScope::Interactions),
            ("views.update", BotScope::Interactions),
        ];
        assert_eq!(allowed, expected, "every method open to bots must be reviewed and listed explicitly");

        // Public, Account, admin, personal, and app-management methods must never accept bots.
        for meta in rpc.methods() {
            if !matches!(meta.scope, Scope::Workspace) {
                assert!(meta.bot_scope.is_none(), "non-workspace method {} must never declare a bot scope", meta.name);
            }
            for forbidden_prefix in [
                "accounts.",
                "apps.",
                "audit.",
                "commands.",
                "drafts.",
                "exports.",
                "groups.",
                "holds.",
                "imports.",
                "interactions.",
                "invites.",
                "links.",
                "lists.",
                "modals.",
                "notifications.",
                "presence.",
                "reminders.",
                "saved.",
                "scheduled.",
                "sections.",
                "workspaces.",
            ] {
                if meta.name.starts_with(forbidden_prefix) {
                    assert!(meta.bot_scope.is_none(), "method {} must never be open to bots", meta.name);
                }
            }
        }
    }
}
