//! Outgoing signed app event subscriptions: URL challenges, HMAC-SHA256 signatures, secret
//! rotation, retries with `Retry-After`, HTTP 410 termination, auto-pausing, per-channel ordering,
//! multi-server takeover, live permission checks, SSRF safety, loop prevention, and trim safety.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::hmac;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, LOCATION, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rivet_core::account::Secret;
use rivet_core::admin::ListAuditLog;
use rivet_core::apps::{
    APP_EVENT_ID_HEADER, APP_EVENT_SCHEMA_VERSION, APP_EVENT_SIGNATURE_HEADER, APP_EVENT_TIMESTAMP_HEADER, AppEventPayload,
    AppEventRequest, AppEventType, BotScope, ChallengeResponse, Create as CreateApp, CreateToken, CreateWebhook, GetEvents, RemoveEvents,
    RotateEventsSecret, SetEvents, SetEventsPaused, TestEvents, Update as UpdateApp,
};
use rivet_core::channel::{
    Archive, Create as CreateChannel, Invite as InviteToChannel, Join, Leave, Remove as RemoveFromChannel, Update as UpdateChannel,
};
use rivet_core::compliance::{CreateHold, HoldTarget};
use rivet_core::message::{Delete as DeleteMessage, Edit as EditMessage, Post as PostMessage, React};
use rivet_core::workspace::Role;
use rivet_core::{AppEventId, ErrorCode};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::apps::AppEventsOptions;
use rivet_server::bus::Bus;
use rivet_server::compliance::{ComplianceOptions, trim_events_once};
use rivet_server::mail::Mailer;
use rivet_server::totp::SecretKey;
use sqlx::PgPool;
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::harness::{MailBox, PATIENCE, Person, SECRET_KEY, serve, serve_with, server_pool};

/// One HTTP request captured by [`LocalReceiver`].
#[derive(Clone, Debug)]
struct CapturedRequest {
    /// Value of `X-Rivet-Timestamp`, if present.
    timestamp: Option<String>,
    /// Value of `X-Rivet-Signature`, if present.
    signature: Option<String>,
    /// Value of `X-Rivet-Event-Id`, if present.
    event_id: Option<String>,
    /// Raw JSON body bytes exactly as sent over the wire.
    raw_body: Vec<u8>,
    /// Parsed [`AppEventRequest`], if valid JSON.
    parsed: Option<AppEventRequest>,
}

/// Scripted HTTP response popped from [`ReceiverState::scripted`] for event/test requests.
enum ScriptedResponse {
    /// Respond immediately with this HTTP status code.
    Status(StatusCode),
    /// Respond with this HTTP status code and `Retry-After` header.
    RetryAfter(StatusCode, String),
    /// Signal `arrived`, wait for `release`, then respond with `status`.
    Hold {
        /// Notified as soon as the request reaches the receiver.
        arrived: Arc<Notify>,
        /// Released by the test to unblock the response.
        release: Arc<Notify>,
        /// Status returned once released.
        status: StatusCode,
    },
}

/// Shared state behind [`LocalReceiver`].
#[derive(Clone, Default)]
struct ReceiverState {
    /// Every request received on `/events` in arrival order.
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    /// FIFO queue of scripted responses for non-challenge requests on `/events`.
    scripted: Arc<Mutex<VecDeque<ScriptedResponse>>>,
    /// Optional secret that `/events` checks on `url_verification` challenges before echoing.
    verify_challenge_secret: Arc<Mutex<Option<Secret>>>,
    /// Optional alternate loopback address used by `/redir-cross-host`.
    other_addr: Option<SocketAddr>,
    /// Notified whenever any request is recorded on `/events`.
    notify: Arc<Notify>,
}

/// Small local HTTP receiver serving signed event callbacks and failure/redirect test routes.
struct LocalReceiver {
    /// Bound `127.0.0.1:<port>` address.
    addr: SocketAddr,
    /// Shared captured requests and response scripts.
    state: ReceiverState,
    /// Background Axum task aborted on drop.
    task: tokio::task::JoinHandle<()>,
}

impl LocalReceiver {
    /// Starts a new local receiver on an ephemeral loopback port.
    async fn start(other_addr: Option<SocketAddr>) -> Self {
        let state = ReceiverState { other_addr, ..ReceiverState::default() };
        let router = Router::new()
            .route("/events", post(handle_events))
            .route("/bad-challenge", post(handle_bad_challenge))
            .route("/non-json", post(handle_non_json))
            .route("/status-500", post(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route("/redir-same-host", post(handle_redir_same_host))
            .route("/redir-cross-host", post(handle_redir_cross_host))
            .route("/redir-private", post(handle_redir_private))
            .route("/redir-302", post(handle_redir_302))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { addr, state, task }
    }

    /// Formats a local HTTP URL for `path` on this receiver.
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Enqueues one scripted response for the next non-challenge request to `/events`.
    fn push_response(&self, response: ScriptedResponse) {
        self.state.scripted.lock().unwrap().push_back(response);
    }

    /// Requires `/events` to verify the HMAC signature on `url_verification` against `secret`.
    fn require_challenge_secret(&self, secret: Option<Secret>) {
        *self.state.verify_challenge_secret.lock().unwrap() = secret;
    }

    /// Returns a snapshot of all requests captured on `/events`.
    fn requests(&self) -> Vec<CapturedRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    /// Returns all captured `AppEventRequest::Event` callbacks on `/events`.
    fn events(&self) -> Vec<CapturedRequest> {
        self.requests().into_iter().filter(|req| matches!(req.parsed, Some(AppEventRequest::Event { .. }))).collect()
    }

    /// Waits until `/events` has recorded at least `want` event callbacks.
    async fn wait_events(&self, want: usize) -> Vec<CapturedRequest> {
        self.wait_events_until(|events| events.len() >= want).await
    }

    /// Waits until `predicate` returns `true` for the captured event callbacks on `/events`.
    async fn wait_events_until(&self, predicate: impl Fn(&[CapturedRequest]) -> bool) -> Vec<CapturedRequest> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            let notified = self.state.notify.notified();
            let current = self.events();
            if predicate(&current) {
                return current;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for expected app events (got {})", current.len());
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }
}

impl Drop for LocalReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Main receiver handler for `/events`: answers signed challenges and runs scripted responses.
async fn handle_events(State(state): State<ReceiverState>, headers: HeaderMap, body: Bytes) -> Response {
    let timestamp = headers.get(APP_EVENT_TIMESTAMP_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let signature = headers.get(APP_EVENT_SIGNATURE_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let event_id = headers.get(APP_EVENT_ID_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let parsed: Option<AppEventRequest> = serde_json::from_slice(&body).ok();

    let captured = CapturedRequest {
        timestamp: timestamp.clone(),
        signature: signature.clone(),
        event_id,
        raw_body: body.to_vec(),
        parsed: parsed.clone(),
    };
    state.requests.lock().unwrap().push(captured);
    state.notify.notify_waiters();

    if let Some(AppEventRequest::UrlVerification { challenge, .. }) = parsed {
        if let Some(expected_secret) = state.verify_challenge_secret.lock().unwrap().clone() {
            let valid = match (timestamp.as_deref(), signature.as_deref()) {
                (Some(ts), Some(sig)) => verify_hmac(&expected_secret, ts, &body, sig),
                _ => false,
            };
            if !valid {
                return (StatusCode::UNAUTHORIZED, "bad signature").into_response();
            }
        }
        let reply = serde_json::to_vec(&ChallengeResponse { challenge }).unwrap();
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        return (StatusCode::OK, resp_headers, reply).into_response();
    }

    let next = state.scripted.lock().unwrap().pop_front();
    match next {
        Some(ScriptedResponse::Status(code)) => code.into_response(),
        Some(ScriptedResponse::RetryAfter(code, value)) => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(RETRY_AFTER, value.parse().unwrap());
            (code, resp_headers, "slow down").into_response()
        }
        Some(ScriptedResponse::Hold { arrived, release, status }) => {
            arrived.notify_one();
            release.notified().await;
            status.into_response()
        }
        None => (StatusCode::OK, r#"{"ok":true}"#).into_response(),
    }
}

/// Echoes the wrong challenge token so URL verification must fail.
async fn handle_bad_challenge() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    (StatusCode::OK, headers, r#"{"challenge":"wrong-token"}"#).into_response()
}

/// Answers HTTP 200 with non-JSON text so URL verification must fail.
async fn handle_non_json() -> Response {
    (StatusCode::OK, "plain text").into_response()
}

/// Redirects with 307 to `/events` on the same host (permitted).
async fn handle_redir_same_host() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "/events".parse().unwrap());
    (StatusCode::TEMPORARY_REDIRECT, headers).into_response()
}

/// Redirects with 307 to a different loopback host/port (must be refused).
async fn handle_redir_cross_host(State(state): State<ReceiverState>) -> Response {
    let target = format!("http://{}/events", state.other_addr.unwrap());
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, target.parse().unwrap());
    (StatusCode::TEMPORARY_REDIRECT, headers).into_response()
}

/// Redirects with 307 to an RFC 1918 private address (must be refused).
async fn handle_redir_private() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "https://10.0.0.1/events".parse().unwrap());
    (StatusCode::TEMPORARY_REDIRECT, headers).into_response()
}

