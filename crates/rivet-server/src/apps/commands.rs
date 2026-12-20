//! Slash commands, interactive message actions, short-lived response URLs, single-use triggers,
//! modals, and ephemeral message delivery.
//!
//! All outbound callbacks reuse the safe HTTP/1.1 + rustls client from [`crate::links::fetch`],
//! the HMAC-SHA256 signing and secret storage from [`crate::apps::events`], and the per-app/per-workspace
//! concurrency limiter on [`App::app_events`]. No database transaction or workspace lock is ever
//! held across an outbound HTTP request.
//!
//! # Lock order
//!
//! All writes touching workspace tables run inside [`Change`] (Tier 5 `workspaces` lock) and
//! follow ascending table order: `workspaces` -> `app_event_secrets` -> `app_commands` ->
//! `app_interactions` -> `app_triggers` -> `app_response_tokens` -> `app_modals` ->
//! `app_block_images`. Trigger and response token creation and expiry sweeps run without
//! the workspace lock. Modal submissions commit their claims before the callback starts.

use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use jiff::{SignedDuration, Timestamp};
use rivet_core::apps::{APP_EVENT_SCHEMA_VERSION, BotScope, BotScopes};
use rivet_core::blocks::{Block, find_action_element, validate_action_value, validate_modal_values};
use rivet_core::commands::{
    Act, ActModal, ActOutput, AppCommand, AppCommandList, AppCommandRequest, AppInteractionRequest, AvailableCommand, BUILT_IN_COMMANDS,
    CloseModal, CommandResponse, CommandSource, CreateCommand, CreateCommandOutput, DeleteCommand, EphemeralMessage, GetInteractions,
    GetInteractionsOutput, GetModal, InteractionAction, InteractionResponse, List as ListCommands, ListAppCommands,
    ListOutput as ListCommandsOutput, MAX_COMMANDS_PER_APP, MAX_COMMANDS_PER_WORKSPACE, ModalView, ModalViewInput, OpenModal, ResponseType,
    ResponseUrlPayload, Run as RunCommand, RunOutput, SetInteractions, SetInteractionsOutput, SubmitModal, SubmitModalOutput,
    UpdateCommand, UpdateModal, ViewSubmissionResponse, check_command_description, check_command_name, check_command_text,
    check_command_usage_hint, is_built_in_command, resolve_response_text, validate_modal_errors, validate_modal_input,
};
use rivet_core::event::Signal;
use rivet_core::workspace::Role;
use rivet_core::{
    ApiError, AppCommandId, AppEventId, AppResponseTokenId, BotAppId, ChannelId, Empty, EphemeralMessageId, ErrorCode, MemberId, MessageId,
    ModalId, WorkspaceId, markup,
};
use serde_json::json;
use sqlx::types::Json;
use subtle::ConstantTimeEq as _;
use uuid::Uuid;

use crate::admin::record_audit;
use crate::apps::blocks::{BlockTarget, ResolvedBlocks, resolve_blocks};
use crate::apps::events::{build_signed_headers, challenge_failure_message, ensure_signing_secret, load_active_secrets};
use crate::apps::{AppRow, fetch_app, require_can_manage_app, require_manage_apps};
use crate::auth::{Actor, new_token, token_hash};
use crate::bus::{Notice, SignalAudience};
use crate::change::Change;
use crate::channels::{access, writable};
use crate::error::is_duplicate;
use crate::limits::Bucket;
use crate::links::fetch::{FetchFailure, post_json, validate_https_url};
use crate::rpc::Rpc;
use crate::{App, Error, Result, files, links, members, messages, workspaces};

/// Maximum incoming request body size for `POST /apps/respond/{id}/{secret}` (128 KiB).
const MAX_RESPONSE_URL_BODY: usize = 128 * 1024;

/// Maximum rows deleted per table during one background expiration sweep.
const SWEEP_BATCH: i64 = 500;

/// Registers the slash command, interaction, and modal RPC methods.
///
/// Only `views.open` and `views.update` declare a bot scope (`BotScope::Interactions`); every
/// management and human-caller method stays denied to bots.
#[must_use]
pub(super) fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create_command)
        .on(update_command)
        .on(delete_command)
        .on(list_app_commands)
        .on(set_interactions)
        .on(get_interactions)
        .on(list_available)
        .on(run_command)
        .on(act)
        .on(act_modal)
        .on(open_modal)
        .on(update_modal)
        .on(submit_modal)
        .on(close_modal)
        .on(get_modal)
}

/// Mounts `POST /apps/respond/{id}/{secret}` for short-lived delayed response URLs.
pub(super) fn http_routes() -> Router<App> {
    Router::new().route("/apps/respond/{id}/{secret}", post(respond_url).layer(DefaultBodyLimit::disable()))
}

// -------------------------------------------------------------------------------------------------
// Row types & helpers
// -------------------------------------------------------------------------------------------------

