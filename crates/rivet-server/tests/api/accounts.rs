//! Signing up, in and out, email verification, and password resets.

use std::time::Duration;

use rivet_core::account::{
    Me, RequestEmailVerification, RequestPasswordReset, ResetPassword, Secret, SignIn, SignInOutput, SignOut, SignUp, VerifyEmail,
};
use rivet_core::event::ServerFrame;
use rivet_core::{AccountId, ApiError, ErrorCode};
use rivet_server::app::{AppOptions, AuthTiming, Clock};
use rivet_server::bus::Bus;
use rivet_server::mail::Mailer;
use sqlx::PgPool;

use crate::harness::{MailBox, PASSWORD, PATIENCE, Person, extract_code, serve, serve_with, wait_for_xact_lock_waiter};

/// Signs up, signs in across cases into separate sessions, signs out, and checks credential errors match.
#[sqlx::test]
async fn an_account_signs_in_and_out(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada Lovelace").await;
    assert_eq!(ada.call(Me {}).await.unwrap().account.email, "ada.lovelace@example.com");

    // The address matches in any case, and each sign-in is its own session.
    let sign_in = |email: &str, password: &str| SignIn { email: email.into(), password: Secret::new(password) };
    let SignInOutput::SignedIn { session: again } =
        Person::stranger(&address).call(sign_in("ADA.Lovelace@example.com", PASSWORD)).await.unwrap()
    else {
        panic!("expected a session without two-factor enabled");
    };
    let phone = Person { token: Some(again.token), ..Person::stranger(&address) };
    ada.call(SignOut {}).await.unwrap();
    assert_eq!(ada.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(phone.call(Me {}).await.is_ok());

    // A wrong password and an unknown address can't be told apart.
    let wrong = phone.call(sign_in("ada.lovelace@example.com", "not her password")).await.unwrap_err();
    let unknown = phone.call(sign_in("nobody@example.com", PASSWORD)).await.unwrap_err();
    assert_eq!(wrong, unknown);
}

/// Confirms invalid JSON errors explain the problem without echoing secret input values.
#[sqlx::test]
async fn a_misread_request_is_explained_without_repeating_it(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let refusal = async |body: &'static str| {
        let url = format!("http://{address}/api/accounts.signIn");
        reqwest::Client::new().post(url).body(body).send().await.unwrap().json::<ApiError>().await.unwrap()
    };
    let error = refusal(r#"{"email": "ada@example.com", "password": 8675309}"#).await;
    assert_eq!(error.code, ErrorCode::Invalid);
    assert!(!error.message.contains("8675309"), "{}", error.message);
    assert!(refusal(r#"{"email": "ada@example.com"}"#).await.message.contains("missing field `password`"));
}

/// Rejects duplicate emails, malformed addresses, empty names, short passwords, and anonymous `Me`.
#[sqlx::test]
async fn bad_sign_ups_are_refused(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    Person::sign_up(&address, "Ada").await;
    let sign_up =
        |email: &str, name: &str, password: &str| SignUp { email: email.into(), name: name.into(), password: Secret::new(password) };
    let stranger = Person::stranger(&address);
    for (request, code) in [
        (sign_up("Ada@Example.com", "Another Ada", PASSWORD), ErrorCode::Conflict),
        (sign_up("not an email", "Bob", PASSWORD), ErrorCode::Invalid),
        (sign_up("bob@example.com", "  ", PASSWORD), ErrorCode::Invalid),
        (sign_up("bob@example.com", "Bob", "short"), ErrorCode::Invalid),
    ] {
        assert_eq!(stranger.refused(request).await, code);
    }
    assert_eq!(stranger.refused(Me {}).await, ErrorCode::Unauthenticated);
}

/// Covers email verification code replacement, attempt limits, expiry, reuse, and idempotent resend.
#[sqlx::test]
async fn email_verification_codes_handle_replacement_expiry_attempts_and_reuse(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let timing = AuthTiming { code_ttl: Duration::from_secs(300), code_max_attempts: 3, ..AuthTiming::default() };
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), timing, ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::sign_up(&address, "Ada").await;
    assert!(!ada.call(Me {}).await.unwrap().account.email_verified);
    let first_mail = mailbox.next_email().await;
    assert!(first_mail.contains("ada@example.com"));
    let first_code = extract_code(&first_mail);

    // Asking for a new code ends the older one.
    ada.call(RequestEmailVerification {}).await.unwrap();
    let second_code = extract_code(&mailbox.next_email().await);
    assert_ne!(first_code, second_code);
    assert_eq!(ada.refused(VerifyEmail { code: Secret::new(first_code) }).await, ErrorCode::Invalid);

    // After too many wrong guesses, even the right code is refused.
    for _ in 0..2 {
        assert_eq!(ada.refused(VerifyEmail { code: Secret::new("WRONG-CODE") }).await, ErrorCode::Invalid);
    }
    assert_eq!(ada.refused(VerifyEmail { code: Secret::new(&second_code) }).await, ErrorCode::Invalid);

    // An expired code is refused once the clock passes its lifetime.
    ada.call(RequestEmailVerification {}).await.unwrap();
    let expiring_code = extract_code(&mailbox.next_email().await);
    clock.advance(Duration::from_secs(301));
    assert_eq!(ada.refused(VerifyEmail { code: Secret::new(expiring_code) }).await, ErrorCode::Invalid);

    // A fresh code verifies the account (case and hyphens ignored), and cannot be used twice.
    ada.call(RequestEmailVerification {}).await.unwrap();
    let fresh_code = extract_code(&mailbox.next_email().await);
    let messy = fresh_code.to_lowercase().replace('-', " ");
    let verified = ada.call(VerifyEmail { code: Secret::new(messy) }).await.unwrap();
    assert!(verified.email_verified);
    assert!(ada.call(Me {}).await.unwrap().account.email_verified);
    assert_eq!(ada.refused(VerifyEmail { code: Secret::new(fresh_code) }).await, ErrorCode::Invalid);

    // Requesting verification again once verified succeeds without sending more mail.
    let before = mailbox.count();
    ada.call(RequestEmailVerification {}).await.unwrap();
    assert_eq!(mailbox.count(), before);
}

/// Covers reset request anonymity, error parity, replacement, attempts, expiry, reuse, and session end.
#[sqlx::test]
async fn password_reset_hides_account_existence_and_ends_every_session(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let timing = AuthTiming { code_ttl: Duration::from_secs(300), code_max_attempts: 3, ..AuthTiming::default() };
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), timing, ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::founder(&address, "Ada").await;
    let _signup_mail = mailbox.next_email().await;
    let mut gateway = ada.listen().await;

    let stranger = Person::stranger(&address);
    // Known and unknown emails answer the same for reset requests.
    let unknown_req = stranger.call(RequestPasswordReset { email: "nobody@example.com".into() }).await.unwrap();
    let known_req = stranger.call(RequestPasswordReset { email: "ADA@example.com".into() }).await.unwrap();
    assert_eq!(unknown_req, known_req);

    // Only the real account received mail.
    let reset_mail = mailbox.next_email().await;
    assert!(reset_mail.contains("ada@example.com"));
    assert!(!reset_mail.contains("nobody@example.com"));
    let first_code = extract_code(&reset_mail);

    // Wrong code for known vs unknown email gives the exact same error.
    let wrong_known = stranger
        .call(ResetPassword {
            email: "ada@example.com".into(),
            code: Secret::new("BAD1-BAD2"),
            password: Secret::new("a brand new password"),
        })
        .await
        .unwrap_err();
    let wrong_unknown = stranger
        .call(ResetPassword {
            email: "nobody@example.com".into(),
            code: Secret::new("BAD1-BAD2"),
            password: Secret::new("a brand new password"),
        })
        .await
        .unwrap_err();
    assert_eq!(wrong_known, wrong_unknown);
    assert_eq!(wrong_known.code, ErrorCode::Invalid);

    // Replacing a reset code invalidates the older one.
    stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    let second_code = extract_code(&mailbox.next_email().await);
    assert_eq!(
        stranger
            .refused(ResetPassword {
                email: "ada@example.com".into(),
                code: Secret::new(first_code),
                password: Secret::new("a brand new password"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Exhausting attempts closes the code.
    for _ in 0..2 {
        assert_eq!(
            stranger
                .refused(ResetPassword {
                    email: "ada@example.com".into(),
                    code: Secret::new("NOPE-NOPE"),
                    password: Secret::new("a brand new password"),
                })
                .await,
            ErrorCode::Invalid
        );
    }
    assert_eq!(
        stranger
            .refused(ResetPassword {
                email: "ada@example.com".into(),
                code: Secret::new(second_code),
                password: Secret::new("a brand new password"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Expired reset code is refused.
    stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    let expiring = extract_code(&mailbox.next_email().await);
    clock.advance(Duration::from_secs(301));
    assert_eq!(
        stranger
            .refused(ResetPassword {
                email: "ada@example.com".into(),
                code: Secret::new(expiring),
                password: Secret::new("a brand new password"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Valid reset updates the password, cannot be reused, and ends every open session & gateway.
    stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    let final_code = extract_code(&mailbox.next_email().await);
    let new_password = "new correct horse battery";
    stranger
        .call(ResetPassword { email: "ada@example.com".into(), code: Secret::new(&final_code), password: Secret::new(new_password) })
        .await
        .unwrap();

    // Cannot reuse the code.
    assert_eq!(
        stranger
            .refused(ResetPassword {
                email: "ada@example.com".into(),
                code: Secret::new(final_code),
                password: Secret::new("another password here"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Existing HTTP session is refused and open gateway closes.
    assert_eq!(ada.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(matches!(gateway.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Old password fails, new password works.
    assert_eq!(
        stranger.refused(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await,
        ErrorCode::Unauthenticated
    );
    let out = stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(new_password) }).await.unwrap();
    assert!(matches!(out, SignInOutput::SignedIn { .. }));
}

/// Completes a password reset when another unused reset code exists and checks that all of them end.
#[sqlx::test]
async fn password_reset_ends_every_unused_reset_code(db: PgPool) {
    let mailbox = MailBox::new();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), ..AppOptions::default() };
    let address = serve_with(db.clone(), Bus::local(), options).await;

    let ada = Person::sign_up(&address, "Ada").await;
    let _signup_mail = mailbox.next_email().await;
    let account_id = ada.call(Me {}).await.unwrap().account.id;
    let stranger = Person::stranger(&address);

    stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    let code = extract_code(&mailbox.next_email().await);

    // Insert a second unused reset code directly to simulate a concurrent or leftover active row.
    let (other_code, other_hash) = rivet_server::totp::new_email_code();
    sqlx::query(
        "insert into account_codes (id, account_id, purpose, email, code_hash, max_attempts, expires_at, created_at)
         values ($1, $2, 'reset_password', 'ada@example.com', $3, 5, now() + interval '15 minutes', now() - interval '1 second')",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(account_id)
    .bind(&other_hash[..])
    .execute(&db)
    .await
    .unwrap();

    stranger
        .call(ResetPassword { email: "ada@example.com".into(), code: Secret::new(code), password: Secret::new("updated password here") })
        .await
        .unwrap();

    // The leftover unused reset code must have been ended as well.
    assert_eq!(
        stranger
            .refused(ResetPassword { email: "ada@example.com".into(), code: other_code, password: Secret::new("hijacked password here") })
            .await,
        ErrorCode::Invalid
    );
}

/// A sign-in whose password was verified before a password change commits must not create a session.
#[sqlx::test]
async fn sign_in_refuses_when_password_changes_during_hashing(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let account_id = ada.call(Me {}).await.unwrap().account.id;
    let new_hash = rivet_server::auth::hash_password(Secret::new("a totally different password")).await.unwrap();

    // Hold an uncommitted password update on Ada's row: MVCC lets `signIn`'s initial read see the
    // old hash, while locking the row before inserting the session blocks until this commits.
    let mut tx = db.begin().await.unwrap();
    sqlx::query("update accounts set password_hash = $1 where id = $2").bind(new_hash).bind(account_id).execute(&mut *tx).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();

    let stranger = Person::stranger(&address);
    let sign_in_fut = stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) });
    tokio::pin!(sign_in_fut);

    let outcome = tokio::select! {
        res = &mut sign_in_fut => {
            tx.commit().await.unwrap();
            res
        }
        () = wait_for_xact_lock_waiter(&db, &xid) => {
            tx.commit().await.unwrap();
            sign_in_fut.await
        }
    };
    let err = outcome.expect_err("sign-in with a stale password hash must be refused");
    assert_eq!(err.code, ErrorCode::Unauthenticated);
}

/// A sign-in checked before two-factor turns on must not issue a direct session after 2FA commits.
#[sqlx::test]
async fn sign_in_refuses_when_two_factor_turns_on_during_hashing(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let account_id = ada.call(Me {}).await.unwrap().account.id;

    let mut tx = db.begin().await.unwrap();
    sqlx::query("update accounts set totp_secret = $1 where id = $2")
        .bind(&[1u8; 41][..])
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();

    let stranger = Person::stranger(&address);
    let sign_in_fut = stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) });
    tokio::pin!(sign_in_fut);

    let outcome = tokio::select! {
        res = &mut sign_in_fut => {
            tx.commit().await.unwrap();
            res
        }
        () = wait_for_xact_lock_waiter(&db, &xid) => {
            tx.commit().await.unwrap();
            sign_in_fut.await
        }
    };
    let err = outcome.expect_err("sign-in must fail if two-factor turned on mid-request");
    assert_eq!(err.code, ErrorCode::Unauthenticated);
}

/// Runs `request` against a password change that has locked the account but not yet ended its codes.
///
/// Both touch the account and its reset codes. If they lock them in opposite orders, each waits for
/// the other until Postgres ends one of them. Returns what the request answers.
async fn during_a_password_change<T>(
    db: &PgPool,
    account: AccountId,
    request: impl Future<Output = Result<T, ApiError>>,
) -> Result<T, ApiError> {
    let mut tx = db.begin().await.unwrap();
    sqlx::query("select id from accounts where id = $1 for update").bind(account).execute(&mut *tx).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();

    let change = async {
        wait_for_xact_lock_waiter(db, &xid).await;
        sqlx::query("update account_codes set used_at = now() where account_id = $1 and purpose = 'reset_password' and used_at is null")
            .bind(account)
            .execute(&mut *tx)
            .await
            .expect("the password change must not be ended by a deadlock");
        tx.commit().await.unwrap();
    };
    // `join!` polls both futures on this task, so the request is under way while the change waits for it.
    let (answer, ()) = tokio::join!(request, change);
    answer
}

/// Asking for a reset code, or using one, while the password changes must not end in a deadlock.
#[sqlx::test]
async fn password_resets_wait_for_a_password_change(db: PgPool) {
    let mailbox = MailBox::new();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), ..AppOptions::default() };
    let address = serve_with(db.clone(), Bus::local(), options).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let _signup_mail = mailbox.next_email().await;
    let account = ada.call(Me {}).await.unwrap().account.id;
    let stranger = Person::stranger(&address);
    let ask = || RequestPasswordReset { email: "ada@example.com".into() };
    let reset =
        |code| ResetPassword { email: "ada@example.com".into(), code: Secret::new(code), password: Secret::new("updated password here") };

    // The change ends the code this reset is using, so the reset is refused.
    stranger.call(ask()).await.unwrap();
    let code = extract_code(&mailbox.next_email().await);
    let answer = during_a_password_change(&db, account, stranger.call(reset(code))).await;
    assert_eq!(answer.unwrap_err().code, ErrorCode::Invalid);

    // There's an older code to end here. The new one comes after the change, so it works.
    stranger.call(ask()).await.unwrap();
    let _older = mailbox.next_email().await;
    during_a_password_change(&db, account, stranger.call(ask())).await.unwrap();
    let code = extract_code(&mailbox.next_email().await);
    stranger.call(reset(code)).await.unwrap();
}

/// Two requests for a verification code at once leave one that works: the newest.
#[sqlx::test]
async fn verification_codes_asked_for_at_once_replace_each_other(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let account = ada.call(Me {}).await.unwrap().account.id;

    // Hold the account until both requests wait on a lock, so that they overlap.
    let mut holder = db.begin().await.unwrap();
    sqlx::query("select id from accounts where id = $1 for update").bind(account).execute(&mut *holder).await.unwrap();
    let both_waiting = async {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            let waiting: i64 =
                sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            if waiting == 2 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "expected both requests to wait, but {waiting} did");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (first, second) = (ada.call(RequestEmailVerification {}), ada.call(RequestEmailVerification {}));
    // Pinned so that `select!` can poll them by reference, and they can be awaited afterwards.
    tokio::pin!(first, second);
    // Each request is watched on its own, so one that doesn't wait fails the test at once with its answer.
    tokio::select! {
        answer = &mut first => panic!("the first request must wait for the account, but it answered {answer:?}"),
        answer = &mut second => panic!("the second request must wait for the account, but it answered {answer:?}"),
        () = both_waiting => {}
    }
    // The account is let go only after the race above, because the requests may answer from here on.
    holder.commit().await.unwrap();
    let (first, second) = tokio::join!(first, second);
    first.unwrap();
    second.unwrap();

    let unused: i64 = sqlx::query_scalar("select count(*) from account_codes where account_id = $1 and used_at is null")
        .bind(account)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(unused, 1);
}
