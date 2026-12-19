//! Two-factor sign-in with TOTP and single-use recovery codes.

use std::time::Duration;

use rivet_core::ErrorCode;
use rivet_core::account::{
    ConfirmTwoFactor, DisableTwoFactor, Me, RecoveryCodes, Secret, SignIn, SignInOutput, StartTwoFactor, VerifyTwoFactor,
};
use rivet_server::app::{AppOptions, AuthTiming, Clock};
use rivet_server::bus::Bus;
use rivet_server::totp::SecretKey;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, SECRET_KEY, serve, serve_with, wait_for_xact_lock_waiter};

/// Builds a client-side RFC 6238 TOTP generator from a base32 setup secret.
fn totp_for(base32_secret: &str, email: &str) -> totp_rs::Totp {
    let secret = totp_rs::Secret::try_from_base32(base32_secret).unwrap();
    totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret)
        .with_issuer(Some("Rivet"))
        .with_account_name(email)
        .build()
        .unwrap()
}

/// Generates a 6-digit TOTP code at `clock.now() + delta_secs`.
fn code_at(totp: &totp_rs::Totp, clock: &Clock, delta_secs: i64) -> String {
    let unix = u64::try_from(clock.now().as_second() + delta_secs).unwrap();
    totp.generate(unix).to_string()
}

/// Runs start + confirm two-factor setup for `person` and returns the generator, recovery codes,
/// and confirmation code.
async fn enable_two_factor(person: &Person, email: &str, clock: &Clock) -> (totp_rs::Totp, RecoveryCodes, String) {
    let setup = person.call(StartTwoFactor {}).await.unwrap();
    assert!(setup.otpauth_url.expose().starts_with("otpauth://totp/"));
    assert!(setup.otpauth_url.expose().contains("issuer=Rivet"));
    let totp = totp_for(setup.secret.expose(), email);
    let confirm_code = code_at(&totp, clock, 0);
    let recovery = person.call(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(&confirm_code) }).await.unwrap();
    assert_eq!(recovery.codes.len(), 10);
    (totp, recovery, confirm_code)
}

/// Refuses turning on two-factor when `RIVET_SECRET_KEY` is missing and explains what to set.
#[sqlx::test]
async fn two_factor_cannot_be_turned_on_without_secret_key(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let error = ada.call(StartTwoFactor {}).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Forbidden);
    assert!(error.message.contains("RIVET_SECRET_KEY"), "{}", error.message);
}