/// One row read from `app_commands`.
#[derive(Debug, sqlx::FromRow)]
struct CommandRow {
    /// Command ID.
    id: AppCommandId,
    /// Owning app ID.
    app_id: BotAppId,
    /// Lowercase command name without leading `/`.
    name: String,
    /// Short help text.
    description: String,
    /// Argument hint.
    usage_hint: String,
    /// Callback HTTPS URL.
    url: String,
    /// Member who created the command.
    created_by: MemberId,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<CommandRow> for AppCommand {
    fn from(row: CommandRow) -> Self {
        Self {
            id: row.id,
            app: row.app_id,
            name: row.name,
            description: row.description,
            usage_hint: row.usage_hint,
            url: row.url,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// One row read from `app_modals` paired with its app's bot member ID.
#[derive(Debug, sqlx::FromRow)]
struct ModalRow {
    /// Modal ID.
    id: ModalId,
    /// Owning app ID.
    app_id: BotAppId,
    /// App's bot member ID.
    bot_member_id: MemberId,
    /// App-defined callback identifier.
    callback_id: String,
    /// Modal title.
    title: String,
    /// Optional submit button label.
    submit_label: Option<String>,
    /// Optional close button label.
    close_label: Option<String>,
    /// Opaque app metadata never sent to clients.
    private_metadata: String,
    /// Normalized modal blocks.
    blocks: Json<Vec<Block>>,
    /// Optimistic concurrency revision.
    revision: i64,
    /// Expiration timestamp.
    expires_at: jiff_sqlx::Timestamp,
}

impl ModalRow {
    /// Converts into the client-facing [`ModalView`], stripping [`private_metadata`](Self::private_metadata).
    fn into_view(self) -> ModalView {
        ModalView {
            id: self.id,
            app: self.app_id,
            bot_member: self.bot_member_id,
            callback_id: self.callback_id,
            title: self.title,
            submit: self.submit_label,
            close: self.close_label,
            blocks: self.blocks.0,
            revision: self.revision,
            expires_at: self.expires_at.to_jiff(),
        }
    }
}

/// Ensures `target` is enabled and holds `required_scope`.
fn check_app_scope(target: &AppRow, required_scope: BotScope, purpose: &str) -> Result<()> {
    if target.disabled_at.is_some() {
        return Err(ApiError::conflict(format!("Enable the app before {purpose}.")).into());
    }
    let scopes = BotScopes::from_strings(&target.scopes);
    if !scopes.contains(required_scope) {
        return Err(ApiError::forbidden(format!("Grant the {} scope to this app before {purpose}.", required_scope.as_str())).into());
    }
    Ok(())
}

/// Checks the app again under the workspace lock after an external callback or image fetch.
async fn require_callback_app(change: &mut Change, app: BotAppId, scope: BotScope) -> Result<()> {
    let workspace = change.workspace();
    let allowed: bool = sqlx::query_scalar(
        "select exists(select from apps a join members m on m.id = a.bot_member_id
                        where a.id = $1 and a.workspace_id = $2 and $3 = any(a.scopes)
                          and a.disabled_at is null and m.deactivated_at is null)",
    )
    .bind(app)
    .bind(workspace)
    .bind(scope.as_str())
    .fetch_one(change.db())
    .await?;
    if !allowed {
        return Err(ApiError::forbidden("This app can no longer respond. Contact a workspace admin.").into());
    }
    Ok(())
}

/// Validates a callback HTTPS URL using the exact same rules and test allowlist as `apps/events.rs`.
fn check_callback_url(app: &App, raw: &str) -> Result<String> {
    let parsed = validate_https_url(raw.trim(), &app.app_events.options().allowed_loopback_targets)
        .map_err(|reason| ApiError::invalid(challenge_failure_message(reason)))?;
    Ok(String::from(parsed))
}

/// Formats a `response_url` for `(id, secret)` using `public_url` when configured, or a relative
/// server path otherwise.
fn format_response_url(app: &App, id: AppResponseTokenId, secret: &str) -> String {
    match app.app_events.options().public_url.as_deref() {
        Some(base) => format!("{base}/apps/respond/{id}/{secret}"),
        None => format!("/apps/respond/{id}/{secret}"),
    }
}

/// Adds `duration` to `ts`, saturating cleanly on extreme inputs.
fn add_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    let span = SignedDuration::try_from(duration).unwrap_or(SignedDuration::from_secs(60));
    ts.checked_add(span).unwrap_or(ts)
}

/// Maps an outbound callback [`FetchFailure`] to a safe, plain-English error sentence that never
/// leaks the app's URL, command text, or resolved IP addresses.
fn callback_failure_message(reason: FetchFailure, kind: &str) -> &'static str {
    match reason {
        FetchFailure::TimedOut => match kind {
            "command" => "The app did not answer the command in time. Try again.",
            "modal" => "The app did not answer the submission in time. Try again.",
            _ => "The app did not answer in time. Try again.",
        },
        FetchFailure::HeadersTooLarge | FetchFailure::BodyTooLarge => {
            "The app returned a response that was too large. Contact a workspace admin."
        }
        FetchFailure::InvalidUrl
        | FetchFailure::DisallowedAddress
        | FetchFailure::DnsFailed
        | FetchFailure::RedirectFailed
        | FetchFailure::HttpStatus
        | FetchFailure::UnsupportedContentType
        | FetchFailure::InvalidEncoding
        | FetchFailure::Transport => "Rivet could not reach the app. Contact a workspace admin.",
    }
}

/// Issues a short-lived, single-use `rvt_...` trigger token in `app_triggers` without locking `workspaces`.
async fn create_trigger(
    app: &App,
    workspace: WorkspaceId,
    app_id: BotAppId,
    member: MemberId,
    channel: Option<ChannelId>,
    now: Timestamp,
) -> Result<(Uuid, String)> {
    let id = Uuid::now_v7();
    let token = new_token("rvt");
    let hash = token_hash(token.expose());
    let expires_at = add_duration(now, app.app_events.options().trigger_ttl);
    sqlx::query(
        "insert into app_triggers (id, workspace_id, app_id, member_id, channel_id, token_hash, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(workspace)
    .bind(app_id)
    .bind(member)
    .bind(channel)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;
    Ok((id, token.expose().to_owned()))
}

/// Issues a short-lived, limited-use `response_url` token in `app_response_tokens` without locking `workspaces`.
#[expect(clippy::too_many_arguments, reason = "binds every foreign key of the response token row explicitly")]
async fn create_response_token(
    app: &App,
    workspace: WorkspaceId,
    app_id: BotAppId,
    channel: ChannelId,
    thread: Option<MessageId>,
    message: Option<MessageId>,
    member: MemberId,
    now: Timestamp,
) -> Result<(AppResponseTokenId, String)> {
    let id = AppResponseTokenId::new();
    let secret = new_token("rvr");
    let hash = token_hash(secret.expose());
    let max_uses = i32::try_from(app.app_events.options().response_url_max_uses.max(1)).unwrap_or(5);
    let expires_at = add_duration(now, app.app_events.options().response_url_ttl);
    sqlx::query(
        "insert into app_response_tokens (
             id, workspace_id, app_id, channel_id, thread_id, message_id, member_id, secret_hash, max_uses, expires_at, created_at, required_scope
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                 case when $6::uuid is null then 'commands' else 'interactions' end)",
    )
    .bind(id)
    .bind(workspace)
    .bind(app_id)
    .bind(channel)
    .bind(thread)
    .bind(message)
    .bind(member)
    .bind(&hash[..])
    .bind(max_uses)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;
    Ok((id, format_response_url(app, id, secret.expose())))
}

/// Deletes an unused trigger and response token when an app callback fails outright.
async fn revoke_callback_tokens(app: &App, trigger_id: Uuid, response_id: AppResponseTokenId) {
    let _ = sqlx::query("delete from app_triggers where id = $1 and used_at is null").bind(trigger_id).execute(&app.db).await;
    let _ = sqlx::query("delete from app_response_tokens where id = $1 and uses_count = 0").bind(response_id).execute(&app.db).await;
}

/// Delivers an ephemeral message solely to `recipient` via a live gateway `Signal` without writing
/// to `messages`, `events`, search, or unread counts.
#[expect(clippy::too_many_arguments, reason = "explicit fields match EphemeralMessage without a one-use wrapper")]
pub(crate) async fn send_ephemeral(
    app: &App,
    workspace: WorkspaceId,
    channel: ChannelId,
    thread: Option<MessageId>,
    author: MemberId,
    recipient: MemberId,
    text: String,
    blocks: Vec<Block>,
    now: Timestamp,
) -> EphemeralMessage {
    let message = EphemeralMessage { id: EphemeralMessageId::new(), channel, thread, author, recipient, text, blocks, created_at: now };
    app.bus
        .publish(Notice::Signal {
            workspace,
            audience: SignalAudience::Member { member: recipient },
            skip_member: None,
            skip_connection: None,
            version: None,
            signal: Signal::EphemeralMessage { message: Box::new(message.clone()) },
        })
        .await;
    message
}

/// Sends one signed JSON callback to `url` outside any database lock, reusing `events.rs` signing,
/// concurrency limits, and the safe HTTP/1.1 + rustls client.
#[expect(clippy::too_many_arguments, reason = "explicit callback fields keep signing and timeout wiring clear")]
async fn send_signed_callback(
    app: &App,
    workspace: WorkspaceId,
    app_id: BotAppId,
    url: &str,
    secrets: &[rivet_core::account::Secret],
    event_id: Uuid,
    body: Bytes,
    now: Timestamp,
    kind: &str,
) -> Result<crate::links::fetch::PostResponse> {
    let _permit = app
        .app_events
        .try_acquire(workspace, app_id)
        .ok_or_else(|| ApiError::new(ErrorCode::RateLimited, "This app is busy right now. Try again in a moment."))?;
    let headers = build_signed_headers(secrets, now.as_second(), &body, Some(AppEventId(event_id)))?;
    let config = app.app_events.interactive_post_config();
    post_json(url, body, &headers, app.app_events.tls(), &config).await.map_err(|reason| {
        tracing::debug!(%workspace, %app_id, kind, reason = reason.as_str(), "app interactive callback failed");
        ApiError::invalid(callback_failure_message(reason, kind)).into()
    })
}

// -------------------------------------------------------------------------------------------------
// App manager setup RPCs: slash commands & interaction URL
// -------------------------------------------------------------------------------------------------

/// Handles `apps.createCommand`: registers a workspace-unique slash command for an app.
async fn create_command(app: App, actor: Actor, req: CreateCommand) -> Result<CreateCommandOutput> {
    let name = check_command_name(&req.name, true)?;
    let description = check_command_description(&req.description)?;
    let usage_hint = check_command_usage_hint(&req.usage_hint)?;
    let url = check_callback_url(&app, &req.url)?;
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;
    check_app_scope(&target, BotScope::Commands, "registering slash commands")?;

    let app_count: i64 =
        sqlx::query_scalar("select count(*) from app_commands where app_id = $1").bind(target.id).fetch_one(change.db()).await?;
    if app_count >= i64::try_from(MAX_COMMANDS_PER_APP).unwrap_or(25) {
        return Err(ApiError::invalid(format!("An app can register up to {MAX_COMMANDS_PER_APP} slash commands.")).into());
    }
    let ws_count: i64 = sqlx::query_scalar("select count(*) from app_commands where workspace_id = $1")
        .bind(actor.workspace)
        .fetch_one(change.db())
        .await?;
    if ws_count >= i64::try_from(MAX_COMMANDS_PER_WORKSPACE).unwrap_or(200) {
        return Err(ApiError::invalid(format!("A workspace can have up to {MAX_COMMANDS_PER_WORKSPACE} slash commands.")).into());
    }

    let signing_secret = ensure_signing_secret(&app, change.db(), actor.workspace, target.id, now).await?;

    let id = AppCommandId::new();
    let inserted = sqlx::query_as::<_, CommandRow>(
        "insert into app_commands (id, workspace_id, app_id, name, description, usage_hint, url, created_by, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)
         returning id, app_id, name, description, usage_hint, url, created_by, created_at, updated_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(target.id)
    .bind(&name)
    .bind(&description)
    .bind(&usage_hint)
    .bind(&url)
    .bind(actor.member)
    .bind(now_sql)
    .fetch_one(change.db())
    .await;
    let row = match inserted {
        Ok(row) => row,
        Err(error) if is_duplicate(&error, "app_commands_workspace_id_name_key") => {
            return Err(ApiError::conflict(format!("Another app already registered /{name} in this workspace.")).into());
        }
        Err(error) => return Err(error.into()),
    };

    // Never write the callback URL or signing secret into the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.command_created",
        "app_command",
        Some(id.0),
        json!({ "app_id": target.id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(CreateCommandOutput { command: row.into(), signing_secret })
}

/// Handles `apps.updateCommand`: updates an existing slash command's metadata or callback URL.
async fn update_command(app: App, actor: Actor, req: UpdateCommand) -> Result<AppCommand> {
    let next_name = req.name.as_deref().map(|n| check_command_name(n, true)).transpose()?;
    let next_desc = req.description.as_deref().map(check_command_description).transpose()?;
    let next_hint = req.usage_hint.as_deref().map(check_command_usage_hint).transpose()?;
    let next_url = req.url.as_deref().map(|u| check_callback_url(&app, u)).transpose()?;
    let now = app.now();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let before: Option<CommandRow> = sqlx::query_as(
        "select id, app_id, name, description, usage_hint, url, created_by, created_at, updated_at
           from app_commands
          where id = $1 and workspace_id = $2",
    )
    .bind(req.command)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(before) = before else {
        return Err(ApiError::not_found("That slash command doesn't exist.").into());
    };
    let target = fetch_app(change.db(), actor.workspace, before.app_id).await?;
    require_can_manage_app(&actor, &target)?;

    let name = next_name.unwrap_or_else(|| before.name.clone());
    let description = next_desc.unwrap_or_else(|| before.description.clone());
    let usage_hint = next_hint.unwrap_or_else(|| before.usage_hint.clone());
    let url = next_url.unwrap_or_else(|| before.url.clone());
    let url_changed = url != before.url;
    if name == before.name && description == before.description && usage_hint == before.usage_hint && !url_changed {
        return Ok(before.into());
    }

    let updated = sqlx::query_as::<_, CommandRow>(
        "update app_commands
            set name = $2, description = $3, usage_hint = $4, url = $5, updated_at = $6
          where id = $1
         returning id, app_id, name, description, usage_hint, url, created_by, created_at, updated_at",
    )
    .bind(before.id)
    .bind(&name)
    .bind(&description)
    .bind(&usage_hint)
    .bind(&url)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(change.db())
    .await;
    let row = match updated {
        Ok(row) => row,
        Err(error) if is_duplicate(&error, "app_commands_workspace_id_name_key") => {
            return Err(ApiError::conflict(format!("Another app already registered /{name} in this workspace.")).into());
        }
        Err(error) => return Err(error.into()),
    };

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.command_updated",
        "app_command",
        Some(before.id.0),
        json!({ "app_id": target.id, "name": name, "url_changed": url_changed }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(row.into())
}

/// Handles `apps.deleteCommand`: removes a registered slash command.
async fn delete_command(app: App, actor: Actor, req: DeleteCommand) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let found: Option<(BotAppId, String)> = sqlx::query_as("select app_id, name from app_commands where id = $1 and workspace_id = $2")
        .bind(req.command)
        .bind(actor.workspace)
        .fetch_optional(change.db())
        .await?;
    let Some((app_id, name)) = found else {
        return Err(ApiError::not_found("That slash command doesn't exist.").into());
    };
    let target = fetch_app(change.db(), actor.workspace, app_id).await?;
    require_can_manage_app(&actor, &target)?;

    sqlx::query("delete from app_commands where id = $1").bind(req.command).execute(change.db()).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.command_deleted",
        "app_command",
        Some(req.command.0),
        json!({ "app_id": app_id, "name": name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Handles `apps.listCommands`: lists slash commands configured for one app, for app managers.
async fn list_app_commands(app: App, actor: Actor, req: ListAppCommands) -> Result<AppCommandList> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_manage_apps(&mut tx, &actor).await?;
    let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let rows: Vec<CommandRow> = sqlx::query_as(
        "select id, app_id, name, description, usage_hint, url, created_by, created_at, updated_at
           from app_commands
          where workspace_id = $1 and app_id = $2
          order by name asc",
    )
    .bind(actor.workspace)
    .bind(target.id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(AppCommandList { commands: rows.into_iter().map(Into::into).collect() })
}

/// Handles `apps.setInteractions`: sets or clears an app's interaction callback URL.
async fn set_interactions(app: App, actor: Actor, req: SetInteractions) -> Result<SetInteractionsOutput> {
    let validated_url = req.url.as_deref().map(|u| check_callback_url(&app, u)).transpose()?;
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    if let Some(url) = validated_url {
        check_app_scope(&target, BotScope::Interactions, "configuring interactions")?;
        let signing_secret = ensure_signing_secret(&app, change.db(), actor.workspace, target.id, now).await?;
        let previous: Option<String> = sqlx::query_scalar("select url from app_interactions where app_id = $1 and workspace_id = $2")
            .bind(target.id)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
        let url_changed = previous.as_deref() != Some(url.as_str());

        sqlx::query(
            "insert into app_interactions (app_id, workspace_id, url, created_at, updated_at)
             values ($1, $2, $3, $4, $4)
             on conflict (app_id) do update set url = excluded.url, updated_at = excluded.updated_at",
        )
        .bind(target.id)
        .bind(actor.workspace)
        .bind(&url)
        .bind(now_sql)
        .execute(change.db())
        .await?;

        // Never log the callback URL or signing secret in the audit log.
        record_audit(
            &mut change,
            actor.workspace,
            actor.member,
            "app.interactions_configured",
            "app",
            Some(target.id.0),
            json!({ "url_changed": url_changed }),
            now,
        )
        .await?;
        change.commit().await?;
        Ok(SetInteractionsOutput { app: target.id, url: Some(url), signing_secret })
    } else {
        let removed = sqlx::query("delete from app_interactions where app_id = $1 and workspace_id = $2")
            .bind(target.id)
            .bind(actor.workspace)
            .execute(change.db())
            .await?
            .rows_affected();
        if removed > 0 {
            record_audit(&mut change, actor.workspace, actor.member, "app.interactions_removed", "app", Some(target.id.0), json!({}), now)
                .await?;
        }
        change.commit().await?;
        Ok(SetInteractionsOutput { app: target.id, url: None, signing_secret: None })
    }
}

/// Handles `apps.getInteractions`: reads an app's configured interaction callback URL.
async fn get_interactions(app: App, actor: Actor, req: GetInteractions) -> Result<GetInteractionsOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_manage_apps(&mut tx, &actor).await?;
    let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let url: Option<String> = sqlx::query_scalar("select url from app_interactions where app_id = $1 and workspace_id = $2")
        .bind(target.id)
        .bind(actor.workspace)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(GetInteractionsOutput { app: target.id, url })
}

// -------------------------------------------------------------------------------------------------
// Member slash command RPCs: list & run
// -------------------------------------------------------------------------------------------------

/// Handles `commands.list`: returns all built-in and active app commands usable by the caller.
async fn list_available(app: App, actor: Actor, _req: ListCommands) -> Result<ListCommandsOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require_human("list slash commands")?;

    #[derive(sqlx::FromRow)]
    struct Row {
        /// Command name.
        name: String,
        /// Short help text.
        description: String,
        /// Usage hint.
        usage_hint: String,
        /// Owning app ID.
        app_id: BotAppId,
        /// Owning app display name.
        app_name: String,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "select c.name, c.description, c.usage_hint, a.id as app_id, a.name as app_name
           from app_commands c
           join apps a on a.id = c.app_id
           join members m on m.id = a.bot_member_id
          where c.workspace_id = $1
            and a.disabled_at is null
            and m.deactivated_at is null
            and 'commands' = any(a.scopes)
          order by c.name asc",
    )
    .bind(actor.workspace)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut commands: Vec<AvailableCommand> = BUILT_IN_COMMANDS
        .iter()
        .map(|cmd| AvailableCommand {
            name: cmd.name.to_owned(),
            description: cmd.description.to_owned(),
            usage_hint: cmd.usage_hint.to_owned(),
            source: CommandSource::BuiltIn,
        })
        .collect();
    for row in rows {
        commands.push(AvailableCommand {
            name: row.name,
            description: row.description,
            usage_hint: row.usage_hint,
            source: CommandSource::App { app_id: row.app_id, app_name: row.app_name },
        });
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(ListCommandsOutput { commands })
}

/// Active app command details loaded inside a read snapshot before invoking the app.
#[derive(sqlx::FromRow)]
struct RunnableCommand {
    /// Owning app ID.
    app_id: BotAppId,
    /// App's bot member ID.
    bot_member_id: MemberId,
    /// Callback URL.
    url: String,
}

/// Handles `commands.run`: checks channel write permission, sends a signed `slash_command`
/// request with a ~3-second deadline, and applies an immediate `in_channel` or `ephemeral` answer.
async fn run_command(app: App, actor: Actor, req: RunCommand) -> Result<RunOutput> {
    let command_name = check_command_name(&req.command, false)?;
    if is_built_in_command(&command_name) {
        return Err(ApiError::invalid(format!("/{command_name} is a built-in command and runs in your app.")).into());
    }
    // Never log or echo `command_text` in errors, logs, or audit entries.
    let command_text = check_command_text(&req.text)?;

    app.limits.check(Bucket::CommandInvoke, &actor.member.to_string()).await?;

    let (cmd, secrets) = {
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, now).await?;
        actor.require_human("run slash commands")?;
        writable(&mut tx, &actor, req.channel).await?;
        if let Some(root) = req.thread {
            messages::check_thread_root(&mut tx, req.channel, root).await?;
        }
        let cmd: Option<RunnableCommand> = sqlx::query_as(
            "select a.id as app_id, a.bot_member_id, c.url
               from app_commands c
               join apps a on a.id = c.app_id
               join members m on m.id = a.bot_member_id
              where c.workspace_id = $1
                and c.name = $2
                and a.disabled_at is null
                and m.deactivated_at is null
                and 'commands' = any(a.scopes)",
        )
        .bind(actor.workspace)
        .bind(&command_name)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(cmd) = cmd else {
            return Err(ApiError::not_found("That slash command doesn't exist.").into());
        };
        let secrets = load_active_secrets(&app, &mut tx, cmd.app_id, now)
            .await?
            .ok_or_else(|| anyhow::anyhow!("app command is missing its signing secret"))?;
        tx.commit().await?;
        (cmd, secrets)
    };

    let now = app.now();
    let invocation_id = Uuid::now_v7();
    let (trigger_row_id, trigger_id) = create_trigger(&app, actor.workspace, cmd.app_id, actor.member, Some(req.channel), now).await?;
    let (response_id, response_url) =
        create_response_token(&app, actor.workspace, cmd.app_id, req.channel, req.thread, None, actor.member, now).await?;

    let payload = AppCommandRequest {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        kind: "slash_command".to_owned(),
        invocation_id,
        workspace_id: actor.workspace,
        app_id: cmd.app_id,
        command: command_name,
        text: command_text,
        channel_id: req.channel,
        thread_id: req.thread,
        member_id: actor.member,
        trigger_id,
        response_url,
        occurred_at: now,
    };
    let body = Bytes::from(serde_json::to_vec(&payload).map_err(|_| anyhow::anyhow!("couldn't encode slash command JSON"))?);

    let response =
        match send_signed_callback(&app, actor.workspace, cmd.app_id, &cmd.url, &secrets, invocation_id, body, now, "command").await {
            Ok(resp) => resp,
            Err(err) => {
                revoke_callback_tokens(&app, trigger_row_id, response_id).await;
                return Err(err);
            }
        };

    if !response.status.is_success() {
        revoke_callback_tokens(&app, trigger_row_id, response_id).await;
        return Err(ApiError::invalid("The app returned an error while running the command. Try again later.").into());
    }

    if response.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(RunOutput::default());
    }

    let parsed: CommandResponse = serde_json::from_slice(&response.body)
        .map_err(|_| ApiError::invalid("The app returned an unreadable answer. Contact a workspace admin."))?;
    if parsed.text.trim().is_empty() && parsed.blocks.is_empty() {
        return Ok(RunOutput::default());
    }

    apply_command_answer(
        &app,
        actor,
        cmd.app_id,
        cmd.bot_member_id,
        req.channel,
        req.thread,
        parsed.response_type,
        &parsed.text,
        parsed.blocks,
    )
    .await
}

/// Validates, resolves block images outside any DB lock, and posts either an `in_channel` message
/// or an `ephemeral` message for a slash command answer.
#[expect(clippy::too_many_arguments, reason = "explicit parameters keep sync and delayed paths identical")]
async fn apply_command_answer(
    app: &App,
    caller: Actor,
    app_id: BotAppId,
    bot_member: MemberId,
    channel: ChannelId,
    thread: Option<MessageId>,
    response_type: ResponseType,
    raw_text: &str,
    blocks: Vec<Block>,
) -> Result<RunOutput> {
    let target = match response_type {
        ResponseType::InChannel => BlockTarget::ChannelMessage { channel, existing_message: None },
        ResponseType::Ephemeral => BlockTarget::Private { recipient: caller.member, is_modal: false },
    };
    let resolved = resolve_blocks(app, caller.workspace, bot_member, target, blocks).await?;
    let text = resolve_response_text(raw_text, &resolved.blocks)?;

    let (mut change, caller) = Change::begin(app, caller).await?;
    require_callback_app(&mut change, app_id, BotScope::Commands).await?;
    writable(change.db(), &caller, channel).await?;
    match response_type {
        ResponseType::Ephemeral => {
            change.commit().await?;
            let ephemeral =
                send_ephemeral(app, caller.workspace, channel, thread, bot_member, caller.member, text, resolved.blocks, app.now()).await;
            Ok(RunOutput { message: None, ephemeral: Some(ephemeral) })
        }
        ResponseType::InChannel => {
            let mut mentions = markup::mentions(&text);
            let now = app.now();
            if let Some(root) = thread {
                messages::check_thread_root(change.db(), channel, root).await?;
            }
            let settings = workspaces::fetch_settings(change.db(), caller.workspace).await?;
            if mentions.everyone && !settings.mention_everyone.allows(Role::Member) {
                return Err(ApiError::forbidden("Apps aren't allowed to notify everyone in a channel here.").into());
            }
            let bot_actor = Actor::for_webhook(caller.workspace, bot_member, app_id);
            let message = messages::post_from_app(&mut change, &bot_actor, channel, thread, &text, &resolved, &mut mentions, now).await?;
            let wake_links = links::sync_on_post(&mut change, message.id, &text, settings.link_previews, now).await?;
            change.commit().await?;
            if wake_links {
                app.links.wake();
            }
            Ok(RunOutput { message: Some(message), ephemeral: None })
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Delayed response URL HTTP endpoint (`POST /apps/respond/{id}/{secret}`)
// -------------------------------------------------------------------------------------------------

/// Pre-lock lookup row for `POST /apps/respond/{id}/{secret}`.
#[derive(sqlx::FromRow)]
struct ResponseTokenLookup {
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Owning app ID.
    app_id: BotAppId,
    /// Target channel ID.
    channel_id: ChannelId,
    /// Target thread root ID, if any.
    thread_id: Option<MessageId>,
    /// Target message ID when created from a message interaction, if any.
    message_id: Option<MessageId>,
    /// Member who triggered the command or interaction.
    member_id: MemberId,
    /// Stored SHA-256 hash of the token secret.
    secret_hash: Vec<u8>,
    /// Number of uses already consumed.
    uses_count: i32,
    /// Maximum uses allowed.
    max_uses: i32,
    /// Expiration timestamp.
    expires_at: jiff_sqlx::Timestamp,
    /// App's bot member ID.
    bot_member_id: MemberId,
    /// Whether the app and bot are active with the original callback scope.
    app_active: bool,
}

/// Handles `POST /apps/respond/{id}/{secret}` for delayed answers to slash commands and
/// interactions, enforcing constant-time secret verification, TTL, and maximum use count.
async fn respond_url(State(app): State<App>, Path((raw_id, secret)): Path<(String, String)>, body: Body) -> Response {
    match respond_url_inner(&app, raw_id, secret, body).await {
        Ok(resp) => resp,
        Err(Error::Api(api)) => {
            let status = match api.code {
                ErrorCode::Invalid => StatusCode::BAD_REQUEST,
                ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
                ErrorCode::Forbidden => StatusCode::FORBIDDEN,
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                ErrorCode::Conflict => StatusCode::GONE,
                ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, axum::Json(api)).into_response()
        }
        Err(error) => {
            tracing::error!(%error, "app response URL failed");
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(ApiError::new(ErrorCode::Internal, "Something went wrong."))).into_response()
        }
    }
}

/// Inner implementation of `POST /apps/respond/{id}/{secret}`.
async fn respond_url_inner(app: &App, raw_id: String, secret: String, body: Body) -> Result<Response> {
    let token_id: AppResponseTokenId = raw_id.parse().map_err(|_| ApiError::not_found("That response URL doesn't exist."))?;
    let provided_hash = token_hash(&secret);

    let lookup: Option<ResponseTokenLookup> = sqlx::query_as(
        "select rt.workspace_id, rt.app_id, rt.channel_id, rt.thread_id, rt.message_id, rt.member_id,
                rt.secret_hash, rt.uses_count, rt.max_uses, rt.expires_at,
                a.bot_member_id,
                (a.disabled_at is null and m.deactivated_at is null and rt.required_scope = any(a.scopes)) as app_active
           from app_response_tokens rt
           join apps a on a.id = rt.app_id
           join members m on m.id = a.bot_member_id
          where rt.id = $1",
    )
    .bind(token_id)
    .fetch_optional(&app.db)
    .await?;

    let Some(lookup) = lookup else {
        return Err(ApiError::not_found("That response URL doesn't exist.").into());
    };
    if !bool::from(lookup.secret_hash.as_slice().ct_eq(&provided_hash[..])) {
        return Err(ApiError::not_found("That response URL doesn't exist.").into());
    }
    let now = app.now();
    if lookup.expires_at.to_jiff() <= now {
        return Err(ApiError::conflict("That response URL has expired.").into());
    }
    if lookup.uses_count >= lookup.max_uses {
        return Err(ApiError::conflict("That response URL has reached its limit of responses.").into());
    }
    if !lookup.app_active {
        return Err(ApiError::forbidden("That app cannot respond. Check its status and permissions.").into());
    }

    let bytes = to_bytes(body, MAX_RESPONSE_URL_BODY).await.map_err(|_| ApiError::invalid("That response body is too large."))?;
    app.limits.check(Bucket::AppResponse, &token_id.to_string()).await?;

    let payload: ResponseUrlPayload =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::invalid("Send a valid JSON response payload."))?;

    if payload.delete_original && payload.replace_original {
        return Err(ApiError::invalid("Choose either delete_original or replace_original, not both.").into());
    }

    if payload.delete_original {
        let Some(target_msg) = lookup.message_id else {
            return Err(ApiError::invalid("This response URL is not attached to an existing message.").into());
        };
        let mut change = Change::begin_background(app, lookup.workspace_id).await?;
        consume_response_use(change.db(), token_id, app.now()).await?;
        let bot_actor = Actor::for_webhook(lookup.workspace_id, lookup.bot_member_id, lookup.app_id);
        let keys = messages::delete_from_app(&mut change, &bot_actor, target_msg, app.now()).await?;
        change.commit().await?;
        files::purge_keys(app, keys).await;
        return Ok((StatusCode::OK, axum::Json(json!({ "ok": true }))).into_response());
    }

    if payload.replace_original {
        let Some(target_msg) = lookup.message_id else {
            return Err(ApiError::invalid("This response URL is not attached to an existing message.").into());
        };
        let resolved = resolve_blocks(
            app,
            lookup.workspace_id,
            lookup.bot_member_id,
            BlockTarget::ChannelMessage { channel: lookup.channel_id, existing_message: Some(target_msg) },
            payload.blocks,
        )
        .await?;
        let text = resolve_response_text(&payload.text, &resolved.blocks)?;
        let mut change = Change::begin_background(app, lookup.workspace_id).await?;
        consume_response_use(change.db(), token_id, app.now()).await?;
        let bot_actor = Actor::for_webhook(lookup.workspace_id, lookup.bot_member_id, lookup.app_id);
        let (updated, wake_links) =
            messages::update_from_app(&mut change, &bot_actor, target_msg, &text, Some(&resolved), app.now()).await?;
        change.commit().await?;
        if wake_links {
            app.links.wake();
        }
        return Ok((StatusCode::OK, axum::Json(updated)).into_response());
    }

    let target = match payload.response_type {
        ResponseType::InChannel => BlockTarget::ChannelMessage { channel: lookup.channel_id, existing_message: None },
        ResponseType::Ephemeral => BlockTarget::Private { recipient: lookup.member_id, is_modal: false },
    };
    let resolved = resolve_blocks(app, lookup.workspace_id, lookup.bot_member_id, target, payload.blocks).await?;
    let text = resolve_response_text(&payload.text, &resolved.blocks)?;

    match payload.response_type {
        ResponseType::Ephemeral => {
            // Confirm the invoking member is still active and can still access the channel.
            let mut change = Change::begin_background(app, lookup.workspace_id).await?;
            let now = app.now();
            consume_response_use(change.db(), token_id, now).await?;
            let member_role = active_member_role(change.db(), lookup.workspace_id, lookup.member_id, now).await?;
            let member_actor = Actor::for_member_check(lookup.workspace_id, lookup.member_id, member_role);
            access(change.db(), &member_actor, lookup.channel_id).await?;
            change.commit().await?;
            let ephemeral = send_ephemeral(
                app,
                lookup.workspace_id,
                lookup.channel_id,
                lookup.thread_id,
                lookup.bot_member_id,
                lookup.member_id,
                text,
                resolved.blocks,
                now,
            )
            .await;
            Ok((StatusCode::OK, axum::Json(ephemeral)).into_response())
        }
        ResponseType::InChannel => {
            let mut mentions = markup::mentions(&text);
            let now = app.now();
            let mut change = Change::begin_background(app, lookup.workspace_id).await?;
            consume_response_use(change.db(), token_id, now).await?;
            // Re-verify the invoking member still has write access and the channel is unarchived.
            let member_role = active_member_role(change.db(), lookup.workspace_id, lookup.member_id, now).await?;
            let member_actor = Actor::for_member_check(lookup.workspace_id, lookup.member_id, member_role);
            writable(change.db(), &member_actor, lookup.channel_id).await?;
            if let Some(root) = lookup.thread_id {
                messages::check_thread_root(change.db(), lookup.channel_id, root).await?;
            }
            let settings = workspaces::fetch_settings(change.db(), lookup.workspace_id).await?;
            if mentions.everyone && !settings.mention_everyone.allows(Role::Member) {
                return Err(ApiError::forbidden("Apps aren't allowed to notify everyone in a channel here.").into());
            }
            let bot_actor = Actor::for_webhook(lookup.workspace_id, lookup.bot_member_id, lookup.app_id);
            let message =
                messages::post_from_app(&mut change, &bot_actor, lookup.channel_id, lookup.thread_id, &text, &resolved, &mut mentions, now)
                    .await?;
            let wake_links = links::sync_on_post(&mut change, message.id, &text, settings.link_previews, now).await?;
            change.commit().await?;
            if wake_links {
                app.links.wake();
            }
            Ok((StatusCode::OK, axum::Json(message)).into_response())
        }
    }
}

/// Atomically increments `uses_count` on `app_response_tokens`, failing with `Conflict` (`410 Gone`)
/// if the app lost permission or the token expired or reached its quota.
async fn consume_response_use(db: &mut sqlx::PgConnection, id: AppResponseTokenId, now: Timestamp) -> Result<()> {
    let rows = sqlx::query(
        "update app_response_tokens
            set uses_count = uses_count + 1
          where id = $1
            and uses_count < max_uses
            and expires_at > $2
            and exists (select from apps a join members m on m.id = a.bot_member_id
                         where a.id = app_response_tokens.app_id and a.workspace_id = app_response_tokens.workspace_id
                           and a.disabled_at is null and m.deactivated_at is null
                           and app_response_tokens.required_scope = any(a.scopes))",
    )
    .bind(id)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(db)
    .await?
    .rows_affected();
    if rows == 0 {
        return Err(ApiError::conflict("That response URL has expired or reached its limit of responses.").into());
    }
    Ok(())
}

/// Reads the live role of an active non-expired workspace member.
async fn active_member_role(db: &mut sqlx::PgConnection, workspace: WorkspaceId, member: MemberId, now: Timestamp) -> Result<Role> {
    let role: Option<Role> = sqlx::query_scalar(
        "select role from members
          where id = $1 and workspace_id = $2 and deactivated_at is null
            and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
    )
    .bind(member)
    .bind(workspace)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(db)
    .await?;
    role.ok_or_else(|| ApiError::forbidden("That member is no longer active in this workspace.").into())
}

// -------------------------------------------------------------------------------------------------
// Interactive message actions (`interactions.act`)
// -------------------------------------------------------------------------------------------------

/// Owning app interaction endpoint loaded inside a read snapshot.
#[derive(sqlx::FromRow)]
struct InteractionTarget {
    /// Owning app ID.
    app_id: BotAppId,
    /// App's bot member ID.
    bot_member_id: MemberId,
    /// Configured interaction callback URL.
    url: String,
}

/// Checks the current control, its value and the caller's access to any selected member or channel.
async fn check_action(
    db: &mut sqlx::PgConnection,
    actor: &Actor,
    blocks: &[Block],
    block: &str,
    action: &str,
    value: &rivet_core::blocks::ActionValue,
) -> Result<()> {
    let element = find_action_element(blocks, block, action).ok_or_else(|| ApiError::not_found("That action is no longer available."))?;
    validate_action_value(element, value)?;

    // Enforce visibility on member and channel pickers so callers cannot probe hidden IDs.
    match value {
        rivet_core::blocks::ActionValue::MemberSelect { selected } => {
            if !members::all_visible(db, actor, &[*selected]).await? {
                return Err(ApiError::invalid("That selected member is not available to you.").into());
            }
        }
        rivet_core::blocks::ActionValue::ChannelSelect { selected } if access(db, actor, *selected).await.is_err() => {
            return Err(ApiError::invalid("That selected channel is not available to you.").into());
        }
        _ => {}
    }

    Ok(())
}

/// Checks the message and control before sending a signed `block_actions` request and applying the answer.
async fn act(app: App, actor: Actor, req: Act) -> Result<ActOutput> {
    app.limits.check(Bucket::InteractionAct, &actor.member.to_string()).await?;

    let (message, target, secrets) = {
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, now).await?;
        actor.require_human("use interactive messages")?;

        let message = messages::find(&mut tx, &actor, req.message).await?;
        check_action(&mut tx, &actor, &message.blocks, &req.block_id, &req.action_id, &req.value).await?;

        let target: Option<InteractionTarget> = sqlx::query_as(
            "select a.id as app_id, a.bot_member_id, i.url
               from apps a
               join app_interactions i on i.app_id = a.id
               join members m on m.id = a.bot_member_id
              where a.workspace_id = $1
                and a.bot_member_id = $2
                and a.disabled_at is null
                and m.deactivated_at is null
                and 'interactions' = any(a.scopes)",
        )
        .bind(actor.workspace)
        .bind(message.author)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(target) = target else {
            return Err(ApiError::conflict("The app that sent this message is not accepting interactions right now.").into());
        };
        let secrets = load_active_secrets(&app, &mut tx, target.app_id, now)
            .await?
            .ok_or_else(|| anyhow::anyhow!("app interaction endpoint is missing its signing secret"))?;
        tx.commit().await?;
        (message, target, secrets)
    };

    let now = app.now();
    let interaction_id = Uuid::now_v7();
    let (trigger_row_id, trigger_id) =
        create_trigger(&app, actor.workspace, target.app_id, actor.member, Some(message.channel), now).await?;
    let (response_id, response_url) =
        create_response_token(&app, actor.workspace, target.app_id, message.channel, message.thread, Some(message.id), actor.member, now)
            .await?;

    let payload = AppInteractionRequest::BlockActions {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        interaction_id,
        workspace_id: actor.workspace,
        app_id: target.app_id,
        channel_id: message.channel,
        message_id: message.id,
        thread_id: message.thread,
        member_id: actor.member,
        trigger_id,
        response_url,
        action: InteractionAction { block_id: req.block_id, action_id: req.action_id, value: req.value },
        occurred_at: now,
    };
    let body = Bytes::from(serde_json::to_vec(&payload).map_err(|_| anyhow::anyhow!("couldn't encode block action JSON"))?);

    let response =
        match send_signed_callback(&app, actor.workspace, target.app_id, &target.url, &secrets, interaction_id, body, now, "interaction")
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                revoke_callback_tokens(&app, trigger_row_id, response_id).await;
                return Err(err);
            }
        };

    if !response.status.is_success() {
        revoke_callback_tokens(&app, trigger_row_id, response_id).await;
        return Err(ApiError::invalid("The app returned an error while handling that action. Try again later.").into());
    }

    if response.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(ActOutput::default());
    }

    let parsed: InteractionResponse = serde_json::from_slice(&response.body)
        .map_err(|_| ApiError::invalid("The app returned an unreadable interaction answer. Contact a workspace admin."))?;

    match parsed {
        InteractionResponse::Ack => Ok(ActOutput::default()),
        InteractionResponse::UpdateMessage { text, blocks } => {
            let resolved = match blocks {
                Some(new_blocks) => Some(
                    resolve_blocks(
                        &app,
                        actor.workspace,
                        target.bot_member_id,
                        BlockTarget::ChannelMessage { channel: message.channel, existing_message: Some(message.id) },
                        new_blocks,
                    )
                    .await?,
                ),
                None => None,
            };
            let next_text = match (text, resolved.as_ref()) {
                (Some(t), blocks) => resolve_response_text(&t, blocks.map_or(&message.blocks, |res| &res.blocks))?,
                (None, Some(res)) => {
                    if !message.text.is_empty() {
                        message.text.clone()
                    } else {
                        resolve_response_text("", &res.blocks)?
                    }
                }
                (None, None) => return Ok(ActOutput::default()),
            };

            let (mut change, actor) = Change::begin(&app, actor).await?;
            require_callback_app(&mut change, target.app_id, BotScope::Interactions).await?;
            // Confirm the caller can still see the message before updating it.
            let _ = messages::find(change.db(), &actor, message.id).await?;
            let bot_actor = Actor::for_webhook(actor.workspace, target.bot_member_id, target.app_id);
            let (updated, wake_links) =
                messages::update_from_app(&mut change, &bot_actor, message.id, &next_text, resolved.as_ref(), app.now()).await?;
            change.commit().await?;
            if wake_links {
                app.links.wake();
            }
            Ok(ActOutput { message: Some(updated), ephemeral: None, modal: None })
        }
        InteractionResponse::Ephemeral { text, blocks } => {
            let resolved = resolve_blocks(
                &app,
                actor.workspace,
                target.bot_member_id,
                BlockTarget::Private { recipient: actor.member, is_modal: false },
                blocks,
            )
            .await?;
            let text = resolve_response_text(&text, &resolved.blocks)?;
            let (mut change, actor) = Change::begin(&app, actor).await?;
            require_callback_app(&mut change, target.app_id, BotScope::Interactions).await?;
            messages::find(change.db(), &actor, message.id).await?;
            change.commit().await?;
            let ephemeral = send_ephemeral(
                &app,
                actor.workspace,
                message.channel,
                message.thread,
                target.bot_member_id,
                actor.member,
                text,
                resolved.blocks,
                app.now(),
            )
            .await;
            Ok(ActOutput { message: None, ephemeral: Some(ephemeral), modal: None })
        }
        InteractionResponse::OpenModal { view } => {
            validate_modal_input(&view)?;
            let resolved = resolve_blocks(
                &app,
                actor.workspace,
                target.bot_member_id,
                BlockTarget::Private { recipient: actor.member, is_modal: true },
                view.blocks.clone(),
            )
            .await?;
            let (mut change, actor) = Change::begin(&app, actor).await?;
            require_callback_app(&mut change, target.app_id, BotScope::Interactions).await?;
            messages::find(change.db(), &actor, message.id).await?;
            // Consume the trigger we just minted so the app cannot also reuse it to open a second modal.
            let used = sqlx::query("update app_triggers set used_at = $2 where id = $1 and used_at is null")
                .bind(trigger_row_id)
                .bind(jiff_sqlx::Timestamp::from(app.now()))
                .execute(change.db())
                .await?
                .rows_affected();
            if used == 0 {
                return Err(ApiError::conflict("A modal was already opened for that interaction.").into());
            }
            let modal =
                insert_and_broadcast_modal(&app, change, target.app_id, target.bot_member_id, actor.member, &view, resolved, app.now())
                    .await?;
            Ok(ActOutput { message: None, ephemeral: None, modal: Some(modal) })
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Modals: views.open, views.update, modals.act, modals.submit, modals.close, modals.get
// -------------------------------------------------------------------------------------------------

/// Inserts a new `app_modals` row and pushes [`Signal::ModalOpened`] solely to `member`.
#[expect(clippy::too_many_arguments, reason = "explicit fields avoid a one-use wrapper struct")]
async fn insert_and_broadcast_modal(
    app: &App,
    mut change: Change,
    app_id: BotAppId,
    bot_member: MemberId,
    member: MemberId,
    view: &ModalViewInput,
    resolved: ResolvedBlocks,
    now: Timestamp,
) -> Result<ModalView> {
    let workspace = change.workspace();
    let modal_id = ModalId::new();
    let expires_at = add_duration(now, app.app_events.options().modal_ttl);
    let callback_id = view.callback_id.trim();
    let title = view.title.trim();
    let submit = view.submit.as_deref().map(str::trim);
    let close = view.close.as_deref().map(str::trim);

    sqlx::query(
        "insert into app_modals (
             id, workspace_id, app_id, member_id, callback_id, title, submit_label, close_label,
             private_metadata, notify_on_close, blocks, revision, expires_at, created_at, updated_at
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $13, $13)",
    )
    .bind(modal_id)
    .bind(workspace)
    .bind(app_id)
    .bind(member)
    .bind(callback_id)
    .bind(title)
    .bind(submit)
    .bind(close)
    .bind(&view.private_metadata)
    .bind(view.notify_on_close)
    .bind(Json(&resolved.blocks))
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;
    change.commit().await?;

    let modal = ModalView {
        id: modal_id,
        app: app_id,
        bot_member,
        callback_id: callback_id.to_owned(),
        title: title.to_owned(),
        submit: submit.map(str::to_owned),
        close: close.map(str::to_owned),
        blocks: resolved.blocks,
        revision: 1,
        expires_at,
    };

    app.bus
        .publish(Notice::Signal {
            workspace,
            audience: SignalAudience::Member { member },
            skip_member: None,
            skip_connection: None,
            version: None,
            signal: Signal::ModalOpened { modal: Box::new(modal.clone()) },
        })
        .await;
    Ok(modal)
}

/// Handles `views.open`: opens a modal for the member named by a single-use `trigger_id`.
///
/// Bot method requiring [`BotScope::Interactions`].
async fn open_modal(app: App, actor: Actor, req: OpenModal) -> Result<ModalView> {
    let Some(bot) = actor.bot() else {
        return Err(ApiError::forbidden("Only workspace apps can open modals.").into());
    };
    validate_modal_input(&req.view)?;

    let hash = token_hash(req.trigger_id.trim());
    let now = app.now();

    // Peek at the trigger and app interaction URL in a read snapshot so we know the recipient
    // before resolving block images outside any DB lock.
    let recipient: MemberId = {
        let mut tx = app.snapshot().await?;
        let mut actor = actor.refresh(&mut tx, now).await?;
        actor.require_scope_for(BotScope::Interactions, "open modals")?;
        if req.view.submit.is_some() || req.view.notify_on_close {
            let has_url: bool = sqlx::query_scalar("select exists(select 1 from app_interactions where app_id = $1 and workspace_id = $2)")
                .bind(bot.app)
                .bind(actor.workspace)
                .fetch_one(&mut *tx)
                .await?;
            if !has_url {
                return Err(ApiError::conflict("Configure an interaction URL for this app before opening submittable modals.").into());
            }
        }
        let found: Option<(MemberId, Option<jiff_sqlx::Timestamp>, jiff_sqlx::Timestamp)> = sqlx::query_as(
            "select member_id, used_at, expires_at
               from app_triggers
              where token_hash = $1 and workspace_id = $2 and app_id = $3",
        )
        .bind(&hash[..])
        .bind(actor.workspace)
        .bind(bot.app)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((member_id, used_at, expires_at)) = found else {
            return Err(ApiError::not_found("That trigger ID doesn't exist or belongs to another app.").into());
        };
        if used_at.is_some() || expires_at.to_jiff() <= now {
            return Err(ApiError::conflict("That trigger ID has already been used or has expired.").into());
        }
        member_id
    };

    let resolved =
        resolve_blocks(&app, actor.workspace, actor.member, BlockTarget::Private { recipient, is_modal: true }, req.view.blocks.clone())
            .await?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    // Atomically consume the single-use trigger so concurrent calls can never both succeed.
    let now = app.now();
    let consumed: Option<MemberId> = sqlx::query_scalar(
        "update app_triggers
            set used_at = $4
          where token_hash = $1
            and workspace_id = $2
            and app_id = $3
            and used_at is null
            and expires_at > $4
         returning member_id",
    )
    .bind(&hash[..])
    .bind(actor.workspace)
    .bind(bot.app)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(change.db())
    .await?;
    let Some(member) = consumed else {
        return Err(ApiError::conflict("That trigger ID has already been used or has expired.").into());
    };

    insert_and_broadcast_modal(&app, change, bot.app, actor.member, member, &req.view, resolved, now).await
}

/// Handles `views.update`: replaces an open modal owned by this app and pushes `Signal::ModalUpdated`.
///
/// Bot method requiring [`BotScope::Interactions`].
async fn update_modal(app: App, actor: Actor, req: UpdateModal) -> Result<ModalView> {
    let Some(bot) = actor.bot() else {
        return Err(ApiError::forbidden("Only workspace apps can update modals.").into());
    };
    validate_modal_input(&req.view)?;

    let now = app.now();
    let recipient: MemberId = {
        let mut tx = app.snapshot().await?;
        let mut actor = actor.refresh(&mut tx, now).await?;
        actor.require_scope_for(BotScope::Interactions, "update modals")?;
        let row: Option<(MemberId, i64, Option<jiff_sqlx::Timestamp>, jiff_sqlx::Timestamp)> = sqlx::query_as(
            "select member_id, revision, closed_at, expires_at
               from app_modals
              where id = $1 and workspace_id = $2 and app_id = $3",
        )
        .bind(req.modal)
        .bind(actor.workspace)
        .bind(bot.app)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((member_id, revision, closed_at, expires_at)) = row else {
            return Err(ApiError::not_found("That modal doesn't exist.").into());
        };
        if closed_at.is_some() || expires_at.to_jiff() <= now {
            return Err(ApiError::conflict("That modal has expired or was closed.").into());
        }
        if let Some(expected) = req.expected_revision
            && revision != expected
        {
            return Err(ApiError::conflict("That modal changed before this update ran.").into());
        }
        member_id
    };

    let resolved =
        resolve_blocks(&app, actor.workspace, actor.member, BlockTarget::Private { recipient, is_modal: true }, req.view.blocks.clone())
            .await?;

    let (change, actor) = Change::begin(&app, actor).await?;
    replace_modal(&app, change, bot.app, actor.member, req, resolved).await
}

/// Commits a replacement view before notifying the owner. A new revision cancels any older submission.
async fn replace_modal(
    app: &App,
    mut change: Change,
    app_id: BotAppId,
    bot_member: MemberId,
    req: UpdateModal,
    resolved: ResolvedBlocks,
) -> Result<ModalView> {
    let workspace = change.workspace();
    let now = app.now();
    let expires_at = add_duration(now, app.app_events.options().modal_ttl);
    let callback_id = req.view.callback_id.trim();
    let title = req.view.title.trim();
    let submit = req.view.submit.as_deref().map(str::trim);
    let close = req.view.close.as_deref().map(str::trim);

    let updated: Option<(i64, MemberId)> = sqlx::query_as(
        "update app_modals
            set callback_id = $4,
                title = $5,
                submit_label = $6,
                close_label = $7,
                private_metadata = $8,
                notify_on_close = $9,
                blocks = $10,
                revision = revision + 1,
                submission_id = null,
                expires_at = $11,
                updated_at = $12
          where id = $1
            and workspace_id = $2
            and app_id = $3
            and closed_at is null
            and expires_at > $12
            and ($13::bigint is null or revision = $13)
         returning revision, member_id",
    )
    .bind(req.modal)
    .bind(workspace)
    .bind(app_id)
    .bind(callback_id)
    .bind(title)
    .bind(submit)
    .bind(close)
    .bind(&req.view.private_metadata)
    .bind(req.view.notify_on_close)
    .bind(Json(&resolved.blocks))
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(req.expected_revision)
    .fetch_optional(change.db())
    .await?;

    let Some((revision, member)) = updated else {
        return Err(ApiError::conflict("That modal expired, was closed, or changed concurrently.").into());
    };

    change.commit().await?;
    let modal = ModalView {
        id: req.modal,
        app: app_id,
        bot_member,
        callback_id: callback_id.to_owned(),
        title: title.to_owned(),
        submit: submit.map(str::to_owned),
        close: close.map(str::to_owned),
        blocks: resolved.blocks,
        revision,
        expires_at,
    };

    app.bus
        .publish(Notice::Signal {
            workspace,
            audience: SignalAudience::Member { member },
            skip_member: None,
            skip_connection: None,
            version: None,
            signal: Signal::ModalUpdated { modal: Box::new(modal.clone()) },
        })
        .await;
    Ok(modal)
}

/// Loads a live modal only for its owner. A different member cannot tell whether it exists.
async fn read_modal(db: &mut sqlx::PgConnection, actor: &Actor, id: ModalId, now: Timestamp) -> Result<ModalRow> {
    let modal: Option<ModalRow> = sqlx::query_as(
        "select m.id, m.app_id, a.bot_member_id, m.callback_id, m.title, m.submit_label, m.close_label,
                m.private_metadata, m.blocks, m.revision, m.expires_at
           from app_modals m
           join apps a on a.id = m.app_id
          where m.id = $1
            and m.workspace_id = $2
            and m.member_id = $3
            and m.closed_at is null
            and m.expires_at > $4",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(db)
    .await?;
    let Some(modal) = modal else {
        return Err(ApiError::not_found("That modal has expired or was closed.").into());
    };
    Ok(modal)
}

/// A member can use a single control or submit the whole form.
enum ModalEvent<'a> {
    /// A change to a control that dispatches immediately.
    Action(&'a ActModal),
    /// A form submission and the ID that claims this revision.
    Submit(&'a SubmitModal, Uuid),
}

/// Validates the current view and claims submissions before releasing the workspace lock.
async fn prepare_modal_callback(
    app: &App,
    actor: Actor,
    event: ModalEvent<'_>,
) -> Result<(ModalRow, String, Vec<rivet_core::account::Secret>)> {
    app.limits.check(Bucket::InteractionAct, &actor.member.to_string()).await?;
    let (mut change, actor) = Change::begin(app, actor).await?;
    actor.require_human("use modals")?;
    let now = app.now();
    let id = match event {
        ModalEvent::Action(req) => req.modal,
        ModalEvent::Submit(req, _) => req.modal,
    };
    let modal = read_modal(change.db(), &actor, id, now).await?;
    match event {
        ModalEvent::Action(req) => {
            if req.revision != modal.revision {
                return Err(ApiError::conflict("This modal changed. Refresh it and try again.").into());
            }
            let control = modal.blocks.0.iter().find(|block| rivet_core::blocks::block_id(block) == Some(&req.block_id));
            if matches!(control, Some(Block::Input { dispatch_action: false, .. })) {
                return Err(ApiError::not_found("That control does not send changes.").into());
            }
            check_action(change.db(), &actor, &modal.blocks.0, &req.block_id, &req.action_id, &req.value).await?;
        }
        ModalEvent::Submit(req, interaction_id) => {
            let (selected_members, selected_channels) = validate_modal_values(&modal.blocks.0, &req.values)?;
            if !selected_members.is_empty() && !members::all_visible(change.db(), &actor, &selected_members).await? {
                return Err(ApiError::invalid("One of the selected members is not available to you.").into());
            }
            for chan in selected_channels {
                if access(change.db(), &actor, chan).await.is_err() {
                    return Err(ApiError::invalid("One of the selected channels is not available to you.").into());
                }
            }
            let claimed = sqlx::query(
                "update app_modals set submission_id = $5
                  where id = $1 and workspace_id = $2 and member_id = $3 and revision = $4
                    and submission_id is null and closed_at is null and expires_at > $6",
            )
            .bind(id)
            .bind(actor.workspace)
            .bind(actor.member)
            .bind(modal.revision)
            .bind(interaction_id)
            .bind(jiff_sqlx::Timestamp::from(now))
            .execute(change.db())
            .await?;
            if claimed.rows_affected() == 0 {
                return Err(ApiError::conflict("This modal changed or already has a pending submission.").into());
            }
        }
    }
    let url: Option<String> = sqlx::query_scalar(
        "select i.url
               from apps a
               join app_interactions i on i.app_id = a.id
               join members bm on bm.id = a.bot_member_id
              where a.id = $1
                and a.workspace_id = $2
                and a.disabled_at is null
                and bm.deactivated_at is null
                and 'interactions' = any(a.scopes)",
    )
    .bind(modal.app_id)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(url) = url else {
        return Err(ApiError::conflict("The app that opened this modal is not accepting interactions right now.").into());
    };
    let secrets = load_active_secrets(app, change.db(), modal.app_id, now)
        .await?
        .ok_or_else(|| anyhow::anyhow!("app interaction endpoint is missing its signing secret"))?;
    change.commit().await?;
    Ok((modal, url, secrets))
}

/// Sends a signed control change without closing the modal. Apps can call `views.update` to respond.
async fn act_modal(app: App, actor: Actor, req: ActModal) -> Result<Empty> {
    let (modal, url, secrets) = prepare_modal_callback(&app, actor, ModalEvent::Action(&req)).await?;
    let now = app.now();
    let interaction_id = Uuid::now_v7();
    let payload = AppInteractionRequest::ViewActions {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        interaction_id,
        workspace_id: actor.workspace,
        app_id: modal.app_id,
        member_id: actor.member,
        modal_id: modal.id,
        revision: modal.revision,
        callback_id: modal.callback_id,
        private_metadata: modal.private_metadata,
        action: InteractionAction { block_id: req.block_id, action_id: req.action_id, value: req.value },
        occurred_at: now,
    };
    let body = Bytes::from(serde_json::to_vec(&payload).map_err(|_| anyhow::anyhow!("couldn't encode modal action JSON"))?);
    let response =
        send_signed_callback(&app, actor.workspace, modal.app_id, &url, &secrets, interaction_id, body, now, "interaction").await?;
    if !response.status.is_success() {
        return Err(ApiError::invalid("The app could not handle that action. Try again.").into());
    }
    Ok(Empty {})
}

/// Submits one revision. A failed callback frees only its own claim so the member can retry.
async fn submit_modal(app: App, actor: Actor, req: SubmitModal) -> Result<SubmitModalOutput> {
    let interaction_id = Uuid::now_v7();
    let (modal, url, secrets) = prepare_modal_callback(&app, actor, ModalEvent::Submit(&req, interaction_id)).await?;
    let result = deliver_submission(&app, actor, req, &modal, interaction_id, &url, &secrets).await;
    if result.is_err() {
        let mut change = Change::begin_background(&app, actor.workspace).await?;
        sqlx::query("update app_modals set submission_id = null where id = $1 and workspace_id = $2 and submission_id = $3")
            .bind(modal.id)
            .bind(actor.workspace)
            .bind(interaction_id)
            .execute(change.db())
            .await?;
        change.commit().await?;
    }
    result
}

/// Runs the callback and any image fetches before taking the lock to apply the answer.
async fn deliver_submission(
    app: &App,
    actor: Actor,
    req: SubmitModal,
    modal: &ModalRow,
    interaction_id: Uuid,
    url: &str,
    secrets: &[rivet_core::account::Secret],
) -> Result<SubmitModalOutput> {
    let now = app.now();
    let payload = AppInteractionRequest::ViewSubmission {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        interaction_id,
        workspace_id: actor.workspace,
        app_id: modal.app_id,
        modal_id: modal.id,
        callback_id: modal.callback_id.clone(),
        private_metadata: modal.private_metadata.clone(),
        member_id: actor.member,
        values: req.values,
        occurred_at: now,
    };
    let body = Bytes::from(serde_json::to_vec(&payload).map_err(|_| anyhow::anyhow!("couldn't encode view submission JSON"))?);
    let response = send_signed_callback(app, actor.workspace, modal.app_id, url, secrets, interaction_id, body, now, "modal").await?;
    if !response.status.is_success() {
        return Err(ApiError::invalid("The app returned an error while handling your submission. Try again.").into());
    }
    let answer = if response.body.iter().all(u8::is_ascii_whitespace) {
        ViewSubmissionResponse::Clear
    } else {
        serde_json::from_slice(&response.body)
            .map_err(|_| ApiError::invalid("The app returned an unreadable modal answer. Contact a workspace admin."))?
    };
    let errors = match answer {
        ViewSubmissionResponse::Update { view } => {
            validate_modal_input(&view)?;
            let target = BlockTarget::Private { recipient: actor.member, is_modal: true };
            let resolved = resolve_blocks(app, actor.workspace, modal.bot_member_id, target, view.blocks.clone()).await?;
            let update = UpdateModal { modal: modal.id, expected_revision: Some(modal.revision), view };
            let change = begin_modal_reply(app, actor, modal, interaction_id, false).await?;
            let modal = replace_modal(app, change, modal.app_id, modal.bot_member_id, update, resolved).await?;
            return Ok(SubmitModalOutput::Updated { modal });
        }
        ViewSubmissionResponse::Errors { errors } => Some(validate_modal_errors(&modal.blocks.0, &errors)?),
        ViewSubmissionResponse::Clear => None,
    };
    let change = begin_modal_reply(app, actor, modal, interaction_id, errors.is_none()).await?;
    change.commit().await?;
    if let Some(errors) = errors {
        return Ok(SubmitModalOutput::Errors { errors });
    }
    app.bus
        .publish(Notice::Signal {
            workspace: actor.workspace,
            audience: SignalAudience::Member { member: actor.member },
            skip_member: None,
            skip_connection: None,
            version: None,
            signal: Signal::ModalClosed { modal_id: modal.id },
        })
        .await;
    Ok(SubmitModalOutput::Closed)
}

/// Consumes this submission's claim only if its view is still current.
/// The caller commits this change together with any replacement view.
async fn begin_modal_reply(app: &App, actor: Actor, modal: &ModalRow, interaction_id: Uuid, close: bool) -> Result<Change> {
    let (mut change, actor) = Change::begin(app, actor).await?;
    require_callback_app(&mut change, modal.app_id, BotScope::Interactions).await?;
    let applied = sqlx::query(
        "update app_modals set submission_id = null,
                closed_at = case when $7 then $6 else null end, updated_at = $6
          where id = $1 and workspace_id = $2 and member_id = $3 and revision = $4
            and submission_id = $5 and closed_at is null and expires_at > $6",
    )
    .bind(modal.id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(modal.revision)
    .bind(interaction_id)
    .bind(jiff_sqlx::Timestamp::from(app.now()))
    .bind(close)
    .execute(change.db())
    .await?;
    if applied.rows_affected() == 0 {
        return Err(ApiError::conflict("That modal changed or closed before the app replied.").into());
    }

    Ok(change)
}

/// Handles `modals.close`: closes the member's modal and sends a best-effort signed `view_closed`
/// callback when `notify_on_close` is enabled.
async fn close_modal(app: App, actor: Actor, req: CloseModal) -> Result<Empty> {
    let now = app.now();
    let closed_row: Option<(BotAppId, String, String, bool)> = sqlx::query_as(
        "update app_modals
            set closed_at = $4, updated_at = $4
          where id = $1
            and workspace_id = $2
            and member_id = $3
            and closed_at is null
         returning app_id, callback_id, private_metadata, notify_on_close",
    )
    .bind(req.modal)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(&app.db)
    .await?;

    let Some((app_id, callback_id, private_metadata, notify_on_close)) = closed_row else {
        return Ok(Empty {});
    };

    app.bus
        .publish(Notice::Signal {
            workspace: actor.workspace,
            audience: SignalAudience::Member { member: actor.member },
            skip_member: None,
            skip_connection: None,
            version: None,
            signal: Signal::ModalClosed { modal_id: req.modal },
        })
        .await;

    if notify_on_close {
        // Best-effort signed close notification: a slow or failing app never traps the user.
        let maybe_target: Option<(String, Vec<rivet_core::account::Secret>)> = {
            let mut tx = app.snapshot().await?;
            let url: Option<String> = sqlx::query_scalar(
                "select i.url
                   from apps a
                   join app_interactions i on i.app_id = a.id
                   join members bm on bm.id = a.bot_member_id
                  where a.id = $1
                    and a.workspace_id = $2
                    and a.disabled_at is null
                    and bm.deactivated_at is null
                    and 'interactions' = any(a.scopes)",
            )
            .bind(app_id)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
            let secrets = match &url {
                Some(_) => load_active_secrets(&app, &mut tx, app_id, now).await?,
                None => None,
            };
            tx.commit().await?;
            url.zip(secrets)
        };

        if let Some((url, secrets)) = maybe_target {
            let interaction_id = Uuid::now_v7();
            let payload = AppInteractionRequest::ViewClosed {
                schema_version: APP_EVENT_SCHEMA_VERSION,
                interaction_id,
                workspace_id: actor.workspace,
                app_id,
                modal_id: req.modal,
                callback_id,
                private_metadata,
                member_id: actor.member,
                occurred_at: now,
            };
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = send_signed_callback(
                    &app,
                    actor.workspace,
                    app_id,
                    &url,
                    &secrets,
                    interaction_id,
                    Bytes::from(bytes),
                    now,
                    "modal_close",
                )
                .await;
            }
        }
    }

    Ok(Empty {})
}

/// Handles `modals.get`: fetches the current state of an open modal for the caller after reconnect.
async fn get_modal(app: App, actor: Actor, req: GetModal) -> Result<ModalView> {
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    actor.require_human("read modals")?;

    let modal = read_modal(&mut tx, &actor, req.modal, now).await?;
    tx.commit().await?;
    Ok(modal.into_view())
}

// -------------------------------------------------------------------------------------------------
// Background expiration sweep (no workspace lock)
// -------------------------------------------------------------------------------------------------

/// Removes expired triggers, response tokens, modals, and ephemeral/unattached block images in
/// bounded batches without locking any workspace row.
pub(super) async fn sweep_expired(app: &App, now: Timestamp) -> Result<()> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    sqlx::query("delete from app_triggers where id in (select id from app_triggers where expires_at <= $1 limit $2)")
        .bind(now_sql)
        .bind(SWEEP_BATCH)
        .execute(&app.db)
        .await?;
    sqlx::query("delete from app_response_tokens where id in (select id from app_response_tokens where expires_at <= $1 limit $2)")
        .bind(now_sql)
        .bind(SWEEP_BATCH)
        .execute(&app.db)
        .await?;
    sqlx::query("delete from app_modals where id in (select id from app_modals where expires_at <= $1 or closed_at <= $1 limit $2)")
        .bind(now_sql)
        .bind(SWEEP_BATCH)
        .execute(&app.db)
        .await?;
    // Deleting expired `app_block_images` rows triggers `queue_app_block_image_deletions`.
    sqlx::query(
        "delete from app_block_images where id in (select id from app_block_images where expires_at is not null and expires_at <= $1 limit $2)",
    )
    .bind(now_sql)
    .bind(SWEEP_BATCH)
    .execute(&app.db)
    .await?;
    Ok(())
}
