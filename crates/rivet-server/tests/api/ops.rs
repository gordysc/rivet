//! Observability, health probes, request IDs, and graceful draining.

use std::time::Duration;

use jiff::SignedDuration;
use reqwest::StatusCode;
use rivet_core::account::Me;
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken, CreateWebhook, RevokeToken};
use rivet_core::channel::Invite as InviteToChannel;
use rivet_core::event::ServerFrame;
use rivet_core::message::Post;
use rivet_core::reminders::Create as CreateReminder;
use rivet_core::{ErrorCode, EventSeq};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::ops::{self, DrainConfig, REQUEST_ID_HEADER};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{self, timeout};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use uuid::Uuid;

use crate::harness::{PATIENCE, Person, server_pool, wait_for_xact_lock_waiter};

/// Starts a server using [`ops::serve`] with a separate metrics listener and explicit shutdown trigger.
async fn start_managed(db: PgPool, drain: DrainConfig) -> (String, String, oneshot::Sender<()>, JoinHandle<anyhow::Result<()>>) {
    let options = AppOptions { limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()), drain, ..AppOptions::default() };
    start_managed_with(db, options).await
}

/// Starts a server using [`ops::serve`] with custom [`AppOptions`] and a separate metrics listener.
async fn start_managed_with(db: PgPool, options: AppOptions) -> (String, String, oneshot::Sender<()>, JoinHandle<anyhow::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let metrics_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metrics_address = metrics_listener.local_addr().unwrap().to_string();
    let app = App::with_options(server_pool(&db), Bus::local(), options);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(ops::serve(app, listener, Some(metrics_listener), async move {
        let _ = stop_rx.await;
    }));
    (address, metrics_address, stop_tx, task)
}

/// Extracts the numeric value of a single Prometheus metric line matching `prefix` (including label
/// braces and trailing space).
fn metric_value(body: &str, prefix: &str) -> f64 {
    body.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("metric line `{prefix}` missing from:\n{body}"))
        .trim()
        .parse()
        .unwrap()
}

