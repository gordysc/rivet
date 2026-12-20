//! Who's calling: tokens, passwords, and the members and accounts behind them.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use rivet_core::account::Secret;
use rivet_core::apps::{BotScope, BotScopes};
use rivet_core::method::{Scope, WORKSPACE_HEADER};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ApiError, BotAppId, BotTokenId, ErrorCode, MemberId, SessionId, WorkspaceId};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};
use tokio::sync::Semaphore;
use tokio::{task, time};

use crate::rpc::Caller;
use crate::{App, Error, Result};

/// Token prefix for scoped bot tokens (`rvb_...`).
pub const BOT_TOKEN_PREFIX: &str = "rvb_";

/// How long a request waits for a password-hashing slot before shedding load.
const HASH_WAIT: Duration = Duration::from_secs(10);

/// Caps concurrent Argon2id hashes so a flood of sign-ins cannot exhaust memory (each hash uses
/// ~19 MiB). Permits are held inside the blocking closure until hashing actually finishes.
static HASH_SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let slots = std::thread::available_parallelism().map(usize::from).unwrap_or(4).clamp(1, 8);
    Arc::new(Semaphore::new(slots))
});

/// A signed-in account: the caller of a [`Scope::Account`] method.
#[derive(Clone, Copy, Debug)]
pub struct SignedIn {
    /// The session the call was made with.
    pub session: SessionId,
    /// Whose session it is.
    pub account: AccountId,
}

impl Caller for SignedIn {
    const SCOPE: Scope = Scope::Account;
}

/// Extracts the raw `Bearer <token>` credential from an HTTP request's `Authorization` header.
fn bearer_token(parts: &Parts) -> Result<&str> {
    parts
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
        .ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first.").into())
}

impl FromRequestParts<App> for SignedIn {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let token = bearer_token(parts)?;
        Self::from_token(&app.db, token, app.now(), app.timing.session_touch_interval).await
    }
}

impl SignedIn {
    /// Finds the session a token belongs to, and updates `last_used_at` at most once per
    /// `touch_interval` so ordinary requests do no database write.
    ///
    /// # Errors
    ///
    /// When a bot token is presented on an account endpoint, or when there's no such session or it
    /// has expired.
    pub async fn from_token(db: &PgPool, token: &str, now: Timestamp, touch_interval: Duration) -> Result<Self> {
        if token.starts_with(BOT_TOKEN_PREFIX) {
            return Err(ApiError::forbidden("Bot tokens can't call account methods.").into());
        }
        let hash = token_hash(token);
        let now_sql = jiff_sqlx::Timestamp::from(now);
        let found: Option<(SessionId, AccountId, jiff_sqlx::Timestamp)> =
            sqlx::query_as("select id, account_id, last_used_at from sessions where token_hash = $1 and expires_at > $2")
                .bind(&hash[..])
                .bind(now_sql)
                .fetch_optional(db)
                .await?;
        let (session, account, last_used_at) =
            found.ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again."))?;
        let interval = SignedDuration::try_from(touch_interval).unwrap_or(SignedDuration::from_secs(60));
        if now.duration_since(last_used_at.to_jiff()) >= interval {
            let cutoff = now.checked_sub(interval).unwrap_or(now);
            sqlx::query("update sessions set last_used_at = $2 where id = $1 and last_used_at <= $3")
                .bind(session)
                .bind(now_sql)
                .bind(jiff_sqlx::Timestamp::from(cutoff))
                .execute(db)
                .await?;
        }
        Ok(Self { session, account })
    }
}

/// Authenticated bot credentials carried by an [`Actor`] when calling with an `rvb_...` token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BotAuth {
    /// The workspace app that owns this bot.
    pub app: BotAppId,
    /// The specific bot token used for this request.
    pub token: BotTokenId,
    /// Scopes granted to [`app`](Self::app) at authentication (or last [`Actor::refresh`]).
    pub scopes: BotScopes,
    /// Scopes required by the RPC method or HTTP route currently running, checked again on every
    /// [`Actor::refresh`] so a concurrent scope removal cannot be bypassed.
    pub required_scopes: BotScopes,
    /// Method name or action label reported if [`required_scopes`](Self::required_scopes) fails on
    /// [`Actor::refresh`].
    pub required_for: Option<&'static str>,
}