/// Covers pending setup expiry, confirmation checks, encryption at rest, drift, and replay refusal.
#[sqlx::test]
async fn two_factor_setup_sign_in_drift_and_replay(db: PgPool) {
    let clock = Clock::default();
    let timing = AuthTiming { challenge_ttl: Duration::from_secs(120), totp_setup_ttl: Duration::from_secs(120), ..AuthTiming::default() };
    let options = AppOptions {
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        timing,
        ..AppOptions::default()
    };
    let address = serve_with(db.clone(), Bus::local(), options).await;

    let ada = Person::sign_up(&address, "Ada").await;
    assert!(!ada.call(Me {}).await.unwrap().account.totp_enabled);

    // Pending setup expires if left unconfirmed.
    let expired_setup = ada.call(StartTwoFactor {}).await.unwrap();
    let expired_totp = totp_for(expired_setup.secret.expose(), "ada@example.com");
    clock.advance(Duration::from_secs(121));
    assert_eq!(
        ada.refused(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(code_at(&expired_totp, &clock, 0)) }).await,
        ErrorCode::Invalid
    );

    // Start fresh setup; wrong password or wrong code fails confirmation.
    let setup = ada.call(StartTwoFactor {}).await.unwrap();
    assert!(!ada.call(Me {}).await.unwrap().account.totp_enabled);
    let totp = totp_for(setup.secret.expose(), "ada@example.com");
    let confirm_code = code_at(&totp, &clock, 0);
    assert_eq!(
        ada.refused(ConfirmTwoFactor { password: Secret::new("wrong password here"), code: Secret::new(&confirm_code) }).await,
        ErrorCode::Invalid
    );
    assert_eq!(ada.refused(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new("000000") }).await, ErrorCode::Invalid);

    let recovery = ada.call(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(&confirm_code) }).await.unwrap();
    assert_eq!(recovery.codes.len(), 10);
    assert!(ada.call(Me {}).await.unwrap().account.totp_enabled);
    assert_eq!(ada.refused(StartTwoFactor {}).await, ErrorCode::Conflict);

    // Stored secret is encrypted at rest, not raw bytes or base32 text.
    let stored: Vec<u8> =
        sqlx::query_scalar("select totp_secret from accounts where email = 'ada@example.com'").fetch_one(&db).await.unwrap();
    assert!(!stored.windows(setup.secret.expose().len()).any(|w| w == setup.secret.expose().as_bytes()));

    let stranger = Person::stranger(&address);
    // Wrong password still answers with the generic unauthenticated error, never leaking 2FA.
    let wrong_pw =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new("wrong password here") }).await.unwrap_err();
    let unknown_email = stranger.call(SignIn { email: "nobody@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap_err();
    assert_eq!(wrong_pw, unknown_email);

    // Right password returns a challenge, not a session.
    let SignInOutput::TwoFactor { challenge } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };

    // Replaying the code from confirmation in the same 30-second step is refused.
    assert_eq!(
        stranger.refused(VerifyTwoFactor { challenge: challenge.clone(), code: Secret::new(&confirm_code) }).await,
        ErrorCode::Invalid
    );

    // Moving forward 30 seconds allows the next step's code to finish sign-in.
    clock.advance(Duration::from_secs(30));
    let next_code = code_at(&totp, &clock, 0);
    let signed_in = stranger.call(VerifyTwoFactor { challenge: challenge.clone(), code: Secret::new(&next_code) }).await.unwrap();
    let device = Person { token: Some(signed_in.token), ..Person::stranger(&address) };
    assert!(device.call(Me {}).await.is_ok());

    // The same challenge cannot be reused.
    assert_eq!(stranger.refused(VerifyTwoFactor { challenge, code: Secret::new(&next_code) }).await, ErrorCode::Unauthenticated);

    // Replaying that TOTP code on a new sign-in challenge is refused, while +1 step drift works.
    let SignInOutput::TwoFactor { challenge: replay_challenge } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    assert_eq!(
        stranger.refused(VerifyTwoFactor { challenge: replay_challenge.clone(), code: Secret::new(&next_code) }).await,
        ErrorCode::Invalid
    );
    let ahead_code = code_at(&totp, &clock, 30);
    stranger.call(VerifyTwoFactor { challenge: replay_challenge, code: Secret::new(ahead_code) }).await.unwrap();
}

