//! Listing and ending sessions, changing passwords, and closing open gateways.

use std::env;
use std::time::Duration;

use rivet_core::ErrorCode;
use rivet_core::account::{
    ChangePassword, ConfirmTwoFactor, EndOtherSessions, EndSession, Me, RequestPasswordReset, ResetPassword, Secret, Sessions, SignIn,
    SignInOutput, SignOut, StartTwoFactor, VerifyTwoFactor,
};
use rivet_core::event::ServerFrame;
use rivet_server::app::{AppOptions, AuthTiming, Clock};
use rivet_server::bus::Bus;
use rivet_server::mail::Mailer;
use rivet_server::totp::SecretKey;
use sqlx::PgPool;

use crate::harness::{MailBox, PASSWORD, Person, SECRET_KEY, extract_code, serve, serve_with, wait_for_xact_lock_waiter};

/// Signs in with a custom `User-Agent` header and attaches the founder's workspace to the session.
async fn sign_in_device(address: &str, email: &str, password: &str, device: &str, founder: &Person) -> Person {
    let stranger = Person::stranger(address);
    let SignInOutput::SignedIn { session } = stranger
        .call_with_headers(SignIn { email: email.into(), password: Secret::new(password) }, &[("user-agent", device)])
        .await
        .unwrap()
    else {
        panic!("expected direct sign-in");
    };
    Person { token: Some(session.token), workspace: founder.workspace.clone(), ..Person::stranger(address) }
}