/// How an [`Actor`] authenticated: a human session or a scoped bot token.
#[derive(Clone, Copy, Debug)]
pub enum ActorAuth {
    /// A signed-in human member with an account session.
    Session(SignedIn),
    /// A bot member authenticating with a scoped `rvb_...` token.
    Bot(BotAuth),
}

/// An active member of a workspace: the caller of a [`Scope::Workspace`] method.
#[derive(Clone, Copy, Debug)]
pub struct Actor {
    /// The workspace the call is about. Every query must be limited to it.
    pub workspace: WorkspaceId,
    /// Who the caller is there.
    pub member: MemberId,
    /// What they may do there. Bots always hold [`Role::Member`].
    pub role: Role,
    /// Whether the caller is a signed-in human session or a scoped bot token.
    pub auth: ActorAuth,
}

impl Caller for Actor {
    const SCOPE: Scope = Scope::Workspace;

    fn check_bot_scope(&mut self, method: &'static str, bot_scope: Option<BotScope>) -> Result<()> {
        self.require_bot_scope(method, bot_scope)?;
        if let (ActorAuth::Bot(bot), Some(required)) = (&mut self.auth, bot_scope) {
            bot.required_scopes.insert(required);
            bot.required_for = Some(method);
        }
        Ok(())
    }
}

/// Row loaded when looking up a bot token by its SHA-256 hash.
#[derive(Debug, sqlx::FromRow)]
struct BotTokenRow {
    /// Token ID.
    token_id: BotTokenId,
    /// Owning app ID.
    app_id: BotAppId,
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// App's bot member ID.
    bot_member_id: MemberId,
    /// Scope names currently configured on the app.
    scopes: Vec<String>,
    /// Last recorded usage time, or `None` if never used yet.
    last_used_at: Option<jiff_sqlx::Timestamp>,
}

impl FromRequestParts<App> for Actor {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let token = bearer_token(parts)?;
        // Parse `rivet-workspace` if present; invalid syntax always fails loudly.
        let workspace_header = match parts.headers.get(WORKSPACE_HEADER) {
            None => None,
            Some(value) => {
                let parsed = value
                    .to_str()
                    .ok()
                    .and_then(|s| s.parse::<WorkspaceId>().ok())
                    .ok_or_else(|| ApiError::invalid(format!("Say which workspace, in the {WORKSPACE_HEADER} header.")))?;
                Some(parsed)
            }
        };

        if token.starts_with(BOT_TOKEN_PREFIX) {
            return Self::from_bot_token(&app.db, token, workspace_header, app.now(), app.timing.bot_token_touch_interval).await;
        }

        let signed_in = SignedIn::from_token(&app.db, token, app.now(), app.timing.session_touch_interval).await?;
        let workspace =
            workspace_header.ok_or_else(|| ApiError::invalid(format!("Say which workspace, in the {WORKSPACE_HEADER} header.")))?;
        Self::find(&app.db, signed_in, workspace, app.now()).await
    }
}

impl Actor {
    /// Who an account is in a workspace at `now`.
    ///
    /// # Errors
    ///
    /// When it isn't an active member there (including an expired guest), whether or not the
    /// workspace exists.
    pub async fn find(db: &PgPool, signed_in: SignedIn, workspace: WorkspaceId, now: Timestamp) -> Result<Self> {
        let found: Option<(MemberId, Role)> = sqlx::query_as(
            "select id, role from members
              where workspace_id = $1 and account_id = $2
                and not is_bot
                and deactivated_at is null
                and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
        )
        .bind(workspace)
        .bind(signed_in.account)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_optional(db)
        .await?;
        let (member, role) = found.ok_or_else(|| ApiError::forbidden("You aren't a member of that workspace."))?;
        Ok(Self { workspace, member, role, auth: ActorAuth::Session(signed_in) })
    }