/// Redirects with 302 (must be refused on POST).
async fn handle_redir_302() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "/events".parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Independently verifies `X-Rivet-Signature` in constant time against `secret`, `timestamp`, and
/// raw request `body`, matching the receiver contract documented in `docs/app-events.md`.
fn verify_hmac(secret: &Secret, timestamp: &str, body: &[u8], signature_header: &str) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.expose().as_bytes());
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(b"v1:");
    ctx.update(timestamp.as_bytes());
    ctx.update(b":");
    ctx.update(body);
    let tag = ctx.sign();
    let mut expected = String::with_capacity(64);
    for byte in tag.as_ref() {
        let _ = write!(&mut expected, "{byte:02x}");
    }
    let expected_bytes = expected.as_bytes();
    signature_header.split(',').map(str::trim).any(|entry| {
        entry.strip_prefix("v1=").is_some_and(|hex| hex.len() == expected_bytes.len() && bool::from(hex.as_bytes().ct_eq(expected_bytes)))
    })
}

/// Starts a server configured with custom `AppOptions` and returns `(address, App)`.
async fn serve_app(db: PgPool, bus: Bus, options: AppOptions) -> (String, App) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let db = server_pool(&db);
    let shutdown_db = db.clone();
    let app = App::with_options(db, bus, options);
    let router_app = app.clone();
    let drain = Arc::clone(&app.drain);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router_app.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                drain.begin_stop();
            })
            .await;
    });
    (address, app)
}

/// Builds fast test [`AppEventsOptions`] allowing `targets`.
fn test_event_options(targets: Vec<SocketAddr>) -> AppEventsOptions {
    AppEventsOptions {
        poll_interval: Duration::from_millis(50),
        retry_base_delay: Duration::from_secs(2),
        retry_max_delay: Duration::from_secs(60),
        max_retry_after: Duration::from_secs(120),
        allowed_loopback_targets: targets,
        ..AppEventsOptions::default()
    }
}

