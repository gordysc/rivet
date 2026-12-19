//! Signing up, in and out, email verification, password resets, two-factor sign-in, and sessions.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use rivet_core::account::{
    Account, ChangePassword, ConfirmTwoFactor, DisableTwoFactor, EndOtherSessions, EndSession, MIN_PASSWORD, Me, MeOutput, RecoveryCodes,
    RequestEmailVerification, RequestPasswordReset, ResetPassword, Secret, Session, SessionInfo, Sessions, SessionsOutput, SignIn,
    SignInOutput, SignOut, SignUp, StartTwoFactor, TwoFactorSetup, VerifyEmail, VerifyTwoFactor,
};
use rivet_core::{AccountId, ApiError, Empty, ErrorCode, SessionId};
use sqlx::{PgConnection, PgExecutor};
use uuid::Uuid;

use crate::app::AuthTiming;
use crate::auth::{SignedIn, check_password, hash_password, new_token, token_hash};
use crate::bus::Notice;
use crate::error::is_duplicate;
use crate::limits::{self, Bucket};
use crate::rpc::{Anyone, Rpc};
use crate::sso::{self, PasswordAction};
use crate::{App, Result, mail, totp, workspaces};

/// The methods of [`rivet_core::account`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(sign_up)
        .on(sign_in)
        .on(sign_out)
        .on(me)
        .on(request_email_verification)
        .on(verify_email)
        .on(request_password_reset)
        .on(reset_password)
        .on(start_two_factor)
        .on(confirm_two_factor)
        .on(verify_two_factor)
        .on(disable_two_factor)
        .on(sessions)
        .on(end_session)
        .on(end_other_sessions)
        .on(change_password)
}

/// An account row projected to the public [`Account`] fields.
#[derive(Debug, sqlx::FromRow)]
struct AccountRow {
    /// Account ID.
    id: AccountId,
    /// Lowercase email address.
    email: String,
    /// Full name.
    name: String,
    /// Whether `email_verified_at` is set.
    email_verified: bool,
    /// Whether `totp_secret` is set.
    totp_enabled: bool,
    /// Account creation timestamp from Postgres.
    created_at: jiff_sqlx::Timestamp,
}