    /// Authenticates an `rvb_...` bot token, checks an optional `rivet-workspace` header against
    /// the token's workspace, and updates `last_used_at` at most once per `touch_interval`.
    ///
    /// # Errors
    ///
    /// When the token is unknown or revoked, the app is disabled, its bot is deactivated, or
    /// `requested_workspace` names a different workspace.
    pub async fn from_bot_token(
        db: &PgPool,
        token: &str,
        requested_workspace: Option<WorkspaceId>,
        now: Timestamp,
        touch_interval: Duration,
    ) -> Result<Self> {
        let hash = token_hash(token);
        let row: Option<BotTokenRow> = sqlx::query_as(
            "select bt.id as token_id, bt.app_id, a.workspace_id, a.bot_member_id, a.scopes, bt.last_used_at
               from bot_tokens bt
               join apps a on a.id = bt.app_id
               join members m on m.id = a.bot_member_id
              where bt.token_hash = $1
                and bt.revoked_at is null
                and a.disabled_at is null
                and m.deactivated_at is null
                and m.is_bot",
        )
        .bind(&hash[..])
        .fetch_optional(db)
        .await?;
        let Some(row) = row else {
            return Err(ApiError::new(ErrorCode::Unauthenticated, "That bot token isn't valid or has been revoked.").into());
        };
        if requested_workspace.is_some_and(|ws| ws != row.workspace_id) {
            return Err(ApiError::forbidden("You aren't a member of that workspace.").into());
        }
        let interval = SignedDuration::try_from(touch_interval).unwrap_or(SignedDuration::from_secs(5 * 60));
        let should_touch = row.last_used_at.is_none_or(|last| now.duration_since(last.to_jiff()) >= interval);
        if should_touch {
            let cutoff = now.checked_sub(interval).unwrap_or(now);
            sqlx::query("update bot_tokens set last_used_at = $2 where id = $1 and (last_used_at is null or last_used_at <= $3)")
                .bind(row.token_id)
                .bind(jiff_sqlx::Timestamp::from(now))
                .bind(jiff_sqlx::Timestamp::from(cutoff))
                .execute(db)
                .await?;
        }
        Ok(Self {
            workspace: row.workspace_id,
            member: row.bot_member_id,
            role: Role::Member,
            auth: ActorAuth::Bot(BotAuth {
                app: row.app_id,
                token: row.token_id,
                scopes: BotScopes::from_strings(&row.scopes),
                required_scopes: BotScopes::EMPTY,
                required_for: None,
            }),
        })
    }

    /// Builds a bot [`Actor`] for an incoming webhook posting as `member` in `workspace`.
    #[must_use]
    pub(crate) fn for_webhook(workspace: WorkspaceId, member: MemberId, app: BotAppId) -> Self {
        Self {
            workspace,
            member,
            role: Role::Member,
            auth: ActorAuth::Bot(BotAuth {
                app,
                token: BotTokenId(uuid::Uuid::nil()),
                scopes: BotScopes::from_slice(&[BotScope::MessagesWrite]),
                required_scopes: BotScopes::EMPTY,
                required_for: None,
            }),
        }
    }

    /// Builds a human [`Actor`] handle from an already-verified workspace member row, used when a
    /// delayed response URL re-checks whether the invoking member can still write to a channel.
    #[must_use]
    pub(crate) fn for_member_check(workspace: WorkspaceId, member: MemberId, role: Role) -> Self {
        Self {
            workspace,
            member,
            role,
            auth: ActorAuth::Session(SignedIn { session: SessionId(uuid::Uuid::nil()), account: AccountId(uuid::Uuid::nil()) }),
        }
    }