/// Covers challenge expiry, attempt caps, single-use recovery codes, and disabling two-factor.
#[sqlx::test]
async fn two_factor_challenge_expiry_attempts_recovery_codes_and_disable(db: PgPool) {
    let clock = Clock::default();
    let timing = AuthTiming { challenge_ttl: Duration::from_secs(120), challenge_max_attempts: 3, ..AuthTiming::default() };
    let options = AppOptions {
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        timing,
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::sign_up(&address, "Ada").await;
    let (totp, recovery, _) = enable_two_factor(&ada, "ada@example.com", &clock).await;
    let stranger = Person::stranger(&address);

    // An expired challenge is refused even with a valid code.
    let SignInOutput::TwoFactor { challenge: expiring } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    clock.advance(Duration::from_secs(121));
    assert_eq!(
        stranger.refused(VerifyTwoFactor { challenge: expiring, code: Secret::new(code_at(&totp, &clock, 0)) }).await,
        ErrorCode::Unauthenticated
    );

    // Too many wrong guesses exhausts the challenge.
    let SignInOutput::TwoFactor { challenge: locked } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    // A wrong code can be tried again, until the last try ends the sign-in. The codes tell them apart.
    for expected in [ErrorCode::Invalid, ErrorCode::Invalid, ErrorCode::Unauthenticated] {
        assert_eq!(stranger.refused(VerifyTwoFactor { challenge: locked.clone(), code: Secret::new("111111") }).await, expected);
    }
    clock.advance(Duration::from_secs(30));
    assert_eq!(
        stranger.refused(VerifyTwoFactor { challenge: locked, code: Secret::new(code_at(&totp, &clock, 0)) }).await,
        ErrorCode::Unauthenticated
    );

    // A recovery code signs in once, and fails a second time.
    let SignInOutput::TwoFactor { challenge: recovery_challenge } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    let used_recovery = recovery.codes[0].clone();
    let via_recovery = stranger.call(VerifyTwoFactor { challenge: recovery_challenge, code: used_recovery.clone() }).await.unwrap();
    assert_eq!(via_recovery.account.email, "ada@example.com");

    let SignInOutput::TwoFactor { challenge: reuse_recovery } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    assert_eq!(stranger.refused(VerifyTwoFactor { challenge: reuse_recovery, code: used_recovery }).await, ErrorCode::Invalid);

    // Disabling requires both password and a valid code, returning Invalid so the client stays signed in.
    clock.advance(Duration::from_secs(30));
    let disable_code = code_at(&totp, &clock, 0);
    assert_eq!(
        ada.refused(DisableTwoFactor { password: Secret::new("wrong password here"), code: Secret::new(&disable_code) }).await,
        ErrorCode::Invalid
    );
    assert_eq!(ada.refused(DisableTwoFactor { password: Secret::new(PASSWORD), code: Secret::new("000000") }).await, ErrorCode::Invalid);
    ada.call(DisableTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(disable_code) }).await.unwrap();
    assert!(!ada.call(Me {}).await.unwrap().account.totp_enabled);

    // Sign-in now returns a session directly again.
    let direct = stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    assert!(matches!(direct, SignInOutput::SignedIn { .. }));
}

/// Confirming and disabling two-factor both refuse when the password hash changes mid-request.
#[sqlx::test]
async fn two_factor_mutations_refuse_when_password_changes_during_hashing(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions {
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        ..AppOptions::default()
    };
    let address = serve_with(db.clone(), Bus::local(), options).await;

    // 1. Confirm fails if password changes while Argon2 runs.
    let ada = Person::sign_up(&address, "Ada").await;
    let ada_id = ada.call(Me {}).await.unwrap().account.id;
    let setup = ada.call(StartTwoFactor {}).await.unwrap();
    let ada_totp = totp_for(setup.secret.expose(), "ada@example.com");
    let swapped = rivet_server::auth::hash_password(Secret::new("swapped password here")).await.unwrap();

    let mut tx = db.begin().await.unwrap();
    sqlx::query("update accounts set password_hash = $1 where id = $2").bind(&swapped).bind(ada_id).execute(&mut *tx).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();
    let confirm_fut = ada.call(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(code_at(&ada_totp, &clock, 0)) });
    tokio::pin!(confirm_fut);
    let confirm_out = tokio::select! {
        res = &mut confirm_fut => {
            tx.commit().await.unwrap();
            res
        }
        () = wait_for_xact_lock_waiter(&db, &xid) => {
            tx.commit().await.unwrap();
            confirm_fut.await
        }
    };
    assert_eq!(confirm_out.unwrap_err().code, ErrorCode::Invalid);

    // 2. Disable fails if password changes while Argon2 runs.
    let bob = Person::sign_up(&address, "Bob").await;
    let bob_id = bob.call(Me {}).await.unwrap().account.id;
    let (bob_totp, _, _) = enable_two_factor(&bob, "bob@example.com", &clock).await;
    clock.advance(Duration::from_secs(30));

    let mut tx = db.begin().await.unwrap();
    sqlx::query("update accounts set password_hash = $1 where id = $2").bind(&swapped).bind(bob_id).execute(&mut *tx).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();
    let disable_fut = bob.call(DisableTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(code_at(&bob_totp, &clock, 0)) });
    tokio::pin!(disable_fut);
    let disable_out = tokio::select! {
        res = &mut disable_fut => {
            tx.commit().await.unwrap();
            res
        }
        () = wait_for_xact_lock_waiter(&db, &xid) => {
            tx.commit().await.unwrap();
            disable_fut.await
        }
    };
    assert_eq!(disable_out.unwrap_err().code, ErrorCode::Invalid);
    assert!(bob.call(Me {}).await.unwrap().account.totp_enabled);
}