impl From<AccountRow> for Account {
    fn from(row: AccountRow) -> Self {
        Self {
            id: row.id,
            email: row.email,
            name: row.name,
            email_verified: row.email_verified,
            totp_enabled: row.totp_enabled,
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// An account row locked during sign-in to confirm credentials did not change while hashing.
#[derive(sqlx::FromRow)]
struct LockedSignInAccount {
    /// Public account fields used if a session is created directly.
    #[sqlx(flatten)]
    account: AccountRow,
    /// Current PHC password hash, compared against the hash that Argon2 just verified.
    password_hash: Option<String>,
}

/// One active session row for `accounts.sessions`.
#[derive(Debug, sqlx::FromRow)]
struct SessionRow {
    /// Session ID.
    id: SessionId,
    /// Client `User-Agent` recorded at sign-in.
    user_agent: String,
    /// When the session was created.
    created_at: jiff_sqlx::Timestamp,
    /// Approximate last-seen timestamp, updated at most once per touch interval.
    last_used_at: jiff_sqlx::Timestamp,
}

/// Active email verification or password reset code locked for verification.
#[derive(Debug, sqlx::FromRow)]
struct CodeRow {
    /// Code row ID.
    id: Uuid,
    /// Email address the code was issued for.
    email: String,
    /// SHA-256 hash of the normalised code.
    code_hash: Vec<u8>,
    /// Failed guesses recorded so far.
    attempts: i32,
    /// Maximum wrong guesses allowed before the code is closed.
    max_attempts: i32,
    /// When the code stops working.
    expires_at: jiff_sqlx::Timestamp,
}

/// Pending two-factor sign-in challenge locked during `accounts.verifyTwoFactor`.
#[derive(Debug, sqlx::FromRow)]
struct ChallengeRow {
    /// Challenge row ID.
    id: Uuid,
    /// Account that passed the password step.
    account_id: AccountId,
    /// Failed code guesses so far.
    attempts: i32,
    /// Maximum wrong guesses allowed before the challenge closes.
    max_attempts: i32,
    /// When the challenge expires.
    expires_at: jiff_sqlx::Timestamp,
    /// Set once consumed or exhausted.
    used_at: Option<jiff_sqlx::Timestamp>,
}

/// Account fields locked while verifying a second-factor code.
#[derive(sqlx::FromRow)]
struct TwoFactorAccount {
    /// Lowercase email, used as the TOTP account label.
    email: String,
    /// Current PHC password hash (re-checked when a password was verified before the transaction).
    password_hash: Option<String>,
    /// Encrypted TOTP secret when two-factor is enabled.
    totp_secret: Option<Vec<u8>>,
    /// Highest 30-second TOTP step accepted so far.
    totp_last_step: Option<i64>,
}

/// Account fields locked while confirming a pending two-factor setup.
#[derive(sqlx::FromRow)]
struct PendingTwoFactorRow {
    /// Lowercase email, used as the TOTP account label.
    email: String,
    /// Current PHC password hash, re-checked against what Argon2 verified before the transaction.
    password_hash: Option<String>,
    /// Already-enabled secret, if another request confirmed setup concurrently.
    totp_secret: Option<Vec<u8>>,
    /// Encrypted pending secret waiting for confirmation.
    totp_pending_secret: Option<Vec<u8>>,
    /// Expiry of the pending setup.
    totp_pending_expires_at: Option<jiff_sqlx::Timestamp>,
}

/// Creates a new account, opens its first session, and emails a verification code after commit.
async fn sign_up(app: App, caller: Anyone, req: SignUp) -> Result<Session> {
    app.limits.check(Bucket::SignUpIp, &limits::ip_key(caller.ip)).await?;
    let email = tidy_email(&req.email)?;
    let name = req.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::invalid("Enter your name, in up to 100 characters.").into());
    }
    check_strength(&req.password)?;
    {
        let mut conn = app.db.acquire().await?;
        sso::require_password_allowed(&app, &mut conn, &email, None, PasswordAction::SignUp).await?;
    }

    // Hash before opening a transaction so Argon2 never holds a database connection.
    let hash = hash_password(req.password).await?;
    let now = app.now();
    let (verify_code, verify_hash) = totp::new_email_code();

    let mut tx = app.db.begin().await?;
    // Tier 1 before Tier 3/4: serialize against concurrent `sso.setProvider(required = true)`.
    sso::lock_domain_shared(&mut tx, &email).await?;
    sso::require_password_allowed(&app, &mut tx, &email, None, PasswordAction::SignUp).await?;
    let added = sqlx::query_as::<_, AccountRow>(
        "insert into accounts (id, email, name, password_hash, created_at) values ($1, $2, $3, $4, $5)
         returning id, email::text as email, name, email_verified_at is not null as email_verified,
                   totp_secret is not null as totp_enabled, created_at",
    )
    .bind(AccountId::new())
    .bind(&email)
    .bind(&name)
    .bind(hash)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_one(&mut *tx)
    .await;
    // `AccountRow` converts via `From`; `?` converts `sqlx::Error` via `From<sqlx::Error> for Error`.
    let account: Account = match added {
        Ok(row) => row.into(),
        Err(error) if is_duplicate(&error, "accounts_email_key") => {
            return Err(ApiError::conflict("There's already an account with that email. Sign in instead.").into());
        }
        Err(error) => return Err(error.into()),
    };
    let session = insert_session(&mut *tx, account.clone(), &caller.user_agent, now, app.timing.session_ttl).await?;
    issue_code(&mut tx, account.id, "verify_email", &account.email, &verify_hash, now, app.timing).await?;
    tx.commit().await?;

    let minutes = app.timing.code_ttl.as_secs().div_ceil(60).max(1);
    app.mailer.send_later(mail::email_verification(&account.email, &account.name, verify_code.expose(), minutes));
    Ok(session)
}

/// Checks a password and opens either a session or a short-lived two-factor challenge.
async fn sign_in(app: App, caller: Anyone, req: SignIn) -> Result<SignInOutput> {
    let email = req.email.trim().to_lowercase();
    app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await?;
    app.limits.check(Bucket::SignInAccount, &email).await?;

    let found: Option<(AccountId, Option<String>, bool)> =
        sqlx::query_as("select id, password_hash, totp_secret is not null from accounts where email = $1::citext")
            .bind(&email)
            .fetch_optional(&app.db)
            .await?;
    let (id, hash, has_totp) = match found {
        Some((id, hash, has_totp)) => (Some(id), hash, has_totp),
        None => (None, None, false),
    };
    {
        let mut conn = app.db.acquire().await?;
        sso::require_password_allowed(&app, &mut conn, &email, id, PasswordAction::SignIn).await?;
    }
    // Clone the hash before moving it into the blocking Argon2 task so we can verify it did not
    // change while hashing ran.
    let expected_hash = hash.clone();
    let matches = check_password(req.password, hash).await?;
    // `let ... else` binds the verified values or returns early with the same error for both
    // unknown emails and wrong passwords.
    let (Some(id), Some(expected_hash)) = (id.filter(|_| matches), expected_hash) else {
        return Err(bad_credentials().into());
    };

    // Lock the email domain (Tier 1) before the account row (Tier 3) so a concurrent
    // `sso.setProvider(required = true)` cannot delete sessions before we insert one, and a
    // password reset, password change, or two-factor toggle during Argon2 invalidates this sign-in.
    let now = app.now();
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &email).await?;
    let locked: Option<LockedSignInAccount> = sqlx::query_as(
        "select id, email::text as email, name, email_verified_at is not null as email_verified,
                totp_secret is not null as totp_enabled, created_at, password_hash
           from accounts where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(locked) = locked else {
        return Err(bad_credentials().into());
    };
    if locked.password_hash.as_deref() != Some(expected_hash.as_str()) || locked.account.totp_enabled != has_totp {
        return Err(bad_credentials().into());
    }
    // Re-check SSO enforcement inside the transaction in case `required` turned on during Argon2.
    sso::require_password_allowed(&app, &mut tx, &locked.account.email, Some(id), PasswordAction::SignIn).await?;

    if locked.account.totp_enabled {
        let challenge = new_token("rvc");
        let expires_at = add_duration(now, app.timing.challenge_ttl);
        sqlx::query(
            "insert into two_factor_challenges (id, account_id, token_hash, max_attempts, expires_at, created_at)
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(&token_hash(challenge.expose())[..])
        .bind(app.timing.challenge_max_attempts)
        .bind(jiff_sqlx::Timestamp::from(expires_at))
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(SignInOutput::TwoFactor { challenge });
    }

    let session = insert_session(&mut *tx, locked.account.into(), &caller.user_agent, now, app.timing.session_ttl).await?;
    tx.commit().await?;
    Ok(SignInOutput::SignedIn { session })
}

/// Deletes the caller's current session and tells every server to close its gateways.
async fn sign_out(app: App, caller: SignedIn, _: SignOut) -> Result<Empty> {
    sqlx::query("delete from sessions where id = $1").bind(caller.session).execute(&app.db).await?;
    app.bus.publish(Notice::SessionsEnded { sessions: vec![caller.session] }).await;
    Ok(Empty {})
}

/// Returns the caller's account and the workspaces they belong to.
async fn me(app: App, caller: SignedIn, _: Me) -> Result<MeOutput> {
    let account = fetch_account(&app.db, caller.account).await?;
    let workspaces = workspaces::entries(&app.db, caller.account, app.now()).await?;
    Ok(MeOutput { account, workspaces })
}

/// Issues a fresh verification code for an unverified account and emails it after commit.
async fn request_email_verification(app: App, caller: SignedIn, _: RequestEmailVerification) -> Result<Empty> {
    app.limits.check(Bucket::MailAccount, &caller.account.to_string()).await?;
    let (code, hash) = totp::new_email_code();
    let now = app.now();
    let mut tx = app.db.begin().await?;
    // Two requests at once take turns here, so the second ends the code that the first one made.
    lock_account(&mut tx, caller.account).await?;
    let account = fetch_account(&mut *tx, caller.account).await?;
    if account.email_verified {
        return Ok(Empty {});
    }
    issue_code(&mut tx, account.id, "verify_email", &account.email, &hash, now, app.timing).await?;
    tx.commit().await?;

    let minutes = app.timing.code_ttl.as_secs().div_ceil(60).max(1);
    app.mailer.send_later(mail::email_verification(&account.email, &account.name, code.expose(), minutes));
    Ok(Empty {})
}

/// Consumes a single-use verification code and marks the caller's email address verified.
async fn verify_email(app: App, caller: SignedIn, req: VerifyEmail) -> Result<Account> {
    app.limits.check(Bucket::CodeVerify, &caller.account.to_string()).await?;
    let candidate = totp::hash_code(req.code.expose());
    let now = app.now();

    let mut tx = app.db.begin().await?;
    lock_account(&mut tx, caller.account).await?;
    let matched = check_email_code(&mut tx, caller.account, "verify_email", &candidate, now).await?;
    let Some((code_id, code_email)) = matched else {
        // Commit so the incremented attempt count persists even though we return an error.
        tx.commit().await?;
        return Err(invalid_code().into());
    };

    sqlx::query("update account_codes set used_at = $2 where id = $1")
        .bind(code_id)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *tx)
        .await?;
    sqlx::query("update accounts set email_verified_at = coalesce(email_verified_at, $2) where id = $1 and email = $3::citext")
        .bind(caller.account)
        .bind(jiff_sqlx::Timestamp::from(now))
        .bind(&code_email)
        .execute(&mut *tx)
        .await?;
    let account = fetch_account(&mut *tx, caller.account).await?;
    tx.commit().await?;
    Ok(account)
}

/// Issues a single-use password reset code if an account has `req.email`, answering identically either way.
async fn request_password_reset(app: App, caller: Anyone, req: RequestPasswordReset) -> Result<Empty> {
    let email = tidy_email(&req.email)?;
    app.limits.check(Bucket::MailIp, &limits::ip_key(caller.ip)).await?;
    app.limits.check(Bucket::MailAccount, &email).await?;

    // Always generate a code and commit a transaction, and send mail only after commit, so known
    // and unknown addresses take about the same time and answer the same.
    let (code, hash) = totp::new_email_code();
    let now = app.now();
    let mut tx = app.db.begin().await?;
    // Lock the domain (Tier 1) before the account (Tier 3) and its codes (Tier 4).
    sso::lock_domain_shared(&mut tx, &email).await?;
    let found: Option<(AccountId, String)> =
        sqlx::query_as("select id, name from accounts where email = $1::citext for update").bind(&email).fetch_optional(&mut *tx).await?;
    sso::require_password_allowed(&app, &mut tx, &email, found.as_ref().map(|(id, _)| *id), PasswordAction::PasswordReset).await?;
    let outgoing = if let Some((account_id, name)) = found {
        issue_code(&mut tx, account_id, "reset_password", &email, &hash, now, app.timing).await?;
        let minutes = app.timing.code_ttl.as_secs().div_ceil(60).max(1);
        Some(mail::password_reset(&email, &name, code.expose(), minutes))
    } else {
        None
    };
    tx.commit().await?;

    if let Some(mail) = outgoing {
        app.mailer.send_later(mail);
    }
    Ok(Empty {})
}

/// Replaces a password using a reset code, closes all reset codes and challenges, and ends every session.
async fn reset_password(app: App, caller: Anyone, req: ResetPassword) -> Result<Empty> {
    let email = tidy_email(&req.email)?;
    check_strength(&req.password)?;
    app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await?;
    app.limits.check(Bucket::CodeVerify, &email).await?;

    let candidate = totp::hash_code(req.code.expose());
    let now = app.now();

    // Check the code in a short transaction first so invalid attempts never trigger Argon2 and
    // failed attempts are counted atomically.
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &email).await?;
    let account_id: Option<AccountId> =
        sqlx::query_scalar("select id from accounts where email = $1::citext").bind(&email).fetch_optional(&mut *tx).await?;
    sso::require_password_allowed(&app, &mut tx, &email, account_id, PasswordAction::PasswordReset).await?;
    let matched = match account_id {
        Some(id) => check_email_code(&mut tx, id, "reset_password", &candidate, now).await?.map(|(code_id, _)| (id, code_id)),
        None => None,
    };
    tx.commit().await?;
    let Some((account_id, code_id)) = matched else {
        return Err(invalid_code().into());
    };

