//! Rate limits: in memory, shared across servers through Redis, and proxy-aware client addresses.

use std::env;
use std::time::Duration;

use redis::AsyncCommands as _;
use rivet_core::ErrorCode;
use rivet_core::account::{RequestEmailVerification, RequestPasswordReset, Secret, SignIn, SignUp};
use rivet_core::workspace::{CreateInvite, Role};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::limits::{LimitRules, Rule};
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{PASSWORD, Person, serve_with};

/// Enforces per-IP and per-account limits in memory and verifies windows reset when the clock advances.
#[sqlx::test]
async fn in_memory_limits_cover_sign_in_sign_up_invites_and_mail(db: PgPool) {
    let clock = Clock::default();
    let rules = LimitRules {
        sign_in_account: Rule { max: 2, window: Duration::from_secs(60) },
        sign_in_ip: Rule { max: 20, window: Duration::from_secs(60) },
        sign_up_ip: Rule { max: 2, window: Duration::from_secs(60) },
        invite_account: Rule { max: 2, window: Duration::from_secs(60) },
        mail_account: Rule { max: 2, window: Duration::from_secs(60) },
        mail_ip: Rule { max: 20, window: Duration::from_secs(60) },
        ..LimitRules::default()
    };
    let options = AppOptions { limits: rules, clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    // Sign-up limit per IP: 2 allowed, 3rd refused with wait time, then allowed after clock advances.
    let ada = Person::founder(&address, "Ada").await;
    let _bob = Person::sign_up(&address, "Bob").await;
    let stranger = Person::stranger(&address);
    let err = stranger
        .call(SignUp { email: "carol@example.com".into(), name: "Carol".into(), password: Secret::new(PASSWORD) })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RateLimited);
    assert!(err.message.contains("Wait"), "{}", err.message);

    // Sign-in limit per account.
    for _ in 0..2 {
        assert_eq!(
            stranger.refused(SignIn { email: "ada@example.com".into(), password: Secret::new("wrong password") }).await,
            ErrorCode::Unauthenticated
        );
    }
    let sign_in_err = stranger.call(SignIn { email: "ADA@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap_err();
    assert_eq!(sign_in_err.code, ErrorCode::RateLimited);

    // Invite limit per account.
    for _ in 0..2 {
        ada.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    }
    assert_eq!(ada.refused(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await, ErrorCode::RateLimited);

    // Mail-sending limit per account (both verification and password reset).
    for _ in 0..2 {
        ada.call(RequestEmailVerification {}).await.unwrap();
    }
    assert_eq!(ada.refused(RequestEmailVerification {}).await, ErrorCode::RateLimited);

    for _ in 0..2 {
        stranger.call(RequestPasswordReset { email: "ada@example.com".into() }).await.unwrap();
    }
    assert_eq!(stranger.refused(RequestPasswordReset { email: "ADA@example.com".into() }).await, ErrorCode::RateLimited);

    // Advancing the clock past the window resets the limits.
    clock.advance(Duration::from_secs(61));
    assert!(ada.call(RequestEmailVerification {}).await.is_ok());
    assert!(stranger.call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.is_ok());
}

/// Ignores `X-Forwarded-For` when `trusted_proxies == 0` and uses right-anchored entries when enabled.
#[sqlx::test]
async fn forwarded_for_is_trusted_only_when_configured(db: PgPool) {
    let rules = LimitRules { sign_up_ip: Rule { max: 1, window: Duration::from_secs(60) }, ..LimitRules::default() };

    // With trusted_proxies = 0, spoofing X-Forwarded-For does not bypass the per-IP limit.
    let direct = serve_with(db.clone(), Bus::local(), AppOptions { limits: rules, trusted_proxies: 0, ..AppOptions::default() }).await;
    let stranger = Person::stranger(&direct);
    stranger
        .call_with_headers(
            SignUp { email: "one@example.com".into(), name: "One".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "198.51.100.1")],
        )
        .await
        .unwrap();
    let err = stranger
        .call_with_headers(
            SignUp { email: "two@example.com".into(), name: "Two".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "198.51.100.2")],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RateLimited);

    // With trusted_proxies = 1, distinct rightmost IPs get distinct buckets, while spoofing left
    // entries cannot escape the real client's bucket.
    let proxied = serve_with(db, Bus::local(), AppOptions { limits: rules, trusted_proxies: 1, ..AppOptions::default() }).await;
    let client = Person::stranger(&proxied);
    client
        .call_with_headers(
            SignUp { email: "three@example.com".into(), name: "Three".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "203.0.113.1, 198.51.100.10")],
        )
        .await
        .unwrap();
    // Changing only the spoofed left entry still hits 198.51.100.10's bucket.
    let spoofed = client
        .call_with_headers(
            SignUp { email: "four@example.com".into(), name: "Four".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "203.0.113.2, 198.51.100.10")],
        )
        .await
        .unwrap_err();
    assert_eq!(spoofed.code, ErrorCode::RateLimited);

    // A genuinely different client IP from the trusted proxy is allowed.
    client
        .call_with_headers(
            SignUp { email: "five@example.com".into(), name: "Five".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "198.51.100.11")],
        )
        .await
        .unwrap();
}