    /// Re-reads the caller's live role, scopes, and active status inside an open transaction or
    /// snapshot.
    ///
    /// Call this after locking a workspace in [`Change::begin`](crate::change::Change::begin) so a
    /// concurrent demotion, deactivation, guest expiry, token revocation, app disable, or scope
    /// change cannot be skipped.
    ///
    /// # Errors
    ///
    /// When a human member has been deactivated or expired at `now`, or when a bot token has been
    /// revoked or its app disabled.
    pub async fn refresh(self, db: &mut PgConnection, now: Timestamp) -> Result<Self> {
        match self.auth {
            ActorAuth::Session(_) => {
                let found: Option<Role> = sqlx::query_scalar(
                    "select role from members
                      where workspace_id = $1 and id = $2
                        and not is_bot
                        and deactivated_at is null
                        and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
                )
                .bind(self.workspace)
                .bind(self.member)
                .bind(jiff_sqlx::Timestamp::from(now))
                .fetch_optional(db)
                .await?;
                let role = found.ok_or_else(|| ApiError::forbidden("You aren't a member of that workspace."))?;
                Ok(Self { role, ..self })
            }
            ActorAuth::Bot(bot) => {
                let scopes: Option<Vec<String>> = sqlx::query_scalar(
                    "select a.scopes
                       from bot_tokens bt
                       join apps a on a.id = bt.app_id
                       join members m on m.id = a.bot_member_id
                      where bt.id = $1
                        and a.id = $2
                        and a.workspace_id = $3
                        and m.id = $4
                        and bt.revoked_at is null
                        and a.disabled_at is null
                        and m.deactivated_at is null
                        and m.is_bot",
                )
                .bind(bot.token)
                .bind(bot.app)
                .bind(self.workspace)
                .bind(self.member)
                .fetch_optional(db)
                .await?;
                let Some(scopes) = scopes else {
                    return Err(ApiError::new(ErrorCode::Unauthenticated, "That bot token isn't valid or has been revoked.").into());
                };
                let live_scopes = BotScopes::from_strings(&scopes);
                // Re-enforce every scope recorded for this request (by `Rpc::on` or HTTP route
                // guards) so removing a scope between authentication and the snapshot/lock cannot
                // slip through.
                for required in BotScope::ALL {
                    if bot.required_scopes.contains(required) && !live_scopes.contains(required) {
                        let target = bot.required_for.unwrap_or("perform this action");
                        let msg = if target.contains('.') {
                            format!("This app needs the {} scope to call {target}.", required.as_str())
                        } else {
                            format!("This app needs the {} scope to {target}.", required.as_str())
                        };
                        return Err(ApiError::forbidden(msg).into());
                    }
                }
                Ok(Self { role: Role::Member, auth: ActorAuth::Bot(BotAuth { scopes: live_scopes, ..bot }), ..self })
            }
        }
    }

    /// Returns whether this caller authenticated with a bot token.
    #[must_use]
    pub const fn is_bot(&self) -> bool {
        matches!(self.auth, ActorAuth::Bot(_))
    }

    /// Returns the bot authentication details when this caller is a bot.
    #[must_use]
    pub const fn bot(&self) -> Option<BotAuth> {
        match self.auth {
            ActorAuth::Bot(bot) => Some(bot),
            ActorAuth::Session(_) => None,
        }
    }

    /// Returns the signed-in account session when this caller is a human member.
    #[must_use]
    pub const fn session(&self) -> Option<SignedIn> {
        match self.auth {
            ActorAuth::Session(signed_in) => Some(signed_in),
            ActorAuth::Bot(_) => None,
        }
    }

    /// Requires a signed-in human member rather than a bot token.
    ///
    /// # Errors
    ///
    /// When the caller is a bot. `doing` finishes `"Bots can't …."`.
    pub fn require_human(&self, doing: &str) -> Result<SignedIn> {
        self.session().ok_or_else(|| ApiError::forbidden(format!("Bots can't {doing}.")).into())
    }

    /// Returns whether this caller holds `scope` (always `true` for human sessions).
    #[must_use]
    pub const fn has_scope(&self, scope: BotScope) -> bool {
        match self.auth {
            ActorAuth::Session(_) => true,
            ActorAuth::Bot(bot) => bot.scopes.contains(scope),
        }
    }

    /// Whether this caller may read public channels they have not been added to.
    ///
    /// Full human members may read all public channels; guests may not. Bots may see unjoined
    /// public channels only when their app holds [`BotScope::ChannelsRead`].
    #[must_use]
    pub fn can_read_public_channels(&self) -> bool {
        match self.auth {
            ActorAuth::Session(_) => self.role > Role::Guest,
            ActorAuth::Bot(bot) => bot.scopes.contains(BotScope::ChannelsRead),
        }
    }