    // Hash outside any transaction so slow work never holds a database connection or lock.
    let password_hash = hash_password(req.password).await?;
    let finish = app.now();
    let finish_sql = jiff_sqlx::Timestamp::from(finish);
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &email).await?;
    lock_account(&mut tx, account_id).await?;
    sso::require_password_allowed(&app, &mut tx, &email, Some(account_id), PasswordAction::PasswordReset).await?;
    let consumed: Option<Uuid> = sqlx::query_scalar(
        "update account_codes set used_at = $2
          where id = $1 and used_at is null and expires_at > $2 and attempts < max_attempts
         returning id",
    )
    .bind(code_id)
    .bind(finish_sql)
    .fetch_optional(&mut *tx)
    .await?;
    if consumed.is_none() {
        return Err(invalid_code().into());
    }
    // End every other unused reset code for this account so no leftover code stays valid.
    sqlx::query("update account_codes set used_at = $2 where account_id = $1 and purpose = 'reset_password' and used_at is null")
        .bind(account_id)
        .bind(finish_sql)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update accounts set password_hash = $1 where id = $2").bind(password_hash).bind(account_id).execute(&mut *tx).await?;
    let ended: Vec<SessionId> =
        sqlx::query_scalar("delete from sessions where account_id = $1 returning id").bind(account_id).fetch_all(&mut *tx).await?;
    sqlx::query("delete from two_factor_challenges where account_id = $1").bind(account_id).execute(&mut *tx).await?;
    tx.commit().await?;

    if !ended.is_empty() {
        app.bus.publish(Notice::SessionsEnded { sessions: ended }).await;
    }
    Ok(Empty {})
}