/// IPv6 callers sharing a /64 prefix share one per-address limit; a different /64 gets its own.
#[sqlx::test]
async fn ipv6_callers_share_a_slash_64_bucket(db: PgPool) {
    let rules = LimitRules { sign_up_ip: Rule { max: 1, window: Duration::from_secs(60) }, ..LimitRules::default() };
    let address = serve_with(db, Bus::local(), AppOptions { limits: rules, trusted_proxies: 1, ..AppOptions::default() }).await;
    let client = Person::stranger(&address);

    client
        .call_with_headers(
            SignUp { email: "v6-one@example.com".into(), name: "One".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "2001:db8:abcd:1::1")],
        )
        .await
        .unwrap();
    // Another address inside the same /64 hits the same bucket.
    let same_prefix = client
        .call_with_headers(
            SignUp { email: "v6-two@example.com".into(), name: "Two".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "2001:db8:abcd:1::dead:beef")],
        )
        .await
        .unwrap_err();
    assert_eq!(same_prefix.code, ErrorCode::RateLimited);

    // An address in another /64 is allowed.
    client
        .call_with_headers(
            SignUp { email: "v6-three@example.com".into(), name: "Three".into(), password: Secret::new(PASSWORD) },
            &[("x-forwarded-for", "2001:db8:abcd:2::1")],
        )
        .await
        .unwrap();
}

/// Two servers sharing Redis enforce one combined limit, and keys never store raw emails or IPs.
#[sqlx::test]
async fn redis_limits_are_shared_across_servers_with_hashed_keys(db: PgPool) {
    let Ok(redis_url) = env::var("REDIS_URL") else {
        eprintln!("skipped: set REDIS_URL to run this");
        return;
    };
    let rules = LimitRules {
        sign_in_account: Rule { max: 3, window: Duration::from_secs(60) },
        sign_in_ip: Rule { max: 100, window: Duration::from_secs(60) },
        ..LimitRules::default()
    };
    let one = serve_with(
        db.clone(),
        Bus::redis(&redis_url).await.unwrap(),
        AppOptions { limits: rules, trusted_proxies: 1, ..AppOptions::default() },
    )
    .await;
    let two =
        serve_with(db, Bus::redis(&redis_url).await.unwrap(), AppOptions { limits: rules, trusted_proxies: 1, ..AppOptions::default() })
            .await;

    // Unique email and client IP so repeated test runs do not collide in Redis.
    let unique = Uuid::now_v7().simple().to_string();
    let email = format!("shared-{unique}@example.com");
    let fake_ip = format!("198.51.100.{}", (unique.as_bytes()[0] % 200) + 20);
    let headers = [("x-forwarded-for", fake_ip.as_str())];

    let on_one = Person::stranger(&one);
    let on_two = Person::stranger(&two);
    // Two hits on server one, one hit on server two -> 3 total, all reach the handler.
    for client in [&on_one, &on_two, &on_one] {
        let err =
            client.call_with_headers(SignIn { email: email.clone(), password: Secret::new("wrong password") }, &headers).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthenticated);
    }
    // Fourth hit on server two is refused because the counter is shared through Redis.
    let limited =
        on_two.call_with_headers(SignIn { email: email.clone(), password: Secret::new("wrong password") }, &headers).await.unwrap_err();
    assert_eq!(limited.code, ErrorCode::RateLimited);

    // Verify no Redis key holds the raw email or IP address.
    let client = redis::Client::open(redis_url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let keys: Vec<String> = conn.keys("rivet:limit:*").await.unwrap();
    assert!(!keys.is_empty());
    for key in &keys {
        assert!(!key.contains(&unique), "Redis key leaked email: {key}");
        assert!(!key.contains(&fake_ip), "Redis key leaked IP: {key}");
    }
}