    /// Whether this caller may read the full workspace member directory rather than only peers in
    /// shared channels.
    #[must_use]
    pub fn can_read_all_members(&self) -> bool {
        match self.auth {
            ActorAuth::Session(_) => self.role > Role::Guest,
            ActorAuth::Bot(bot) => bot.scopes.contains(BotScope::PeopleRead),
        }
    }

    /// Enforces a method's declared [`Method::BOT_SCOPE`](rivet_core::Method::BOT_SCOPE) for bot
    /// callers. Human callers always pass.
    ///
    /// # Errors
    ///
    /// When the caller is a bot and `bot_scope` is `None` (denied by default) or missing from the
    /// app's scopes.
    pub fn require_bot_scope(&self, method: &str, bot_scope: Option<BotScope>) -> Result<()> {
        let ActorAuth::Bot(bot) = self.auth else {
            return Ok(());
        };
        let Some(required) = bot_scope else {
            return Err(ApiError::forbidden(format!("Bot tokens can't call {method}.")).into());
        };
        if !bot.scopes.contains(required) {
            return Err(ApiError::forbidden(format!("This app needs the {} scope to call {method}.", required.as_str())).into());
        }
        Ok(())
    }

    /// Checks that a bot caller holds `scope` and records it on `self` so every subsequent
    /// [`Actor::refresh`] (including inside [`Change::begin`](crate::change::Change::begin))
    /// enforces it again. Human callers always pass.
    ///
    /// Use this on HTTP routes outside [`Rpc`](crate::rpc::Rpc) and on RPC methods that need an
    /// additional scope beyond [`Method::BOT_SCOPE`](rivet_core::Method::BOT_SCOPE).
    ///
    /// # Errors
    ///
    /// When the caller is a bot without `scope`. `doing` finishes `"This app needs the … scope to …."`.
    pub fn require_scope_for(&mut self, scope: BotScope, doing: &'static str) -> Result<()> {
        self.require_scope(scope, doing)?;
        if let ActorAuth::Bot(bot) = &mut self.auth {
            bot.required_scopes.insert(scope);
            bot.required_for.get_or_insert(doing);
        }
        Ok(())
    }

    /// Checks that a bot caller holds `scope` for an HTTP route or post-lock re-check. Human
    /// callers always pass.
    ///
    /// # Errors
    ///
    /// When the caller is a bot without `scope`. `doing` finishes `"This app needs the … scope to …."`.
    pub fn require_scope(&self, scope: BotScope, doing: &str) -> Result<()> {
        if self.has_scope(scope) {
            return Ok(());
        }
        Err(ApiError::forbidden(format!("This app needs the {} scope to {doing}.", scope.as_str())).into())
    }

    /// Loads an active human member of `workspace` at `now` (neither a bot, deactivated, nor an
    /// expired guest) as an [`Actor`] for background work such as scheduled message delivery.
    ///
    /// Bots have no login account and cannot schedule messages, so they are excluded here.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub(crate) async fn find_active_member(
        db: &mut PgConnection,
        workspace: WorkspaceId,
        member: MemberId,
        now: Timestamp,
    ) -> Result<Option<Self>> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select m.role, m.account_id from members m where m.workspace_id = ");
        qb.push_bind(workspace).push(" and m.id = ").push_bind(member).push(" and not m.is_bot and m.account_id is not null and ");
        crate::members::push_active_filter(&mut qb, "m", now);
        let found: Option<(Role, AccountId)> = qb.build_query_as().fetch_optional(db).await?;
        Ok(found.map(|(role, account)| Self {
            workspace,
            member,
            role,
            auth: ActorAuth::Session(SignedIn { session: SessionId(uuid::Uuid::nil()), account }),
        }))
    }

    /// Checks that the caller has at least this role.
    ///
    /// # Errors
    ///
    /// When they don't. `doing` finishes the sentence "You need to be an admin to …".
    pub fn require(&self, role: Role, doing: &str) -> Result<()> {
        if self.role >= role {
            return Ok(());
        }
        let who = match role {
            Role::Guest | Role::Member => "a full member",
            Role::Admin => "an admin",
            Role::Owner => "an owner",
        };
        Err(ApiError::forbidden(format!("You need to be {who} to {doing}.")).into())
    }
}