/// Generates and stores an encrypted pending TOTP secret and returns the setup details.
async fn start_two_factor(app: App, caller: SignedIn, _: StartTwoFactor) -> Result<TwoFactorSetup> {
    let key = require_secret_key(&app)?;
    let account = fetch_account(&app.db, caller.account).await?;
    if account.totp_enabled {
        return Err(ApiError::conflict("Two-factor sign-in is already turned on.").into());
    }

    let raw = totp::new_secret();
    let config = totp::build(&raw, &account.email)?;
    let (secret, otpauth_url) = totp::setup_details(&config)?;
    let encrypted = key.encrypt_totp(caller.account, &raw)?;
    let expires_at = add_duration(app.now(), app.timing.totp_setup_ttl);

    let updated = sqlx::query(
        "update accounts set totp_pending_secret = $2, totp_pending_expires_at = $3
          where id = $1 and totp_secret is null",
    )
    .bind(caller.account)
    .bind(encrypted)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .execute(&app.db)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::conflict("Two-factor sign-in is already turned on.").into());
    }
    Ok(TwoFactorSetup { secret, otpauth_url })
}

/// Activates two-factor sign-in after verifying the account's password and a live TOTP code.
async fn confirm_two_factor(app: App, caller: SignedIn, req: ConfirmTwoFactor) -> Result<RecoveryCodes> {
    let key = require_secret_key(&app)?;
    app.limits.check(Bucket::SignInAccount, &caller.account.to_string()).await?;

    let current: (String, Option<String>, bool) =
        sqlx::query_as("select email::text, password_hash, totp_secret is not null from accounts where id = $1")
            .bind(caller.account)
            .fetch_one(&app.db)
            .await?;
    if current.2 {
        return Err(ApiError::conflict("Two-factor sign-in is already turned on.").into());
    }
    let expected_hash = current.1.clone();
    if !check_password(req.password, current.1).await? {
        // Signed-in caller: use `Invalid` so clients don't treat this as an ended session.
        return Err(ApiError::invalid("That password isn't right.").into());
    }
    let Some(expected_hash) = expected_hash else {
        return Err(ApiError::invalid("That password isn't right.").into());
    };

    let now = app.now();
    let generated = totp::new_recovery_codes();
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &current.0).await?;
    let row: PendingTwoFactorRow = sqlx::query_as(
        "select email::text as email, password_hash, totp_secret, totp_pending_secret, totp_pending_expires_at
           from accounts where id = $1 for update",
    )
    .bind(caller.account)
    .fetch_one(&mut *tx)
    .await?;
    sso::require_password_allowed(&app, &mut tx, &row.email, Some(caller.account), PasswordAction::SignIn).await?;
    if row.password_hash.as_deref() != Some(expected_hash.as_str()) {
        return Err(ApiError::invalid("That password isn't right.").into());
    }
    if row.totp_secret.is_some() {
        return Err(ApiError::conflict("Two-factor sign-in is already turned on.").into());
    }
    let (Some(pending), Some(expires_at)) = (row.totp_pending_secret, row.totp_pending_expires_at) else {
        return Err(ApiError::invalid("Start two-factor setup before confirming it.").into());
    };
    if expires_at.to_jiff() <= now {
        return Err(ApiError::invalid("That two-factor setup has expired. Start again.").into());
    }

    let raw = key.decrypt_totp(caller.account, &pending)?;
    let config = totp::build(&raw, &row.email)?;
    let Some(step) = totp::verify_code(&config, req.code.expose(), now, None) else {
        return Err(ApiError::invalid("That code didn't match. Check your authenticator app and try again.").into());
    };

    sqlx::query(
        "update accounts
            set totp_secret = $2, totp_last_step = $3, totp_pending_secret = null, totp_pending_expires_at = null
          where id = $1",
    )
    .bind(caller.account)
    .bind(pending)
    .bind(step)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from recovery_codes where account_id = $1").bind(caller.account).execute(&mut *tx).await?;
    let mut codes = Vec::with_capacity(generated.len());
    let now_sql = jiff_sqlx::Timestamp::from(now);
    for (code, hash) in generated {
        sqlx::query("insert into recovery_codes (id, account_id, code_hash, created_at) values ($1, $2, $3, $4)")
            .bind(Uuid::now_v7())
            .bind(caller.account)
            .bind(&hash[..])
            .bind(now_sql)
            .execute(&mut *tx)
            .await?;
        codes.push(code);
    }
    tx.commit().await?;
    Ok(RecoveryCodes { codes })
}

