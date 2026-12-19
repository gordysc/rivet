//! Who's calling: tokens, passwords, and the members and accounts behind them.

use anyhow::anyhow;
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rivet_core::account::Secret;
use rivet_core::method::{Scope, WORKSPACE_HEADER};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ApiError, ErrorCode, MemberId, WorkspaceId};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::task;
use uuid::Uuid;

use crate::rpc::Caller;
use crate::{App, Error, Result};

/// A signed-in account: the caller of a [`Scope::Account`] method.
#[derive(Clone, Copy, Debug)]
pub struct SignedIn {
    /// The session the call was made with.
    pub session: Uuid,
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
        Self::from_token(&app.db, token).await
    }
}

impl SignedIn {
    /// Finds the session a token belongs to, and notes that it was used.
    ///
    /// # Errors
    ///
    /// When there's no such session, or it has expired.
    pub async fn from_token(db: &PgPool, token: &str) -> Result<Self> {
        let hash = token_hash(token);
        let found: Option<(Uuid, AccountId)> =
            sqlx::query_as("select id, account_id from sessions where token_hash = $1 and expires_at > now()")
                .bind(&hash[..])
                .fetch_optional(db)
                .await?;
        let (session, account) =
            found.ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again."))?;
        // Once an hour is enough to show when a device was last used, and spares a write each call.
        sqlx::query("update sessions set last_used_at = now() where id = $1 and last_used_at < now() - interval '1 hour'")
            .bind(session)
            .execute(db)
            .await?;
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
        Self::find(&app.db, signed_in, workspace).await
    }
}

impl Actor {
    /// Who an account is in a workspace.
    ///
    /// # Errors
    ///
    /// When it isn't an active member there, whether or not the workspace exists.
    pub async fn find(db: &PgPool, signed_in: SignedIn, workspace: WorkspaceId) -> Result<Self> {
        let found: Option<(MemberId, Role)> =
            sqlx::query_as("select id, role from members where workspace_id = $1 and account_id = $2 and deactivated_at is null")
                .bind(workspace)
                .bind(signed_in.account)
                .fetch_optional(db)
                .await?;
        let (member, role) = found.ok_or_else(|| ApiError::forbidden("You aren't a member of that workspace."))?;
        Ok(Self { workspace, member, role, signed_in })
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

/// Hashes a password to store it, off the async threads since it's slow on purpose.
///
/// # Errors
///
/// When hashing fails, which it shouldn't.
pub async fn hash_password(password: Secret) -> Result<String> {
    let hashed = task::spawn_blocking(move || Argon2::default().hash_password(password.expose().as_bytes()).map(|h| h.to_string())).await;
    Ok(hashed.map_err(anyhow::Error::from)?.map_err(|e| anyhow!("couldn't hash a password: {e}"))?)
}

/// Whether a password is the one that was hashed. With no hash it takes as long and says no, so
/// the time taken doesn't reveal which accounts exist.
///
/// # Errors
///
/// When the check can't run, which it always should.
pub async fn check_password(password: Secret, hash: Option<String>) -> Result<bool> {
    /// The hash of a password nobody has, made with the settings used above.
    const NOBODY: &str = "$argon2id$v=19$m=19456,t=2,p=1$cml2ZXQtbm9ib2R5LXNhbHQ$qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqo";
    let checked = task::spawn_blocking(move || {
        let known = hash.is_some();
        let hash = hash.as_deref().unwrap_or(NOBODY);
        let matches =
            PasswordHash::new(hash).is_ok_and(|hash| Argon2::default().verify_password(password.expose().as_bytes(), &hash).is_ok());
        known && matches
    });
    Ok(checked.await.map_err(anyhow::Error::from)?)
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
}