/// Lists devices, checks `last_seen_at` throttling, refuses cross-account ends, and closes gateways.
#[sqlx::test]
async fn sessions_list_devices_throttle_last_seen_and_end_individually(db: PgPool) {
    let clock = Clock::default();
    let timing = AuthTiming { session_touch_interval: Duration::from_secs(60), ..AuthTiming::default() };
    let options = AppOptions { clock: clock.clone(), timing, ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = Person::sign_up(&address, "Bob").await;
    let laptop = sign_in_device(&address, "ada@example.com", PASSWORD, "Rivet Desktop (Linux)", &ada).await;
    let phone = sign_in_device(&address, "ada@example.com", PASSWORD, "Rivet Phone", &ada).await;

    let list = laptop.call(Sessions {}).await.unwrap().sessions;
    assert_eq!(list.len(), 3);
    let current = list.iter().find(|s| s.current).unwrap();
    assert_eq!(current.device, "Rivet Desktop (Linux)");
    let phone_info = list.iter().find(|s| s.device == "Rivet Phone").unwrap();
    assert!(!phone_info.current);

    // Immediate requests do not write last_seen_at; advancing past a minute updates it.
    let initial_seen = current.last_seen_at;
    clock.advance(Duration::from_secs(20));
    laptop.call(Me {}).await.unwrap();
    let after_20s = laptop.call(Sessions {}).await.unwrap().sessions.into_iter().find(|s| s.current).unwrap();
    assert_eq!(after_20s.last_seen_at, initial_seen);

    clock.advance(Duration::from_secs(45));
    laptop.call(Me {}).await.unwrap();
    let after_65s = laptop.call(Sessions {}).await.unwrap().sessions.into_iter().find(|s| s.current).unwrap();
    assert!(after_65s.last_seen_at > initial_seen);

    // Another account cannot end Ada's session, and gets NotFound.
    assert_eq!(bob.refused(EndSession { session: phone_info.id }).await, ErrorCode::NotFound);

    // Ending the phone's session refuses its HTTP calls and closes its open gateway immediately.
    let mut phone_gateway = phone.listen().await;
    laptop.call(EndSession { session: phone_info.id }).await.unwrap();
    assert_eq!(phone.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(matches!(phone_gateway.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Ending it a second time returns NotFound.
    assert_eq!(laptop.refused(EndSession { session: phone_info.id }).await, ErrorCode::NotFound);
}

/// Confirms `endOtherSessions` and `signOut` refuse HTTP calls and close affected gateways promptly.
#[sqlx::test]
async fn end_other_sessions_and_sign_out_close_gateways(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let phone = sign_in_device(&address, "ada@example.com", PASSWORD, "Phone", &ada).await;
    let tablet = sign_in_device(&address, "ada@example.com", PASSWORD, "Tablet", &ada).await;

    let mut ada_gw = ada.listen().await;
    let mut phone_gw = phone.listen().await;
    let mut tablet_gw = tablet.listen().await;

    ada.call(EndOtherSessions {}).await.unwrap();
    assert_eq!(phone.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert_eq!(tablet.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(matches!(phone_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));
    assert!(matches!(tablet_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Current session stays alive until it signs out, which closes its own gateway.
    assert!(ada.call(Me {}).await.is_ok());
    ada.call(SignOut {}).await.unwrap();
    assert!(matches!(ada_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));
}

/// A session that ends before the client says hello gets no events, and its gateway closes.
#[sqlx::test]
async fn ending_a_session_stops_a_gateway_that_is_still_opening(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let phone = sign_in_device(&address, "ada@example.com", PASSWORD, "Phone", &ada).await;

    let mut opening = phone.open().await;
    ada.call(EndOtherSessions {}).await.unwrap();
    assert!(matches!(opening.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));
}

/// Confirms `changePassword` checks the current password, updates it, and ends every other session.
#[sqlx::test]
async fn change_password_requires_current_and_ends_other_sessions(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let other = sign_in_device(&address, "ada@example.com", PASSWORD, "Other Device", &ada).await;
    let mut other_gw = other.listen().await;

    // Wrong current password or weak new password is refused with Invalid (never Unauthenticated,
    // which clients read as an ended session).
    assert_eq!(
        ada.refused(ChangePassword {
            current_password: Secret::new("not her password"),
            new_password: Secret::new("brand new password here"),
        })
        .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(ChangePassword { current_password: Secret::new(PASSWORD), new_password: Secret::new("short") }).await,
        ErrorCode::Invalid
    );

    let updated = "brand new password here";
    ada.call(ChangePassword { current_password: Secret::new(PASSWORD), new_password: Secret::new(updated) }).await.unwrap();

    // Current session still works; the other session is ended over HTTP and gateway.
    assert!(ada.call(Me {}).await.is_ok());
    assert_eq!(other.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert!(matches!(other_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Old password fails, new password works.
    let stranger = Person::stranger(&address);
    assert_eq!(
        stranger.refused(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await,
        ErrorCode::Unauthenticated
    );
    assert!(matches!(
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(updated) }).await.unwrap(),
        SignInOutput::SignedIn { .. }
    ));
}

/// Changing a password closes open two-factor challenges and unused password reset codes.
#[sqlx::test]
async fn change_password_closes_open_challenges_and_reset_codes(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions {
        mailer: Mailer::folder(mailbox.path()).unwrap(),
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::sign_up(&address, "Ada").await;
    let _signup_mail = mailbox.next_email().await;

    // Turn on two-factor so sign-in produces a challenge.
    let setup = ada.call(StartTwoFactor {}).await.unwrap();
    let secret = totp_rs::Secret::try_from_base32(setup.secret.expose()).unwrap();
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret)
        .with_issuer(Some("Rivet"))
        .with_account_name("ada@example.com")
        .build()
        .unwrap();
    let confirm_code = totp.generate(u64::try_from(clock.now().as_second()).unwrap()).to_string();
    ada.call(ConfirmTwoFactor { password: Secret::new(PASSWORD), code: Secret::new(confirm_code) }).await.unwrap();

    // Open a two-factor challenge and request a password reset code before changing the password.
    let stranger = Person::stranger(&address);
    let SignInOutput::TwoFactor { challenge } =
        stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a two-factor challenge");
    };
    stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    let reset_code = extract_code(&mailbox.next_email().await);

    ada.call(ChangePassword { current_password: Secret::new(PASSWORD), new_password: Secret::new("brand new password here") })
        .await
        .unwrap();

    // Both the open challenge and the unused reset code must now be refused.
    clock.advance(Duration::from_secs(30));
    let next_totp = totp.generate(u64::try_from(clock.now().as_second()).unwrap()).to_string();
    assert_eq!(stranger.refused(VerifyTwoFactor { challenge, code: Secret::new(next_totp) }).await, ErrorCode::Unauthenticated);
    assert_eq!(
        stranger
            .refused(ResetPassword {
                email: "ada@example.com".into(),
                code: Secret::new(reset_code),
                password: Secret::new("hijacked password here"),
            })
            .await,
        ErrorCode::Invalid
    );
}

/// Changing a password must fail if another password change commits while Argon2 is running.
#[sqlx::test]
async fn change_password_refuses_when_password_changes_during_hashing(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::sign_up(&address, "Ada").await;
    let account_id = ada.call(Me {}).await.unwrap().account.id;
    let concurrent_hash = rivet_server::auth::hash_password(Secret::new("concurrently reset password")).await.unwrap();

    let mut tx = db.begin().await.unwrap();
    sqlx::query("update accounts set password_hash = $1 where id = $2")
        .bind(concurrent_hash)
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();

    let change_fut =
        ada.call(ChangePassword { current_password: Secret::new(PASSWORD), new_password: Secret::new("stale password change attempt") });
    tokio::pin!(change_fut);

    let outcome = tokio::select! {
        res = &mut change_fut => {
            tx.commit().await.unwrap();
            res
        }
        () = wait_for_xact_lock_waiter(&db, &xid) => {
            tx.commit().await.unwrap();
            change_fut.await
        }
    };
    let err = outcome.expect_err("changePassword must fail when the password changed concurrently");
    assert_eq!(err.code, ErrorCode::Invalid);
}

/// Ending a session on one server closes its open gateway on another server through Redis.
#[sqlx::test]
async fn ending_a_session_closes_its_gateway_on_another_server(db: PgPool) {
    let Ok(redis) = env::var("REDIS_URL") else {
        eprintln!("skipped: set REDIS_URL to run this");
        return;
    };
    let here = serve(db.clone(), Bus::redis(&redis).await.unwrap()).await;
    let there = serve(db, Bus::redis(&redis).await.unwrap()).await;

    let ada = Person::founder(&here, "Ada").await;
    let other = sign_in_device(&there, "ada@example.com", PASSWORD, "Remote Laptop", &ada).await;
    let mut remote_gw = other.listen().await;

    let started = std::time::Instant::now();
    ada.call(EndOtherSessions {}).await.unwrap();
    assert!(matches!(remote_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));
    assert!(started.elapsed().as_secs() < 5, "gateway should close promptly over the bus, not wait for the 30s check");
    assert_eq!(other.refused(Me {}).await, ErrorCode::Unauthenticated);
}