/// Finishes sign-in by checking a TOTP or recovery code against a short-lived challenge.
async fn verify_two_factor(app: App, caller: Anyone, req: VerifyTwoFactor) -> Result<Session> {
    app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await?;
    let hash = token_hash(req.challenge.expose());
    let now = app.now();
    // Closure captures nothing; keeps the repeated error wording in one place.
    let expired = || ApiError::new(ErrorCode::Unauthenticated, "That sign-in has expired. Sign in again.");

    let looked_up: Option<(AccountId, String)> = sqlx::query_as(
        "select c.account_id, a.email::text
           from two_factor_challenges c
           join accounts a on a.id = c.account_id
          where c.token_hash = $1 and c.used_at is null and c.expires_at > $2 and c.attempts < c.max_attempts",
    )
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(&app.db)
    .await?;
    let Some((account_id, email)) = looked_up else {
        return Err(expired().into());
    };
    app.limits.check(Bucket::SignInAccount, &account_id.to_string()).await?;

    let mut tx = app.db.begin().await?;
    // Global lock order: domain (Tier 1) -> account (Tier 3) -> challenge (Tier 4).
    sso::lock_domain_shared(&mut tx, &email).await?;
    let account_row: Option<TwoFactorAccount> =
        sqlx::query_as("select email::text as email, password_hash, totp_secret, totp_last_step from accounts where id = $1 for update")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(account_row) = account_row else {
        return Err(expired().into());
    };
    sso::require_password_allowed(&app, &mut tx, &account_row.email, Some(account_id), PasswordAction::SignIn).await?;
    let challenge: Option<ChallengeRow> = sqlx::query_as(
        "select id, account_id, attempts, max_attempts, expires_at, used_at
           from two_factor_challenges where token_hash = $1 and account_id = $2 for update",
    )
    .bind(&hash[..])
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(challenge) = challenge else {
        return Err(expired().into());
    };
    if challenge.used_at.is_some() || challenge.expires_at.to_jiff() <= now || challenge.attempts >= challenge.max_attempts {
        return Err(expired().into());
    }

    let verified = verify_second_factor(&mut tx, &app, challenge.account_id, &account_row, &req.code, now).await?;
    if !verified {
        let next = challenge.attempts + 1;
        let used_at = (next >= challenge.max_attempts).then_some(jiff_sqlx::Timestamp::from(now));
        sqlx::query("update two_factor_challenges set attempts = $2, used_at = coalesce(used_at, $3) where id = $1")
            .bind(challenge.id)
            .bind(next)
            .bind(used_at)
            .execute(&mut *tx)
            .await?;
        // Commit the attempt increment even on failure so wrong guesses cannot be replayed by rollback.
        tx.commit().await?;
        // Two error codes, so a client knows whether to ask for another code or for the password.
        return Err(if next >= challenge.max_attempts {
            ApiError::new(ErrorCode::Unauthenticated, "Too many wrong codes. Sign in again.").into()
        } else {
            ApiError::invalid("That code didn't match. Try again.").into()
        });
    }

    sqlx::query("update two_factor_challenges set used_at = $2 where id = $1")
        .bind(challenge.id)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *tx)
        .await?;
    let account = fetch_account(&mut *tx, challenge.account_id).await?;
    let session = insert_session(&mut *tx, account, &caller.user_agent, now, app.timing.session_ttl).await?;
    tx.commit().await?;
    Ok(session)
}