/// A new token that can't be guessed. `prefix` says what it's for, so a leaked one can be told
/// apart, such as `rvs` for a session.
#[must_use]
pub fn new_token(prefix: &str) -> Secret {
    let bytes: [u8; 32] = rand::random();
    Secret::new(format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

/// What's stored of a token. The token is random, so a fast hash is enough.
#[must_use]
pub fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Hashes a password to store it, off the async threads and bounded in concurrency.
///
/// # Errors
///
/// When the hashing queue is full or hashing fails.
pub async fn hash_password(password: Secret) -> Result<String> {
    let permit = acquire_hash_slot(&HASH_SLOTS, HASH_WAIT).await?;
    // Move `permit` into the blocking closure so it stays held until Argon2 finishes freeing its
    // memory, even if the caller's request future is dropped mid-hash.
    let hashed = task::spawn_blocking(move || {
        let _permit = permit;
        Argon2::default().hash_password(password.expose().as_bytes()).map(|h| h.to_string())
    })
    .await;
    Ok(hashed.map_err(anyhow::Error::from)?.map_err(|e| anyhow!("couldn't hash a password: {e}"))?)
}

/// Whether a password is the one that was hashed. With no hash it takes as long and says no, so
/// the time taken doesn't reveal which accounts exist.
///
/// # Errors
///
/// When the hashing queue is full or the check cannot run.
pub async fn check_password(password: Secret, hash: Option<String>) -> Result<bool> {
    /// The hash of a password nobody has, made with the settings used above.
    const NOBODY: &str = "$argon2id$v=19$m=19456,t=2,p=1$cml2ZXQtbm9ib2R5LXNhbHQ$qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqo";
    let permit = acquire_hash_slot(&HASH_SLOTS, HASH_WAIT).await?;
    let checked = task::spawn_blocking(move || {
        let _permit = permit;
        let known = hash.is_some();
        let hash = hash.as_deref().unwrap_or(NOBODY);
        let matches =
            PasswordHash::new(hash).is_ok_and(|hash| Argon2::default().verify_password(password.expose().as_bytes(), &hash).is_ok());
        known && matches
    });
    Ok(checked.await.map_err(anyhow::Error::from)?)
}

/// Waits up to `wait` for one Argon2 concurrency permit, shedding excess load with `RateLimited`.
async fn acquire_hash_slot(slots: &Arc<Semaphore>, wait: Duration) -> Result<tokio::sync::OwnedSemaphorePermit> {
    // `acquire_owned` returns a `'static` permit that can be moved into `spawn_blocking`.
    let acquired = time::timeout(wait, Arc::clone(slots).acquire_owned())
        .await
        .map_err(|_| ApiError::new(ErrorCode::RateLimited, "The server is busy. Try again in a moment."))?;
    Ok(acquired.map_err(|e| anyhow!("password hashing is unavailable: {e}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passwords_match_only_their_own_hash() {
        let hash = hash_password(Secret::new("correct horse battery")).await.unwrap();
        assert!(check_password(Secret::new("correct horse battery"), Some(hash.clone())).await.unwrap());
        assert!(!check_password(Secret::new("wrong horse battery"), Some(hash)).await.unwrap());
        assert!(!check_password(Secret::new("anything"), None).await.unwrap());
    }

    /// If this hash didn't parse, checking it would be instant and give unknown accounts away.
    #[test]
    fn the_stand_in_hash_costs_as_much_as_a_real_one() {
        let nobody =
            PasswordHash::new("$argon2id$v=19$m=19456,t=2,p=1$cml2ZXQtbm9ib2R5LXNhbHQ$qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqo");
        let real = Argon2::default().hash_password(b"x").unwrap();
        assert_eq!(nobody.unwrap().params, real.params);
    }

    #[tokio::test]
    async fn full_hashing_slots_shed_load_with_rate_limited() {
        let slots = Arc::new(Semaphore::new(1));
        let _held = acquire_hash_slot(&slots, Duration::from_secs(1)).await.unwrap();
        let err = acquire_hash_slot(&slots, Duration::from_millis(5)).await.unwrap_err();
        assert!(matches!(err, Error::Api(api) if api.code == ErrorCode::RateLimited));
    }
}