/// Waits until `apps.getEvents` has recorded at least `min_deliveries` history entries so
/// `finish_delivery` has committed before advancing the test clock.
async fn wait_history_len(owner: &Person, app_id: rivet_core::BotAppId, min_deliveries: usize) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let info = owner.call(GetEvents { app: app_id, delivery_limit: Some(100) }).await.unwrap();
        if info.deliveries.len() >= min_deliveries {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {min_deliveries} delivery history rows (got {})",
            info.deliveries.len()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Builds a [`Person`] handle authenticating with a bot token in `owner`'s workspace.
fn bot_client(owner: &Person, token: Secret) -> Person {
    Person { http: reqwest::Client::new(), address: owner.address.clone(), token: Some(token), workspace: owner.workspace.clone() }
}

/// Verifies URL challenges (both pre-provisioned secret and one-step creation), signatures,
/// scope validation, `apps.testEvents`, secret encryption at rest, and audit log hygiene.
#[sqlx::test]
async fn url_challenge_signatures_test_event_and_audit_hygiene(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let secret_key = SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap();
    let options = AppOptions {
        secret_key: Some(secret_key),
        app_events: test_event_options(vec![receiver.addr]),
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db.clone(), Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let guest = owner.invite("Eve", Role::Guest).await;

    let app = owner
        .call(CreateApp { name: "Events Bot".into(), description: "Receives signed events".into(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();

    // Missing scope or empty event list are refused before touching the network.
    assert_eq!(owner.refused(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![] }).await, ErrorCode::Invalid);
    assert_eq!(
        owner.refused(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::ChannelCreated] }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        owner.refused(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::MemberJoinedWorkspace] }).await,
        ErrorCode::Forbidden
    );

    // Guests and bot tokens can never manage app events.
    assert_eq!(guest.refused(GetEvents { app: app.id, delivery_limit: None }).await, ErrorCode::Forbidden);
    let bot_token = owner.call(CreateToken { app: app.id, name: "Bot".into() }).await.unwrap();
    let bot = bot_client(&owner, bot_token.token);
    assert_eq!(bot.refused(GetEvents { app: app.id, delivery_limit: None }).await, ErrorCode::Forbidden);

    // Bad challenge responses are refused without saving the subscription.
    for bad_path in ["/bad-challenge", "/non-json", "/status-500"] {
        assert_eq!(
            owner.refused(SetEvents { app: app.id, url: receiver.url(bad_path), events: vec![AppEventType::MessagePosted] }).await,
            ErrorCode::Invalid
        );
    }
    let empty_state = owner.call(GetEvents { app: app.id, delivery_limit: None }).await.unwrap();
    assert!(empty_state.subscription.is_none());
    assert!(!empty_state.has_signing_secret);

    // Pre-provision a signing secret so the receiver can verify the HMAC signature on the initial challenge.
    let rotated = owner.call(RotateEventsSecret { app: app.id }).await.unwrap();
    assert!(rotated.secret.expose().starts_with("rves_"));
    assert!(rotated.previous_expires_at.is_none());
    receiver.require_challenge_secret(Some(rotated.secret.clone()));

    // Confirm the signing secret is encrypted at rest when `RIVET_SECRET_KEY` is configured.
    let (stored_bytes, stored_enc): (Vec<u8>, bool) =
        sqlx::query_as("select signing_secret, signing_secret_encrypted from app_event_secrets where app_id = $1")
            .bind(app.id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(stored_enc);
    assert_ne!(stored_bytes.as_slice(), rotated.secret.expose().as_bytes());

    let configured = owner
        .call(SetEvents {
            app: app.id,
            url: receiver.url("/events"),
            events: vec![AppEventType::MessagePosted, AppEventType::MessagePosted],
        })
        .await
        .unwrap();
    assert!(configured.signing_secret.is_none(), "pre-provisioned secret is not shown a second time");
    assert_eq!(configured.subscription.events, vec![AppEventType::MessagePosted]);
    assert!(!configured.subscription.paused);

    // Send a signed synthetic test event and verify signature + delivery history.
    let test_out = owner.call(TestEvents { app: app.id }).await.unwrap();
    assert!(test_out.ok);
    assert_eq!(test_out.status_code, Some(200));
    let test_req = receiver
        .requests()
        .into_iter()
        .find(|r| matches!(r.parsed, Some(AppEventRequest::Test { event_id, .. }) if event_id == test_out.event_id))
        .expect("receiver got test request");
    assert_eq!(test_req.event_id.as_deref(), Some(test_out.event_id.to_string().as_str()));
    assert!(verify_hmac(
        &rotated.secret,
        test_req.timestamp.as_deref().unwrap(),
        &test_req.raw_body,
        test_req.signature.as_deref().unwrap()
    ));

    let state = owner.call(GetEvents { app: app.id, delivery_limit: Some(10) }).await.unwrap();
    assert!(state.has_signing_secret);
    assert_eq!(state.deliveries.len(), 1);
    assert_eq!(state.deliveries[0].event_type, "test");
    assert!(state.deliveries[0].succeeded);
    assert_eq!(state.deliveries[0].status_code, Some(200));

    // One-step creation on a second app generates and returns the signing secret once.
    receiver.require_challenge_secret(None);
    let app2 = owner
        .call(CreateApp { name: "One Step Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    let one_step =
        owner.call(SetEvents { app: app2.id, url: receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();
    let one_step_secret = one_step.signing_secret.expect("initial one-step setup returns secret once");
    assert!(one_step_secret.expose().starts_with("rves_"));

    // Pause, resume, and remove the subscription.
    let paused = owner.call(SetEventsPaused { app: app.id, paused: true }).await.unwrap();
    assert!(paused.paused);
    assert!(paused.pause_reason.is_some());
    let resumed = owner.call(SetEventsPaused { app: app.id, paused: false }).await.unwrap();
    assert!(!resumed.paused);
    owner.call(RemoveEvents { app: app.id }).await.unwrap();
    let removed = owner.call(GetEvents { app: app.id, delivery_limit: None }).await.unwrap();
    assert!(removed.subscription.is_none());
    assert!(!removed.has_signing_secret);

    // Audit log records every lifecycle action and never leaks URLs or secrets.
    let audit = owner.call(ListAuditLog::default()).await.unwrap();
    let actions: Vec<&str> = audit.entries.iter().map(|e| e.action.as_str()).collect();
    for expected in [
        "app.events_secret_rotated",
        "app.events_configured",
        "app.events_tested",
        "app.events_paused",
        "app.events_resumed",
        "app.events_removed",
    ] {
        assert!(actions.contains(&expected), "missing audit action {expected} in {actions:?}");
    }
    let audit_json = serde_json::to_string(&audit).unwrap();
    assert!(!audit_json.contains(rotated.secret.expose()));
    assert!(!audit_json.contains(one_step_secret.expose()));
    assert!(!audit_json.contains("rves_"));
    assert!(!audit_json.contains(&receiver.url("/events")));
}

/// Verifies every supported workspace event type delivers a signed version-1 public payload.
#[sqlx::test]
async fn all_workspace_event_types_deliver_signed_public_payloads(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let options = AppOptions {
        app_events: test_event_options(vec![receiver.addr]),
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let ben = owner.invite("Ben", Role::Member).await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp {
            name: "All Events Bot".into(),
            description: String::new(),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::PeopleRead],
        })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();

    let configured = owner
        .call(SetEvents {
            app: app.id,
            url: receiver.url("/events"),
            events: vec![
                AppEventType::MessagePosted,
                AppEventType::MessageEdited,
                AppEventType::MessageDeleted,
                AppEventType::AppMention,
                AppEventType::ReactionAdded,
                AppEventType::ReactionRemoved,
                AppEventType::MemberJoinedChannel,
                AppEventType::MemberLeftChannel,
                AppEventType::ChannelCreated,
                AppEventType::ChannelRenamed,
                AppEventType::ChannelArchived,
                AppEventType::MemberJoinedWorkspace,
            ],
        })
        .await
        .unwrap();
    let secret = configured.signing_secret.unwrap();

    // 1. Message posted mentioning the bot -> both `message.posted` and `app.mention`.
    let posted = owner.post(general, &format!("Hey <@{}> ship it", app.bot_member)).await;
    // 2. Edit the message -> `message.edited`.
    owner.call(EditMessage { message: posted.id, text: format!("Hey <@{}> shipped!", app.bot_member), blocks: None }).await.unwrap();
    // 3. Thread reply updates the root's reply count, which must NOT trigger a fake `message.edited`.
    let reply = owner
        .call(PostMessage {
            channel: general,
            text: "Following up".into(),
            thread: Some(posted.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    // 4. Add and remove reaction on `posted` (which stays live) -> `reaction.added` and `reaction.removed`.
    owner.call(React { message: posted.id, emoji: "tada".into(), on: true }).await.unwrap();
    owner.call(React { message: posted.id, emoji: "tada".into(), on: false }).await.unwrap();
    // 5. Delete reply -> `message.deleted`.
    owner.call(DeleteMessage { message: reply.id }).await.unwrap();
    // 6. Create, join, leave, rename, archive a public channel.
    let releases =
        owner.call(CreateChannel { name: "releases".into(), purpose: "Deploys".into(), private: false }).await.unwrap().channel.id;
    owner.call(InviteToChannel { channel: releases, members: vec![app.bot_member] }).await.unwrap();
    ben.call(Join { channel: releases }).await.unwrap();
    ben.call(Leave { channel: releases }).await.unwrap();
    owner.call(UpdateChannel { channel: releases, name: Some("deploys".into()), topic: None, purpose: None }).await.unwrap();
    owner.call(Archive { channel: releases }).await.unwrap();
    // 7. Invite a new member to the workspace -> `member.joined_workspace`.
    let cara = owner.invite("Cara", Role::Member).await;

    // Wait until every expected event type has arrived.
    let expected_types = [
        AppEventType::MessagePosted,
        AppEventType::MessageEdited,
        AppEventType::MessageDeleted,
        AppEventType::AppMention,
        AppEventType::ReactionAdded,
        AppEventType::ReactionRemoved,
        AppEventType::MemberJoinedChannel,
        AppEventType::MemberLeftChannel,
        AppEventType::ChannelCreated,
        AppEventType::ChannelRenamed,
        AppEventType::ChannelArchived,
        AppEventType::MemberJoinedWorkspace,
    ];
    let captured = receiver
        .wait_events_until(|events| {
            let seen: HashSet<AppEventType> = events
                .iter()
                .filter_map(|req| match &req.parsed {
                    Some(AppEventRequest::Event { event, .. }) => Some(event.event_type()),
                    _ => None,
                })
                .collect();
            expected_types.iter().all(|ty| seen.contains(ty))
        })
        .await;

    let mut seen_types = HashSet::new();
    let mut edited_count = 0usize;
    for req in &captured {
        assert!(verify_hmac(&secret, req.timestamp.as_deref().unwrap(), &req.raw_body, req.signature.as_deref().unwrap()));
        let Some(AppEventRequest::Event { schema_version, event, .. }) = &req.parsed else {
            panic!("expected event request");
        };
        assert_eq!(*schema_version, APP_EVENT_SCHEMA_VERSION);
        seen_types.insert(event.event_type());
        match event {
            AppEventPayload::MessageEdited { message } => {
                edited_count += 1;
                assert_eq!(message.id, posted.id);
                assert!(message.text.contains("shipped!"));
            }
            AppEventPayload::MessageDeleted { message_id, .. } => {
                assert_eq!(*message_id, reply.id);
                assert!(!String::from_utf8_lossy(&req.raw_body).contains("Following up"));
            }
            AppEventPayload::ChannelRenamed { channel } => assert_eq!(channel.name, "deploys"),
            AppEventPayload::ChannelArchived { channel } => assert!(channel.archived),
            AppEventPayload::MemberJoinedWorkspace { member } => assert_eq!(member.id, cara.member()),
            _ => {}
        }
    }
    assert_eq!(edited_count, 1, "thread reply must not emit a duplicate message.edited");
    for expected in expected_types {
        assert!(seen_types.contains(&expected), "missing delivered event type {expected:?} in {seen_types:?}");
    }
}

/// Verifies secret rotation signs with both the new and previous secrets during the grace window,
/// then signs only with the new secret once the window expires.
#[sqlx::test]
async fn secret_rotation_signs_with_both_during_grace_window_then_only_new(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let clock = Clock::default();
    let options = AppOptions {
        clock: clock.clone(),
        app_events: AppEventsOptions { secret_rotation_grace: Duration::from_secs(60), ..test_event_options(vec![receiver.addr]) },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp { name: "Rotate Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();

    let secret_1 = owner
        .call(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::MessagePosted] })
        .await
        .unwrap()
        .signing_secret
        .unwrap();

    let rotated = owner.call(RotateEventsSecret { app: app.id }).await.unwrap();
    let secret_2 = rotated.secret;
    assert!(rotated.previous_expires_at.is_some());

    // Inside grace window: signature header carries BOTH new and old signatures.
    owner.post(general, "during overlap").await;
    let during = receiver.wait_events(1).await;
    let req1 = &during[0];
    let sig1 = req1.signature.as_deref().unwrap();
    let ts1 = req1.timestamp.as_deref().unwrap();
    assert_eq!(sig1.split(',').count(), 2);
    assert!(verify_hmac(&secret_2, ts1, &req1.raw_body, sig1));
    assert!(verify_hmac(&secret_1, ts1, &req1.raw_body, sig1));

    // Past grace window: signature header carries ONLY the new secret.
    clock.advance(Duration::from_secs(65));
    owner.post(general, "after overlap").await;
    let after = receiver.wait_events(2).await;
    let req2 = &after[1];
    let sig2 = req2.signature.as_deref().unwrap();
    let ts2 = req2.timestamp.as_deref().unwrap();
    assert_eq!(sig2.split(',').count(), 1);
    assert!(verify_hmac(&secret_2, ts2, &req2.raw_body, sig2));
    assert!(!verify_hmac(&secret_1, ts2, &req2.raw_body, sig2));
}

/// Verifies retries with stable event IDs, `Retry-After` delays, auto-pausing with manager email
/// notifications and resume, and permanent removal on HTTP 410 Gone.
#[sqlx::test]
async fn retries_retry_after_auto_pause_and_410_gone(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let clock = Clock::default();
    let mailbox = MailBox::new();
    let options = AppOptions {
        clock: clock.clone(),
        mailer: Mailer::folder(mailbox.path()).unwrap(),
        app_events: AppEventsOptions {
            max_attempts: 5,
            pause_after_failures: 3,
            retry_base_delay: Duration::from_secs(2),
            retry_max_delay: Duration::from_secs(60),
            max_retry_after: Duration::from_secs(120),
            ..test_event_options(vec![receiver.addr])
        },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    // Signing up sends its own email. Take it now, so that the next one is about the app.
    let _ada_verify = mailbox.next_email().await;
    let general = owner.channel("general").await;

    let app =
        owner.call(CreateApp { name: "Retry Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] }).await.unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    owner.call(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // 1. Retries + Retry-After + stable event_id across attempts.
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    receiver.push_response(ScriptedResponse::RetryAfter(StatusCode::TOO_MANY_REQUESTS, "30".into()));
    receiver.push_response(ScriptedResponse::Status(StatusCode::OK));

    owner.post(general, "retry me").await;
    let first = receiver.wait_events(1).await;
    let first_id = first[0].event_id.clone().unwrap();
    wait_history_len(&owner, app.id, 1).await;

    // Advance past base backoff (2s) so attempt 2 runs and hits `429 Retry-After: 30`.
    clock.advance(Duration::from_secs(3));
    let second = receiver.wait_events(2).await;
    assert_eq!(second[1].event_id.as_deref(), Some(first_id.as_str()));
    wait_history_len(&owner, app.id, 2).await;

    // Advance only 10s (< 30s Retry-After): attempt 3 must NOT happen yet.
    clock.advance(Duration::from_secs(10));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(receiver.events().len(), 2, "must honour Retry-After delay");

    // Advance past the 30s Retry-After window: attempt 3 succeeds with the same event_id.
    clock.advance(Duration::from_secs(25));
    let third = receiver.wait_events(3).await;
    assert_eq!(third[2].event_id.as_deref(), Some(first_id.as_str()));
    wait_history_len(&owner, app.id, 3).await;

    let history = owner.call(GetEvents { app: app.id, delivery_limit: Some(10) }).await.unwrap();
    assert_eq!(history.subscription.as_ref().unwrap().consecutive_failures, 0);
    assert_eq!(history.deliveries.len(), 3);
    assert_eq!(history.deliveries[0].status_code, Some(200));
    assert_eq!(history.deliveries[1].status_code, Some(429));
    assert_eq!(history.deliveries[2].status_code, Some(500));

    // 2. Auto-pause after 3 consecutive failures + manager email + manual resume.
    receiver.push_response(ScriptedResponse::Status(StatusCode::BAD_GATEWAY));
    receiver.push_response(ScriptedResponse::Status(StatusCode::BAD_GATEWAY));
    receiver.push_response(ScriptedResponse::Status(StatusCode::BAD_GATEWAY));
    receiver.push_response(ScriptedResponse::Status(StatusCode::OK));

    owner.post(general, "cause pause").await;
    receiver.wait_events(4).await;
    wait_history_len(&owner, app.id, 4).await;
    clock.advance(Duration::from_secs(5));
    receiver.wait_events(5).await;
    wait_history_len(&owner, app.id, 5).await;
    clock.advance(Duration::from_secs(10));
    receiver.wait_events(6).await;

    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let info = owner.call(GetEvents { app: app.id, delivery_limit: None }).await.unwrap();
        if info.subscription.as_ref().is_some_and(|s| s.paused) {
            assert_eq!(info.subscription.as_ref().unwrap().consecutive_failures, 3);
            assert!(info.subscription.as_ref().unwrap().pause_reason.as_deref().unwrap().contains("HTTP 502"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "subscription should have auto-paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let pause_email = mailbox.next_email().await;
    assert!(pause_email.contains("Retry Bot"), "email should name the app: {pause_email}");
    assert!(pause_email.contains("HTTP 502"), "email should explain why: {pause_email}");
    assert!(!pause_email.contains(&receiver.url("/events")), "email must not expose receiver URL");

    // Resume and confirm the pending event delivers cleanly.
    owner.call(SetEventsPaused { app: app.id, paused: false }).await.unwrap();
    receiver.wait_events(7).await;

    // 3. HTTP 410 Gone ends the subscription permanently and notifies managers while preserving history.
    receiver.push_response(ScriptedResponse::Status(StatusCode::GONE));
    owner.post(general, "gone now").await;
    receiver.wait_events(8).await;

    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let info = owner.call(GetEvents { app: app.id, delivery_limit: Some(10) }).await.unwrap();
        if info.subscription.is_none() {
            assert!(!info.has_signing_secret);
            assert_eq!(info.deliveries[0].status_code, Some(410));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "410 should have removed the subscription");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ended_email = mailbox.next_email().await;
    assert!(ended_email.contains("410 Gone"));
}

/// Verifies live delivery-time authorization: leaving a channel, losing a scope, private channel
/// isolation, deleted messages (even under legal hold), and cross-workspace isolation.
#[sqlx::test]
async fn live_permissions_private_channels_deleted_messages_and_workspace_isolation(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let clock = Clock::default();
    let options = AppOptions {
        clock: clock.clone(),
        app_events: AppEventsOptions { retry_base_delay: Duration::from_secs(10), ..test_event_options(vec![receiver.addr]) },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let other_owner = Person::founder(&address, "Zoe").await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp {
            name: "Scoped Bot".into(),
            description: String::new(),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead],
        })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();

    owner
        .call(SetEvents {
            app: app.id,
            url: receiver.url("/events"),
            events: vec![
                AppEventType::MessagePosted,
                AppEventType::MessageDeleted,
                AppEventType::ChannelCreated,
                AppEventType::ChannelRenamed,
                AppEventType::ChannelArchived,
            ],
        })
        .await
        .unwrap();

    // Another workspace cannot see or touch Ada's app subscription, and its events never leak.
    assert_eq!(other_owner.refused(GetEvents { app: app.id, delivery_limit: None }).await, ErrorCode::NotFound);
    assert_eq!(other_owner.refused(RemoveEvents { app: app.id }).await, ErrorCode::NotFound);
    let other_general = other_owner.channel("general").await;
    other_owner.post(other_general, "foreign workspace secret").await;

    // Private channel without bot: messages, renames, and archive must NEVER be delivered.
    let secret_ch =
        owner.call(CreateChannel { name: "top-secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    owner.post(secret_ch, "private without bot").await;
    owner.call(UpdateChannel { channel: secret_ch, name: Some("still-secret".into()), topic: None, purpose: None }).await.unwrap();
    owner.call(Archive { channel: secret_ch }).await.unwrap();

    // Private channel WITH bot: messages ARE delivered until the bot is removed.
    let team_priv =
        owner.call(CreateChannel { name: "team-private".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    owner.call(InviteToChannel { channel: team_priv, members: vec![app.bot_member] }).await.unwrap();
    owner.post(team_priv, "allowed private message").await;
    receiver
        .wait_events_until(|events| {
            events.iter().any(|r| {
                matches!(&r.parsed, Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) if message.text == "allowed private message")
            })
        })
        .await;

    // 1. Bot leaves channel while a delivery is waiting for retry -> pending retry is dropped at once.
    let before_1 = owner.call(GetEvents { app: app.id, delivery_limit: Some(100) }).await.unwrap().deliveries.len();
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    owner.post(team_priv, "queued before removal").await;
    wait_history_len(&owner, app.id, before_1 + 1).await;
    owner.call(RemoveFromChannel { channel: team_priv, member: app.bot_member }).await.unwrap();
    owner.post(team_priv, "posted after removal").await;
    clock.advance(Duration::from_secs(20));

    // 2. App loses `messages:read` scope while a delivery is waiting for retry -> dropped at once.
    let before_2 = owner.call(GetEvents { app: app.id, delivery_limit: Some(100) }).await.unwrap().deliveries.len();
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    owner.post(general, "queued before scope drop").await;
    wait_history_len(&owner, app.id, before_2 + 1).await;
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::ChannelsRead]) }).await.unwrap();
    owner.post(general, "posted without scope").await;
    // Deliveries of one channel keep their order, and a rename needs only `channels:read`. When the
    // rename arrives, the worker has dropped both messages, so it's safe to give the scope back.
    owner.call(UpdateChannel { channel: general, name: Some("town-square".into()), topic: None, purpose: None }).await.unwrap();
    clock.advance(Duration::from_secs(20));
    wait_history_len(&owner, app.id, before_2 + 2).await;

    // 3. Restore scope, place a legal hold on #general, fail first try, then delete message before retry:
    //    the held message's text MUST NOT be resent on retry.
    owner
        .call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::ChannelsRead, BotScope::MessagesRead]) })
        .await
        .unwrap();
    owner
        .call(CreateHold { name: "Audit Hold".into(), reason: "Keep records".into(), target: HoldTarget::Channel(general) })
        .await
        .unwrap();
    let before_3 = owner.call(GetEvents { app: app.id, delivery_limit: Some(100) }).await.unwrap().deliveries.len();
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    let doomed = owner.post(general, "held secret text").await;
    wait_history_len(&owner, app.id, before_3 + 1).await;
    owner.call(DeleteMessage { message: doomed.id }).await.unwrap();
    clock.advance(Duration::from_secs(20));

    // Post a final fence message and verify nothing forbidden ever leaked.
    owner.post(general, "final fence").await;
    let all = receiver
        .wait_events_until(|events| {
            events.iter().any(|r| {
                matches!(&r.parsed, Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) if message.text == "final fence")
            })
        })
        .await;
    // Expected: allowed private (1), attempt 1 of queued before removal (2), attempt 1 of queued before scope drop (3),
    // channel.renamed (4), attempt 1 of held message (5), message.deleted (6), final fence (7).
    let texts: Vec<String> = all
        .iter()
        .filter_map(|r| match &r.parsed {
            Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) => Some(message.text.clone()),
            _ => None,
        })
        .collect();
    assert!(!texts.iter().any(|t| t == "foreign workspace secret"));
    assert!(!texts.iter().any(|t| t == "private without bot"));
    assert!(!texts.iter().any(|t| t == "posted after removal"));
    assert!(!texts.iter().any(|t| t == "posted without scope"));
    assert_eq!(texts.iter().filter(|t| t.as_str() == "queued before removal").count(), 1, "must not retry after leaving channel");
    assert_eq!(texts.iter().filter(|t| t.as_str() == "queued before scope drop").count(), 1, "must not retry after losing scope");
    assert_eq!(texts.iter().filter(|t| t.as_str() == "held secret text").count(), 1, "must not retry deleted/held message");
    assert!(texts.iter().any(|t| t == "final fence"));
}

/// Verifies a bot never receives events for its own messages, edits, deletes, reactions, or
/// incoming webhook posts, preventing self-loops.
#[sqlx::test]
async fn bot_never_receives_its_own_messages_or_webhook_posts(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let options = AppOptions {
        app_events: test_event_options(vec![receiver.addr]),
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp {
            name: "Echo Guard".into(),
            description: String::new(),
            scopes: vec![BotScope::MessagesRead, BotScope::MessagesWrite, BotScope::ReactionsWrite],
        })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    owner
        .call(SetEvents {
            app: app.id,
            url: receiver.url("/events"),
            events: vec![
                AppEventType::MessagePosted,
                AppEventType::MessageEdited,
                AppEventType::MessageDeleted,
                AppEventType::AppMention,
                AppEventType::ReactionAdded,
                AppEventType::ReactionRemoved,
            ],
        })
        .await
        .unwrap();

    let created_token = owner.call(CreateToken { app: app.id, name: "Bot".into() }).await.unwrap();
    let bot = bot_client(&owner, created_token.token);
    let bot_msg = bot.post(general, &format!("Self ping <@{}>", app.bot_member)).await;
    bot.call(EditMessage { message: bot_msg.id, text: "Self edited".into(), blocks: None }).await.unwrap();
    bot.call(React { message: bot_msg.id, emoji: "wave".into(), on: true }).await.unwrap();
    bot.call(React { message: bot_msg.id, emoji: "wave".into(), on: false }).await.unwrap();
    bot.call(DeleteMessage { message: bot_msg.id }).await.unwrap();

    let webhook = owner.call(CreateWebhook { app: app.id, channel: general, name: "Hook".into() }).await.unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{address}/hooks/{}/{}", webhook.info.id, webhook.secret.expose()))
        .json(&serde_json::json!({ "text": format!("Webhook self ping <@{}>", app.bot_member) }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Post one human message as a fence; only it should arrive.
    owner.post(general, "human fence").await;
    let _ = receiver.wait_events(1).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let events = receiver.events();
    assert_eq!(events.len(), 1, "bot should never receive its own posts, edits, deletes, reactions, or webhook posts");
    let Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) = &events[0].parsed else {
        panic!("expected human MessagePosted");
    };
    assert_eq!(message.text, "human fence");
}

/// Verifies strict per-channel FIFO ordering across retries, single delivery across two competing
/// servers, and fenced crash takeover when one server hangs mid-delivery.
#[sqlx::test]
async fn per_channel_order_two_servers_and_crash_takeover(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let clock = Clock::default();
    let bus = Bus::local();
    let base_opts = || AppOptions {
        clock: clock.clone(),
        app_events: AppEventsOptions {
            lease_ttl: Duration::from_secs(5),
            total_timeout: Duration::from_secs(20),
            retry_base_delay: Duration::from_secs(2),
            ..test_event_options(vec![receiver.addr])
        },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };

    // Start two competing servers on the same database and bus.
    let addr_a = serve_with(db.clone(), bus.clone(), base_opts()).await;
    let _addr_b = serve_with(db.clone(), bus.clone(), base_opts()).await;

    let owner = Person::founder(&addr_a, "Ada").await;
    let general = owner.channel("general").await;
    let ops = owner.call(CreateChannel { name: "ops".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let app =
        owner.call(CreateApp { name: "Order Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] }).await.unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    owner.call(InviteToChannel { channel: ops, members: vec![app.bot_member] }).await.unwrap();
    owner.call(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // 1. Order + two servers: fail attempt 1 of `g-1` in #general, post 4 more in #general and
    //    3 in #ops. #general must stay strictly ordered while #ops progresses freely.
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    owner.post(general, "g-1").await;
    receiver.wait_events(1).await;
    wait_history_len(&owner, app.id, 1).await;

    for i in 2..=5 {
        owner.post(general, &format!("g-{i}")).await;
    }
    for i in 1..=3 {
        owner.post(ops, &format!("o-{i}")).await;
    }
    // Wait for #ops deliveries while g-1 is backing off, then advance clock for g-1 retry.
    receiver.wait_events(4).await;
    clock.advance(Duration::from_secs(3));
    let batch = receiver.wait_events(9).await;

    // Deduplicate by event_id keeping the last (successful) attempt and check per-channel order.
    let mut by_channel: HashMap<_, Vec<String>> = HashMap::new();
    let mut seen_ids: HashSet<AppEventId> = HashSet::new();
    for req in &batch {
        let Some(AppEventRequest::Event { event_id, event: AppEventPayload::MessagePosted { message, .. }, .. }) = &req.parsed else {
            continue;
        };
        if seen_ids.insert(*event_id) {
            by_channel.entry(message.channel_id).or_default().push(message.text.clone());
        }
    }
    assert_eq!(by_channel.get(&general).unwrap(), &vec!["g-1", "g-2", "g-3", "g-4", "g-5"]);
    assert_eq!(by_channel.get(&ops).unwrap(), &vec!["o-1", "o-2", "o-3"]);

    // 2. Crash takeover: hang the first attempt of `takeover-1` (simulating a frozen server holding
    //    a lease), post `takeover-2` behind it, advance past `lease_ttl`, and confirm another server
    //    takes over `takeover-1` with the SAME event_id, then delivers `takeover-2`.
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    receiver.push_response(ScriptedResponse::Hold {
        arrived: Arc::clone(&arrived),
        release: Arc::clone(&release),
        status: StatusCode::INTERNAL_SERVER_ERROR,
    });
    owner.post(general, "takeover-1").await;
    tokio::time::timeout(PATIENCE, arrived.notified()).await.expect("first server should start delivering takeover-1");
    owner.post(general, "takeover-2").await;

    // Advance past `lease_ttl` (5s) so the second server steals the expired lease.
    clock.advance(Duration::from_secs(7));
    let after_takeover = receiver.wait_events(batch.len() + 3).await;
    let tail = &after_takeover[batch.len()..];
    let id_first_try = tail[0].event_id.as_deref().unwrap();
    let id_takeover_try = tail[1].event_id.as_deref().unwrap();
    assert_eq!(id_first_try, id_takeover_try, "takeover must reuse the exact same stable event_id");
    let Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) = &tail[2].parsed else {
        panic!("expected takeover-2 after takeover-1");
    };
    assert_eq!(message.text, "takeover-2");

    // Unblock the stale first server's HTTP 500 and confirm fencing keeps consecutive_failures at 0.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let status = owner.call(GetEvents { app: app.id, delivery_limit: None }).await.unwrap();
    assert_eq!(status.subscription.unwrap().consecutive_failures, 0);
}

/// Verifies SSRF protections (HTTPS-only, private/metadata/unlisted loopback addresses, cross-host
/// and 302 redirects), event log trimming protection for active subscriptions, and worker metrics.
#[sqlx::test]
async fn production_refuses_plain_http_and_private_addresses(db: PgPool) {
    // A production-mode server (empty loopback allowlist) refuses plain HTTP and private/metadata IPs.
    let prod_addr = serve(db, Bus::local()).await;
    let prod_owner = Person::founder(&prod_addr, "Prod").await;
    let prod_app = prod_owner
        .call(CreateApp { name: "Prod Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    for bad_url in [
        "http://hooks.example.com/events",
        "https://127.0.0.1/events",
        "https://10.0.0.1/events",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/events",
        "https://user:pass@hooks.example.com/events",
        "https://hooks.example.com:8443/events",
    ] {
        assert_eq!(
            prod_owner.refused(SetEvents { app: prod_app.id, url: bad_url.into(), events: vec![AppEventType::MessagePosted] }).await,
            ErrorCode::Invalid,
            "{bad_url} must be refused"
        );
    }
}

/// Verifies that redirects never reach an unlisted address, that trimming keeps the events an active
/// subscription still needs but not those of a paused one, and that metrics report the worker.
///
/// Only one server may run on this database. A second one with an empty loopback allowlist could
/// claim the delivery, fail it and record the history row this test waits for.
#[sqlx::test]
async fn redirects_trim_protection_and_metrics(db: PgPool) {
    // 1. Redirect safety: unlisted loopback target must receive 0 hits; cross-host, private, and 302
    //    redirects fail; same-host 307 redirect succeeds.
    let secret_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&secret_hits);
    let secret_router = Router::new().fallback(post(move || {
        let hits = Arc::clone(&hits_clone);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    }));
    let secret_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let secret_addr = secret_listener.local_addr().unwrap();
    let secret_task = tokio::spawn(async move {
        let _ = axum::serve(secret_listener, secret_router).await;
    });

    let receiver = LocalReceiver::start(Some(secret_addr)).await;
    let clock = Clock::default();
    let options = AppOptions {
        clock: clock.clone(),
        compliance: ComplianceOptions { event_log_ttl: Duration::from_secs(5 * 60), ..ComplianceOptions::default() },
        app_events: AppEventsOptions {
            max_delivery_age: Duration::from_secs(30 * 60),
            // Equal jitter is in [12.5m, 25m], so advancing 10m keeps the delivery pending while
            // crossing the 5m `event_log_ttl` boundary.
            retry_base_delay: Duration::from_secs(25 * 60),
            retry_max_delay: Duration::from_secs(25 * 60),
            pause_after_failures: 100,
            ..test_event_options(vec![receiver.addr])
        },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let (addr, app_handle) = serve_app(db.clone(), Bus::local(), options).await;
    let owner = Person::founder(&addr, "Ada").await;
    let general = owner.channel("general").await;
    let app =
        owner.call(CreateApp { name: "Safe Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] }).await.unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();

    for bad_target in [
        format!("http://{secret_addr}/events"),
        receiver.url("/redir-cross-host"),
        receiver.url("/redir-private"),
        receiver.url("/redir-302"),
    ] {
        assert_eq!(
            owner.refused(SetEvents { app: app.id, url: bad_target.clone(), events: vec![AppEventType::MessagePosted] }).await,
            ErrorCode::Invalid,
            "{bad_target} must be refused"
        );
    }
    assert_eq!(secret_hits.load(Ordering::SeqCst), 0, "unlisted loopback target must never be contacted");

    // Same-host 307 redirect succeeds cleanly.
    owner.call(SetEvents { app: app.id, url: receiver.url("/redir-same-host"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // 2. Event log trimming keeps events an active subscription still needs within `max_delivery_age`,
    //    and a paused subscription never blocks trimming.
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    let pending_msg = owner.post(general, "keep me until delivered").await;
    receiver.wait_events(1).await;
    wait_history_len(&owner, app.id, 1).await;

    // Advance 10 minutes: older than `event_log_ttl` (5m), still within `max_delivery_age` (30m).
    clock.advance(Duration::from_secs(10 * 60));
    let _ = trim_events_once(&app_handle).await.unwrap();
    let kept: bool = sqlx::query_scalar("select exists(select 1 from events where workspace_id = $1 and seq = $2)")
        .bind(owner.workspace.as_ref().unwrap().workspace.id)
        .bind(pending_msg.seq)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(kept, "active subscription within max_delivery_age must protect its needed event from trimming");

    // Pause the subscription (dead/inactive): trimming must now remove the expired event cleanly.
    owner.call(SetEventsPaused { app: app.id, paused: true }).await.unwrap();
    let report = trim_events_once(&app_handle).await.unwrap();
    assert!(report.trimmed_events >= 1);
    let still_there: bool = sqlx::query_scalar("select exists(select 1 from events where workspace_id = $1 and seq = $2)")
        .bind(owner.workspace.as_ref().unwrap().workspace.id)
        .bind(pending_msg.seq)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!still_there, "paused subscription must never block event trimming");

    // 3. Metrics report the `app_events` worker.
    let rendered = app_handle.metrics.render(&db);
    assert!(rendered.contains(r#"rivet_worker_runs_total{worker="app_events"} "#), "{rendered}");
    assert!(rendered.contains(r#"rivet_worker_oldest_due_age_seconds{worker="app_events"} "#), "{rendered}");

    secret_task.abort();
}

/// Verifies that changing a subscription's URL fences late `410 Gone` responses from the old URL
/// via subscription versioning, and that removing a subscription while a delivery is completing
/// finishes cleanly without deadlocking.
#[sqlx::test]
async fn url_change_fences_late_410_and_concurrent_remove_completes_cleanly(db: PgPool) {
    let old_receiver = LocalReceiver::start(None).await;
    let new_receiver = LocalReceiver::start(None).await;
    let options = AppOptions {
        app_events: AppEventsOptions {
            total_timeout: Duration::from_secs(20),
            lease_ttl: Duration::from_secs(30),
            ..test_event_options(vec![old_receiver.addr, new_receiver.addr])
        },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp { name: "Versioned Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();

    owner.call(SetEvents { app: app.id, url: old_receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // Hold a delivery in flight to `old_receiver` that will answer `410 Gone` once released.
    let arrived_old = Arc::new(Notify::new());
    let release_old = Arc::new(Notify::new());
    old_receiver.push_response(ScriptedResponse::Hold {
        arrived: Arc::clone(&arrived_old),
        release: Arc::clone(&release_old),
        status: StatusCode::GONE,
    });
    owner.post(general, "switched url event").await;
    tokio::time::timeout(PATIENCE, arrived_old.notified()).await.expect("old receiver should receive in-flight request");

    // Switch the subscription to `new_receiver` while the old request is still in flight.
    owner.call(SetEvents { app: app.id, url: new_receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // Release the old receiver's late `410 Gone`: it must NOT delete or fail the new subscription.
    release_old.notify_one();
    let delivered = new_receiver
        .wait_events_until(|events| {
            events.iter().any(|r| {
                matches!(&r.parsed, Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) if message.text == "switched url event")
            })
        })
        .await;
    assert!(!delivered.is_empty());

    let state = owner.call(GetEvents { app: app.id, delivery_limit: Some(10) }).await.unwrap();
    let sub = state.subscription.expect("late 410 for old URL must never delete the new subscription");
    assert_eq!(sub.url, new_receiver.url("/events"));
    assert!(!sub.paused);
    assert_eq!(sub.consecutive_failures, 0);
    assert!(state.has_signing_secret);

    // Concurrent `removeEvents` while a delivery is completing must not deadlock.
    let arrived_rm = Arc::new(Notify::new());
    let release_rm = Arc::new(Notify::new());
    new_receiver.push_response(ScriptedResponse::Hold {
        arrived: Arc::clone(&arrived_rm),
        release: Arc::clone(&release_rm),
        status: StatusCode::INTERNAL_SERVER_ERROR,
    });
    owner.post(general, "remove while in flight").await;
    tokio::time::timeout(PATIENCE, arrived_rm.notified()).await.expect("new receiver should receive in-flight request");

    let remove_owner = owner.clone();
    let app_id = app.id;
    let remove_task = tokio::spawn(async move { remove_owner.call(RemoveEvents { app: app_id }).await.unwrap() });
    release_rm.notify_one();
    tokio::time::timeout(PATIENCE, remove_task).await.expect("removeEvents must not deadlock").unwrap();

    let gone = owner.call(GetEvents { app: app.id, delivery_limit: None }).await.unwrap();
    assert!(gone.subscription.is_none());
    assert!(!gone.has_signing_secret);
}

/// Verifies `next_pending_deadline` ignores blocked followers and full-capacity rows without
/// losing wake-ups, and that empty-batch ingest advances cleanly over trimmed events without
/// skipping subsequent commits.
#[sqlx::test]
async fn deadline_skips_unclaimable_rows_wakes_on_freed_capacity_and_empty_ingest_keeps_new_events(db: PgPool) {
    let receiver = LocalReceiver::start(None).await;
    let clock = Clock::default();
    let options = AppOptions {
        clock: clock.clone(),
        compliance: ComplianceOptions { event_log_ttl: Duration::from_secs(60), ..ComplianceOptions::default() },
        app_events: AppEventsOptions {
            // Long poll interval proves freeing a concurrency slot wakes the worker immediately
            // rather than waiting for the next poll tick.
            poll_interval: Duration::from_secs(60),
            max_app_deliveries: 1,
            retry_base_delay: Duration::from_secs(20 * 60),
            retry_max_delay: Duration::from_secs(20 * 60),
            max_delivery_age: Duration::from_secs(30 * 60),
            total_timeout: Duration::from_secs(20),
            lease_ttl: Duration::from_secs(30),
            allowed_loopback_targets: vec![receiver.addr],
            ..AppEventsOptions::default()
        },
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        ..AppOptions::default()
    };
    let (addr, app_handle) = serve_app(db.clone(), Bus::local(), options).await;
    let owner = Person::founder(&addr, "Ada").await;
    let general = owner.channel("general").await;
    let ops = owner.call(CreateChannel { name: "ops".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let app = owner
        .call(CreateApp { name: "Capacity Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] })
        .await
        .unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    owner.call(InviteToChannel { channel: ops, members: vec![app.bot_member] }).await.unwrap();
    owner.call(SetEvents { app: app.id, url: receiver.url("/events"), events: vec![AppEventType::MessagePosted] }).await.unwrap();

    // 1. Hold channel #general at full per-app capacity (`max_app_deliveries = 1`) while #ops has a
    //    due delivery waiting. Releasing #general must wake the worker immediately (well under 60s).
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    receiver.push_response(ScriptedResponse::Hold { arrived: Arc::clone(&arrived), release: Arc::clone(&release), status: StatusCode::OK });
    owner.post(general, "cap-1").await;
    tokio::time::timeout(PATIENCE, arrived.notified()).await.expect("cap-1 should occupy the sole app slot");

    owner.post(ops, "cap-2").await;
    // Wait until `cap-2` is ingested into `app_event_deliveries`, then confirm `next_pending_deadline`
    // returns `None` while the app is at capacity (never spinning on `cap-2`).
    let ingest_deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let queued: i64 =
            sqlx::query_scalar("select count(*) from app_event_deliveries where app_id = $1").bind(app.id).fetch_one(&db).await.unwrap();
        if queued >= 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < ingest_deadline, "cap-2 should be ingested into deliveries");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let now = app_handle.now();
    let cap = now.checked_add(jiff::SignedDuration::from_secs(3600)).unwrap();
    assert_eq!(
        app_handle.app_events.next_pending_deadline(&db, now, cap).await.unwrap(),
        None,
        "full-capacity app must not return an immediate deadline"
    );

    // Release `cap-1`; `cap-2` must arrive promptly via wake without waiting for the 60s poll interval.
    release.notify_one();
    tokio::time::timeout(
        Duration::from_secs(10),
        receiver.wait_events_until(|events| {
            events.iter().any(|r| {
                matches!(&r.parsed, Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) if message.text == "cap-2")
            })
        }),
    )
    .await
    .expect("freed capacity must wake the worker promptly without a lost wake-up");

    // 2. Head-of-line retry in #general blocks a due follower in #general: `next_pending_deadline`
    //    must return E1's future retry time (`> now`), never E2's past `next_attempt_at`.
    receiver.push_response(ScriptedResponse::Status(StatusCode::INTERNAL_SERVER_ERROR));
    owner.post(general, "head-retry").await;
    wait_history_len(&owner, app.id, 3).await;
    owner.post(general, "blocked-follower").await;

    let follower_deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let queued: i64 =
            sqlx::query_scalar("select count(*) from app_event_deliveries where app_id = $1").bind(app.id).fetch_one(&db).await.unwrap();
        if queued >= 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < follower_deadline, "blocked-follower should be ingested");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let check_now = app_handle.now();
    let check_cap = check_now.checked_add(jiff::SignedDuration::from_secs(3600)).unwrap();
    let deadline = app_handle.app_events.next_pending_deadline(&db, check_now, check_cap).await.unwrap();
    assert!(
        deadline.is_some_and(|ts| ts > check_now),
        "deadline must point to the head row's future retry, not the due follower: {deadline:?} vs {check_now:?}"
    );

    // 3. Pause, post and trim old events so `events` is empty past `cursor_seq`, resume, and verify
    //    the empty-batch cursor advance never skips a subsequent event.
    owner.call(SetEventsPaused { app: app.id, paused: true }).await.unwrap();
    owner.post(ops, "trimmed-while-paused").await;
    clock.advance(Duration::from_secs(35 * 60));
    let _ = trim_events_once(&app_handle).await.unwrap();

    owner.call(SetEventsPaused { app: app.id, paused: false }).await.unwrap();
    owner.post(ops, "after-empty-ingest").await;
    receiver
        .wait_events_until(|events| {
            events.iter().any(|r| {
                matches!(&r.parsed, Some(AppEventRequest::Event { event: AppEventPayload::MessagePosted { message, .. }, .. }) if message.text == "after-empty-ingest")
            })
        })
        .await;
}