/// Turns off two-factor sign-in after checking the account's password and a TOTP or recovery code.
async fn disable_two_factor(app: App, caller: SignedIn, req: DisableTwoFactor) -> Result<Empty> {
    app.limits.check(Bucket::SignInAccount, &caller.account.to_string()).await?;
    let current: (String, Option<String>, bool) =
        sqlx::query_as("select email::text, password_hash, totp_secret is not null from accounts where id = $1")
            .bind(caller.account)
            .fetch_one(&app.db)
            .await?;
    if !current.2 {
        return Err(ApiError::invalid("Two-factor sign-in isn't turned on.").into());
    }
    let expected_hash = current.1.clone();
    if !check_password(req.password, current.1).await? {
        return Err(ApiError::invalid("That password isn't right.").into());
    }
    let Some(expected_hash) = expected_hash else {
        return Err(ApiError::invalid("That password isn't right.").into());
    };

    let now = app.now();
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &current.0).await?;
    let row: TwoFactorAccount =
        sqlx::query_as("select email::text as email, password_hash, totp_secret, totp_last_step from accounts where id = $1 for update")
            .bind(caller.account)
            .fetch_one(&mut *tx)
            .await?;
    if row.password_hash.as_deref() != Some(expected_hash.as_str()) {
        return Err(ApiError::invalid("That password isn't right.").into());
    }
    if row.totp_secret.is_none() {
        return Err(ApiError::invalid("Two-factor sign-in isn't turned on.").into());
    }
    let verified = verify_second_factor(&mut tx, &app, caller.account, &row, &req.code, now).await?;
    if !verified {
        return Err(ApiError::invalid("That code didn't match.").into());
    }

    sqlx::query(
        "update accounts
            set totp_secret = null, totp_last_step = null, totp_pending_secret = null, totp_pending_expires_at = null
          where id = $1",
    )
    .bind(caller.account)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from recovery_codes where account_id = $1").bind(caller.account).execute(&mut *tx).await?;
    sqlx::query("delete from two_factor_challenges where account_id = $1").bind(caller.account).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Empty {})
}

/// Lists all unexpired sessions on the caller's account, most recently seen first.
async fn sessions(app: App, caller: SignedIn, _: Sessions) -> Result<SessionsOutput> {
    let rows: Vec<SessionRow> = sqlx::query_as(
        "select id, user_agent, created_at, last_used_at from sessions
          where account_id = $1 and expires_at > $2
          order by last_used_at desc, created_at desc",
    )
    .bind(caller.account)
    .bind(jiff_sqlx::Timestamp::from(app.now()))
    .fetch_all(&app.db)
    .await?;
    let sessions = rows
        .into_iter()
        .map(|row| SessionInfo {
            id: row.id,
            device: row.user_agent,
            created_at: row.created_at.to_jiff(),
            last_seen_at: row.last_used_at.to_jiff(),
            current: row.id == caller.session,
        })
        .collect();
    Ok(SessionsOutput { sessions })
}

/// Ends one session belonging to the caller and closes its open gateways across all servers.
async fn end_session(app: App, caller: SignedIn, req: EndSession) -> Result<Empty> {
    let deleted = sqlx::query("delete from sessions where id = $1 and account_id = $2")
        .bind(req.session)
        .bind(caller.account)
        .execute(&app.db)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("That session doesn't exist.").into());
    }
    app.bus.publish(Notice::SessionsEnded { sessions: vec![req.session] }).await;
    Ok(Empty {})
}

/// Ends every session on the caller's account except the current one and closes their gateways.
async fn end_other_sessions(app: App, caller: SignedIn, _: EndOtherSessions) -> Result<Empty> {
    let ended: Vec<SessionId> = sqlx::query_scalar("delete from sessions where account_id = $1 and id <> $2 returning id")
        .bind(caller.account)
        .bind(caller.session)
        .fetch_all(&app.db)
        .await?;
    if !ended.is_empty() {
        app.bus.publish(Notice::SessionsEnded { sessions: ended }).await;
    }
    Ok(Empty {})
}

