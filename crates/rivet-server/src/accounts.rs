//! Signing up, in and out.

#![allow(clippy::missing_docs_in_private_items, reason = "not documented in full yet: #44")]

use rivet_core::account::{Account, MIN_PASSWORD, Me, MeOutput, Secret, Session, SignIn, SignOut, SignUp};
use rivet_core::{AccountId, ApiError, Empty, ErrorCode};
use sqlx::{PgExecutor, PgPool};
use uuid::Uuid;

use crate::auth::{SignedIn, check_password, hash_password, new_token, token_hash};
use crate::error::is_duplicate;
use crate::rpc::{Anyone, Rpc};
use crate::{App, Result, workspaces};

/// The methods of [`rivet_core::account`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(sign_up).on(sign_in).on(sign_out).on(me)
}

/// An account's row.
#[derive(Debug, sqlx::FromRow)]
struct AccountRow {
    id: AccountId,
    email: String,
    name: String,
    created_at: jiff_sqlx::Timestamp,
}

impl From<AccountRow> for Account {
    fn from(row: AccountRow) -> Self {
        Self { id: row.id, email: row.email, name: row.name, created_at: row.created_at.to_jiff() }
    }
}

async fn sign_up(app: App, caller: Anyone, req: SignUp) -> Result<Session> {
    let email = tidy_email(&req.email)?;
    let name = req.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::invalid("Enter your name, in up to 100 characters.").into());
    }
    check_strength(&req.password)?;

    let hash = hash_password(req.password).await?;
    let added = sqlx::query_as::<_, AccountRow>(
        "insert into accounts (id, email, name, password_hash) values ($1, $2, $3, $4)
         returning id, email::text as email, name, created_at",
    )
    .bind(AccountId::new())
    .bind(email)
    .bind(name)
    .bind(hash)
    .fetch_one(&app.db)
    .await;
    let account = match added {
        Ok(row) => row.into(),
        Err(error) if is_duplicate(&error, "accounts_email_key") => {
            return Err(ApiError::conflict("There's already an account with that email. Sign in instead.").into());
        }
        Err(error) => return Err(error.into()),
    };
    start_session(&app.db, account, &caller).await
}

async fn sign_in(app: App, caller: Anyone, req: SignIn) -> Result<Session> {
    let found: Option<(AccountId, Option<String>)> = sqlx::query_as("select id, password_hash from accounts where email = $1::citext")
        .bind(req.email.trim())
        .fetch_optional(&app.db)
        .await?;
    let (id, hash) = found.unzip();
    let matches = check_password(req.password, hash.flatten()).await?;
    let Some(id) = id.filter(|_| matches) else {
        // The same answer for both, so that nobody can find out who has an account.
        return Err(ApiError::new(ErrorCode::Unauthenticated, "That email and password don't match.").into());
    };
    let account = fetch_account(&app.db, id).await?;
    start_session(&app.db, account, &caller).await
}

async fn sign_out(app: App, caller: SignedIn, _: SignOut) -> Result<Empty> {
    sqlx::query("delete from sessions where id = $1").bind(caller.session).execute(&app.db).await?;
    Ok(Empty {})
}

async fn me(app: App, caller: SignedIn, _: Me) -> Result<MeOutput> {
    let account = fetch_account(&app.db, caller.account).await?;
    let workspaces = workspaces::entries(&app.db, caller.account).await?;
    Ok(MeOutput { account, workspaces })
}

/// An account that's known to exist.
///
/// # Errors
///
/// When it doesn't after all.
pub async fn fetch_account(db: impl PgExecutor<'_>, id: AccountId) -> Result<Account> {
    let row: AccountRow =
        sqlx::query_as("select id, email::text as email, name, created_at from accounts where id = $1").bind(id).fetch_one(db).await?;
    Ok(row.into())
}

/// Signs an account in on a device, which stays signed in for 90 days.
///
/// # Errors
///
/// When the database does.
pub async fn start_session(db: &PgPool, account: Account, caller: &Anyone) -> Result<Session> {
    let token = new_token("rvs");
    sqlx::query(
        "insert into sessions (id, account_id, token_hash, user_agent, expires_at) values ($1, $2, $3, $4, now() + interval '90 days')",
    )
    .bind(Uuid::now_v7())
    .bind(account.id)
    .bind(&token_hash(token.expose())[..])
    .bind(&caller.user_agent)
    .execute(db)
    .await?;
    Ok(Session { token, account })
}

fn tidy_email(email: &str) -> Result<String> {
    let email = email.trim().to_lowercase();
    // Only sending mail to it can say more than this.
    let plausible = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.contains('@'));
    if plausible { Ok(email) } else { Err(ApiError::invalid("Enter an email address, such as ada@example.com.").into()) }
}

fn check_strength(password: &Secret) -> Result<()> {
    let length = password.expose().chars().count();
    if length < MIN_PASSWORD {
        return Err(ApiError::invalid(format!("Use at least {MIN_PASSWORD} characters for your password.")).into());
    }
    // Hashing takes time in proportion to length, so there has to be a limit.
    if length > 1000 {
        return Err(ApiError::invalid("Use no more than 1,000 characters for your password.").into());
    }
    Ok(())
}