/// Metrics live only on the separate metrics listener, label API calls by registered method name
/// instead of raw path, ignore unknown paths, and never leak user data.
#[sqlx::test]
async fn metrics_use_registered_methods_and_stay_off_public_listener(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, metrics_address, stop, task) = start_managed(db, drain).await;
    let http = reqwest::Client::new();

    // The public listener must never expose `/metrics`.
    let public_metrics = http.get(format!("http://{address}/metrics")).send().await.unwrap();
    assert_eq!(public_metrics.status(), StatusCode::NOT_FOUND);

    // Trigger registered API methods (success + auth failure), an unknown path, and gateway traffic.
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let mut gateway = ada.listen().await;

    let stranger = Person::stranger(&address);
    let _ = stranger.call(Me {}).await;

    let unknown = http.post(format!("http://{address}/api/totally.unknown.endpoint")).body("{}").send().await.unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    ada.post(general, "secret message text for metrics test").await;
    assert_eq!(gateway.message().await.text, "secret message text for metrics test");

    // Scrape the separate metrics listener while the gateway is still open.
    let scrape = http.get(format!("http://{metrics_address}/metrics")).send().await.unwrap();
    assert_eq!(scrape.status(), StatusCode::OK);
    let content_type = scrape.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(content_type.starts_with("text/plain; version=0.0.4"));
    let body = scrape.text().await.unwrap();

    // API calls are labelled by registered method name and bounded outcome, never raw paths.
    assert!(body.contains(r#"rivet_api_requests_total{method="accounts.signUp",outcome="ok"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_requests_total{method="messages.post",outcome="ok"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_requests_total{method="accounts.me",outcome="unauthenticated"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_request_duration_seconds_bucket{method="messages.post",outcome="ok",le="+Inf"} 1"#), "{body}");
    assert!(!body.contains("totally.unknown.endpoint"), "unknown path added a metric label:\n{body}");
    assert!(!body.contains("/api/"), "raw HTTP path leaked into metrics:\n{body}");

    // Gateway, database pool, and background worker metrics are reported.
    assert!(body.contains("rivet_gateway_connections_open 1\n"), "{body}");
    assert!(body.contains("rivet_gateway_events_published_total "), "{body}");
    assert!(body.contains("rivet_gateway_events_delivered_total "), "{body}");
    assert!(body.contains("rivet_gateway_slow_clients_dropped_total 0\n"), "{body}");
    assert!(body.contains(r#"rivet_db_pool_connections{state="in_use"} "#), "{body}");
    assert!(body.contains(r#"rivet_db_pool_connections{state="idle"} "#), "{body}");
    assert!(body.contains("rivet_db_pool_acquire_duration_seconds_count "), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="status_expiry"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="reminders_due"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="saved_due"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="scheduled_messages"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="scheduled_statuses"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_runs_total{worker="thumbnails"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="files_sweep"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="reminders_due"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="saved_due"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="scheduled_messages"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="scheduled_statuses"} "#), "{body}");
    assert!(body.contains(r#"rivet_worker_oldest_due_age_seconds{worker="link_previews"} "#), "{body}");

    // Sensitive data and IDs never appear in metrics output.
    assert!(!body.contains("ada@example.com"));
    assert!(!body.contains("secret message text"));
    assert!(!body.contains(&ada.workspace.as_ref().unwrap().workspace.id.to_string()));
    assert!(!body.contains(&ada.member().to_string()));

    gateway.close().await;
    let _ = stop.send(());
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// Every HTTP response includes `x-request-id`, preserving safe caller IDs and replacing unsafe ones.
#[sqlx::test]
async fn request_id_header_is_returned_on_responses(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, _, stop, task) = start_managed(db, drain).await;
    let http = reqwest::Client::new();

    let generated = http.get(format!("http://{address}/livez")).send().await.unwrap();
    assert_eq!(generated.status(), StatusCode::OK);
    let generated_id = generated.headers().get(&REQUEST_ID_HEADER).unwrap().to_str().unwrap().to_owned();
    assert!(Uuid::parse_str(&generated_id).is_ok(), "expected UUID request id, got {generated_id}");

    let echoed = http.get(format!("http://{address}/readyz")).header(&REQUEST_ID_HEADER, "proxy-req-42").send().await.unwrap();
    assert_eq!(echoed.status(), StatusCode::OK);
    assert_eq!(echoed.headers().get(&REQUEST_ID_HEADER).unwrap().to_str().unwrap(), "proxy-req-42");

    let sanitized = http.get(format!("http://{address}/livez")).header(&REQUEST_ID_HEADER, "not valid with spaces").send().await.unwrap();
    let replaced = sanitized.headers().get(&REQUEST_ID_HEADER).unwrap().to_str().unwrap();
    assert_ne!(replaced, "not valid with spaces");
    assert!(Uuid::parse_str(replaced).is_ok());

    let _ = stop.send(());
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// Readiness fails immediately once draining starts while liveness stays healthy during drain wait.
#[sqlx::test]
async fn readiness_fails_while_draining_and_liveness_stays_ok(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::from_millis(400),
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, _, stop, task) = start_managed(db, drain).await;
    let http = reqwest::Client::new();

    assert_eq!(http.get(format!("http://{address}/livez")).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(http.get(format!("http://{address}/readyz")).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(http.get(format!("http://{address}/health")).send().await.unwrap().status(), StatusCode::OK);

    // Trigger shutdown; readiness must fail during `drain_wait` while the listener is still up.
    let _ = stop.send(());

    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let ready = http.get(format!("http://{address}/readyz")).send().await.unwrap();
        if ready.status() == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(ready.text().await.unwrap(), "draining");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "readiness never turned 503 during drain");
        time::sleep(Duration::from_millis(10)).await;
    }

    // `/health` also reports draining, while `/livez` stays 200 OK without touching Postgres.
    assert_eq!(http.get(format!("http://{address}/health")).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(http.get(format!("http://{address}/livez")).send().await.unwrap().status(), StatusCode::OK);

    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// An open gateway receives RFC 6455 close code `1001` (`Going Away`) when draining starts.
#[sqlx::test]
async fn open_gateway_is_told_to_reconnect_on_drain(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::from_millis(40),
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, _, stop, task) = start_managed(db, drain).await;

    let ada = Person::founder(&address, "Ada").await;
    let mut gateway = ada.listen().await;

    let _ = stop.send(());

    let close = gateway.next_close().await.expect("expected a WebSocket close frame payload");
    assert_eq!(close.code, CloseCode::Away);

    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// An in-flight API call blocked on Postgres finishes cleanly before the draining server exits.
#[sqlx::test]
async fn in_flight_api_call_finishes_before_drain_exits(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, _, stop, task) = start_managed(db.clone(), drain).await;

    let ada = Person::founder(&address, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let general = ada.channel("general").await;

    // Hold the workspace row lock so the upcoming `messages.post` stays genuinely in-flight.
    let mut blocker = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
        .bind(workspace)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *blocker).await.unwrap();

    let caller = ada.clone();
    let post_task = tokio::spawn(async move { caller.post(general, "finish before exit").await });
    wait_for_xact_lock_waiter(&db, &xid).await;

    // Trigger graceful drain while `messages.post` is blocked in Postgres.
    let _ = stop.send(());
    time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished(), "server exited while an API request was still in-flight");

    // Release the workspace lock; the in-flight request must succeed and the server must then exit.
    blocker.commit().await.unwrap();
    let posted = timeout(PATIENCE, post_task).await.unwrap().unwrap();
    assert_eq!(posted.text, "finish before exit");
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// Bot scope refusals count with `outcome="forbidden"`, and webhook calls use the fixed
/// `webhooks.receive` label without exposing webhook IDs or secrets.
#[sqlx::test]
async fn bot_scope_refusals_and_webhooks_record_bounded_metrics(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, metrics_address, stop, task) = start_managed(db, drain).await;
    let http = reqwest::Client::new();

    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    let app =
        owner.call(CreateApp { name: "Alert Bot".into(), description: String::new(), scopes: vec![BotScope::ChannelsRead] }).await.unwrap();
    let token = owner.call(CreateToken { app: app.id, name: "ci".into() }).await.unwrap();
    let bot = Person {
        http: reqwest::Client::new(),
        address: owner.address.clone(),
        token: Some(token.token),
        workspace: owner.workspace.clone(),
    };

    // Bot lacks `MessagesWrite`: RPC rejects by scope before reading JSON and counts `forbidden`.
    assert_eq!(
        bot.refused(Post {
            channel: general,
            text: "nope".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new()
        })
        .await,
        ErrorCode::Forbidden
    );

    // Add bot to #general and exercise both a valid and invalid incoming webhook delivery.
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    let hook = owner.call(CreateWebhook { app: app.id, channel: general, name: "CI".into() }).await.unwrap();

    let ok_resp = http
        .post(format!("http://{address}/hooks/{}/{}", hook.info.id, hook.secret.expose()))
        .json(&serde_json::json!({ "text": "deploy complete" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    let bad_resp = http
        .post(format!("http://{address}/hooks/{}/rvw_wrong_secret", hook.info.id))
        .json(&serde_json::json!({ "text": "denied" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::NOT_FOUND);

    let body = http.get(format!("http://{metrics_address}/metrics")).send().await.unwrap().text().await.unwrap();
    assert!(body.contains(r#"rivet_api_requests_total{method="messages.post",outcome="forbidden"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_requests_total{method="webhooks.receive",outcome="ok"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_requests_total{method="webhooks.receive",outcome="not_found"} 1"#), "{body}");
    assert!(!body.contains(&hook.info.id.to_string()), "webhook ID leaked into metrics:\n{body}");
    assert!(!body.contains(hook.secret.expose()), "webhook secret leaked into metrics:\n{body}");
    assert!(!body.contains("rvw_wrong_secret"), "bad webhook secret leaked into metrics:\n{body}");

    let _ = stop.send(());
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// Revoking a bot token still closes its gateway with `Unauthenticated`, and graceful drain closes
/// remaining bot gateway connections with WebSocket close code `1001` (`Going Away`).
#[sqlx::test]
async fn bot_gateway_handles_revoked_token_and_graceful_drain(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::from_millis(30),
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, _, stop, task) = start_managed(db, drain).await;

    let owner = Person::founder(&address, "Ada").await;
    let app = owner
        .call(CreateApp { name: "Listener Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    let token_revoked = owner.call(CreateToken { app: app.id, name: "revoked".into() }).await.unwrap();
    let token_draining = owner.call(CreateToken { app: app.id, name: "draining".into() }).await.unwrap();

    let bot_revoked = Person {
        http: reqwest::Client::new(),
        address: owner.address.clone(),
        token: Some(token_revoked.token),
        workspace: owner.workspace.clone(),
    };
    let bot_draining = Person {
        http: reqwest::Client::new(),
        address: owner.address.clone(),
        token: Some(token_draining.token),
        workspace: owner.workspace.clone(),
    };

    let mut gw_revoked = bot_revoked.connect(EventSeq::ZERO).await;
    assert!(matches!(gw_revoked.next().await, ServerFrame::Ready { .. }));
    let mut gw_draining = bot_draining.connect(EventSeq::ZERO).await;
    assert!(matches!(gw_draining.next().await, ServerFrame::Ready { .. }));

    // Revoking `token_revoked` must immediately close its socket with `Unauthenticated`.
    owner.call(RevokeToken { token: token_revoked.info.id }).await.unwrap();
    assert!(matches!(gw_revoked.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Draining must close the remaining open bot gateway with close code `1001`.
    let _ = stop.send(());
    let close = gw_draining.next_close().await.expect("expected a WebSocket close frame payload");
    assert_eq!(close.code, CloseCode::Away);

    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// A protected API request without credentials whose body never finishes is refused immediately
/// without waiting for body bytes, and still records the rejected call in metrics.
#[sqlx::test]
async fn unauthenticated_request_with_unfinished_body_is_refused_immediately(db: PgPool) {
    let drain = DrainConfig {
        drain_wait: Duration::ZERO,
        drain_timeout: Duration::from_secs(5),
        gateway_drain_jitter: Duration::ZERO,
        readiness_timeout: Duration::from_secs(2),
    };
    let (address, metrics_address, stop, task) = start_managed(db, drain).await;

    // Promise a 4 KiB body over raw HTTP/1.1 and deliberately send zero body bytes while keeping
    // the socket open. Authentication must reject at once without reading the body.
    let mut stream = TcpStream::connect(&address).await.unwrap();
    stream
        .write_all(b"POST /api/accounts.me HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n")
        .await
        .unwrap();
    stream.flush().await.unwrap();

    let response = timeout(Duration::from_secs(2), async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\r\n\r\n") && text.contains("unauthenticated") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
    .await
    .expect("server waited for the unfinished body instead of refusing immediately");
    assert!(response.starts_with("HTTP/1.1 401"), "expected 401 Unauthorized, got:\n{response}");
    assert!(response.contains("unauthenticated"), "expected unauthenticated error body, got:\n{response}");
    drop(stream);

    let http = reqwest::Client::new();
    let body = http.get(format!("http://{metrics_address}/metrics")).send().await.unwrap().text().await.unwrap();
    assert!(body.contains(r#"rivet_api_requests_total{method="accounts.me",outcome="unauthenticated"} 1"#), "{body}");
    assert!(body.contains(r#"rivet_api_request_duration_seconds_count{method="accounts.me",outcome="unauthenticated"} 1"#), "{body}");

    let _ = stop.send(());
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}

/// The oldest-due-age gauge stays non-zero when the only workspace with overdue work is waiting in
/// retry backoff, and returns to zero once the work succeeds.
#[sqlx::test]
async fn oldest_due_gauge_reports_overdue_work_during_retry_backoff(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock: clock.clone(),
        drain: DrainConfig {
            drain_wait: Duration::ZERO,
            drain_timeout: Duration::from_secs(5),
            gateway_drain_jitter: Duration::ZERO,
            readiness_timeout: Duration::from_secs(2),
        },
        ..AppOptions::default()
    };
    let (address, metrics_address, stop, task) = start_managed_with(db.clone(), options).await;
    let http = reqwest::Client::new();

    let ada = Person::founder(&address, "Ada").await;
    let due_at = clock.now().checked_add(SignedDuration::from_secs(10)).unwrap();
    ada.call(CreateReminder { text: "overdue reminder".into(), due_at, message: None }).await.unwrap();

    // Force `reminders` updates to fail so Ada's workspace enters retry backoff.
    sqlx::query(
        "create function fail_reminder_update() returns trigger language plpgsql as $$
         begin
             raise exception 'simulated reminder failure';
         end;
         $$",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "create trigger fail_reminder_update_trig
           before update on reminders
           for each row execute function fail_reminder_update()",
    )
    .execute(&db)
    .await
    .unwrap();

    // Advance the clock past `due_at` so the reminder is ~20 seconds overdue.
    clock.advance(Duration::from_secs(30));

    // Wait for a pass that fails (putting Ada's workspace into backoff), then wait for a later
    // pass that completes without another failure (proving Ada's workspace was skipped).
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let mut observed_after_fail: Option<(u64, u64)> = None;
    let age_while_skipped = loop {
        let body = http.get(format!("http://{metrics_address}/metrics")).send().await.unwrap().text().await.unwrap();
        let runs = metric_value(&body, r#"rivet_worker_runs_total{worker="reminders_due"} "#) as u64;
        let failures = metric_value(&body, r#"rivet_worker_failures_total{worker="reminders_due"} "#) as u64;
        let age = metric_value(&body, r#"rivet_worker_oldest_due_age_seconds{worker="reminders_due"} "#);

        if failures >= 1 {
            match observed_after_fail {
                None => observed_after_fail = Some((runs, failures)),
                Some((_, prev_failures)) if failures > prev_failures => {
                    observed_after_fail = Some((runs, failures));
                }
                Some((prev_runs, _)) if runs > prev_runs => break age,
                Some(_) => {}
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "reminders_due never ran a skipped pass during backoff");
        time::sleep(Duration::from_millis(50)).await;
    };
    assert!(age_while_skipped >= 15.0, "expected overdue age >= 15s while workspace was in retry backoff, got {age_while_skipped}");

    // Remove the failure trigger and advance past the backoff cooldown; the reminder must fire and
    // clear the oldest-due gauge back to zero.
    sqlx::query("drop trigger fail_reminder_update_trig on reminders").execute(&db).await.unwrap();
    sqlx::query("drop function fail_reminder_update()").execute(&db).await.unwrap();
    clock.advance(Duration::from_secs(65));

    let clear_deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let body = http.get(format!("http://{metrics_address}/metrics")).send().await.unwrap().text().await.unwrap();
        let age = metric_value(&body, r#"rivet_worker_oldest_due_age_seconds{worker="reminders_due"} "#);
        if age == 0.0 {
            break;
        }
        assert!(tokio::time::Instant::now() < clear_deadline, "reminders_due oldest age stayed {age} after recovery");
        time::sleep(Duration::from_millis(50)).await;
    }

    let _ = stop.send(());
    timeout(PATIENCE, task).await.unwrap().unwrap().unwrap();
}
