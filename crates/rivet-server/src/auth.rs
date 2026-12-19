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
use rivet_core::method::{Scope, WORKSPACE_HEADER};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ApiError, ErrorCode, MemberId, SessionId, WorkspaceId};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};
use tokio::sync::Semaphore;
use tokio::{task, time};

use crate::rpc::Caller;
use crate::{App, Error, Result};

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

impl FromRequestParts<App> for SignedIn {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let token = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
            .ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
        Self::from_token(&app.db, token, app.now(), app.timing.session_touch_interval).await
    }
}

impl SignedIn {
    /// Finds the session a token belongs to, and updates `last_used_at` at most once per
    /// `touch_interval` so ordinary requests do no database write.
    ///
    /// # Errors
    ///
    /// When there's no such session, or it has expired.
    pub async fn from_token(db: &PgPool, token: &str, now: Timestamp, touch_interval: Duration) -> Result<Self> {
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

/// An active member of a workspace: the caller of a [`Scope::Workspace`] method.
#[derive(Clone, Copy, Debug)]
pub struct Actor {
    /// The workspace the call is about. Every query must be limited to it.
    pub workspace: WorkspaceId,
    /// Who the caller is there.
    pub member: MemberId,
    /// What they may do there.
    pub role: Role,
    /// Their account and session.
    pub signed_in: SignedIn,
}

impl Caller for Actor {
    const SCOPE: Scope = Scope::Workspace;
}

impl FromRequestParts<App> for Actor {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let signed_in = SignedIn::from_request_parts(parts, app).await?;
        let workspace = parts
            .headers
            .get(WORKSPACE_HEADER)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .ok_or_else(|| ApiError::invalid(format!("Say which workspace, in the {WORKSPACE_HEADER} header.")))?;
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
                and deactivated_at is null
                and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
        )
        .bind(workspace)
        .bind(signed_in.account)
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_optional(db)
        .await?;
        let (member, role) = found.ok_or_else(|| ApiError::forbidden("You aren't a member of that workspace."))?;
        Ok(Self { workspace, member, role, signed_in })
    }

    /// Re-reads the caller's live role and active status inside an open transaction or snapshot.
    ///
    /// Call this after locking a workspace in [`Change::begin`](crate::change::Change::begin) so a
    /// concurrent demotion, deactivation, or guest expiry cannot be skipped.
    ///
    /// # Errors
    ///
    /// When the member has been deactivated or their guest access has expired at `now`.
    pub async fn refresh(self, db: &mut PgConnection, now: Timestamp) -> Result<Self> {
        let found: Option<Role> = sqlx::query_scalar(
            "select role from members
              where workspace_id = $1 and id = $2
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

    /// Loads an active member of `workspace` at `now` (neither deactivated nor an expired guest)
    /// as an [`Actor`] for background work such as scheduled message delivery.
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
        qb.push_bind(workspace).push(" and m.id = ").push_bind(member).push(" and ");
        crate::members::push_active_filter(&mut qb, "m", now);
        let found: Option<(Role, AccountId)> = qb.build_query_as().fetch_optional(db).await?;
        Ok(found.map(|(role, account)| Self {
            workspace,
            member,
            role,
            signed_in: SignedIn { session: SessionId(uuid::Uuid::nil()), account },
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