/// Changes the caller's password, ends every other session, and closes open challenges and reset codes.
async fn change_password(app: App, caller: SignedIn, req: ChangePassword) -> Result<Empty> {
    app.limits.check(Bucket::SignInAccount, &caller.account.to_string()).await?;
    check_strength(&req.new_password)?;

    let (current_email, current_hash): (String, Option<String>) =
        sqlx::query_as("select email::text, password_hash from accounts where id = $1").bind(caller.account).fetch_one(&app.db).await?;
    let expected_hash = current_hash.clone();
    if !check_password(req.current_password, current_hash).await? {
        return Err(ApiError::invalid("Your current password isn't right.").into());
    }
    let Some(expected_hash) = expected_hash else {
        return Err(ApiError::invalid("Your current password isn't right.").into());
    };

    let new_hash = hash_password(req.new_password).await?;
    let now_sql = jiff_sqlx::Timestamp::from(app.now());
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &current_email).await?;
    // Lock the account row and re-check the hash so a concurrent reset or password change cannot
    // be overwritten using a password that was already replaced.
    let (latest_email, latest_hash): (String, Option<String>) =
        sqlx::query_as("select email::text, password_hash from accounts where id = $1 for update")
            .bind(caller.account)
            .fetch_one(&mut *tx)
            .await?;
    sso::require_password_allowed(&app, &mut tx, &latest_email, Some(caller.account), PasswordAction::ChangePassword).await?;
    if latest_hash.as_deref() != Some(expected_hash.as_str()) {
        return Err(ApiError::invalid("Your current password isn't right.").into());
    }
    sqlx::query("update accounts set password_hash = $1 where id = $2").bind(new_hash).bind(caller.account).execute(&mut *tx).await?;
    let ended: Vec<SessionId> = sqlx::query_scalar("delete from sessions where account_id = $1 and id <> $2 returning id")
        .bind(caller.account)
        .bind(caller.session)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query("delete from two_factor_challenges where account_id = $1").bind(caller.account).execute(&mut *tx).await?;
    sqlx::query("update account_codes set used_at = $2 where account_id = $1 and purpose = 'reset_password' and used_at is null")
        .bind(caller.account)
        .bind(now_sql)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    if !ended.is_empty() {
        app.bus.publish(Notice::SessionsEnded { sessions: ended }).await;
    }
    Ok(Empty {})
}

/// An account that's known to exist.
///
/// # Errors
///
/// When it doesn't after all.
pub async fn fetch_account(db: impl PgExecutor<'_>, id: AccountId) -> Result<Account> {
    let row: AccountRow = sqlx::query_as(
        "select id, email::text as email, name, email_verified_at is not null as email_verified,
                totp_secret is not null as totp_enabled, created_at
           from accounts where id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(row.into())
}

/// Signs an account in on a device, which stays signed in for the configured session lifetime.
///
/// Serialises against concurrent `sso.setProvider(required = true)` via the domain advisory lock
/// so a password session cannot be created for a covered non-owner once SSO is required.
///
/// # Errors
///
/// When required SSO forbids password sign-in for this account, or when the database fails.
pub async fn start_session(app: &App, account: Account, caller: &Anyone) -> Result<Session> {
    let mut tx = app.db.begin().await?;
    sso::lock_domain_shared(&mut tx, &account.email).await?;
    sso::require_password_allowed(app, &mut tx, &account.email, Some(account.id), PasswordAction::SignIn).await?;
    let session = insert_session(&mut *tx, account, &caller.user_agent, app.now(), app.timing.session_ttl).await?;
    tx.commit().await?;
    Ok(session)
}

/// Inserts a new password-authenticated session row with a freshly generated bearer token.
async fn insert_session(db: impl PgExecutor<'_>, account: Account, user_agent: &str, now: Timestamp, ttl: Duration) -> Result<Session> {
    insert_session_with_method(db, account, user_agent, now, ttl, "password").await
}

/// Inserts a new SSO-authenticated session row with a freshly generated bearer token.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn insert_sso_session(
    db: impl PgExecutor<'_>,
    account: Account,
    user_agent: &str,
    now: Timestamp,
    ttl: Duration,
) -> Result<Session> {
    insert_session_with_method(db, account, user_agent, now, ttl, "sso").await
}

/// Inserts a new session row tagged with `auth_method` (`"password"` or `"sso"`).
async fn insert_session_with_method(
    db: impl PgExecutor<'_>,
    account: Account,
    user_agent: &str,
    now: Timestamp,
    ttl: Duration,
    auth_method: &str,
) -> Result<Session> {
    let token = new_token("rvs");
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let expires_sql = jiff_sqlx::Timestamp::from(add_duration(now, ttl));
    sqlx::query(
        "insert into sessions (id, account_id, token_hash, user_agent, auth_method, created_at, last_used_at, expires_at)
         values ($1, $2, $3, $4, $5, $6, $6, $7)",
    )
    .bind(SessionId::new())
    .bind(account.id)
    .bind(&token_hash(token.expose())[..])
    .bind(user_agent)
    .bind(auth_method)
    .bind(now_sql)
    .bind(expires_sql)
    .execute(db)
    .await?;
    Ok(Session { token, account })
}

/// Locks an account until `tx` ends, so that changes to its password and its codes take turns.
///
/// Follows the global lock order documented on [`crate::sso::domain_lock_key`]: acquire any domain
/// advisory lock first (Tier 1), then the account row (Tier 3), then child tables (Tier 4), then
/// any workspace row via [`Change`](crate::change::Change) (Tier 5).
pub(crate) async fn lock_account(tx: &mut PgConnection, account: AccountId) -> Result<()> {
    sqlx::query("select id from accounts where id = $1 for update").bind(account).execute(&mut *tx).await?;
    Ok(())
}

/// Ends any prior unused code of `purpose` for `account_id` and records the new hashed code.
async fn issue_code(
    tx: &mut PgConnection,
    account_id: AccountId,
    purpose: &str,
    email: &str,
    hash: &[u8; 32],
    now: Timestamp,
    timing: AuthTiming,
) -> Result<()> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let expires_sql = jiff_sqlx::Timestamp::from(add_duration(now, timing.code_ttl));
    sqlx::query("update account_codes set used_at = $3 where account_id = $1 and purpose = $2 and used_at is null")
        .bind(account_id)
        .bind(purpose)
        .bind(now_sql)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into account_codes (id, account_id, purpose, email, code_hash, max_attempts, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(Uuid::now_v7())
    .bind(account_id)
    .bind(purpose)
    .bind(email)
    .bind(&hash[..])
    .bind(timing.code_max_attempts)
    .bind(expires_sql)
    .bind(now_sql)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Checks the newest unused code for `(account_id, purpose)` and counts failed attempts.
///
/// The caller must commit `tx` even when this returns `None` so attempt increments persist.
async fn check_email_code(
    tx: &mut PgConnection,
    account_id: AccountId,
    purpose: &str,
    candidate: &[u8; 32],
    now: Timestamp,
) -> Result<Option<(Uuid, String)>> {
    let row: Option<CodeRow> = sqlx::query_as(
        "select id, email::text as email, code_hash, attempts, max_attempts, expires_at
           from account_codes
          where account_id = $1 and purpose = $2 and used_at is null
          order by created_at desc limit 1 for update",
    )
    .bind(account_id)
    .bind(purpose)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    if row.expires_at.to_jiff() <= now || row.attempts >= row.max_attempts {
        return Ok(None);
    }
    if totp::hashes_match(&row.code_hash, candidate) {
        return Ok(Some((row.id, row.email)));
    }
    let next = row.attempts + 1;
    let used_at = (next >= row.max_attempts).then_some(jiff_sqlx::Timestamp::from(now));
    sqlx::query("update account_codes set attempts = $2, used_at = coalesce(used_at, $3) where id = $1")
        .bind(row.id)
        .bind(next)
        .bind(used_at)
        .execute(&mut *tx)
        .await?;
    Ok(None)
}

/// Verifies either an unused RFC 6238 TOTP code or a single-use recovery code.
///
/// Expects the caller to hold a `FOR UPDATE` lock on the account row inside `tx`.
async fn verify_second_factor(
    tx: &mut PgConnection,
    app: &App,
    account_id: AccountId,
    account: &TwoFactorAccount,
    submitted: &Secret,
    now: Timestamp,
) -> Result<bool> {
    if totp::is_totp_code(submitted.expose())
        && let Some(blob) = account.totp_secret.as_deref()
    {
        if let Some(key) = &app.secret_key {
            let raw = key.decrypt_totp(account_id, blob)?;
            let config = totp::build(&raw, &account.email)?;
            if let Some(step) = totp::verify_code(&config, submitted.expose(), now, account.totp_last_step) {
                let updated = sqlx::query(
                    "update accounts set totp_last_step = $2
                      where id = $1 and (totp_last_step is null or totp_last_step < $2)",
                )
                .bind(account_id)
                .bind(step)
                .execute(&mut *tx)
                .await?;
                if updated.rows_affected() == 1 {
                    return Ok(true);
                }
            }
        } else {
            tracing::error!(%account_id, "RIVET_SECRET_KEY is not set; cannot check TOTP codes");
        }
    }

    let hash = totp::hash_code(submitted.expose());
    let consumed: Option<Uuid> = sqlx::query_scalar(
        "update recovery_codes set used_at = $3
          where account_id = $1 and code_hash = $2 and used_at is null
         returning id",
    )
    .bind(account_id)
    .bind(&hash[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(&mut *tx)
    .await?;
    Ok(consumed.is_some())
}

/// Returns the configured encryption key, or a clear error telling the admin what to set.
fn require_secret_key(app: &App) -> Result<&totp::SecretKey> {
    app.secret_key.as_ref().ok_or_else(|| {
        ApiError::forbidden("Two-factor sign-in isn't enabled on this server. Ask an administrator to set RIVET_SECRET_KEY.").into()
    })
}

/// Generic credential failure used whenever sign-in should not reveal which field was wrong.
fn bad_credentials() -> ApiError {
    ApiError::new(ErrorCode::Unauthenticated, "That email and password don't match.")
}

/// Generic code failure used for missing, wrong, expired, or exhausted email and reset codes.
fn invalid_code() -> ApiError {
    ApiError::invalid("That code isn't valid or has expired.")
}

/// Adds `duration` to `now`, clamping rather than panicking on out-of-range durations.
fn add_duration(now: Timestamp, duration: Duration) -> Timestamp {
    let span = SignedDuration::try_from(duration).unwrap_or(SignedDuration::from_secs(60));
    now.checked_add(span).unwrap_or(now)
}

/// Trims, lowercases, and performs a basic syntax check on an email address.
pub(crate) fn tidy_email(email: &str) -> Result<String> {
    let email = email.trim().to_lowercase();
    // Only sending mail to it can say more than this.
    let plausible = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.contains('@'));
    if plausible { Ok(email) } else { Err(ApiError::invalid("Enter an email address, such as ada@example.com.").into()) }
}

/// Checks password length bounds (minimum strength and maximum hashing cost).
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
